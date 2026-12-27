//! PCM5101 I2S audio output driver (split from logic::mp3).
//!
//! Owns the PSRAM frame queue between the decode tick (producer,
//! CPU0 logic) and the embassy output task (consumer): queue
//! storage/atomics, the circular DMA ring (PSRAM-backed,
//! never stopped so BCK/LRCK and the PCM5101 PLL stay locked), and
//! `audio_out_task` itself (I2S TX init + feeder loop).
//!
//! Producer API (called from the decode tick only):
//! `queue_free_slots` / `queue_reserve` / `queue_commit` /
//! `take_zfill`. Slot layout: word0 = valid data-word count,
//! data words follow at +1.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_time::Instant;
use esp_hal::{
    Blocking,
    dma::{DmaDescriptor, DmaTxBuffer, Owner, Preparation},
    i2s::master::{Channels, DataFormat, I2s, I2sTx, Polarity, TdmConfig, TdmUnitConfig},
    peripherals::{DMA_CH2, GPIO38, GPIO47, GPIO48, I2S0},
    time::Rate,
};

fn alloc_psram<T>(layout: alloc::alloc::Layout) -> *mut T {
    // SAFETY: PSRAM (External) allocation, never freed; sole
    // accessor is the frame queue below. Null on OOM: the caller
    // (audio_out_task) parks forever instead of panicking.
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    };
    ptr as *mut T
}
/// Mono words per decoded frame and frame-queue depth. The
/// queue (~200 ms of audio) sits in PSRAM between the decode
/// tick (producer) and `audio_out_task` (consumer), mirroring
/// xiaozhi-esp32's decode/playback queue split.
/// Mono words per decoded frame (1152 samples x 2 ch); must match
/// the decode side's PCM scratch (`logic::mp3` PCM_MAX).
pub const FRAME_WORDS: usize = 2304;
const FRAME_Q: usize = 32;
/// Circular DMA ring: RING_SLOTS x SLOT_BYTES payload (~186 ms
/// total at 44100 Hz stereo16; halved from 16 slots for
/// main-stack headroom — see logic::mp3 stack-guard note).
/// Descriptors chain in a loop (last.next = first, suc_eof =
/// false) so one `write` circulates forever and the I2S clocks
/// never stop. The feeder refills each slot while it is still
/// GUARD_SLOTS ahead of the playhead (tracked by elapsed time
/// at 44100*4 B/s). TEMP-ASSISTANT-AUDIO trial rate/format:
/// aimindseye Assistant ESP-IDF i2s_std Philips (see
/// audio_out_task); the feeder math assumes stereo16 frames.
/// Storage uses SLOT_STRIDE per slot (4096); SLOT_BYTES (4092)
/// stays the descriptor/payload length and feeder timeline
/// unit, so storage (RING_BYTES) and timeline extent
/// (RING_PAYLOAD_BYTES) differ by the per-slot padding.
pub const I2S_RATE_HZ: u32 = 44100;
const RING_SLOTS: usize = 8;
const SLOT_BYTES: usize = 4092;
const SLOT_STRIDE: usize = 4096;
const RING_BYTES: usize = RING_SLOTS * SLOT_STRIDE;
const RING_PAYLOAD_BYTES: usize = RING_SLOTS * SLOT_BYTES;
/// Guard ahead of the playhead: 7 slots ≈162 ms. Must exceed
/// the worst feeder starvation during decode bursts (~150-180 ms
/// on the same executor) or the catch-up skip fires and the DMA
/// replays a stale slot.
const GUARD_SLOTS: usize = 7;

static mut FRAME_BUF: *mut u32 = core::ptr::null_mut();
static FRAME_HEAD: AtomicU32 = AtomicU32::new(0);
static FRAME_TAIL: AtomicU32 = AtomicU32::new(0);
static ZFILL: AtomicU32 = AtomicU32::new(0);
// u32-backed (Xtensa has no AtomicU64; repo precedent in
// drivers::display busy_us): widened to u64 in `stats()`.
// Per-track reset keeps every value far from the u32 wrap.
static ZFILL_TOT: AtomicU32 = AtomicU32::new(0);
static QEMPTY: AtomicU32 = AtomicU32::new(0);
static FEED_GAP_MAX_US: AtomicU32 = AtomicU32::new(0);
static QDEPTH_MIN: AtomicU32 = AtomicU32::new(u32::MAX);
static STALE_SKIP: AtomicU32 = AtomicU32::new(0);
static STREAM_BEGIN: AtomicBool = AtomicBool::new(false);


/// Free committed queue slots (partial uncommitted slot not
/// counted). Decode gate requires >= 2 so a frame's streamed
/// words (<=1152 + partial remainder) never run out of slots
/// mid-frame.
pub fn queue_free_slots() -> u32 {
    if unsafe { FRAME_BUF }.is_null() {
        return 0;
    }
    let head = FRAME_HEAD.load(Ordering::Relaxed);
    let tail = FRAME_TAIL.load(Ordering::Acquire);
    (FRAME_Q as u32).saturating_sub(head.wrapping_sub(tail))
}
/// Producer side (decode tick): reserve the next slot, or null
/// when the queue is full / not yet allocated by the task.
pub fn queue_reserve() -> *mut u32 {
    let base = unsafe { FRAME_BUF };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    let head = FRAME_HEAD.load(Ordering::Relaxed);
    let tail = FRAME_TAIL.load(Ordering::Acquire);
    if head.wrapping_sub(tail) >= FRAME_Q as u32 {
        return core::ptr::null_mut();
    }
    // SAFETY: single producer (`tick`); slot index from the
    // monotonic head, unpublished until `queue_commit`.
    unsafe { base.add((head % FRAME_Q as u32) as usize * FRAME_WORDS) }
}

pub fn queue_commit() {
    FRAME_HEAD.fetch_add(1, Ordering::Release);
}

/// Consumer side (audio task): peek the oldest queued frame.
fn queue_read_slot() -> Option<*mut u32> {
    let head = FRAME_HEAD.load(Ordering::Acquire);
    let tail = FRAME_TAIL.load(Ordering::Relaxed);
    if tail >= head {
        return None;
    }
    let base = unsafe { FRAME_BUF };
    if base.is_null() {
        return None;
    }
    // SAFETY: single consumer (audio task); slot stays valid
    // until `queue_consume_one`.
    Some(unsafe { base.add((tail % FRAME_Q as u32) as usize * FRAME_WORDS) })
}

fn queue_consume_one() {
    FRAME_TAIL.fetch_add(1, Ordering::Release);
}

/// Committed frame-queue depth (head - tail); min-sampled by
/// the feeder for MP3STAT. Consumer-side ordering mirrors
/// `queue_read_slot`.
pub(crate) fn queue_depth() -> u32 {
    let head = FRAME_HEAD.load(Ordering::Acquire);
    let tail = FRAME_TAIL.load(Ordering::Relaxed);
    head.wrapping_sub(tail).min(FRAME_Q as u32)
}

/// Circular TX ring buffer: descriptors chained in a loop so
/// the DMA transmits the slots forever. esp-hal 1.3 removed
/// the circular write API, hence this hand-rolled DmaTxBuffer
/// (same shape as esp-hal's own DmaLoopBuf, but a ring).
/// Storage is PSRAM-backed, lazy-allocated once and never
/// freed (the transfer is leaked, never stopped); the
/// descriptors stay in DRAM.
struct RingTxBuf {
    descs: *mut DmaDescriptor,
    buf: *mut u8,
}

#[repr(align(16))]
struct RingDescs([DmaDescriptor; RING_SLOTS]);
static mut RING_DESCS: RingDescs = RingDescs([DmaDescriptor::EMPTY; RING_SLOTS]);

#[repr(align(16))]
struct RingData([u8; RING_BYTES]);
static mut RING_DATA_PTR: *mut RingData = core::ptr::null_mut();

/// Lazy one-shot PSRAM accessor for the ring data (same
/// pattern as `drivers::display::chunk_buf`): allocated on
/// first call, never freed. `RingData` is `align(16)`, so the
/// base (and every SLOT_STRIDE slot) keeps DMA alignment.
/// Callers hold only the raw pointer, never a reference to
/// the big slice. Single-threaded at `RingTxBuf::new` (audio
/// task init, before DMA starts).
fn ring_data_ptr() -> *mut u8 {
    unsafe {
        let slot = core::ptr::addr_of_mut!(RING_DATA_PTR);
        if (*slot).is_null() {
            *slot = crate::esp::board::alloc_psram_slice::<RingData>(1).as_mut_ptr();
        }
        (*slot).cast::<u8>()
    }
}

/// Flush `[ptr, ptr+len)` from CPU DCache to PSRAM so GDMA
/// (reads physical memory, bypassing DCache) sees feeder
/// writes. Public path: `esp_hal::dma::aligned::DmaAlignedMut`
/// (`pub mod aligned`, dma/mod.rs:74; `writeback`,
/// dma/aligned.rs:211 — `#[instability::unstable]`, enabled by
/// this crate's esp-hal `unstable` feature). This is the exact
/// call esp-hal's own TX buffers make in `prepare()`
/// (`DmaLoopBuf`: `self.buffer.writeback()`,
/// dma/buffers/mod.rs:1943); internally it gates on
/// `region_needs_cache_op` (PSRAM counts) then calls
/// `soc::cache_writeback_addr` — `esp_hal::soc` itself is a
/// private module (lib.rs:481 `mod soc`), so the wrapper is
/// the only app-reachable route.
///
/// SAFETY (caller): range is CPU-written PSRAM ring storage
/// at SLOT_STRIDE slot starts (the same addresses the DMA
/// descriptors already require); writeback-only use discards
/// nothing, so neighbouring cachelines are safe.
fn ring_writeback(ptr: *mut u8, len: usize) {
    let slice = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
    let mut aligned =
        unsafe { esp_hal::dma::aligned::DmaAlignedMut::new_unchecked(slice) };
    aligned.writeback();
}

impl RingTxBuf {
    fn new() -> Self {
        let descs = core::ptr::addr_of_mut!(RING_DESCS).cast::<DmaDescriptor>();
        let buf = ring_data_ptr();
        for i in 0..RING_SLOTS {
            // SAFETY: descriptors static, data lazy PSRAM; taken
            // exactly once, before DMA starts.
            let d = unsafe { &mut *descs.add(i) };
            d.buffer = unsafe { buf.add(i * SLOT_STRIDE) };
            d.next = unsafe { descs.add((i + 1) % RING_SLOTS) };
            d.set_owner(Owner::Dma);
            d.set_suc_eof(false);
            d.set_length(SLOT_BYTES);
            d.set_size(SLOT_BYTES);
        }
        Self { descs, buf }
    }
}

unsafe impl DmaTxBuffer for RingTxBuf {
    type View = Self;
    type Final = Self;

    fn prepare(&mut self) -> Preparation {
        // Flush the pre-write fill: esp-hal's own TX buffers
        // writeback in prepare(); the channel path only fences.
        ring_writeback(self.buf, RING_BYTES);
        Preparation {
            start: self.descs,
            accesses_psram: true,
            burst_align: None,
            check_owner: Some(false),
            auto_write_back: false,
        }
    }

    fn into_view(self) -> Self {
        self
    }

    fn from_view(view: Self) -> Self {
        view
    }
}


/// Audio output task (xiaozhi `audio_output` equivalent): owns
/// the I2S transmitter and runs one never-ending circular DMA
/// transfer (see RingTxBuf). BCK/LRCK never stop, so the
/// PCM5101 PLL stays locked; this task only refills ring slots
/// ahead of the playhead from the frame queue.
#[embassy_executor::task]
pub async fn audio_out_task(
    i2s: I2S0<'static>,
    ch: DMA_CH2<'static>,
    din: GPIO47<'static>,
    bclk: GPIO48<'static>,
    ws: GPIO38<'static>,
) {
    // Frame queue backing store in PSRAM (DMA-fed consumer
    // copies out; the queue itself is never DMA-read).
    let layout = alloc::alloc::Layout::array::<u32>(FRAME_WORDS * FRAME_Q)
        .expect("frame queue layout");
    let qptr = alloc_psram::<[u32; FRAME_WORDS * FRAME_Q]>(layout);
    if qptr.is_null() {
        crate::dlog!("[MP3] frame queue alloc failed");
        loop {
            embassy_time::Timer::after_secs(3600).await;
        }
    }
    // SAFETY: published before the producer can run (task spawn
    // precedes the main loop's first tick in practice; the
    // producer also null-checks).
    unsafe { FRAME_BUF = (*qptr).as_mut_ptr() };

    // TEMP-ASSISTANT-AUDIO trial: aimindseye Assistant drives
    // this board via ESP-IDF i2s_std Philips
    // (I2S_STD_PHILIPS_SLOT_DEFAULT_CONFIG, audio_pcm_shim.c):
    // 16-bit slots, ws_pol=false, bit_shift=true, native rate.
    // esp-hal TDM Philips preset is the register equivalent
    // (tx_tdm_en, msb_shift=bit_shift, HalfFrame WS,
    // left_align); ActiveLow = tx_ws_idle_pol=0 = ws_pol=false.
    // This replaces the xiaozhi mono32@24000 + ActiveHigh trial.
    let tx_unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(I2S_RATE_HZ))
        .with_data_format(DataFormat::Data32Channel16)
        .with_channels(Channels::STEREO);
    let cfg = TdmConfig::new_tdm_philips()
        .with_tx_config(tx_unit)
        .with_ws_polarity(Polarity::ActiveLow);
    let i2s = match I2s::new(i2s, ch, cfg) {
        Ok(v) => v,
        Err(e) => {
            crate::dlog!("[MP3] I2S init failed: {:?}", e);
            loop {
                embassy_time::Timer::after_secs(3600).await;
            }
        }
    };
    let tx: I2sTx<'_, Blocking> = i2s
        .i2s_tx
        .with_bclk(bclk)
        .with_ws(ws)
        .with_dout(din)
        .build();

    let mut ring = RingTxBuf::new();
    let ring_base = ring.buf;

    let mut frame_ptr: *const u32 = core::ptr::null();
    let mut frame_off = 0usize;
    let mut frame_words = 0usize;
    // Copy one ring slot (4092 B) from the frame queue,
    // zero-padded when starved so the timeline never slips.
    // Queue slot layout: word0 = valid data word count,
    // data follows at +1. The count matters: a decoded frame
    // is 1152 words in a 2304-word slot; copying the whole
    // slot replayed stale words from 16 frames ago as
    // periodic garbage bursts (the "da-da-da" fault, and the
    // noise in every prior format trial).
    let mut fill_slot = |dst: &mut [u8]| {
        let mut filled = 0usize;
        while filled < dst.len() {
            if frame_ptr.is_null() {
                match queue_read_slot() {
                    Some(p) => {
                        // SAFETY: committed slot, word0 = count.
                        frame_words = unsafe { *p } as usize;
                        frame_ptr = unsafe { p.add(1) };
                        frame_off = 0;
                    }
                    None => break,
                }
            }
            let avail = (frame_words - frame_off) * 4;
            let n = avail.min(dst.len() - filled);
            // SAFETY: slot owned by consumer until fully copied.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (frame_ptr as *const u8).add(frame_off * 4),
                    dst.as_mut_ptr().add(filled),
                    n,
                );
            }
            filled += n;
            frame_off += n / 4;
            if frame_off >= frame_words {
                frame_ptr = core::ptr::null();
                frame_words = 0;
                queue_consume_one();
            }
        }
        if filled < dst.len() {
            ZFILL.fetch_add(1, Ordering::Relaxed);
            ZFILL_TOT.fetch_add(1, Ordering::Relaxed);
            dst[filled..].fill(0);
        }
        if filled == 0 {
            QEMPTY.fetch_add(1, Ordering::Relaxed);
        }
        // Flush this slot to PSRAM before DMA reaches it:
        // feeder refills bypass write()/prepare() entirely.
        // Stride range keeps the tail cacheline whole.
        ring_writeback(dst.as_mut_ptr(), SLOT_STRIDE);
    };

    for i in 0..RING_SLOTS {
        // SAFETY: DMA not started yet; slots are in PSRAM ring storage.
        let dst = unsafe {
            core::slice::from_raw_parts_mut(ring_base.add(i * SLOT_STRIDE), SLOT_BYTES)
        };
        fill_slot(dst);
    }
    let transfer = match tx.write(ring) {
        Ok(t) => t,
        Err((e, _, _)) => {
            crate::dlog!("[MP3] I2S TX start failed: {:?}", e);
            loop {
                embassy_time::Timer::after_secs(3600).await;
            }
        }
    };
    // The DMA circulates the ring forever; never stop it
    // (stopping halts BCK/LRCK and the PCM5101 PLL relocks
    // audibly). The transfer is leaked on purpose.
    core::mem::forget(transfer);
    crate::dlog!("[MP3] I2S TX started (44100 Hz stereo16 Philips -> PCM5101, circular ring)");

    // Feeder: track the playhead by elapsed time at the fixed
    // 44100 Hz clock and refill each slot while it is still
    // GUARD_SLOTS ahead of the DMA. On stream_begin (track
    // start) re-anchor filled_until to the current DMA
    // position and prime the ring ahead of the playing slot;
    // if the feeder ever falls behind the playhead, skip
    // ahead instead of refilling stale slots the DMA would
    // replay. (Per-track adaptive clock tried 2026-12-25:
    // 22050 Hz switch logged OK but produced silence —
    // reverted; rate adaptation needs another route.)
    let t0 = Instant::now();
    let mut filled_until = RING_PAYLOAD_BYTES as u64;
    let mut prev_feed = Instant::now();
    loop {
        embassy_time::Timer::after_millis(5).await;
        let now_feed = Instant::now();
        let gap_us = now_feed.duration_since(prev_feed).as_micros();
        prev_feed = now_feed;
        FEED_GAP_MAX_US.fetch_max(gap_us.min(u32::MAX as u64) as u32, Ordering::Relaxed);
        QDEPTH_MIN.fetch_min(queue_depth(), Ordering::Relaxed);
        let playhead = t0.elapsed().as_micros() * (I2S_RATE_HZ as u64 * 4) / 1_000_000;
        if STREAM_BEGIN.swap(false, Ordering::Relaxed) {
            // Re-anchor the logical timeline to the current DMA
            // position: prime every slot ahead of the playing
            // slot in ascending order so queue data lands
            // sequentially (zero-pads when the queue is empty).
            let cur = playhead - (playhead % SLOT_BYTES as u64);
            let mut pos = cur + SLOT_BYTES as u64;
            let end = cur + RING_PAYLOAD_BYTES as u64;
            while pos < end {
                let idx = ((pos / SLOT_BYTES as u64) % RING_SLOTS as u64) as usize;
                // SAFETY: slot at cur is playing and skipped;
                // slots ahead are still in the future.
                let dst = unsafe {
                    core::slice::from_raw_parts_mut(ring_base.add(idx * SLOT_STRIDE), SLOT_BYTES)
                };
                fill_slot(dst);
                pos += SLOT_BYTES as u64;
            }
            filled_until = end;
        }
        let cur = playhead - (playhead % SLOT_BYTES as u64);
        if filled_until <= cur {
            // Feeder fell behind the DMA: jump to the first
            // unplayed slot instead of filling stale slots.
            filled_until = cur + SLOT_BYTES as u64;
            STALE_SKIP.fetch_add(1, Ordering::Relaxed);
        }
        let target = playhead + (GUARD_SLOTS * SLOT_BYTES) as u64;
        while filled_until < target {
            let idx = ((filled_until / SLOT_BYTES as u64) % RING_SLOTS as u64) as usize;
            // SAFETY: slot idx starts playing >= GUARD_SLOTS
            // slots from now; the ring storage is PSRAM-backed.
            let dst = unsafe {
                core::slice::from_raw_parts_mut(ring_base.add(idx * SLOT_STRIDE), SLOT_BYTES)
            };
            fill_slot(dst);
            filled_until += SLOT_BYTES as u64;
        }
    }
}


/// Zero-fill slot count since the last take (stats reporting).
pub fn take_zfill() -> u32 {
    ZFILL.swap(0, Ordering::Relaxed)
}

/// Producer-side discard: zero the word-count header of every
/// committed queue slot so the feeder skips pending frames instead
/// of playing them. FRAME_TAIL is left to the consumer, avoiding
/// races with an in-progress ring fill.
pub fn drop_pending() {
    let base = unsafe { FRAME_BUF };
    if base.is_null() {
        return;
    }
    let head = FRAME_HEAD.load(Ordering::Acquire);
    let tail = FRAME_TAIL.load(Ordering::Acquire);
    let mut n = head.wrapping_sub(tail).min(FRAME_Q as u32);
    let mut idx = (tail % FRAME_Q as u32) as usize;
    while n > 0 {
        // SAFETY: slot is committed between tail and head; the
        // consumer reads word0 only when it starts that slot.
        unsafe {
            *base.add(idx * FRAME_WORDS) = 0;
        }
        idx += 1;
        if idx >= FRAME_Q {
            idx = 0;
        }
        n -= 1;
    }
}

/// Signal the feeder to re-anchor its logical timeline to the
/// current DMA position (track start, called from
/// `logic::mp3::reset_stats` alongside `reset_stats`).
pub fn stream_begin() {
    STREAM_BEGIN.store(true, Ordering::Relaxed);
}

/// Reset cumulative MP3STAT consumer counters (track start,
/// called from `logic::mp3::reset_stats`). The windowed
/// `ZFILL` counter behind `take_zfill` is untouched.
pub fn reset_stats() {
    ZFILL_TOT.store(0, Ordering::Relaxed);
    QEMPTY.store(0, Ordering::Relaxed);
    FEED_GAP_MAX_US.store(0, Ordering::Relaxed);
    QDEPTH_MIN.store(u32::MAX, Ordering::Relaxed);
    STALE_SKIP.store(0, Ordering::Relaxed);
}

/// Cumulative consumer MP3STAT counters in contract order:
/// (zfill, qempty, feed_gap_max_us, qdepth_min, skip).
pub fn stats() -> (u64, u64, u64, u32, u64) {
    (
        ZFILL_TOT.load(Ordering::Relaxed) as u64,
        QEMPTY.load(Ordering::Relaxed) as u64,
        FEED_GAP_MAX_US.load(Ordering::Relaxed) as u64,
        QDEPTH_MIN.load(Ordering::Relaxed),
        STALE_SKIP.load(Ordering::Relaxed) as u64,
    )
}
