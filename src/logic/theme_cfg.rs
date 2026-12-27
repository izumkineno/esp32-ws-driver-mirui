//! `THEME.CFG` palette loader: reads the optional root config
//! file from the SD card through the `sd_ops` single mailbox
//! (`submit`/`poll_result`, main loop only) and falls back to the
//! built-in Doro midnight defaults when the file is missing or
//! unreadable.
//!
//! Format: text lines `key=#RRGGBB` or `key=RRGGBB`; `#` comments
//! and blank lines are ignored, CRLF is tolerated. Missing or
//! invalid keys keep their default value. At most 2048 bytes are
//! read. One resolution per mount (reloaded on an
//! unmount->mount transition or an explicit
//! [`request_reload`]); `mount_epoch` bumps on every SD
//! mutation, so it is deliberately not used to key reloads.
//! While unmounted the current theme is kept.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::drivers::sd_write::WErr;
use crate::logic::sd_ops::{self, SdRemote};

const CFG_PATH: &[u8] = b"THEME.CFG";
const CFG_CAP: usize = 2048;
/// An op whose DONE never arrives (e.g. an FM `execute` claimed
/// the slot) is abandoned and retried on the next tick, mirroring
/// `debug_log`.
const INFLIGHT_TIMEOUT_MS: u64 = 2000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ThemePalette {
    pub surface: u32,
    pub surface_variant: u32,
    pub card_hi: u32,
    pub track: u32,
    pub outline: u32,
    pub on_surface: u32,
    pub on_surface_variant: u32,
    pub primary: u32,
    pub on_primary: u32,
    pub secondary: u32,
    pub tertiary: u32,
    pub success: u32,
    pub warning: u32,
    pub error: u32,
    pub shadow: u32,
}

impl Default for ThemePalette {
    /// Doro midnight defaults, used when `THEME.CFG` is absent,
    /// unreadable, or missing/invalid for a given key.
    fn default() -> Self {
        Self {
            surface: 0x0B0D22,
            surface_variant: 0x171A3B,
            card_hi: 0x121538,
            track: 0x1E1B45,
            outline: 0x34325E,
            on_surface: 0xFFF6F8,
            on_surface_variant: 0x9B97C4,
            primary: 0xFFA6CF,
            on_primary: 0x1A1030,
            secondary: 0xB9B4FF,
            tertiary: 0x7CE4C5,
            success: 0x7CE4C5,
            warning: 0xFFC46B,
            error: 0xFF78B7,
            shadow: 0x060812,
        }
    }
}

static RELOAD: AtomicBool = AtomicBool::new(false);
static LOADED: AtomicBool = AtomicBool::new(false);

/// Ask [`service`] to re-read `THEME.CFG` on the next main-loop
/// tick (consumed only while no read is in flight).
pub fn request_reload() {
    RELOAD.store(true, Ordering::Release);
}

/// True after the first resolution (file parsed, missing, or
/// read failed — i.e. a palette was handed to the caller).
pub fn loaded() -> bool {
    LOADED.load(Ordering::Acquire)
}

struct State {
    inflight: bool,
    since_ms: u64,
    attempted: bool,
}

/// Main-loop-only state, wrapped for `Sync` like `debug_log`.
struct StateCell(UnsafeCell<State>);
// SAFETY: accessed only from the main loop, never concurrently.
unsafe impl Sync for StateCell {}
static STATE: StateCell = StateCell(UnsafeCell::new(State {
    inflight: false,
    since_ms: 0,
    attempted: false,
}));

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

/// Main-loop service: submit/poll the `THEME.CFG` read at most
/// once per mount (or when a reload was requested) and return
/// the resolved palette exactly once per attempt. Polls the
/// mailbox only while its own read is in flight; a result whose
/// card vanished mid-read is dropped, and an abandoned
/// (timed-out) read is retried on a later tick.
///
/// Reloads are keyed to `mounted` transitions, NOT to
/// `mount_epoch`: the epoch also bumps on every SD mutation
/// (`refresh_after_write`), which must not re-read/re-apply the
/// theme. `_mount_epoch` is accepted for call-site symmetry and
/// ignored.
pub fn service(sd: &mut SdRemote, mounted: bool, _mount_epoch: u32) -> Option<ThemePalette> {
    // SAFETY: main-loop only (see module docs); held across the
    // poll/submit below, neither of which re-enters this service.
    let st = unsafe { &mut *STATE.0.get() };
    if st.inflight {
        if let Some((code, len, _epoch)) = sd.poll_result() {
            st.inflight = false;
            if !mounted {
                // Card vanished mid-read: drop the result and
                // clear `attempted` so the remount reloads.
                // (An epoch change alone, e.g. from an SD
                // mutation on the same card, keeps the read.)
                st.attempted = false;
                return None;
            }
            st.attempted = true;
            LOADED.store(true, Ordering::Release);
            if code == 0 {
                let n = (len as usize).min(CFG_CAP);
                let (pal, keys) = parse(&sd_ops::response_bytes(len)[..n]);
                crate::dlog!("[THEME] loaded bytes={} keys={}", n, keys);
                return Some(pal);
            } else if code == WErr::NotFound as i32 {
                crate::dlog!("[THEME] defaults (no THEME.CFG)");
                return Some(ThemePalette::default());
            } else {
                crate::dlog!("[THEME] read failed code={}, defaults", code);
                return Some(ThemePalette::default());
            }
        }
        if now_ms().saturating_sub(st.since_ms) >= INFLIGHT_TIMEOUT_MS {
            // Slot was claimed elsewhere; abandon without
            // resolving so the next tick retries the read.
            st.inflight = false;
            st.attempted = false;
        }
        return None;
    }
    if !mounted {
        // Keep the current theme; clearing `attempted` makes
        // the next mount re-read. A pending reload request is
        // left untouched (not swapped) so it survives unmount.
        st.attempted = false;
        return None;
    }
    let reload = RELOAD.swap(false, Ordering::AcqRel);
    if !reload && st.attempted {
        return None;
    }
    if sd.submit(sd_ops::OP_READ, CFG_PATH, &[], 0, CFG_CAP as u32) {
        st.inflight = true;
        st.since_ms = now_ms();
    } else if reload {
        // Mailbox busy; keep the request for the next tick.
        RELOAD.store(true, Ordering::Release);
    }
    None
}

fn trim(mut b: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = b.split_first() {
        if first == b' ' || first == b'\t' || first == b'\r' {
            b = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = b.split_last() {
        if last == b' ' || last == b'\t' || last == b'\r' {
            b = rest;
        } else {
            break;
        }
    }
    b
}

fn parse_hex6(v: &[u8]) -> Option<u32> {
    if v.len() != 6 {
        return None;
    }
    let mut out: u32 = 0;
    for &c in v {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'a'..=b'f' => (c - b'a' + 10) as u32,
            b'A'..=b'F' => (c - b'A' + 10) as u32,
            _ => return None,
        };
        out = (out << 4) | d;
    }
    Some(out)
}

/// Apply one `key=value` pair; returns the field bit on a known
/// key so the caller can count distinct applied keys.
fn apply(pal: &mut ThemePalette, key: &[u8], val: u32) -> Option<u16> {
    match key {
        b"surface" => {
            pal.surface = val;
            Some(1 << 0)
        }
        b"surface_variant" => {
            pal.surface_variant = val;
            Some(1 << 1)
        }
        b"card_hi" => {
            pal.card_hi = val;
            Some(1 << 2)
        }
        b"track" => {
            pal.track = val;
            Some(1 << 3)
        }
        b"outline" => {
            pal.outline = val;
            Some(1 << 4)
        }
        b"on_surface" => {
            pal.on_surface = val;
            Some(1 << 5)
        }
        b"on_surface_variant" => {
            pal.on_surface_variant = val;
            Some(1 << 6)
        }
        b"primary" => {
            pal.primary = val;
            Some(1 << 7)
        }
        b"on_primary" => {
            pal.on_primary = val;
            Some(1 << 8)
        }
        b"secondary" => {
            pal.secondary = val;
            Some(1 << 9)
        }
        b"tertiary" => {
            pal.tertiary = val;
            Some(1 << 10)
        }
        b"success" => {
            pal.success = val;
            Some(1 << 11)
        }
        b"warning" => {
            pal.warning = val;
            Some(1 << 12)
        }
        b"error" => {
            pal.error = val;
            Some(1 << 13)
        }
        b"shadow" => {
            pal.shadow = val;
            Some(1 << 14)
        }
        _ => None,
    }
}

/// Parse `THEME.CFG` bytes over the defaults; returns the
/// palette and the number of distinct keys applied.
fn parse(bytes: &[u8]) -> (ThemePalette, u32) {
    let mut pal = ThemePalette::default();
    let mut mask: u16 = 0;
    for raw in bytes.split(|b| *b == b'\n') {
        let line = trim(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let Some(eq) = line.iter().position(|b| *b == b'=') else {
            continue;
        };
        let key = trim(&line[..eq]);
        let mut val = trim(&line[eq + 1..]);
        if val.first() == Some(&b'#') {
            val = trim(&val[1..]);
        }
        let Some(hex) = parse_hex6(val) else {
            continue;
        };
        if let Some(bit) = apply(&mut pal, key, hex) {
            mask |= bit;
        }
    }
    (pal, mask.count_ones())
}
