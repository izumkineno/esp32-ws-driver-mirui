//! MP3 decode + DSP producer tick (output lives in
//! `drivers::audio_out`: PSRAM frame queue, I2S DMA ring, output
//! task; this module only decodes and pushes frames into it).
//!
//! Called once per main-loop iteration after any queued SD action
//! has been consumed. Streams sectors from `SdBrowser::fs_probe`
//! through a 16 KiB input window into a `nanomp3-core` decoder under
//! a strict per-tick budget, resamples to 44100 Hz, runs the DSP
//! chain, pushes stereo16 words into the audio_out frame queue,
//! publishes state/position through the `MonitorHandle` setters,
//! and logs a `[MP3]` stats line about every 2 s while playing.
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

use nanomp3_core::{DecodeError, Decoder, FrameInfo};
use crate::drivers::audio_out::{self, FRAME_WORDS, I2S_RATE_HZ};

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
/// Per-tick frame budget: up to 7 frames, further bounded by
/// the 240 ms time budget (backstop) and queue pacing in `tick`
/// (stop when fewer than 2 queue slots are free).
const MAX_FRAMES_PER_TICK: u32 = 7;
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
pub(crate) struct DspState {
    hp_x1: i32,
    hp_y1: i32,
    bass_lp: i32,
    treb_lp: i32,
    env: i32,
}

pub(crate) const DSP_IDLE: DspState = DspState {
    hp_x1: 0,
    hp_y1: 0,
    bass_lp: 0,
    treb_lp: 0,
    env: 0,
};

/// One sample through DC-block -> bass shelf -> treble shelf ->
/// gain -> peak limiter. Fixed point (i64 products); shelves are
/// one-pole LP/HP mixes (~200 Hz / ~4 kHz at 44.1 kHz).
pub(crate) fn dsp_push(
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
        y = ((y as i64 * (((ceil as i64) << 15) / (st.env | 1) as i64)) >> 15) as i32;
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
    // MP3STAT lifetime maxima/minima (reset per track).
    dec_max_us: u64,
    fill_max_us: u64,
    tick_gap_max_us: u64,
    last_tick_us: u64,
    qfree_min: u32,
    perr_total: u64,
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
    dec_max_us: 0,
    fill_max_us: 0,
    tick_gap_max_us: 0,
    last_tick_us: 0,
    qfree_min: u32::MAX,
    perr_total: 0,
};

/// CPU0 single-threaded player (mirrors the `ui::components::list`
/// texture cache precedent).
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

/// Construct a Decoder directly in allocated storage. `Decoder`
/// is 22784B and `Decoder::new()` returns it by value; a plain
/// `*dst = Decoder::new()` may materialize the temporary on the
/// caller's stack, which (measured on device) overflowed the
/// ~33KiB main stack into the stack guard on track start.
/// #[inline(never)] + destination pointer argument forces sret
/// construction at `dst` with no large stack temporary.
#[inline(never)]
fn decoder_init_in_place(dst: *mut Decoder) {
    // SAFETY: dst points to fresh, exclusively owned Decoder
    // storage (raw allocation in ensure_alloc / live Box in
    // reset_stats). Decoder is plain arrays (no Drop), so
    // overwriting a live value wholesale matches assignment.
    unsafe { dst.write(Decoder::new()) }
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
            crate::dlog!("[MP3] input_win alloc failed");
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly INPUT_WIN
        // bytes, exclusively owned by the player.
        p.input_win = Some(unsafe { Box::from_raw(ptr) });
    }
    if p.decoder.is_none() {
        crate::dlog!("[MP3] decoder {}B", core::mem::size_of::<Decoder>());
        // Internal RAM preferred (ESPHome wheel: decoder in
        // internal RAM cuts PSRAM cache-miss decode cost);
        // PSRAM fallback when the heap cannot hold it.
        let layout = alloc::alloc::Layout::new::<Decoder>();
        let mut ptr = alloc_internal::<Decoder>(layout);
        if ptr.is_null() {
            ptr = alloc_psram::<Decoder>(layout);
        }
        if ptr.is_null() {
            crate::dlog!("[MP3] decoder alloc failed");
            return false;
        }
        // SAFETY: fresh PSRAM allocation sized for one Decoder,
        // exclusively owned by the player.
        p.decoder = Some(unsafe { Box::from_raw(ptr) });
        let dec_ptr = p.decoder.as_deref_mut().expect("just allocated") as *mut Decoder;
        decoder_init_in_place(dec_ptr);
    }
    if p.pcm.is_none() {
        let layout = alloc::alloc::Layout::array::<i16>(PCM_MAX)
            .expect("MP3: pcm scratch layout");
        let ptr = alloc_internal::<[i16; PCM_MAX]>(layout);
        if ptr.is_null() {
            crate::dlog!("[MP3] pcm alloc failed (internal)");
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly PCM_MAX
        // samples, exclusively owned by the player.
        p.pcm = Some(unsafe { Box::from_raw(ptr) });
    }
    true
}


#[inline(never)]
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
    p.dec_max_us = 0;
    p.fill_max_us = 0;
    p.tick_gap_max_us = 0;
    p.last_tick_us = 0;
    p.qfree_min = u32::MAX;
    p.perr_total = 0;
    audio_out::reset_stats();
    audio_out::stream_begin();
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
        decoder_init_in_place(dec);
    }
}

/// Release the internal-RAM decoder + PCM scratch (27,392 B)
/// held across Finished/Error so idle heap returns to the
/// pre-play baseline. The PSRAM input window is kept for reuse
/// on reopen. The next Playing/toggle/fresh request
/// re-allocates via `ensure_alloc` and re-inits via the
/// finished/error reopen path in `tick`. `#[inline(never)]`
/// keeps the Box drops out of tick's stack frame.
#[inline(never)]
fn release_heavy_buffers(p: &mut Mp3Player) {
    let dec = p.decoder.take();
    let pcm = p.pcm.take();
    if dec.is_some() || pcm.is_some() {
        drop(dec);
        drop(pcm);
        crate::dlog!("[MP3] released decoder+pcm");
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
    u32::try_from(p.samples_total / (p.rate | 1) as u64).unwrap_or(u32::MAX)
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
        crate::dlog!("[MP3] state {}->{}", prev.0, cur.0);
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

/// Silence is the feeder's job now (zero-filled descriptors keep
/// the clocks running); state transitions only stop the producer.
fn audio_silence(_p: &mut Mp3Player) {}

/// Resample one decoded frame to 44100 Hz stereo and push words
/// into the audio_out frame queue (DSP chain per sample).
/// Extracted from tick #[inline(never)] so tick's own stack
/// frame stays small: measured tick frame was 8832B, which with
/// the embassy main future overflowed the ~33KiB main stack
/// into the stack guard on track start (on-device trap).
#[inline(never)]
fn push_resampled(
    p: &mut Mp3Player,
    info: &FrameInfo,
    src: &[i16],
    chan_mode: u8,
    bass_add: i32,
    treb_add: i32,
    gain_q15: i32,
    ceil: i32,
) {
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
                        p.queue_slot = audio_out::queue_reserve();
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
                            audio_out::queue_commit();
                            p.queue_slot = core::ptr::null_mut();
                            p.queue_words = 0;
                        }
                    } else {
                        p.push_errs = p.push_errs.saturating_add(1);
                        p.perr_total = p.perr_total.saturating_add(1);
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
}
/// Decode one frame through a noinline wrapper: nanomp3's decode
/// carries KBs of stack scratch, and letting fat-LTO inline it
/// into tick inflated tick's frame to ~8.8KiB (measured), which
/// with the embassy main future overflowed the ~33KiB main
/// stack into the stack guard on track start.
#[inline(never)]
fn decode_one(
    decoder: &mut Decoder,
    input: &[u8],
    pcm: &mut [i16],
) -> (usize, Result<FrameInfo, DecodeError>) {
    decoder.decode(input, pcm)
}

#[inline(never)]
pub async fn tick(browser: &mut SdBrowser, handle: &MonitorHandle) {
    let p = player();
    if p.state == ST_PLAYING && p.last_tick_us > 0 {
        let gap_us = now_us().saturating_sub(p.last_tick_us);
        if gap_us > p.tick_gap_max_us {
            p.tick_gap_max_us = gap_us;
        }
    }
    p.last_tick_us = now_us();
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
        crate::dlog!("[MP3] start");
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
            // Terminal states published by a previous tick: mirror,
            // release the heavy internal buffers, and stop.
            // Reopening happens only on the user's TOGGLE edge
            // (expected back to Playing, handled below), never
            // spontaneously -- that was a livelock (reopen ->
            // decode -> Finished -> reopen ...). The next
            // Playing/toggle/fresh request re-allocates via
            // `ensure_alloc` and restarts via the
            // finished/error/cursor-none reopen path in step 3.
            p.state = handle.model.mp3_state();
            release_heavy_buffers(p);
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

    // 4/5. Bounded work per tick: up to 16 fills + up to
    // MAX_FRAMES_PER_TICK (7) frames, further bounded by the
    // 240 ms time budget (backstop) and queue pacing (stop
    // decoding when fewer than 2 queue slots are free, so a
    // frame is never truncated by the push; see below).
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
            let dur_us = now_us().saturating_sub(ft0);
            p.fill_us = p.fill_us.saturating_add(dur_us);
            if dur_us > p.fill_max_us {
                p.fill_max_us = dur_us;
            }
            if p.input_len - p.input_pos < MIN_DECODE_BUFFER && !p.eof {
                continue;
            }
        }
        // Time budget per tick (backstop): with DMA overlap a
        // frame costs ~26 ms of drain; allow up to 7 frames so
        // the UI step amortizes (playback page is static while playing).
        if decoded > 0 && now_us().saturating_sub(t0_us) > 240_000 {
            break;
        }
        // Pace by queue space: never decode a frame we would
        // have to drop (queue full = consumer behind realtime).
        let qfree = audio_out::queue_free_slots();
        if qfree < p.qfree_min {
            p.qfree_min = qfree;
        }
        if qfree < 2 {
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
            let (c, r) = decode_one(decoder, &win[p.input_pos..p.input_len], &mut pcm[..]);
            out_len = match &r {
                Ok(info) => info.samples_produced * info.channels.num() as usize,
                Err(e) => match e.frame_info() {
                    Some(info) => info.samples_produced * info.channels.num() as usize,
                    None => 0,
                },
            };
            let dur_us = now_us().saturating_sub(dec_t0);
            p.dec_us = p.dec_us.saturating_add(dur_us);
            if dur_us > p.dec_max_us {
                p.dec_max_us = dur_us;
            }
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
                        let est = (f.size * 8) / (((info.bitrate | 1) as u64) * 1000);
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
                // SAFETY: pcm scratch is exclusively owned by the
                // player and untouched by push_resampled; the raw
                // slice breaks the borrow overlap with &mut p.
                let src = unsafe {
                    core::slice::from_raw_parts(
                        core::ptr::addr_of_mut!(*pcm).cast::<i16>(),
                        out_len.min(PCM_MAX),
                    )
                };
                push_resampled(p, &info, src, chan_mode, bass_add, treb_add, gain_q15, ceil);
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
                let dur_us = now_us().saturating_sub(ft0);
                if dur_us > p.fill_max_us {
                    p.fill_max_us = dur_us;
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
        // Yield between frames so the feeder task polls during
        // decode bursts; without it the feeder starves past the
        // 162 ms guard and the catch-up skip replays a stale DMA
        // slot (intro stutter).
        embassy_time::Timer::after_micros(1).await;
    }


    // 6. EOF: file drained and window consumed.
    if p.eof && p.input_pos >= p.input_len && p.state == ST_PLAYING {
        p.state = ST_FINISHED;
        if !p.queue_slot.is_null() && p.queue_words > 0 {
            // SAFETY: reserved slot, word0 = count.
            unsafe { *p.queue_slot = p.queue_words as u32 };
            audio_out::queue_commit();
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
            crate::dlog!(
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
                audio_out::take_zfill(),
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

/// MP3STAT producer+consumer counters as two field lines joined
/// by '\n' (no `[MP3STAT]`/`[MP3STB]` prefix; the debug_ops arm
/// adds them via dlog!). Split because the single line exceeded
/// the 120-byte log slot and trailing fields were truncated.
pub fn stats_line() -> alloc::string::String {
    let p = player();
    let (zfill, qempty, feed_gap_max_us, qdepth_min, skip) = audio_out::stats();
    alloc::format!(
        "frames={} state={} dec_max_us={} fill_max_us={} tick_gap_max_us={} qfree_min={} perr={}\nzfill={} qempty={} feed_gap_max_us={} qdepth_min={} fed={} skip={}",
        p.frames,
        p.state,
        p.dec_max_us,
        p.fill_max_us,
        p.tick_gap_max_us,
        p.qfree_min,
        p.perr_total,
        zfill,
        qempty,
        feed_gap_max_us,
        qdepth_min,
        p.fed_bytes,
        skip
    )
}
