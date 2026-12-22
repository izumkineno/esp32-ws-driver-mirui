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

use crate::drivers::sd_card::SdProbe;
use crate::drivers::sd_fs::{FileCursor, FileRef, Fs};
use crate::logic::model::MonitorHandle;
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
const MAX_FRAMES_PER_TICK: u32 = 2;
/// Decode only with at least this much buffered (or at EOF):
/// minimp3 skips a frame cut off at the window end as junk, so
/// decoding right after a single 512 B fill would eat every
/// frame boundary. 4 KiB guarantees a whole frame plus margin.
const MIN_DECODE_BUFFER: usize = 4096;
/// `[MP3]` stats line period while playing.
const LOG_PERIOD_US: u64 = 2_000_000;

struct Mp3Player {
    decoder: Option<Box<Decoder>>,
    input_win: Option<Box<[u8; INPUT_WIN]>>,
    pcm: Option<Box<[i16; PCM_MAX]>>,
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
    eof: bool,
    last_log_us: u64,
    last_synced: (u8, u32, u32, u32, u32),
}

const EMPTY_PLAYER: Mp3Player = Mp3Player {
    decoder: None,
    input_win: None,
    pcm: None,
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
    eof: false,
    last_log_us: 0,
    last_synced: (ST_IDLE, 0, 0, 0, 0),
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
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly INPUT_WIN
        // bytes, exclusively owned by the player.
        p.input_win = Some(unsafe { Box::from_raw(ptr) });
    }
    if p.pcm.is_none() {
        let layout = alloc::alloc::Layout::array::<i16>(PCM_MAX)
            .expect("MP3: pcm scratch layout");
        let ptr = alloc_psram::<[i16; PCM_MAX]>(layout);
        if ptr.is_null() {
            return false;
        }
        // SAFETY: fresh PSRAM allocation of exactly PCM_MAX
        // samples, exclusively owned by the player.
        p.pcm = Some(unsafe { Box::from_raw(ptr) });
    }
    if p.decoder.is_none() {
        let ptr = alloc_psram::<Decoder>(alloc::alloc::Layout::new::<Decoder>());
        if ptr.is_null() {
            return false;
        }
        // SAFETY: fresh PSRAM allocation sized for one Decoder,
        // exclusively owned by the player.
        p.decoder = Some(unsafe { Box::from_raw(ptr) });
        if let Some(dec) = p.decoder.as_deref_mut() {
            *dec = Decoder::new();
        }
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
    p.rms_acc = 0;
    p.peak = 0;
    p.rms_n = 0;
    p.fed_bytes = 0;
    p.eof = false;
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

pub fn tick(browser: &mut SdBrowser, handle: &MonitorHandle) {
    let p = player();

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
        p.last_synced.0 = ST_PLAYING;
    }

    // 2. Expected state from the model.
    match handle.model.mp3_state() {
        ST_IDLE => {
            p.state = ST_IDLE;
            sync(p, handle);
            return;
        }
        ST_PAUSED => {
            p.state = ST_PAUSED;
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

    // 4/5. Bounded work: <=1 fill + <=2 frames this tick.
    let mut filled = false;
    let mut decoded: u32 = 0;
    while decoded < MAX_FRAMES_PER_TICK {
        if p.input_len - p.input_pos < MIN_DECODE_BUFFER && !p.eof {
            if filled {
                break;
            }
            match fill_once(p, fs, probe) {
                Ok(_) => {
                    filled = true;
                }
                Err(()) => {
                    sync(p, handle);
                    browser.on_card_lost(handle);
                    return;
                }
            }
            if p.input_len - p.input_pos < MIN_DECODE_BUFFER && !p.eof {
                break;
            }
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
            let (c, r) = decoder.decode(&win[p.input_pos..p.input_len], &mut pcm[..]);
            out_len = match &r {
                Ok(info) => info.samples_produced * info.channels.num() as usize,
                Err(e) => match e.frame_info() {
                    Some(info) => info.samples_produced * info.channels.num() as usize,
                    None => 0,
                },
            };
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
                if filled {
                    break;
                }
                match fill_once(p, fs, probe) {
                    Ok(_) => {
                        filled = true;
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
                "[MP3] frames={} pos={}s total={}s rate={} rms={} peak={} fed={}B",
                p.frames,
                pos_s(p),
                p.total_s,
                p.rate,
                rms,
                p.peak,
                p.fed_bytes
            );
        }
    }
}
