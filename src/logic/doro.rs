//! Doro frame-pack loader + desk-clock animation runtime.
//!
//! The animation pack lives at `DORO/DORO.BIN` on the SD card and
//! is read through the `sd_ops` single mailbox (`submit` /
//! `poll_result`, main loop only): a 76 B header+table read first
//! (validated, then the whole pack is staged into a lazily
//! allocated PSRAM buffer), followed by 8192 B body chunks. The
//! loader runs regardless of the current page; the runtime state
//! (focus / poke / bubble / frame / y-offset) is advanced only on
//! `PAGE_CLOCK` and packed into the model via `doro_ui_pack`.
//!
//! Concurrency: `STATE` is touched only from the main loop
//! (cooperative, no `await` while held — `debug_log` pattern).
//! [`ready`] is an atomic mirror for WiFi-task readers;
//! [`frame`] is called from paint on the main loop, like the
//! loader itself.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::logic::model::{doro_ui_pack, MonitorHandle, DORO_ACT_TAP, PAGE_CLOCK};
use crate::logic::sd_ops::{self, SdRemote};

/// Maximum accepted `DORO.BIN` size (header+table+pixel data).
pub const MAX_PACK_BYTES: u32 = 1_572_864;

const PACK_PATH: &[u8] = b"DORO/DORO.BIN";
/// Header (16 B) + 3 clip entries x 20 B.
const HEADER_LEN: usize = 76;
const CHUNK: u32 = 8192;
/// An op whose DONE never arrives (e.g. an FM `execute` claimed
/// the slot) is abandoned and the load retried, mirroring
/// `debug_log` / `theme_cfg`.
const INFLIGHT_TIMEOUT_MS: u64 = 2000;
const FOCUS_HOLD_MS: u64 = 8000;
const INTRO_MS: u64 = 180;
/// Timing used before any pack is loaded. Idle clips follow the
/// runtime formula default (420 ms); the poke clip uses the
/// spec's not-loaded default (1 frame, 400 ms), which only sets
/// how long a tap-poke stays active with no pack present.
const DEFAULT_IDLE_FRAME_MS: u64 = 420;
const DEFAULT_POKE_FRAME_MS: u64 = 400;
const DEFAULT_FRAMES: u64 = 1;

#[derive(Clone, Copy)]
struct ClipInfo {
    frame_ms: u16,
    width: u16,
    height: u16,
    frames: u16,
    data_offset: u32,
    data_len: u32,
}

const EMPTY_CLIP: ClipInfo = ClipInfo {
    frame_ms: 0,
    width: 0,
    height: 0,
    frames: 0,
    data_offset: 0,
    data_len: 0,
};

/// One pixel frame inside the loaded pack (RGBA8888, row-major).
#[derive(Clone, Copy)]
pub struct FrameView {
    pub bytes: &'static [u8],
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No attempt running; next submit reads the header.
    Idle,
    Header,
    Body,
    Done,
    Failed,
}

struct State {
    // Loader.
    phase: Phase,
    inflight: bool,
    since_ms: u64,
    pending_reload: bool,
    has_mount: bool,
    attempted: bool,
    total_len: u32,
    next_off: u32,
    clips: [ClipInfo; 3],
    // Runtime (PAGE_CLOCK only).
    focus: bool,
    poke_active: bool,
    bubble: u8,
    focus_since_ms: u64,
    poke_start_ms: u64,
    focus_deadline_ms: u64,
    last_ui: u32,
}

/// Main-loop-only state, wrapped for `Sync` like `debug_log`.
struct StateCell(UnsafeCell<State>);
// SAFETY: accessed only from the main loop, never concurrently.
unsafe impl Sync for StateCell {}
static STATE: StateCell = StateCell(UnsafeCell::new(State {
    phase: Phase::Idle,
    inflight: false,
    since_ms: 0,
    pending_reload: false,
    has_mount: false,
    attempted: false,
    total_len: 0,
    next_off: 0,
    clips: [EMPTY_CLIP; 3],
    focus: false,
    poke_active: false,
    bubble: 0,
    focus_since_ms: 0,
    poke_start_ms: 0,
    focus_deadline_ms: 0,
    // Sentinel: a real pack (bits 0..15) never equals this, so
    // the first post-boot pack is always published once.
    last_ui: u32::MAX,
}));

static READY: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
static BUF_PTR: AtomicUsize = AtomicUsize::new(0);

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

/// Ask [`service`] to re-read `DORO.BIN` (the buffer is kept and
/// overwritten). A request made mid-load restarts the load from
/// the header once the in-flight op drains.
pub fn request_reload() {
    RELOAD.store(true, Ordering::Release);
}

/// True once a pack has been fully loaded for the current card.
/// Safe to call from WiFi tasks.
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// The PSRAM pack buffer, allocated once (never freed) and reused
/// across reloads.
fn buf_mut() -> &'static mut [u8] {
    if BUF_PTR.load(Ordering::Relaxed) == 0 {
        let ptr = crate::esp::board::alloc_psram_slice::<u8>(MAX_PACK_BYTES as usize).as_mut_ptr();
        BUF_PTR.store(ptr as usize, Ordering::Relaxed);
    }
    unsafe {
        core::slice::from_raw_parts_mut(
            BUF_PTR.load(Ordering::Relaxed) as *mut u8,
            MAX_PACK_BYTES as usize,
        )
    }
}

/// Frame `index` of `clip` (0 = small idle, 1 = focus idle,
/// 2 = focus poke) in the loaded pack, or `None` when no pack is
/// ready or the clip/index is out of range.
pub fn frame(clip: u8, index: u8) -> Option<FrameView> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let ptr = BUF_PTR.load(Ordering::Relaxed);
    if ptr == 0 {
        return None;
    }
    // SAFETY: main-loop paint only (see module docs); `clips` is
    // fully written before READY is published.
    let st = unsafe { &*STATE.0.get() };
    let ci = st.clips.get(clip as usize)?;
    if ci.frames == 0 || index as u16 >= ci.frames {
        return None;
    }
    let frame_len = (ci.width as usize)
        .checked_mul(ci.height as usize)?
        .checked_mul(4)?;
    let start = (ci.data_offset as usize).checked_add(frame_len.checked_mul(index as usize)?)?;
    let end = start.checked_add(frame_len)?;
    if end > st.total_len as usize || end > MAX_PACK_BYTES as usize {
        return None;
    }
    // SAFETY: buffer is MAX_PACK_BYTES of PSRAM, allocated once
    // and never moved/freed; `start..end` was validated against
    // the pack layout and `total_len` above.
    let bytes = unsafe { core::slice::from_raw_parts((ptr as *const u8).add(start), frame_len) };
    Some(FrameView {
        bytes,
        width: ci.width,
        height: ci.height,
    })
}

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Validate the 76 B header+table. On success returns the total
/// pack length and the per-clip layout (offsets are absolute
/// file offsets, contiguous from `HEADER_LEN`). Entry reserved
/// fields carry no required value and are ignored.
fn parse_header(b: &[u8]) -> Option<(u32, [ClipInfo; 3])> {
    if b.len() < HEADER_LEN {
        return None;
    }
    if &b[0..4] != b"DORO" || u16le(b, 4) != 1 || u16le(b, 6) != 3 {
        return None;
    }
    let total_len = u32le(b, 8);
    if u32le(b, 12) != 0 || total_len > MAX_PACK_BYTES {
        return None;
    }
    let mut clips = [EMPTY_CLIP; 3];
    let mut expected: u32 = HEADER_LEN as u32;
    for (i, ci) in clips.iter_mut().enumerate() {
        let off = 16 + i * 20;
        let kind = b[off];
        let frame_ms = u16le(b, off + 2);
        let width = u16le(b, off + 4);
        let height = u16le(b, off + 6);
        let frames = u16le(b, off + 8);
        let data_offset = u32le(b, off + 12);
        let data_len = u32le(b, off + 16);
        let (want_w, want_h): (u16, u16) = match kind {
            0 => (96, 96),
            1 | 2 => (192, 180),
            _ => return None,
        };
        if kind as usize != i
            || width != want_w
            || height != want_h
            || !(1..=8).contains(&frames)
            || !(20..=5000).contains(&frame_ms)
        {
            return None;
        }
        let want_len = (width as u32)
            .checked_mul(height as u32)?
            .checked_mul(4)?
            .checked_mul(frames as u32)?;
        if data_len != want_len || data_offset != expected {
            return None;
        }
        expected = expected.checked_add(data_len)?;
        *ci = ClipInfo {
            frame_ms,
            width,
            height,
            frames,
            data_offset,
            data_len,
        };
    }
    if expected != total_len {
        return None;
    }
    Some((total_len, clips))
}

/// Terminal load failure for the current mount: clears readiness
/// and suppresses retries until a reload or a mount change.
fn fail_load(st: &mut State, code: i32, stage: &str) {
    READY.store(false, Ordering::Release);
    st.phase = Phase::Failed;
    st.attempted = true;
    crate::dlog!("[DORO] load failed code={} stage={}", code, stage);
}

/// Back to "read the header next" for the state's current mount.
fn reset_attempt(st: &mut State) {
    st.phase = Phase::Idle;
    st.attempted = false;
    st.total_len = 0;
    st.next_off = 0;
}

/// Submit the next read (header from `Idle`, next body chunk
/// from `Body`) when the mailbox slot is free.
fn submit_next(sd: &mut SdRemote, st: &mut State, now: u64) {
    let (off, want) = match st.phase {
        Phase::Idle => (0, HEADER_LEN as u32),
        Phase::Body => {
            if st.next_off >= st.total_len {
                return;
            }
            (st.next_off, (st.total_len - st.next_off).min(CHUNK))
        }
        _ => return,
    };
    if sd.submit(sd_ops::OP_READ, PACK_PATH, &[], off, want) {
        if st.phase == Phase::Idle {
            st.phase = Phase::Header;
        }
        st.inflight = true;
        st.since_ms = now;
    }
}

/// One loader step: poll the in-flight op (only while inflight),
/// or submit the next read. Mount/reload bookkeeping lives here;
/// runs regardless of the current page.
fn loader_step(sd: &mut SdRemote, st: &mut State, mounted: bool, _mount_epoch: u32, now: u64) {
    // A reload requested mid-load takes effect as soon as the
    // in-flight op drains: its result is discarded, not trusted.
    let reload_now = RELOAD.swap(false, Ordering::AcqRel);
    if reload_now {
        if st.inflight {
            st.pending_reload = true;
        } else if !mounted {
            // Keep the request for the mount that follows.
            RELOAD.store(true, Ordering::Release);
        }
    }

    if st.inflight {
        let Some((code, len, _op_epoch)) = sd.poll_result() else {
            if now.saturating_sub(st.since_ms) >= INFLIGHT_TIMEOUT_MS {
                // Stolen/abandoned DONE (see module docs): drop
                // the op and restart the load on a later tick.
                st.inflight = false;
                st.pending_reload = false;
                READY.store(false, Ordering::Release);
                reset_attempt(st);
            }
            return;
        };
        st.inflight = false;
        if !mounted || st.pending_reload {
            // Card vanished mid-load, or a reload superseded
            // this attempt: discard and start over. Note the
            // mount epoch is deliberately NOT compared here:
            // it also bumps on any SD mutation (e.g. a theme
            // upload), which must not invalidate loaded frames.
            st.pending_reload = false;
            READY.store(false, Ordering::Release);
            reset_attempt(st);
            st.has_mount = mounted;
            return;
        }
        match st.phase {
            Phase::Header => {
                if code != 0 {
                    fail_load(st, code, "hdr");
                    return;
                }
                if len != HEADER_LEN as u32 {
                    fail_load(st, 0, "hdr");
                    return;
                }
                let hdr = sd_ops::response_bytes(len);
                match parse_header(hdr) {
                    Some((total_len, clips)) => {
                        st.clips = clips;
                        st.total_len = total_len;
                        // Copy the header out before the next
                        // submit overwrites the response buffer.
                        buf_mut()[..HEADER_LEN].copy_from_slice(&hdr[..HEADER_LEN]);
                        st.next_off = HEADER_LEN as u32;
                        st.phase = Phase::Body;
                    }
                    None => fail_load(st, 0, "format"),
                }
            }
            Phase::Body => {
                if code != 0 {
                    fail_load(st, code, "read");
                    return;
                }
                let want = (st.total_len - st.next_off).min(CHUNK);
                if len == 0 || len > want {
                    fail_load(st, 0, "read");
                    return;
                }
                let src = sd_ops::response_bytes(len);
                let start = st.next_off as usize;
                buf_mut()[start..start + len as usize].copy_from_slice(src);
                st.next_off += len;
                if st.next_off >= st.total_len {
                    st.phase = Phase::Done;
                    st.attempted = true;
                    READY.store(true, Ordering::Release);
                    let frames: u32 = st.clips.iter().map(|c| c.frames as u32).sum();
                    crate::dlog!(
                        "[DORO] loaded bytes={} clips=3 frames={}",
                        st.total_len,
                        frames
                    );
                }
            }
            _ => {}
        }
        return;
    }

    if !mounted {
        READY.store(false, Ordering::Release);
        st.has_mount = false;
        reset_attempt(st);
        return;
    }
    if reload_now || !st.has_mount {
        // First mount (or remount after a pull), or explicit
        // reload: (re)attempt once. The allocated buffer is
        // reused and overwritten in place.
        READY.store(false, Ordering::Release);
        reset_attempt(st);
        st.has_mount = true;
        submit_next(sd, st, now);
        return;
    }
    if st.attempted {
        // Loaded or failed for this mount; no retries until a
        // reload or an unmount/remount (above). SD mutations
        // (mount-epoch bumps) while continuously mounted do
        // not re-trigger a load.
        return;
    }
    submit_next(sd, st, now);
}

/// `(frames, frame_ms)` for animation timing: the loaded clip's
/// values when a pack is ready, the spec defaults otherwise.
fn clip_timing(st: &State, clip: usize) -> (u64, u64) {
    if READY.load(Ordering::Relaxed) {
        if let Some(ci) = st.clips.get(clip) {
            if ci.frames != 0 && ci.frame_ms != 0 {
                return (ci.frames as u64, ci.frame_ms as u64);
            }
        }
    }
    let frame_ms = if clip == 2 {
        DEFAULT_POKE_FRAME_MS
    } else {
        DEFAULT_IDLE_FRAME_MS
    };
    (DEFAULT_FRAMES, frame_ms)
}

/// Publish `v` to the model only when it differs from the last
/// pack this runtime sent.
fn publish(st: &mut State, handle: &MonitorHandle, v: u32) {
    if v != st.last_ui {
        st.last_ui = v;
        handle.set_doro_ui(v);
    }
}

/// One runtime step. `act` is the already-consumed doro action
/// for this tick; outside `PAGE_CLOCK` the state resets and the
/// default pack is published (no animation).
fn runtime_step(st: &mut State, handle: &MonitorHandle, act: u32, now: u64) {
    if handle.page() != PAGE_CLOCK {
        st.focus = false;
        st.poke_active = false;
        st.bubble = 0;
        st.focus_since_ms = 0;
        st.poke_start_ms = 0;
        st.focus_deadline_ms = 0;
        publish(st, handle, doro_ui_pack(false, false, 0, 0, 0));
        return;
    }

    if act == DORO_ACT_TAP {
        if !st.focus {
            st.focus = true;
            st.bubble = 0;
            st.focus_since_ms = now;
        } else {
            st.bubble = (st.bubble + 1) % 5;
        }
        st.poke_start_ms = now;
        st.poke_active = true;
        st.focus_deadline_ms = now + FOCUS_HOLD_MS;
    }
    if st.focus && now >= st.focus_deadline_ms {
        st.focus = false;
        st.poke_active = false;
    }

    let mut frame_idx: u8 = 0;
    let mut y_off: i32 = 0;
    if !st.focus {
        let (frames, frame_ms) = clip_timing(st, 0);
        frame_idx = ((now / frame_ms) % frames) as u8;
    } else {
        let mut y: i64 = 0;
        let intro = now.saturating_sub(st.focus_since_ms);
        if intro < INTRO_MS {
            y += ((INTRO_MS - intro) * 14 / INTRO_MS) as i64;
        }
        if st.poke_active {
            let (frames, frame_ms) = clip_timing(st, 2);
            let t = now.saturating_sub(st.poke_start_ms);
            let total = frames * frame_ms;
            if t >= total {
                st.poke_active = false;
            } else {
                frame_idx = (t / frame_ms) as u8;
                // Parabolic dip, peaking at -12 mid-poke.
                y -= (4 * t * (total - t) * 12 / (total * total)) as i64;
            }
        }
        if !st.poke_active {
            let (frames, frame_ms) = clip_timing(st, 1);
            frame_idx = ((now / frame_ms) % frames) as u8;
        }
        y_off = y.clamp(-16, 16) as i32;
    }

    let v = doro_ui_pack(st.focus, st.poke_active, st.bubble, frame_idx, y_off);
    publish(st, handle, v);
}

/// Main-loop service (every iteration): advance the pack loader,
/// consume one queued doro action, and advance the clock-page
/// animation. Never allocates and never blocks.
pub fn service(sd: &mut SdRemote, handle: &MonitorHandle, mounted: bool, mount_epoch: u32) {
    let now = now_ms();
    let act = handle.take_doro_action();
    // SAFETY: main-loop only (see module docs); held across the
    // poll/submit below, neither of which re-enters this service.
    let st = unsafe { &mut *STATE.0.get() };
    loader_step(sd, st, mounted, mount_epoch, now);
    runtime_step(st, handle, act, now);
}
