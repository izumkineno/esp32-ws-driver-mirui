//! WiFi debug bridge: monitor mirror atomics + single-slot command
//! mailbox + deferred reboot, consumed by the main loop.
//!
//! The HTTP tasks (CPU0, wifi.rs) never touch the model or the SD
//! card directly: they publish a [`MonitorSnapshot`] mirror here
//! (one `AtomicU32` per field, written by `publish_snapshot` from
//! the main loop) and submit one command at a time through the
//! mailbox below; [`service`] runs on the main loop and executes
//! it. This mirrors the `sd_ops` mailbox discipline.

use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

use embassy_time::Timer;

use super::model::{
    MonitorHandle, MonitorSnapshot, PAGE_AUDIO, PAGE_FX, PAGE_LIST, PAGE_MONITOR, PAGE_MP3,
    PAGE_SD, PAGE_TEXT, PAGE_WIFI,
};
use super::sd_ops::SdRemote;

/// Command codes carried by the mailbox (`cmd` form field values in
/// `drivers::wifi` map onto these).
pub const CMD_PAGE: u32 = 1;
pub const CMD_MP3: u32 = 2;
pub const CMD_AP: u32 = 3;
pub const CMD_LOGLEVEL: u32 = 4;
pub const CMD_CLEARLOG: u32 = 5;

/// Response codes: 0 = OK, negative = executor error.
pub const RESP_OK: i32 = 0;
pub const RESP_ERR: i32 = -1;

/// Model MP3 state codes (`logic::mp3`: ST_IDLE=0, ST_PLAYING=1,
/// ST_PAUSED=2; the player adds local ST_FINISHED=3 / ST_ERROR=4
/// which it mirrors back into the model as Idle). "Stopped" for
/// the reboot gate is therefore the Idle value 0.
pub const MP3_IDLE: u16 = 0;
pub const MP3_PLAYING: u16 = 1;
pub const MP3_PAUSED: u16 = 2;

// --- Monitor mirror (one atomic per field) ---

/// Mirror fields read by the HTTP status endpoint.
#[derive(Clone, Copy)]
pub enum MirrorField {
    HeapUsed,
    HeapTotal,
    PsramUsed,
    PsramTotal,
    FlashUsed,
    FlashTotal,
    SdPresent,
    SdTotalMib,
    SdFreeMib,
    SdFreeKnown,
    BattMv,
    BattPct,
    Cpu0,
    Cpu1,
    UptimeS,
    Page,
    SdFail,
    DiscReason,
    Mp3State,
    Mp3PosS,
    Mp3TotalS,
}

const MIRROR_COUNT: usize = 21;

static MIRROR: [AtomicU32; MIRROR_COUNT] = [const { AtomicU32::new(0) }; MIRROR_COUNT];

fn mirror_store(field: MirrorField, v: u32) {
    MIRROR[field as usize].store(v, Ordering::Relaxed);
}

/// Read one mirrored field (0 until the first publish).
pub fn mirror(field: MirrorField) -> u32 {
    MIRROR[field as usize].load(Ordering::Relaxed)
}

/// Publish one snapshot instant into the mirror atomics (main loop,
/// ~1 Hz next to `MonitorHandle::update`).
pub fn publish_snapshot(
    snap: &MonitorSnapshot,
    page: u8,
    sd_fail: u32,
    disc_reason: u32,
    mp3_state: u16,
    mp3_pos_s: u32,
    mp3_total_s: u32,
) {
    mirror_store(MirrorField::HeapUsed, snap.heap_used_kib);
    mirror_store(MirrorField::HeapTotal, snap.heap_total_kib);
    mirror_store(MirrorField::PsramUsed, snap.psram_used_kib);
    mirror_store(MirrorField::PsramTotal, snap.psram_total_kib);
    mirror_store(MirrorField::FlashUsed, snap.flash_used_kib);
    mirror_store(MirrorField::FlashTotal, snap.flash_total_kib);
    mirror_store(MirrorField::SdPresent, snap.sd_present as u32);
    mirror_store(MirrorField::SdTotalMib, snap.sd_total_mib);
    mirror_store(MirrorField::SdFreeMib, snap.sd_free_mib);
    mirror_store(MirrorField::SdFreeKnown, snap.sd_free_known as u32);
    mirror_store(MirrorField::BattMv, snap.battery_mv as u32);
    mirror_store(MirrorField::BattPct, snap.battery_pct as u32);
    mirror_store(MirrorField::Cpu0, snap.cpu0_pct as u32);
    mirror_store(MirrorField::Cpu1, snap.cpu1_pct as u32);
    mirror_store(MirrorField::UptimeS, snap.uptime_s);
    mirror_store(MirrorField::Page, page as u32);
    mirror_store(MirrorField::SdFail, sd_fail);
    mirror_store(MirrorField::DiscReason, disc_reason);
    mirror_store(MirrorField::Mp3State, mp3_state as u32);
    mirror_store(MirrorField::Mp3PosS, mp3_pos_s);
    mirror_store(MirrorField::Mp3TotalS, mp3_total_s);
}

/// Mirrored MP3 state (model enum values: 0 idle, 1 playing, 2 paused).
pub fn mp3_state() -> u16 {
    mirror(MirrorField::Mp3State) as u16
}

// --- Command mailbox (single slot, BSS well under 64 B) ---

const ST_IDLE: u32 = 0;
const ST_FILLING: u32 = 1;
const ST_PENDING: u32 = 2;
const ST_DONE: u32 = 3;
const ST_ERR: u32 = 4;

static REQ_STATE: AtomicU32 = AtomicU32::new(ST_IDLE);
static REQ_CMD: AtomicU32 = AtomicU32::new(0);
static REQ_ARG: AtomicU32 = AtomicU32::new(0);
static RESP_CODE: AtomicI32 = AtomicI32::new(0);

/// Submit one command. False when a command is already in flight
/// (the HTTP layer maps that to 409 busy).
pub fn submit(cmd: u32, arg: u32) -> bool {
    if REQ_STATE
        .compare_exchange(ST_IDLE, ST_FILLING, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    REQ_CMD.store(cmd, Ordering::Relaxed);
    REQ_ARG.store(arg, Ordering::Relaxed);
    RESP_CODE.store(RESP_ERR, Ordering::Relaxed);
    REQ_STATE.store(ST_PENDING, Ordering::Relaxed);
    true
}

/// Poll for the executor result (wifi task side, `sd_ops::execute`
/// pattern): `Some(code)` once DONE/ERR lands, `None` on timeout.
/// Consuming a result frees the slot for the next submit.
pub async fn await_result(timeout_ms: u32) -> Option<i32> {
    let steps = (timeout_ms / 5).max(1);
    for _ in 0..steps {
        let st = REQ_STATE.load(Ordering::Relaxed);
        if st == ST_DONE || st == ST_ERR {
            let code = RESP_CODE.load(Ordering::Relaxed);
            let _ = REQ_STATE.compare_exchange(st, ST_IDLE, Ordering::Relaxed, Ordering::Relaxed);
            return Some(code);
        }
        Timer::after_millis(5).await;
    }
    // Timed out: best-effort reclaim so a wedged executor cannot
    // brick the slot forever (the executor only acts on PENDING).
    let _ = REQ_STATE.compare_exchange(ST_PENDING, ST_IDLE, Ordering::Relaxed, Ordering::Relaxed);
    None
}

// --- Deferred reboot ---

/// Main-loop ticks left before reset (0 = none pending). Set to 30
/// (~500 ms at the main-loop frame cadence) by `request_reboot` so
/// the HTTP response flushes before the device goes down.
static REBOOT_TICKS: AtomicU32 = AtomicU32::new(0);
static REBOOT_FORCE: AtomicU32 = AtomicU32::new(0);

/// Ask the main loop to flush the SD log and reset shortly after.
/// The MP3-busy gate lives at the HTTP layer (`force` bypasses it).
pub fn request_reboot(force: bool) {
    REBOOT_FORCE.store(force as u32, Ordering::Relaxed);
    REBOOT_TICKS.store(30, Ordering::Relaxed);
}

fn execute(handle: &MonitorHandle, cmd: u32, arg: u32) -> i32 {
    match cmd {
        CMD_PAGE => {
            match arg as u8 {
                PAGE_LIST => handle.goto_list(),
                PAGE_MONITOR => handle.goto_monitor(),
                PAGE_SD => handle.goto_sd(),
                PAGE_TEXT => handle.goto_text(),
                PAGE_MP3 => handle.goto_mp3(),
                PAGE_AUDIO => handle.goto_audio(),
                PAGE_FX => handle.model.goto_fx(),
                PAGE_WIFI => handle.model.goto_wifi(),
                _ => return RESP_ERR,
            }
            RESP_OK
        }
        // arg: 0 = stop (Idle), 1 = play (Playing), 2 = pause
        // (Paused) — the model enum in `logic::mp3`.
        CMD_MP3 => match arg {
            0 => { handle.set_mp3_state(MP3_IDLE as u8); RESP_OK }
            1 => { handle.set_mp3_state(MP3_PLAYING as u8); RESP_OK }
            2 => { handle.set_mp3_state(MP3_PAUSED as u8); RESP_OK }
            _ => return RESP_ERR,
        },
        CMD_AP => {
            crate::drivers::wifi::set_ap(arg != 0);
            RESP_OK
        }
        CMD_LOGLEVEL => {
            crate::esp::dbglog::set_ring_on(arg != 0);
            RESP_OK
        }
        CMD_CLEARLOG => {
            crate::esp::dbglog::reset();
            RESP_OK
        }
        _ => RESP_ERR,
    }
}

/// Main-loop service: run one pending command, then service the
/// reboot countdown (flush the SD log first, then reset).
pub fn service(handle: &MonitorHandle, sd: &mut SdRemote) {
    if REQ_STATE.load(Ordering::Relaxed) == ST_PENDING {
        let cmd = REQ_CMD.load(Ordering::Relaxed);
        let arg = REQ_ARG.load(Ordering::Relaxed);
        let code = execute(handle, cmd, arg);
        RESP_CODE.store(code, Ordering::Relaxed);
        let done_state = if code == RESP_OK { ST_DONE } else { ST_ERR };
        let _ = REQ_STATE.compare_exchange(ST_PENDING, done_state, Ordering::Relaxed, Ordering::Relaxed);
        crate::dlog!("[DBG] cmd={} arg={} resp={}", cmd, arg, code);
    }
    let ticks = REBOOT_TICKS.load(Ordering::Relaxed);
    if ticks > 0 {
        if ticks == 1 {
            REBOOT_TICKS.store(0, Ordering::Relaxed);
            let _ = REBOOT_FORCE.load(Ordering::Relaxed);
            crate::dlog!("[DBG] reboot requested: flushing SD log");
            crate::logic::debug_log::flush_now(sd);
            // esp-hal 1.3.0 `system::software_reset() -> !`
            // (registry esp-hal-1.3.0/src/system/mod.rs:336).
            esp_hal::system::software_reset();
        } else {
            REBOOT_TICKS.store(ticks - 1, Ordering::Relaxed);
        }
    }
}
