//! MP3 decode-only playback tick (phase 1: no I2S output yet).
//!
//! Called once per main-loop iteration after any queued SD action
//! has been consumed. Streams sectors from `SdBrowser::fs_probe`
//! through a 16 KiB input window into a `nanomp3-core` decoder under
//! a strict per-tick budget (at most one sector fill + two decoded
//! frames, so touch/render never starve), accumulates RMS/peak
//! statistics over the decoded PCM, publishes state/position through
//! the `MonitorHandle` setters, and logs a `[MP3]` stats line about
//! every 2 s while playing. Decoded PCM is measured and discarded;
//! the I2S output stage is a later phase.
//!
//! Playback intent is owned by the model: `handle.model.mp3_state()`
//! is the expected state (0 Idle, 1 Playing, 2 Paused); this tick
//! mirrors it into its local state (adds 3 Finished, 4 Error) and
//! writes back only changed fields. A fresh request arrives via
//! `SdBrowser::take_mp3_request`. When the expected state flips back
//! to Playing after Finished/Error, the saved `FileRef` is reopened
//! from the start.

extern crate alloc;

use alloc::boxed::Box;

use nanomp3_core::{DecodeError, Decoder};
use esp_hal::{
    Blocking,
    i2s::master::{Channels, DataFormat, I2s, I2sTx, Polarity, TdmConfig, TdmUnitConfig},
    peripherals::{DMA_CH2, GPIO38, GPIO47, GPIO48, I2S0},
    time::Rate,
};
use core::sync::atomic::{AtomicU32, Ordering};
use esp_hal::dma::{DmaDescriptor, DmaTxBuffer, Owner, Preparation};
use embassy_time::Instant;

use crate::drivers::sd_card::SdProbe;
use crate::drivers::sd_fs::{FileCursor, FileRef, Fs};
use crate::logic::model::{gain_q15_of, shelf_add_q15_of, MonitorHandle};
use super::sd_browser::SdBrowser;

/// Model/local state codes.
const ST_IDLE: u8 = 0;
const ST_PLAYING: u8 = 1;
const ST_PAUSED: u8 = 2;
const ST_FINISHED: u8 = 3;
const ST_ERROR: u8 = 4;

/// Input window bytes; the decoder wants several frames buffered.
const INPUT_WIN: usize = 16384;
/// PCM scratch samples (the decoder minimum is 1152 x 2 channels).
const PCM_MAX: usize = nanomp3_core::MAX_SAMPLES_PER_FRAME;
/// Per-tick budgets: one sector fill, two frames.
const MAX_FRAMES_PER_TICK: u32 = 3;
/// Decode only with at least this much buffered (or at EOF):
/// minimp3 skips a frame cut off at the window end as junk, so
/// decoding right after a single 512 B fill would eat every
/// frame boundary. 4 KiB guarantees a whole frame plus margin.
const MIN_DECODE_BUFFER: usize = 4096;
/// `[MP3]` stats line period while playing.
const LOG_PERIOD_US: u64 = 2_000_000;

/// Producer DSP state (DC block, shelves, limiter envelope).
/// Reset on every track start (`reset_stats`).
#[derive(Clone, Copy)]
struct DspState {
    hp_x1: i32,
    hp_y1: i32,
    bass_lp: i32,
    treb_lp: i32,
    env: i32,
}

const DSP_IDLE: DspState = DspState {
    hp_x1: 0,
    hp_y1: 0,
    bass_lp: 0,
    treb_lp: 0,
    env: 0,
};

/// One sample through DC-block -> bass shelf -> treble shelf ->
/// gain -> peak limiter. Fixed point (i64 products); shelves are
/// one-pole LP/HP mixes (~200 Hz / ~4 kHz at 44.1 kHz).
fn dsp_push(
    st: &mut DspState,
    x: i32,
    bass_add: i32,
    treb_add: i32,
    gain_q15: i32,
    ceil: i32,
) -> i16 {
    let hp = x - st.hp_x1 + (((st.hp_y1 as i64 * 32700) >> 15) as i32);
    st.hp_x1 = x;
    st.hp_y1 = hp;
    let mut y = hp.clamp(-32768, 32767);
    st.bass_lp += (((y - st.bass_lp) as i64 * 918) >> 15) as i32;
    y += ((st.bass_lp as i64 * bass_add as i64) >> 15) as i32;
    st.treb_lp += (((y - st.treb_lp) as i64 * 14083) >> 15) as i32;
    let hf = y - st.treb_lp;
    y += ((hf as i64 * treb_add as i64) >> 15) as i32;
    y = ((y as i64 * gain_q15 as i64) >> 15) as i32;
    let a = y.abs();
    if a > st.env {
        st.env = a;
    } else if st.env > 0 {
        st.env -= (st.env >> 10).max(1);
    }
    if st.env > ceil && st.env > 0 {
        y = ((y as i64 * (((ceil as i64) << 15) / st.env as i64)) >> 15) as i32;
    }
    y.clamp(-32768, 32767) as i16
}

struct Mp3Player {
    decoder: Option<Box<Decoder>>,
    input_win: Option<Box<[u8; INPUT_WIN]>>,
    pcm: Option<Box<[i16; PCM_MAX]>>,
    /// Decoded PCM goes into the PSRAM frame queue consumed by
    /// `audio_out_task`; the player owns no I2S/DMA state.
    rate_warned: bool,
    input_len: usize,
    input_pos: usize,
    cursor: Option<FileCursor>,
    file: Option<FileRef>,
    state: u8,
    frames: u32,
    total_s: u32,
    /// Per-channel samples produced so far.
    samples_total: u64,
    rate: u32,
    rms_acc: u64,
    peak: i32,
    rms_n: u64,
    fed_bytes: u64,
    /// Windowed decode/fill busy time (microseconds), logged then
    /// reset by the 2 s stats line.
    dec_us: u64,
    fill_us: u64,
    pushed_bytes: u64,
    push_errs: u32,
    av_ok: u32,
    av_err: u32,
    av_last: u32,
    eof: bool,
    last_log_us: u64,
    last_synced: (u8, u32, u32, u32, u32),
    dsp_l: DspState,
    dsp_r: DspState,
    /// Queue stream state (partial slot being filled).
    queue_slot: *mut u32,
    queue_words: usize,
    rs_prev_l: i16,
    rs_prev_r: i16,
    rs_pos_q16: u32,
}

const EMPTY_PLAYER: Mp3Player = Mp3Player {
    decoder: None,
    input_win: None,
    pcm: None,
    rate_warned: false,
    input_len: 0,
    input_pos: 0,
    cursor: None,
    file: None,
    state: ST_IDLE,
    frames: 0,
    total_s: 0,
    samples_total: 0,
    rate: 0,
    rms_acc: 0,
    peak: 0,
    rms_n: 0,
    fed_bytes: 0,
    dec_us: 0,
    fill_us: 0,
    pushed_bytes: 0,
    push_errs: 0,
    av_ok: 0,
    av_err: 0,
    av_last: 0,
    eof: false,
    last_log_us: 0,
    last_synced: (ST_IDLE, 0, 0, 0, 0),
    dsp_l: DSP_IDLE,
    dsp_r: DSP_IDLE,
    queue_slot: core::ptr::null_mut(),
    queue_words: 0,
    rs_prev_l: 0,
    rs_prev_r: 0,
    rs_pos_q16: 0,
};

/// CPU0 single-threaded player (mirrors the `ui::home` texture
/// cache precedent).
static mut PLAYER: Mp3Player = EMPTY_PLAYER;

fn player() -> &'static mut Mp3Player {
    // SAFETY: CPU0-only access; `tick` is the sole caller and never
    // re-enters.
    unsafe { &mut *core::ptr::addr_of_mut!(PLAYER) }
}

fn alloc_psram<T>(layout: alloc::alloc::Layout) -> *mut T {
    // SAFETY: PSRAM (External) allocation, never freed; sole
    // accessor is the static player above. Null on OOM: the caller
    // (`ensure_alloc`) turns that into the Error state, not a panic.
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    };
    ptr as *mut T
}

fn alloc_internal<T>(layout: alloc::alloc::Layout) -> *mut T {
    // Internal-RAM allocation for the hot decode path: PSRAM
    // cache misses measurably slow minimp3's IMDCT loop on
    // Xtensa. Null on OOM, same contract as `alloc_psram`.
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::Internal.into(), layout)
    };
    ptr as *mut T
}

/// Lazily allocate the input window, PCM scratch and decoder.
/// Returns false (allocations made so far are kept) when PSRAM is
/// exhausted; the caller publishes the Error state instead of
/// panicking.
fn ensure_alloc(p: &mut Mp3Player) -> bool {
    if p.input_win.is_none() {
        let layout = alloc::alloc::Layout::from_size_align(INPUT_WIN, 4)
            .expect("MP3: input window layout");
        let ptr = alloc_psram::<[u8; INPUT_WIN]>(layout);
        if ptr.is_null() {
            esp_println::println!("[MP3] input_win alloc failed");
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly INPUT_WIN
        // bytes, exclusively owned by the player.
        p.input_win = Some(unsafe { Box::from_raw(ptr) });
    }
    if p.decoder.is_none() {
        esp_println::println!("[MP3] decoder {}B", core::mem::size_of::<Decoder>());
        // Internal RAM preferred (ESPHome wheel: decoder in
        // internal RAM cuts PSRAM cache-miss decode cost);
        // PSRAM fallback when the heap cannot hold it.
        let layout = alloc::alloc::Layout::new::<Decoder>();
        let mut ptr = alloc_internal::<Decoder>(layout);
        if ptr.is_null() {
            ptr = alloc_psram::<Decoder>(layout);
        }
        if ptr.is_null() {
            esp_println::println!("[MP3] decoder alloc failed");
            return false;
        }
        // SAFETY: fresh PSRAM allocation sized for one Decoder,
        // exclusively owned by the player.
        p.decoder = Some(unsafe { Box::from_raw(ptr) });
        if let Some(dec) = p.decoder.as_deref_mut() {
            *dec = Decoder::new();
        }
    }
    if p.pcm.is_none() {
        let layout = alloc::alloc::Layout::array::<i16>(PCM_MAX)
            .expect("MP3: pcm scratch layout");
        let ptr = alloc_internal::<[i16; PCM_MAX]>(layout);
        if ptr.is_null() {
            esp_println::println!("[MP3] pcm alloc failed (internal)");
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly PCM_MAX
        // samples, exclusively owned by the player.
        p.pcm = Some(unsafe { Box::from_raw(ptr) });
    }
    true
}


fn reset_stats(p: &mut Mp3Player) {
    p.input_len = 0;
    p.input_pos = 0;
    p.frames = 0;
    p.total_s = 0;
    p.samples_total = 0;
    p.rate = 0;
    p.rate_warned = false;
    p.rms_acc = 0;
    p.peak = 0;
    p.rms_n = 0;
    p.fed_bytes = 0;
    p.dec_us = 0;
    p.fill_us = 0;
    p.eof = false;
    p.dsp_l = DSP_IDLE;
    p.dsp_r = DSP_IDLE;
    p.rs_prev_l = 0;
    p.rs_prev_r = 0;
    p.rs_pos_q16 = 0;
    // Discard any uncommitted partial queue slot.
    p.queue_slot = core::ptr::null_mut();
    p.queue_words = 0;
    if let Some(dec) = p.decoder.as_deref_mut() {
        *dec = Decoder::new();
    }
}

/// Total duration from the first frame's Xing/Info header (exact
/// frame count), when present. `win` starts at or before the
/// first frame (ID3 junk before the sync is skipped by the scan).
fn xing_total_s(win: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i + 4 <= win.len() {
        if win[i] == 0xFF && win[i + 1] & 0xE0 == 0xE0 {
            let h = &win[i..i + 4];
            let ver = (h[1] >> 3) & 3; // 3=MPEG1 2=MPEG2 0=MPEG2.5 (1=reserved)
            let layer_bits = (h[1] >> 1) & 3; // 3=L1 2=L2 1=L3 (0=reserved)
            let sr_idx = (h[2] >> 2) & 3;
            if ver == 1 || layer_bits == 0 || sr_idx == 3 {
                i += 1;
                continue;
            }
            let rate: u32 = match (ver, sr_idx) {
                (3, 0) => 44100,
                (3, 1) => 48000,
                (3, 2) => 32000,
                (2, 0) => 22050,
                (2, 1) => 24000,
                (2, 2) => 16000,
                (_, 0) => 11025,
                (_, 1) => 12000,
                _ => 8000,
            };
            let spf: u64 = match layer_bits {
                3 => 384,
                2 => 1152,
                _ => {
                    if ver == 3 {
                        1152
                    } else {
                        576
                    }
                }
            };
            let mono = (h[3] >> 6) == 3;
            let side = if ver == 3 {
                if mono { 17 } else { 32 }
            } else if mono {
                9
            } else {
                17
            };
            let x = i + 4 + side;
            if x + 12 <= win.len() && (&win[x..x + 4] == b"Xing" || &win[x..x + 4] == b"Info") {
                let flags = u32::from_be_bytes(win[x + 4..x + 8].try_into().ok()?);
                if flags & 1 != 0 {
                    let frames = u32::from_be_bytes(win[x + 8..x + 12].try_into().ok()?);
                    if frames > 0 {
                        return Some(u32::try_from(frames as u64 * spf / rate as u64).unwrap_or(u32::MAX));
                    }
                }
            }
            return None; // first frame carries no Xing header
        }
        i += 1;
    }
    None
}

fn pos_s(p: &Mp3Player) -> u32 {
    if p.rate == 0 {
        return 0;
    }
    u32::try_from(p.samples_total / p.rate as u64).unwrap_or(u32::MAX)
}

/// Publish only the fields that changed since the last sync.
fn sync(p: &mut Mp3Player, handle: &MonitorHandle) {
    let cur = (p.state, pos_s(p), p.rate, p.frames, p.total_s);
    let prev = p.last_synced;
    if cur == prev {
        return;
    }
    if cur.0 != prev.0 {
        handle.set_mp3_state(cur.0);
        esp_println::println!("[MP3] state {}->{}", prev.0, cur.0);
    }
    if cur.1 != prev.1 {
        handle.set_mp3_pos_s(cur.1);
    }
    if cur.2 != prev.2 {
        handle.set_mp3_rate(cur.2);
    }
    if cur.3 != prev.3 {
        handle.set_mp3_frames(cur.3);
    }
    if cur.4 != prev.4 {
        handle.set_mp3_total_s(cur.4);
    }
    p.last_synced = cur;
}

/// One sector fill into the input window (compacting it first).
/// `Ok(true)` = bytes arrived, `Ok(false)` = EOF (window drained by
/// the caller finishes the stream). On `Err` the local state is set
/// to Error; the caller syncs and returns.
fn fill_once(p: &mut Mp3Player, fs: &mut Fs, probe: &mut SdProbe) -> Result<bool, ()> {
    if p.input_pos > 0 {
        let win = p.input_len - p.input_pos;
        if let Some(buf) = p.input_win.as_deref_mut() {
            buf.copy_within(p.input_pos..p.input_len, 0);
        }
        p.input_len = win;
        p.input_pos = 0;
    }
    if p.input_len >= INPUT_WIN {
        return Ok(false);
    }
    let cursor = match p.cursor.as_mut() {
        Some(c) => c,
        None => return Ok(false),
    };
    match fs.fill(probe, cursor) {
        Ok(0) => {
            p.eof = true;
            Ok(false)
        }
        Ok(n) => {
            let chunk = fs.chunk();
            let take = n.min(chunk.len()).min(INPUT_WIN - p.input_len);
            if let Some(buf) = p.input_win.as_deref_mut() {
                buf[p.input_len..p.input_len + take].copy_from_slice(&chunk[..take]);
            }
            p.input_len += take;
            p.fed_bytes = p.fed_bytes.saturating_add(take as u64);
            Ok(take > 0)
        }
        Err(_) => {
            p.state = ST_ERROR;
            Err(())
        }
    }
}

fn isqrt_u64(n: u64) -> u64 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}

fn now_us() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros()
}

/// Mono words per decoded frame and frame-queue depth. The
/// queue (~200 ms of audio) sits in PSRAM between the decode
/// tick (producer) and `audio_out_task` (consumer), mirroring
/// xiaozhi-esp32's decode/playback queue split.
const FRAME_WORDS: usize = PCM_MAX;
const FRAME_Q: usize = 32;
/// Circular DMA ring: RING_SLOTS x SLOT_BYTES (~186 ms total).
/// Descriptors chain in a loop (last.next = first, suc_eof =
/// false) so one `write` circulates forever and the I2S clocks
/// never stop. The feeder refills each slot while it is still
/// GUARD_SLOTS ahead of the playhead (tracked by elapsed time
/// at 44100*4 B/s). TEMP-ASSISTANT-AUDIO trial rate/format:
/// aimindseye Assistant ESP-IDF i2s_std Philips (see
/// audio_out_task); the feeder math assumes stereo16 frames.
const I2S_RATE_HZ: u32 = 44100;
const RING_SLOTS: usize = 16;
const SLOT_BYTES: usize = 4092;
const RING_BYTES: usize = RING_SLOTS * SLOT_BYTES;
const GUARD_SLOTS: usize = 5;

static mut FRAME_BUF: *mut u32 = core::ptr::null_mut();
static FRAME_HEAD: AtomicU32 = AtomicU32::new(0);
static FRAME_TAIL: AtomicU32 = AtomicU32::new(0);
static ZFILL: AtomicU32 = AtomicU32::new(0);


/// Free committed queue slots (partial uncommitted slot not
/// counted). Decode gate requires >= 2 so a frame's streamed
/// words (<=1152 + partial remainder) never run out of slots
/// mid-frame.
fn queue_free_slots() -> u32 {
    if unsafe { FRAME_BUF }.is_null() {
        return 0;
    }
    let head = FRAME_HEAD.load(Ordering::Relaxed);
    let tail = FRAME_TAIL.load(Ordering::Acquire);
    (FRAME_Q as u32).saturating_sub(head.wrapping_sub(tail))
}
/// Producer side (decode tick): reserve the next slot, or null
/// when the queue is full / not yet allocated by the task.
fn queue_reserve() -> *mut u32 {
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

fn queue_commit() {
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

/// Circular TX ring buffer: descriptors chained in a loop so
/// the DMA transmits the slots forever. esp-hal 1.3 removed
/// the circular write API, hence this hand-rolled DmaTxBuffer
/// (same shape as esp-hal's own DmaLoopBuf, but a ring).
/// Storage is static (the transfer is leaked, never stopped).
struct RingTxBuf {
    descs: *mut DmaDescriptor,
    buf: *mut u8,
}

#[repr(align(16))]
struct RingDescs([DmaDescriptor; RING_SLOTS]);
static mut RING_DESCS: RingDescs = RingDescs([DmaDescriptor::EMPTY; RING_SLOTS]);

#[repr(align(16))]
struct RingData([u8; RING_BYTES]);
static mut RING_DATA: RingData = RingData([0; RING_BYTES]);

impl RingTxBuf {
    fn new() -> Self {
        let descs = core::ptr::addr_of_mut!(RING_DESCS).cast::<DmaDescriptor>();
        let buf = core::ptr::addr_of_mut!(RING_DATA).cast::<u8>();
        for i in 0..RING_SLOTS {
            // SAFETY: statics taken exactly once, before DMA starts.
            let d = unsafe { &mut *descs.add(i) };
            d.buffer = unsafe { buf.add(i * SLOT_BYTES) };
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
        Preparation {
            start: self.descs,
            accesses_psram: false,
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
        esp_println::println!("[MP3] frame queue alloc failed");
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
            esp_println::println!("[MP3] I2S init failed: {:?}", e);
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
            dst[filled..].fill(0);
        }
    };

    for i in 0..RING_SLOTS {
        // SAFETY: DMA not started yet; the storage is static.
        let dst = unsafe {
            core::slice::from_raw_parts_mut(ring_base.add(i * SLOT_BYTES), SLOT_BYTES)
        };
        fill_slot(dst);
    }
    let transfer = match tx.write(ring) {
        Ok(t) => t,
        Err((e, _, _)) => {
            esp_println::println!("[MP3] I2S TX start failed: {:?}", e);
            loop {
                embassy_time::Timer::after_secs(3600).await;
            }
        }
    };
    // The DMA circulates the ring forever; never stop it
    // (stopping halts BCK/LRCK and the PCM5101 PLL relocks
    // audibly). The transfer is leaked on purpose.
    core::mem::forget(transfer);
    esp_println::println!("[MP3] I2S TX started (44100 Hz stereo16 Philips -> PCM5101, circular ring)");

    // Feeder: track the playhead by elapsed time at the fixed
    // 44100 Hz clock and refill each slot while it is still
    // GUARD_SLOTS ahead of the DMA. (Per-track adaptive clock
    // tried 2026-12-25: 22050 Hz switch logged OK but produced
    // silence — reverted; rate adaptation needs another route.)
    let t0 = Instant::now();
    let mut filled_until = RING_BYTES as u64;
    loop {
        embassy_time::Timer::after_millis(5).await;
        let playhead = t0.elapsed().as_micros() * (I2S_RATE_HZ as u64 * 4) / 1_000_000;
        let target = playhead + (GUARD_SLOTS * SLOT_BYTES) as u64;
        while filled_until < target {
            let idx = ((filled_until / SLOT_BYTES as u64) % RING_SLOTS as u64) as usize;
            // SAFETY: slot idx starts playing >= GUARD_SLOTS
            // slots from now; the ring storage is static.
            let dst = unsafe {
                core::slice::from_raw_parts_mut(ring_base.add(idx * SLOT_BYTES), SLOT_BYTES)
            };
            fill_slot(dst);
            filled_until += SLOT_BYTES as u64;
        }
    }
}

/// Silence is the feeder's job now (zero-filled descriptors keep
/// the clocks running); state transitions only stop the producer.
fn audio_silence(_p: &mut Mp3Player) {}

#[inline(never)]
pub fn tick(browser: &mut SdBrowser, handle: &MonitorHandle) {
    let p = player();
    let gain_q15: i32 = if handle.model.muted() {
        0
    } else {
        gain_q15_of(handle.model.gain_db_x10())
    };
    let bass_add: i32 = shelf_add_q15_of(handle.model.bass_db_x10());
    let treb_add: i32 = shelf_add_q15_of(handle.model.treble_db_x10());
    let ceil: i32 = gain_q15_of(handle.model.limit_db_x10());
    let chan_mode: u8 = handle.model.chan_mode();

    // 1. Fresh request: reset and publish Playing immediately.
    if let Some(file) = browser.take_mp3_request() {
        // Keep the FileRef even if allocation fails below, so a
        // later TOGGLE back to Playing can retry the stream.
        p.file = Some(file);
        if !ensure_alloc(p) {
            p.state = ST_ERROR;
            sync(p, handle);
            return;
        }
        reset_stats(p);
        p.cursor = None;
        p.state = ST_PLAYING;
        handle.set_mp3_state(ST_PLAYING);
        esp_println::println!("[MP3] start");
        p.last_synced.0 = ST_PLAYING;
    }

    // 2. Expected state from the model.
    match handle.model.mp3_state() {
        ST_IDLE => {
            p.state = ST_IDLE;
            audio_silence(p);
            sync(p, handle);
            return;
        }
        ST_PAUSED => {
            p.state = ST_PAUSED;
            audio_silence(p);
            sync(p, handle);
            return;
        }
        ST_PLAYING => {}
        ST_FINISHED | ST_ERROR => {
            // Terminal states published by a previous tick: mirror
            // and stop. Reopening happens only on the user's
            // TOGGLE edge (expected back to Playing, handled
            // below), never spontaneously -- that was a livelock
            // (reopen -> decode -> Finished -> reopen ...).
            p.state = handle.model.mp3_state();
            audio_silence(p);
            sync(p, handle);
            return;
        }
        _ => {}
    }
    if p.file.is_none() {
        return;
    }
    if !ensure_alloc(p) {
        p.state = ST_ERROR;
        sync(p, handle);
        return;
    }

    // 3. Volume access; reopen (re)starts the stream when the local
    //    side is finished/error or has no cursor yet.
    let Some((fs, probe)) = browser.fs_probe() else {
        if p.state == ST_PLAYING {
            p.state = ST_ERROR;
            sync(p, handle);
            browser.on_card_lost(handle);
        }
        return;
    };
    if p.state == ST_FINISHED || p.state == ST_ERROR || p.cursor.is_none() {
        let file = p.file.expect("checked above");
        p.cursor = Some(fs.open(&file));
        reset_stats(p);
        p.state = ST_PLAYING;
        sync(p, handle);
    }

    // 4/5. Bounded work per tick: up to 4 fills + up to
    // MAX_FRAMES_PER_TICK frames, audio-paced: stop decoding
    // while the I2S DMA cannot hold one whole frame (4608 B),
    // so a frame is never truncated by the push (see below).
    let t0_us = now_us();
    let mut fills = 0u32;
    let mut decoded: u32 = 0;
    while decoded < MAX_FRAMES_PER_TICK {
        if p.input_len - p.input_pos < MIN_DECODE_BUFFER && !p.eof {
            if fills >= 16 {
                break;
            }
            let ft0 = now_us();
            match fill_once(p, fs, probe) {
                Ok(_) => {
                    fills += 1;
                }
                Err(()) => {
                    sync(p, handle);
                    browser.on_card_lost(handle);
                    return;
                }
            }
            p.fill_us = p.fill_us.saturating_add(now_us().saturating_sub(ft0));
            if p.input_len - p.input_pos < MIN_DECODE_BUFFER && !p.eof {
                continue;
            }
        }
        // Time budget per tick: with DMA overlap a frame costs
        // ~26 ms of drain; allow up to 8 frames so the UI step
        // amortizes (playback page is static while playing).
        if decoded > 0 && now_us().saturating_sub(t0_us) > 240_000 {
            break;
        }
        // Pace by queue space: never decode a frame we would
        // have to drop (queue full = consumer behind realtime).
        if queue_free_slots() < 2 {
            break;
        }
        if p.total_s == 0 && p.frames == 0 {
            let t = p
                .input_win
                .as_deref()
                .and_then(|w| xing_total_s(&w[p.input_pos..p.input_len]));
            if let Some(t) = t {
                p.total_s = t;
            }
        }
        let decoder = p.decoder.as_deref_mut().expect("ensure_alloc above");
        let win = p.input_win.as_deref().expect("ensure_alloc above");
        let pcm = p.pcm.as_deref_mut().expect("ensure_alloc above");
        let out_len;
        let (consumed, result) = {
            let dec_t0 = now_us();
            let (c, r) = decoder.decode(&win[p.input_pos..p.input_len], &mut pcm[..]);
            out_len = match &r {
                Ok(info) => info.samples_produced * info.channels.num() as usize,
                Err(e) => match e.frame_info() {
                    Some(info) => info.samples_produced * info.channels.num() as usize,
                    None => 0,
                },
            };
            p.dec_us = p.dec_us.saturating_add(now_us().saturating_sub(dec_t0));
            (c, r)
        };
        match result {
            Ok(info) => {
                p.input_pos += consumed;
                p.frames = p.frames.saturating_add(1);
                p.samples_total = p.samples_total.saturating_add(info.samples_produced as u64);
                if p.rate == 0 {
                    p.rate = info.sample_rate;
                }
                if p.total_s == 0 && info.bitrate > 0 {
                    // Fallback estimate (no Xing header): file size
                    // at the first frame's bitrate. Exact for CBR,
                    // a few percent off for VBR (ID3 bytes included).
                    if let Some(f) = p.file.as_ref() {
                        let est = (f.size * 8) / (info.bitrate as u64 * 1000);
                        p.total_s = u32::try_from(est).unwrap_or(u32::MAX);
                    }
                }
                for &s in &pcm[..out_len.min(PCM_MAX)] {
                    let v = s as i64;
                    p.rms_acc = p.rms_acc.saturating_add((v * v) as u64);
                    let a = v.abs() as i32;
                    if a > p.peak {
                        p.peak = a;
                    }
                }
                p.rms_n = p.rms_n.saturating_add(out_len as u64);
                // I2S output: decoded frame resampled (linear
                // interpolation, fixed-point phase) from the
                // file rate to the fixed 44100 Hz stereo16
                // Philips clock, packed (R<<16)|L per word.
                // Output words stream into queue slots (word0
                // = count, data from +1); a full slot commits
                // mid-frame, the partial tail commits at EOF.
                // Full DSP chain per channel (DC-block HP,
                // shelves, gain, peak limiter ceiling).
                // slots; chan_mode 0/2 duplicate L/R, MIX =
                // true stereo. (Restored 2026-12-25 to the
                // resampler build: 2.MP3 normal speed; its
                // 1.MP3 speedup report remains unresolved.)
                let src = &pcm[..out_len.min(PCM_MAX)];
                let n_in = info.samples_produced as usize;
                let prev_l = p.rs_prev_l as i32;
                let prev_r = p.rs_prev_r as i32;
                let pair = |i: usize| -> (i32, i32) {
                    if i == 0 {
                        (prev_l, prev_r)
                    } else {
                        let j = i - 1;
                        if info.channels.num() == 1 {
                            let s = src[j] as i32;
                            (s, s)
                        } else {
                            let l = src[2 * j] as i32;
                            let r = src[2 * j + 1] as i32;
                            match chan_mode {
                                0 => (l, l),
                                2 => (r, r),
                                _ => (l, r),
                            }
                        }
                    }
                };
                let rate_hz = if info.sample_rate == 0 {
                    I2S_RATE_HZ
                } else {
                    info.sample_rate
                };
                let step_q16 =
                    ((rate_hz as u64 * 65536) + (I2S_RATE_HZ as u64) / 2) / I2S_RATE_HZ as u64;
                let mut pos = p.rs_pos_q16 as u64;
                let mut pushed = 0usize;
                while (pos >> 16) < n_in as u64 {
                    let idx = (pos >> 16) as usize;
                    let frac = (pos & 0xffff) as i32;
                    let (al, ar) = pair(idx);
                    let (bl, br) = pair(idx + 1);
                    let l = al + (((bl - al) * frac) >> 16);
                    let r = ar + (((br - ar) * frac) >> 16);
                    let gl = dsp_push(&mut p.dsp_l, l, bass_add, treb_add, gain_q15, ceil);
                    let gr = dsp_push(&mut p.dsp_r, r, bass_add, treb_add, gain_q15, ceil);
                    let word = (gl as u16 as u32) | ((gr as u16 as u32) << 16);
                    if p.queue_slot.is_null() {
                        p.queue_slot = queue_reserve();
                        p.queue_words = 0;
                    }
                    if !p.queue_slot.is_null() {
                        // SAFETY: reserved slot, < FRAME_WORDS-1
                        // data words written so far.
                        unsafe { *p.queue_slot.add(1 + p.queue_words) = word };
                        p.queue_words += 1;
                        pushed += 1;
                        if p.queue_words >= FRAME_WORDS - 1 {
                            unsafe { *p.queue_slot = p.queue_words as u32 };
                            queue_commit();
                            p.queue_slot = core::ptr::null_mut();
                            p.queue_words = 0;
                        }
                    } else {
                        p.push_errs = p.push_errs.saturating_add(1);
                    }
                    pos += step_q16;
                }
                p.rs_pos_q16 = (pos - ((n_in as u64) << 16)) as u32;
                if n_in > 0 {
                    let (pl, pr) = pair(n_in);
                    p.rs_prev_l = pl as i16;
                    p.rs_prev_r = pr as i16;
                }
                if pushed > 0 {
                    p.av_ok = p.av_ok.saturating_add(1);
                    p.pushed_bytes = p.pushed_bytes.saturating_add((pushed * 4) as u64);
                }
                decoded += 1;
            }
            Err(DecodeError::ReservoirUnavailable(info)) => {
                // Normal for the first frame(s) after (re)start:
                // skip the frame, remember the rate.
                p.input_pos += consumed;
                if p.rate == 0 {
                    p.rate = info.sample_rate;
                }
                decoded += 1;
            }
            Err(DecodeError::NoFrame) => {
                // No complete frame buffered: junk was consumed,
                // refill once and retry within this tick. At EOF
                // the undecodable residue is swallowed whole so
                // the Finished transition below can fire.
                p.input_pos += consumed;
                if p.eof {
                    p.input_pos = p.input_len;
                    break;
                }
                if fills >= 16 {
                    break;
                }
                match fill_once(p, fs, probe) {
                    Ok(_) => {
                        fills += 1;
                    }
                    Err(()) => {
                        sync(p, handle);
                        browser.on_card_lost(handle);
                        return;
                    }
                }
                if p.input_pos >= p.input_len {
                    break;
                }
            }
            Err(_) => {
                // Corrupt / UnsupportedLayer (enum is
                // #[non_exhaustive]): stop, never auto-skip.
                p.state = ST_ERROR;
                sync(p, handle);
                return;
            }
        }
    }


    // 6. EOF: file drained and window consumed.
    if p.eof && p.input_pos >= p.input_len && p.state == ST_PLAYING {
        p.state = ST_FINISHED;
        if !p.queue_slot.is_null() && p.queue_words > 0 {
            // SAFETY: reserved slot, word0 = count.
            unsafe { *p.queue_slot = p.queue_words as u32 };
            queue_commit();
        }
        p.queue_slot = core::ptr::null_mut();
        p.queue_words = 0;
    }

    // 7. Publish changed fields.
    sync(p, handle);

    // 8. Serial stats about every 2 s while playing.
    if p.state == ST_PLAYING {
        let now = now_us();
        if now.saturating_sub(p.last_log_us) >= LOG_PERIOD_US {
            p.last_log_us = now;
            let rms = if p.rms_n > 0 {
                isqrt_u64(p.rms_acc / p.rms_n)
            } else {
                0
            };
            esp_println::println!(
                "[MP3] frames={} pos={}s total={}s rate={} rms={} peak={} fed={}B dec={}us fill={}us push={}B perr={} avok={} averr={} avlast={} zfill={}",
                p.frames,
                pos_s(p),
                p.total_s,
                p.rate,
                rms,
                p.peak,
                p.fed_bytes,
                p.dec_us,
                p.fill_us,
                p.pushed_bytes,
                p.push_errs,
                p.av_ok,
                p.av_err,
                p.av_last,
                ZFILL.swap(0, Ordering::Relaxed),
            );
            p.dec_us = 0;
            p.fill_us = 0;
            p.pushed_bytes = 0;
            p.push_errs = 0;
            p.av_ok = 0;
            p.av_err = 0;
        }
    }
}
