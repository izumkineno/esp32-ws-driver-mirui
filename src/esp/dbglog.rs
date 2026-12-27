//! PSRAM-backed log ring (`dlog!`): format once into a fixed slot,
//! then dual-write the same line to the serial console via
//! `esp_println`. The ring is pulled over HTTP by Wave 2
//! (`GET /api/debug/log`); this module owns the ring only.
//!
//! Concurrency discipline (no locks): every writer and reader runs
//! on CPU0 under the cooperative Embassy executor — the push path
//! (`claim_slot` + format + serial print) has no `await` and never
//! yields, and no interrupt handler logs. The CPU1 flush worker
//! must never call `dlog!` (see `display.rs`). Sequence numbers are
//! atomic only for visibility across the boot-time init handoff.

#![allow(dead_code)] // Wave 2 HTTP endpoints consume the read API below.
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

pub const CAP: usize = 512;
/// 144 B fits the 136 B worst-case `[MEMDUMP] start` line with seven
/// regions and triple 5-digit heap fields.
pub const SLOT_TEXT: usize = 144;
/// Stack fallback buffer used while the ring is off/uninitialized.
pub const STACK_TEXT: usize = 144;

/// One ring row. Field order is part of the Wave 2 contract.
pub struct Slot {
    pub seq: u32,
    pub ts_ms: u32,
    pub len: u16,
    pub trunc: u8,
    pub buf: [u8; SLOT_TEXT],
}

impl Slot {
    const fn zeroed() -> Self {
        Slot {
            seq: 0,
            ts_ms: 0,
            len: 0,
            trunc: 0,
            buf: [0; SLOT_TEXT],
        }
    }
    fn text(&self) -> &str {
        let len = (self.len as usize).min(SLOT_TEXT);
        core::str::from_utf8(&self.buf[..len]).unwrap_or("")
    }
}

static RING: AtomicPtr<Slot> = AtomicPtr::new(core::ptr::null_mut());
static HEAD: AtomicU32 = AtomicU32::new(0);
static CLEARED_BASE: AtomicU32 = AtomicU32::new(0);
static RING_ON: AtomicBool = AtomicBool::new(true);
static INIT_DONE: AtomicBool = AtomicBool::new(false);

/// Allocate the ring in PSRAM (512 slots ~78 KiB). Idempotent:
/// later calls are no-ops. Call once after the PSRAM heap is
/// registered (from firmware `main`, right after `board::init`).
pub fn init() {
    if INIT_DONE.swap(true, Ordering::SeqCst) {
        return;
    }
    if !RING.load(Ordering::SeqCst).is_null() {
        return;
    }
    let slots = crate::esp::board::alloc_psram_slice::<Slot>(CAP);
    for slot in slots.iter_mut() {
        *slot = Slot::zeroed();
    }
    RING.store(slots.as_mut_ptr(), Ordering::SeqCst);
}

pub fn set_ring_on(on: bool) {
    RING_ON.store(on, Ordering::Relaxed);
}

pub fn ring_on() -> bool {
    RING_ON.load(Ordering::Relaxed)
}

/// Next sequence number to be assigned.
pub fn head_seq() -> u32 {
    HEAD.load(Ordering::Relaxed)
}

/// Oldest sequence still readable (ring window ∩ after last clear).
pub fn oldest_seq() -> u32 {
    head_seq()
        .saturating_sub(CAP as u32)
        .max(CLEARED_BASE.load(Ordering::Relaxed))
}

/// Drop everything before the current head: earlier `since`
/// values read back as a gap.
pub fn reset() {
    CLEARED_BASE.store(head_seq(), Ordering::Relaxed);
}

fn slot_at(seq: u32) -> Option<&'static Slot> {
    let ptr = RING.load(Ordering::SeqCst);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr is the leaked `init()` allocation (CAP slots),
    // never freed; seq % CAP is in range. Callers run on CPU0 per
    // the module discipline (no concurrent writer mid-read).
    Some(unsafe { &*ptr.add((seq as usize) % CAP) })
}

/// Claim the next slot for the `dlog!` macro (doc-hidden helper):
/// assigns seq/ts and clears len/trunc. `None` when the ring is
/// off or `init()` has not run yet.
#[doc(hidden)]
pub fn claim_slot() -> Option<&'static mut Slot> {
    if !ring_on() {
        return None;
    }
    let ptr = RING.load(Ordering::SeqCst);
    if ptr.is_null() {
        return None;
    }
    let seq = HEAD.fetch_add(1, Ordering::Relaxed);
    // SAFETY: see `slot_at`; exclusive access is guaranteed by the
    // cooperative single-core discipline (no await between claim
    // and the format/serial write in the macro).
    let slot = unsafe { &mut *ptr.add((seq as usize) % CAP) };
    slot.seq = seq;
    slot.ts_ms = (crate::esp::board::board_uptime_ns() / 1_000_000) as u32;
    slot.len = 0;
    slot.trunc = 0;
    Some(slot)
}

/// `fmt::Write` over a fixed byte slice: excess text is dropped
/// and flagged `trunc`; `finish` backs off to a UTF-8 boundary.
#[doc(hidden)]
pub struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
    trunc: bool,
}

#[doc(hidden)]
impl<'a> SliceWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        SliceWriter {
            buf,
            len: 0,
            trunc: false,
        }
    }
    /// Final (len, trunc); len trimmed to a char boundary.
    pub fn finish(mut self) -> (usize, bool) {
        if self.trunc {
            if let Err(e) = core::str::from_utf8(&self.buf[..self.len]) {
                self.len = e.valid_up_to();
            }
        }
        (self.len, self.trunc)
    }
}

impl fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len() - self.len;
        let take = bytes.len().min(avail);
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        if take < bytes.len() {
            self.trunc = true;
        }
        Ok(())
    }
}

/// Format-once entry for the `dlog!` macro's ring-off path
/// (doc-hidden): writes into `stack`, returns the line text.
#[doc(hidden)]
pub fn format_stack<'a>(stack: &'a mut [u8], args: fmt::Arguments<'_>) -> &'a str {
    let mut w = SliceWriter::new(stack);
    let _ = fmt::write(&mut w, args);
    let (len, _) = w.finish();
    // SAFETY of the unwrap_or: finish() trims to a char boundary.
    core::str::from_utf8(&stack[..len]).unwrap_or("")
}

/// Format the macro arguments into a claimed slot and return its
/// text (doc-hidden helper for `dlog!`).
#[doc(hidden)]
pub fn format_slot<'a>(slot: &'a mut Slot, args: fmt::Arguments<'_>) -> &'a str {
    let (len, trunc) = {
        let mut w = SliceWriter::new(&mut slot.buf);
        let _ = fmt::write(&mut w, args);
        w.finish()
    };
    slot.len = len as u16;
    slot.trunc = trunc as u8;
    slot.text()
}

/// Resolve a `since` cursor to (start seq, gap) per the contract:
/// `since` before the readable window (overwritten or cleared) or
/// beyond the head is a gap; start clamps to the window/head.
fn resolve(since: u32) -> (u32, bool) {
    let head = head_seq();
    let oldest = oldest_seq();
    if since > head {
        (head, true)
    } else if since < oldest {
        (oldest, true)
    } else {
        (since, false)
    }
}

/// Invoke `f(seq, ts_ms, text)` in order for up to `max` entries
/// starting at `since`; returns (next seq, gap).
pub fn for_each_since(
    since: u32,
    max: usize,
    mut f: impl FnMut(u32, u32, &str),
) -> (u32, bool) {
    let (mut seq, gap) = resolve(since);
    let head = head_seq();
    let mut count = 0usize;
    let mut gap = gap;
    while seq < head && count < max {
        let Some(slot) = slot_at(seq) else { break };
        if slot.seq != seq {
            gap = true;
            break;
        }
        f(slot.seq, slot.ts_ms, slot.text());
        seq += 1;
        count += 1;
    }
    (seq, gap)
}

/// Append `"{seq} {ts_ms} {text}\n"` lines from `*since` into
/// `out`; a line that does not fit whole stops the drain (cursor
/// left at that line). Returns bytes written. On a gap the cursor
/// first jumps to the oldest readable seq.
pub fn drain_bytes(since: &mut u32, out: &mut [u8]) -> usize {
    let (mut seq, _) = resolve(*since);
    let head = head_seq();
    let mut written = 0usize;
    // Worst line: 10 (seq) + 1 + 10 (ts) + 1 + 144 + 1 = 167.
    let mut line = [0u8; 176];
    while seq < head {
        let Some(slot) = slot_at(seq) else { break };
        if slot.seq != seq {
            break;
        }
        let mut w = SliceWriter::new(&mut line);
        let _ = fmt::write(
            &mut w,
            format_args!("{} {} {}\n", slot.seq, slot.ts_ms, slot.text()),
        );
        let (len, _) = w.finish();
        if len > out.len() - written {
            break;
        }
        out[written..written + len].copy_from_slice(&line[..len]);
        written += len;
        seq += 1;
    }
    *since = seq;
    written
}

/// Log once into the PSRAM ring (when on) and always to serial.
/// Ring off / not yet initialized: formats into a small stack
/// buffer and prints serial-only. See module docs for the
/// single-core, no-await push discipline.
#[macro_export]
macro_rules! dlog {
    ($($t:tt)*) => {{
        let mut stack = [0u8; $crate::esp::dbglog::STACK_TEXT];
        let text: &str = match $crate::esp::dbglog::claim_slot() {
            Some(slot) => {
                $crate::esp::dbglog::format_slot(slot, ::core::format_args!($($t)*))
            }
            None => $crate::esp::dbglog::format_stack(
                &mut stack,
                ::core::format_args!($($t)*),
            ),
        };
        ::esp_println::println!("{}", text);
    }};
}
