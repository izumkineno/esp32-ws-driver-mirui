//! SD log sink: drains the PSRAM `dbglog` ring to `DEBUG.LOG` on
//! the card, gated by a root `DEBUG.CFG` (`enable=`, `token=`,
//! `level=off|all`, `flush_secs=`). All SD access goes through the
//! `sd_ops` single mailbox (`submit`/`poll_result`), so this state
//! machine never touches the card directly and never blocks a
//! main-loop tick for more than one op.
//!
//! Concurrency: `STATE` is touched only from the main loop
//! (cooperative, no `await` while held — `service`/`flush_now`
//! are synchronous). The config mirrors (`ENABLE`/`LEVEL_ALL`/
//! `FLUSH_SECS_M`) and the token are published with Release stores
//! after a one-time parse and read from WiFi tasks; `status`
//! mirrors are atomic for the same reason.

extern crate alloc;

use alloc::string::String;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use crate::drivers::sd_write::WErr;
use crate::esp::dbglog;
use crate::logic::sd_ops::{self, SdRemote};

const CFG_PATH: &[u8] = b"DEBUG.CFG";
const LOG_PATH: &[u8] = b"DEBUG.LOG";
const CFG_WANT: u32 = 2048;
const STAGE_LEN: usize = 4096;
/// Ring occupancy that forces an early flush (lines).
const OCCUPANCY_FLUSH: u32 = 384;
/// An op whose DONE never arrives (e.g. an FM `execute` claimed
/// the slot) is abandoned and retried after this.
const INFLIGHT_TIMEOUT_MS: u64 = 2000;

static ENABLE: AtomicU8 = AtomicU8::new(0);
/// 1 = all (default), 0 = off.
static LEVEL_ALL: AtomicU8 = AtomicU8::new(1);
static FLUSH_SECS_M: AtomicU32 = AtomicU32::new(2);
static RADIO_START: AtomicBool = AtomicBool::new(false);
static TOKEN_LEN: AtomicU8 = AtomicU8::new(0);
/// Written once at parse (before the Release store of `ENABLE`),
/// read afterwards by `token_matches` on WiFi tasks.
/// `UnsafeCell` in a static needs an explicit `Sync` witness for
/// the Release/Acquire publication handshake in `token_matches`.
struct TokenCell(UnsafeCell<[u8; 32]>);
// SAFETY: single writer (parse) + ENABLE Release/Acquire ordering.
unsafe impl Sync for TokenCell {}
static TOKEN: TokenCell = TokenCell(UnsafeCell::new([0; 32]));
static FLUSHED_M: AtomicU32 = AtomicU32::new(0);
static SD_LOG_OK: AtomicBool = AtomicBool::new(false);
static URGENT: AtomicBool = AtomicBool::new(false);
static STAGING: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Init,
    Truncate,
    TruncateFinish,
    Header,
    Run,
    Disabled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    ReadCfg,
    BeginTrunc,
    FinishTrunc,
    HeaderAppend,
    RunAppend,
}

#[derive(Clone, Copy)]
struct Inflight {
    kind: Kind,
    since_ms: u64,
    cursor_after: u32,
}

struct State {
    phase: Phase,
    inflight: Option<Inflight>,
    epoch: u32,
    last_flush_ms: u64,
    retry_after_ms: u64,
}

/// Main-loop-only state (see module docs), wrapped for `Sync`:
/// touched solely by `service`/`flush_now` on the main loop.
struct StateCell(UnsafeCell<State>);
// SAFETY: accessed only from the main loop, never concurrently.
unsafe impl Sync for StateCell {}
static STATE: StateCell = StateCell(UnsafeCell::new(State {
    phase: Phase::Init,
    inflight: None,
    epoch: 0,
    last_flush_ms: 0,
    retry_after_ms: 0,
}));

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

fn staging() -> &'static mut [u8] {
    if STAGING.load(Ordering::Relaxed) == 0 {
        let layout = alloc::alloc::Layout::array::<u8>(STAGE_LEN).expect("layout");
        let ptr = unsafe {
            esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
        } as *mut u8;
        assert!(!ptr.is_null(), "debug_log staging alloc failed");
        STAGING.store(ptr as usize, Ordering::Relaxed);
    }
    unsafe { core::slice::from_raw_parts_mut(STAGING.load(Ordering::Relaxed) as *mut u8, STAGE_LEN) }
}

/// Whether SD logging is enabled by `DEBUG.CFG` (`enable=1`).
pub fn enabled() -> bool {
    ENABLE.load(Ordering::Acquire) != 0
}

/// `(flushed_seq, sd_log_ok)`: ring cursor durably on the card
/// and whether the last flush attempt succeeded.
pub fn status() -> (u32, bool) {
    (
        FLUSHED_M.load(Ordering::Relaxed),
        SD_LOG_OK.load(Ordering::Relaxed),
    )
}

/// Consume the one-shot radio-start request raised by a parsed
/// `enable=1` config.
pub fn take_radio_start() -> bool {
    RADIO_START.swap(false, Ordering::Relaxed)
}

/// Constant-shape token check: false when logging is disabled or
/// no token is configured; otherwise length-gated byte compare.
pub fn token_matches(bytes: &[u8]) -> bool {
    if ENABLE.load(Ordering::Acquire) == 0 {
        return false;
    }
    let len = TOKEN_LEN.load(Ordering::Acquire) as usize;
    if len == 0 || bytes.len() != len {
        return false;
    }
    // SAFETY: token filled once during parse before the Release
    // store of ENABLE; this Acquire load of ENABLE==1 orders the
    // read after it. Never written again.
    let tok = unsafe { &*TOKEN.0.get() };
    let mut diff = 0u8;
    for i in 0..len {
        diff |= tok[i] ^ bytes[i];
    }
    diff == 0
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    let mut v: u32 = 0;
    let mut any = false;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        any = true;
        v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
    }
    if any { Some(v) } else { None }
}

fn trim(mut s: &[u8]) -> &[u8] {
    while s.first() == Some(&b' ') || s.first() == Some(&b'\t') {
        s = &s[1..];
    }
    while s.last() == Some(&b' ') || s.last() == Some(&b'\t') || s.last() == Some(&b'\r') {
        s = &s[..s.len() - 1];
    }
    s
}

/// Parse `DEBUG.CFG` (`k=v` lines) into the mirrors. Token and
/// level are published before the Release store of `ENABLE`;
/// `level=off` also turns the ring off immediately.
fn parse_cfg(bytes: &[u8]) {
    let mut enable = false;
    let mut level_all = true;
    let mut flush_secs: u32 = 2;
    let mut token = [0u8; 32];
    let mut token_len: u8 = 0;
    for raw in bytes.split(|&b| b == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim(&line[..eq]);
        let val = trim(&line[eq + 1..]);
        match key {
            b"enable" => enable = val == b"1",
            b"token" => {
                token_len = val.len().min(31) as u8;
                token[..token_len as usize].copy_from_slice(&val[..token_len as usize]);
            }
            b"level" => level_all = val != b"off",
            b"flush_secs" => {
                if let Some(v) = parse_u32(val) {
                    if (1..=60).contains(&v) {
                        flush_secs = v;
                    }
                }
            }
            _ => {}
        }
    }
    // SAFETY: single writer (main loop parse, once); readers are
    // ordered by the ENABLE Release/Acquire pair below.
    unsafe {
        *TOKEN.0.get() = token;
    }
    TOKEN_LEN.store(token_len, Ordering::Relaxed);
    LEVEL_ALL.store(level_all as u8, Ordering::Relaxed);
    FLUSH_SECS_M.store(flush_secs, Ordering::Relaxed);
    if !level_all {
        dbglog::set_ring_on(false);
    }
    ENABLE.store(enable as u8, Ordering::Release);
}

fn reset_reason_text() -> String {
    // esp-hal 1.3 clean API: `esp_hal::rtc_cntl::reset_reason(
    // esp_hal::system::Cpu::ProCpu)` -> Option<SocResetReason>
    // (variants per rtc_cntl/rtc/esp32s3.rs); Debug prints the
    // variant name. None (unknown ROM code) reads as "unknown".
    match esp_hal::rtc_cntl::reset_reason(esp_hal::system::Cpu::ProCpu) {
        Some(r) => alloc::format!("{:?}", r),
        None => String::from("unknown"),
    }
}

fn boot_header() -> String {
    let level = if LEVEL_ALL.load(Ordering::Relaxed) != 0 { "all" } else { "off" };
    let secs = FLUSH_SECS_M.load(Ordering::Relaxed);
    alloc::format!(
        "=== BOOT seq_base=0 flushed=0 reset={} flush_secs={} level={} token=REDACTED tick={} ===\n",
        reset_reason_text(),
        secs,
        level,
        now_ms()
    )
}

/// Advance the state machine by one mailbox step (poll the
/// in-flight op, or submit the next one). Never blocks.
pub fn service(sd: &mut SdRemote) {
    let now = now_ms();
    // SAFETY: main-loop only, synchronous, no reentry (see docs).
    let st = unsafe { &mut *STATE.0.get() };
    if st.phase == Phase::Disabled {
        // Re-evaluate DEBUG.CFG when the routed backend changes
        // (SD inserted/removed, internal fallback promoted).
        if sd.storage_epoch() != st.epoch {
            st.phase = Phase::Init;
            st.retry_after_ms = 0;
        }
        return;
    }
    if let Some(inf) = st.inflight {
        match sd.poll_result() {
            Some((code, len, epoch)) => {
                st.inflight = None;
                on_done(st, inf, code, len, epoch, now);
            }
            None => {
                if now.saturating_sub(inf.since_ms) >= INFLIGHT_TIMEOUT_MS {
                    st.inflight = None;
                    on_failure(st, inf.kind, now);
                }
            }
        }
        return;
    }
    if now < st.retry_after_ms {
        return;
    }
    match st.phase {
        Phase::Init => {
            if sd.submit(sd_ops::OP_READ, CFG_PATH, &[], 0, CFG_WANT) {
                st.inflight = Some(Inflight { kind: Kind::ReadCfg, since_ms: now, cursor_after: 0 });
            }
        }
        Phase::Truncate => {
            if sd.submit(sd_ops::OP_WRITE_BEGIN, LOG_PATH, &[], 0, 0) {
                st.inflight = Some(Inflight { kind: Kind::BeginTrunc, since_ms: now, cursor_after: 0 });
            }
        }
        Phase::TruncateFinish => {
            if sd.submit(sd_ops::OP_WRITE_FINISH, LOG_PATH, &[], 0, 0) {
                st.inflight = Some(Inflight { kind: Kind::FinishTrunc, since_ms: now, cursor_after: 0 });
            }
        }
        Phase::Header => {
            let hdr = boot_header();
            if sd.submit(sd_ops::OP_APPEND, LOG_PATH, hdr.as_bytes(), 0, 0) {
                st.inflight = Some(Inflight { kind: Kind::HeaderAppend, since_ms: now, cursor_after: 0 });
            }
        }
        Phase::Run => run_step(sd, st, now),
        Phase::Disabled => {}
    }
}

fn run_step(sd: &mut SdRemote, st: &mut State, now: u64) {
    let flushed = FLUSHED_M.load(Ordering::Relaxed);
    let head = dbglog::head_seq();
    let period_ms = FLUSH_SECS_M.load(Ordering::Relaxed) as u64 * 1000;
    let due = URGENT.load(Ordering::Relaxed)
        || head.wrapping_sub(flushed) >= OCCUPANCY_FLUSH
        || now.saturating_sub(st.last_flush_ms) >= period_ms;
    if !due {
        return;
    }
    let buf = staging();
    let mut cursor = flushed;
    let n = dbglog::drain_bytes(&mut cursor, buf);
    if n == 0 {
        st.last_flush_ms = now;
        return;
    }
    if sd.submit(sd_ops::OP_APPEND, LOG_PATH, &buf[..n], 0, 0) {
        st.inflight = Some(Inflight { kind: Kind::RunAppend, since_ms: now, cursor_after: cursor });
    }
}

fn on_failure(st: &mut State, kind: Kind, now: u64) {
    match kind {
        Kind::ReadCfg => st.retry_after_ms = now + 1000,
        Kind::BeginTrunc => {
            SD_LOG_OK.store(false, Ordering::Relaxed);
            st.retry_after_ms = now + 1000;
        }
        Kind::FinishTrunc => {
            SD_LOG_OK.store(false, Ordering::Relaxed);
            st.phase = Phase::Truncate;
            st.retry_after_ms = now + 1000;
        }
        Kind::HeaderAppend => {
            SD_LOG_OK.store(false, Ordering::Relaxed);
            st.retry_after_ms = now + 1000;
        }
        Kind::RunAppend => {
            SD_LOG_OK.store(false, Ordering::Relaxed);
            st.last_flush_ms = now;
            st.retry_after_ms = now + 250;
        }
    }
}

fn on_done(st: &mut State, inf: Inflight, code: i32, len: u32, epoch: u32, now: u64) {
    const OK: i32 = 0;
    const BUSY: i32 = sd_ops::RESP_BUSY as i32;
    match inf.kind {
        Kind::ReadCfg => {
            if code == OK {
                st.epoch = epoch;
                parse_cfg(sd_ops::response_bytes(len));
                if ENABLE.load(Ordering::Acquire) == 0 {
                    st.phase = Phase::Disabled;
                } else {
                    RADIO_START.store(true, Ordering::Relaxed);
                    st.phase = Phase::Truncate;
                }
            } else if code == WErr::NotMount as i32 {
                // Card not mounted yet (boot probe lands at ~5 s):
                // retry Init instead of disabling for good. A real
                // read failure (incl. NotFound) disables below.
                st.retry_after_ms = now + 1000;
            } else if code == BUSY {
                st.retry_after_ms = now + 100;
            } else {
                // Includes NotFound (no DEBUG.CFG on the active
                // backend) and real read errors. Remember the current
                // storage epoch so a later backend switch retries.
                st.epoch = epoch;
                st.phase = Phase::Disabled;
            }
        }
        Kind::BeginTrunc => {
            if code == OK {
                st.phase = Phase::TruncateFinish;
            } else {
                on_failure(st, Kind::BeginTrunc, now);
            }
        }
        Kind::FinishTrunc => {
            if code == OK {
                st.phase = Phase::Header;
            } else {
                on_failure(st, Kind::FinishTrunc, now);
            }
        }
        Kind::HeaderAppend => {
            if code == OK {
                SD_LOG_OK.store(true, Ordering::Relaxed);
                st.epoch = epoch;
                st.phase = Phase::Run;
                st.last_flush_ms = now;
            } else {
                on_failure(st, Kind::HeaderAppend, now);
            }
        }
        Kind::RunAppend => {
            if code == OK {
                FLUSHED_M.store(inf.cursor_after, Ordering::Relaxed);
                SD_LOG_OK.store(true, Ordering::Relaxed);
                st.last_flush_ms = now;
                if epoch != st.epoch {
                    // Card swapped under us: the old DEBUG.LOG is
                    // gone with it; truncate + header on the new
                    // card (undrained lines are dropped).
                    st.epoch = epoch;
                    FLUSHED_M.store(dbglog::head_seq(), Ordering::Relaxed);
                    st.phase = Phase::Truncate;
                }
            } else {
                on_failure(st, Kind::RunAppend, now);
            }
        }
    }
}

/// Drive the state machine + executor synchronously until the
/// ring is fully flushed to the card or 2 s elapse (reboot path:
/// call before reset). One SD op per loop iteration plus a 1 ms
/// breath so a wedged mailbox cannot hot-spin the core.
pub fn flush_now(sd: &mut SdRemote) {
    URGENT.store(true, Ordering::Relaxed);
    let deadline = now_ms().saturating_add(2000);
    loop {
        service(sd);
        let _ = sd.drive_cached();
        // SAFETY: main-loop only (see module docs); short read.
        let st = unsafe { &*STATE.0.get() };
        let caught_up = st.phase == Phase::Run
            && st.inflight.is_none()
            && dbglog::head_seq().wrapping_sub(FLUSHED_M.load(Ordering::Relaxed)) == 0;
        if caught_up || st.phase == Phase::Disabled || now_ms() >= deadline {
            break;
        }
        esp_hal::delay::Delay::new().delay_millis(1);
    }
    URGENT.store(false, Ordering::Relaxed);
}
