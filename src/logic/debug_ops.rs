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
    MonitorHandle, MonitorSnapshot, PAGE_AUDIO, PAGE_BATTERY, PAGE_BLE, PAGE_CLOCK, PAGE_FX,
    PAGE_LIST, PAGE_MIC, PAGE_MONITOR, PAGE_MP3, PAGE_PERF, PAGE_SCREEN_TEST, PAGE_SD, PAGE_SYSTEM,
    PAGE_TEXT, PAGE_WIFI,
};
use super::sd_ops::SdRemote;

/// Command codes carried by the mailbox (`cmd` form field values in
/// `drivers::wifi` map onto these).
pub const CMD_PAGE: u32 = 1;
pub const CMD_MP3: u32 = 2;
pub const CMD_AP: u32 = 3;
pub const CMD_LOGLEVEL: u32 = 4;
pub const CMD_CLEARLOG: u32 = 5;
pub const CMD_TOUCH: u32 = 6;
pub const CMD_MEMDUMP: u32 = 7;
pub const CMD_DIAG: u32 = 8;
pub const CMD_MP3STAT: u32 = 9;
pub const CMD_DORO_RELOAD: u32 = 10;
pub const CMD_THEME_RELOAD: u32 = 11;
pub const CMD_MIC: u32 = 12;

/// Response codes: 0 = OK, negative = executor error.
pub const RESP_OK: i32 = 0;
pub const RESP_ERR: i32 = -1;
/// A touch script is already running (no other executor error
/// distinguished busy before; the HTTP layer maps this to 409).
pub const RESP_BUSY: i32 = -2;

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
static REQ_ARG2: AtomicU32 = AtomicU32::new(0);
static REQ_ARG3: AtomicU32 = AtomicU32::new(0);
static RESP_CODE: AtomicI32 = AtomicI32::new(0);

/// Submit one command. False when a command is already in flight
/// (the HTTP layer maps that to 409 busy).
pub fn submit(cmd: u32, arg: u32) -> bool {
    submit3(cmd, arg, 0, 0)
}

/// Submit one command with two extra packed args (touch:
/// `arg=(y<<16)|x`, `arg2=(y2<<16)|x2`, `arg3` bit16=is_drag +
/// low16 fling_vy as i16 bits). False when in flight (409 busy).
pub fn submit3(cmd: u32, arg: u32, arg2: u32, arg3: u32) -> bool {
    if REQ_STATE
        .compare_exchange(ST_IDLE, ST_FILLING, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    REQ_CMD.store(cmd, Ordering::Relaxed);
    REQ_ARG.store(arg, Ordering::Relaxed);
    REQ_ARG2.store(arg2, Ordering::Relaxed);
    REQ_ARG3.store(arg3, Ordering::Relaxed);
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
// --- Touch injection script ---
//
// The mirui recognizer derives fling velocity from the LAST
// segment (last Move/Down -> Up delta over the recognizer's tick
// interval), not from the whole-stroke average. So a drag must be
// paced one interpolated Move per service() call (each segment
// clears the >12 px cumulative slop), and a non-fling drag must
// end with a same-coordinate Up (last segment = 0 -> vy=0, no
// accidental fling). A fling instead extrapolates the Up along y
// by fling_vy * ~33 ms (one recognizer tick), giving the last
// segment a matching dy. Executed only from service()/execute()
// on the CPU0 main loop (single-threaded), hence a plain static.
#[derive(Clone, Copy, PartialEq)]
enum TouchPhase {
    Idle,
    DownPending,
    TapHold,
    DragMove,
    DragHold,
    UpPending,
}

#[derive(Clone, Copy)]
struct TouchScript {
    phase: TouchPhase,
    is_drag: bool,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    step: i32,
    total: i32,
    hold_left: u8,
    age: u32,
    down_sent: bool,
    last_x: i32,
    last_y: i32,
    up_x: i32,
    up_y: i32,
}

impl TouchScript {
    const IDLE: Self = Self {
        phase: TouchPhase::Idle,
        is_drag: false,
        x0: 0, y0: 0, x1: 0, y1: 0,
        step: 0, total: 0, hold_left: 0, age: 0,
        down_sent: false, last_x: 0, last_y: 0, up_x: 0, up_y: 0,
    };
}

static mut TOUCH_SCRIPT: TouchScript = TouchScript::IDLE;

/// # Safety: main-loop only (service/execute never concurrent).
unsafe fn touch_script() -> &'static mut TouchScript {
    unsafe { &mut *core::ptr::addr_of_mut!(TOUCH_SCRIPT) }
}

fn touch_isqrt(n: i32) -> i32 {
    let (mut lo, mut hi) = (0i32, 1024i32);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if mid * mid <= n { lo = mid; } else { hi = mid - 1; }
    }
    lo
}

fn touch_emit(edge: crate::drivers::touch::TouchEdge, x: i32, y: i32) -> bool {
    crate::drivers::touch::inject_push(crate::drivers::touch::TouchEvent { edge, x, y })
}

/// One tick of the active touch script (CPU0 main loop).
fn service_touch() {
    use crate::drivers::touch::TouchEdge;
    // SAFETY: service()/execute() run only on the main loop.
    let s = unsafe { touch_script() };
    if s.phase == TouchPhase::Idle {
        return;
    }
    s.age += 1;
    if s.age > 96 {
        // Safety valve: never strand a synthetic finger.
        if s.down_sent {
            let _ = touch_emit(TouchEdge::Up, s.last_x, s.last_y);
        }
        *s = TouchScript::IDLE;
        return;
    }
    match s.phase {
        TouchPhase::Idle => {}
        TouchPhase::DownPending => {
            if touch_emit(TouchEdge::Down, s.x0, s.y0) {
                s.down_sent = true;
                s.last_x = s.x0;
                s.last_y = s.y0;
                if s.is_drag {
                    s.step = 0;
                    s.phase = TouchPhase::DragMove;
                } else {
                    s.hold_left = 2;
                    s.up_x = s.x0;
                    s.up_y = s.y0;
                    s.phase = TouchPhase::TapHold;
                }
            }
        }
        TouchPhase::TapHold | TouchPhase::DragHold => {
            if s.hold_left > 0 {
                s.hold_left -= 1;
            } else {
                s.phase = TouchPhase::UpPending;
                if touch_emit(TouchEdge::Up, s.up_x, s.up_y) {
                    *s = TouchScript::IDLE;
                }
            }
        }
        TouchPhase::DragMove => {
            let step = s.step + 1;
            let (mx, my) = if step >= s.total {
                (s.x1, s.y1)
            } else {
                (
                    s.x0 + (s.x1 - s.x0) * step / s.total,
                    s.y0 + (s.y1 - s.y0) * step / s.total,
                )
            };
            if touch_emit(TouchEdge::Move, mx, my) {
                s.last_x = mx;
                s.last_y = my;
                s.step = step;
                if step >= s.total {
                    s.hold_left = 2;
                    s.phase = TouchPhase::DragHold;
                }
            }
        }
        TouchPhase::UpPending => {
            if touch_emit(TouchEdge::Up, s.up_x, s.up_y) {
                *s = TouchScript::IDLE;
            }
        }
    }
}

// --- Internal-SRAM dump session ---
//
// A memdump runs cooperatively over many service() calls (one
// 512 B step per call, writing MEMDUMP.BIN through the SdRemote
// mailbox like debug_log), so unlike the one-shot commands it
// cannot complete inside execute(): execute() only creates the
// session, service() then steps it to completion. Main-loop only
// (single-threaded), hence a plain static like TOUCH_SCRIPT;
// MEMDUMP_ACTIVE mirrors presence for the wifi task's queue gate.
static mut MEMDUMP_SESSION: Option<crate::logic::memdump::DumpSession> = None;
static MEMDUMP_ACTIVE: AtomicU32 = AtomicU32::new(0);

/// # Safety: main-loop only (service/execute never concurrent).
unsafe fn memdump_session() -> &'static mut Option<crate::logic::memdump::DumpSession> {
    unsafe { &mut *core::ptr::addr_of_mut!(MEMDUMP_SESSION) }
}

/// Queue an internal-SRAM dump to MEMDUMP.BIN on the card.
/// False while a dump session is active (or the mailbox is busy;
/// the HTTP layer maps both to 409 busy).
pub fn queue_memdump() -> bool {
    if MEMDUMP_ACTIVE.load(Ordering::Relaxed) != 0 {
        return false;
    }
    submit(CMD_MEMDUMP, 0)
}

/// One 512 B step of the active dump session (CPU0 main loop).
fn service_memdump(sd: &mut SdRemote) {
    // SAFETY: main-loop only (see above).
    let s = unsafe { memdump_session() };
    let Some(session) = s.as_mut() else { return };
    if session.service(sd) {
        *s = None;
        MEMDUMP_ACTIVE.store(0, Ordering::Relaxed);
    }
}

/// Load a validated tap/drag script; RESP_BUSY if one is active.
/// `fling_vy` is only meaningful for drags.
fn execute_touch_script(x: i32, y: i32, x2: i32, y2: i32, is_drag: bool, fling_vy: i16) -> i32 {
    // SAFETY: main-loop only (via execute()).
    let s = unsafe { touch_script() };
    if s.phase != TouchPhase::Idle {
        return RESP_BUSY;
    }
    let dy = if is_drag && fling_vy != 0 {
        ((fling_vy as i32) * 33 / 1000).clamp(-150, 150)
    } else { 0 };
    let total = if is_drag {
        let dist = touch_isqrt((x2 - x) * (x2 - x) + (y2 - y) * (y2 - y));
        (dist / 13).clamp(1, 8)
    } else { 0 };
    *s = TouchScript {
        phase: TouchPhase::DownPending,
        is_drag,
        x0: x, y0: y, x1: x2, y1: y2,
        step: 0, total, hold_left: 0, age: 0,
        down_sent: false, last_x: x, last_y: y,
        up_x: if is_drag { x2.clamp(0, 359) } else { x },
        up_y: if is_drag { (y2 + dy).clamp(0, 359) } else { y },
    };
    RESP_OK
}

fn execute(handle: &MonitorHandle, cmd: u32, arg: u32, arg2: u32, arg3: u32, diag: &dyn Fn() -> alloc::string::String, mp3stat: &dyn Fn() -> alloc::string::String) -> i32 {
    match cmd {
        CMD_PAGE => {
            match arg as u8 {
                PAGE_LIST => handle.goto_list(),
                PAGE_CLOCK => handle.goto_clock(),
                PAGE_MONITOR => handle.goto_monitor(),
                PAGE_SD => handle.goto_sd(),
                PAGE_TEXT => handle.goto_text(),
                PAGE_MP3 => handle.goto_mp3(),
                PAGE_AUDIO => handle.goto_audio(),
                PAGE_FX => handle.model.goto_fx(),
                PAGE_WIFI => handle.model.goto_wifi(),
                PAGE_PERF => handle.goto_perf(),
                PAGE_SCREEN_TEST => handle.goto_screen_test(),
                PAGE_BATTERY => handle.goto_battery(),
                PAGE_SYSTEM => handle.goto_system(),
                PAGE_BLE => handle.goto_ble(),
                PAGE_MIC => handle.goto_mic(),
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
        CMD_TOUCH => {
            // arg=(y<<16)|x, arg2=(y2<<16)|x2 (0xFFFF/coord =
            // absent), arg3 bit16=is_drag, low16=fling_vy i16.
            let x = (arg & 0xFFFF) as i32;
            let y = ((arg >> 16) & 0xFFFF) as i32;
            let x2 = (arg2 & 0xFFFF) as i32;
            let y2 = ((arg2 >> 16) & 0xFFFF) as i32;
            let is_drag = arg3 & (1 << 16) != 0;
            let fling_vy = (arg3 & 0xFFFF) as u16 as i16;
            // RESP_ERR is this file's invalid-arg code (no
            // RESP_INVALID exists); 0xFFFF sentinel fails <360.
            if x >= 360 || y >= 360 {
                return RESP_ERR;
            }
            if is_drag && (x2 >= 360 || y2 >= 360) {
                return RESP_ERR;
            }
            execute_touch_script(x, y, x2, y2, is_drag, fling_vy)
        }
        CMD_MEMDUMP => {
            // Long-running: only create the session here (RESP_OK
            // = queued ack); service_memdump() steps it to done.
            // SAFETY: main-loop only (see MEMDUMP_SESSION).
            let s = unsafe { memdump_session() };
            if s.is_some() {
                return RESP_BUSY;
            }
            *s = Some(crate::logic::memdump::DumpSession::new());
            MEMDUMP_ACTIVE.store(1, Ordering::Relaxed);
            RESP_OK
        }
        CMD_DIAG => {
            let text = diag();
            for line in text.split('\n') {
                crate::dlog!("[DIAG] {}", line);
            }
            RESP_OK
        }
        CMD_MP3STAT => {
            let text = mp3stat();
            for (i, line) in text.split('\n').enumerate() {
                if i == 0 {
                    crate::dlog!("[MP3STAT] {}", line);
                } else {
                    crate::dlog!("[MP3STB] {}", line);
                }
            }
            RESP_OK
        }
        CMD_DORO_RELOAD => {
            crate::logic::doro::request_reload();
            RESP_OK
        }
        CMD_THEME_RELOAD => {
            crate::logic::theme_cfg::request_reload();
            RESP_OK
        }
        CMD_MIC => {
            let ms = if arg == 0 { crate::logic::mic::DEFAULT_MS } else { arg };
            if !(crate::logic::mic::MIN_MS..=crate::logic::mic::MAX_MS).contains(&ms) {
                return RESP_ERR;
            }
            if crate::logic::mic::start(ms) { RESP_OK } else { RESP_BUSY }
        }
        _ => RESP_ERR,
    }
}

/// Main-loop service: run one pending command, then service the
/// reboot countdown (flush the SD log first, then reset).
pub fn service(handle: &MonitorHandle, sd: &mut SdRemote, diag: &dyn Fn() -> alloc::string::String, mp3stat: &dyn Fn() -> alloc::string::String) {
    if REQ_STATE.load(Ordering::Relaxed) == ST_PENDING {
        let cmd = REQ_CMD.load(Ordering::Relaxed);
        let arg = REQ_ARG.load(Ordering::Relaxed);
        let arg2 = REQ_ARG2.load(Ordering::Relaxed);
        let arg3 = REQ_ARG3.load(Ordering::Relaxed);
        let code = execute(handle, cmd, arg, arg2, arg3, diag, mp3stat);
        RESP_CODE.store(code, Ordering::Relaxed);
        let done_state = if code == RESP_OK { ST_DONE } else { ST_ERR };
        let _ = REQ_STATE.compare_exchange(ST_PENDING, done_state, Ordering::Relaxed, Ordering::Relaxed);
        crate::dlog!("[DBG] cmd={} arg={} resp={}", cmd, arg, code);
    }
    service_memdump(sd);
    service_touch();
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
