//! ICS-43434 microphone capture (`logic::mic`) plus the MIC TEST
//! page state machine: 3 s record -> 16 kHz mono WAV save to
//! `/MIC.WAV` on SD (via the `sd_ops` mailbox) -> playback through
//! the PCM5101 I2S output frame queue (`drivers::audio_out`), so
//! the mic can be verified end-to-end on device.
//!
//! Main-loop only (cooperative, no `await` while held): the static
//! state below is touched by `service` and `start` only on CPU0.
//! Remote `debug_mic` captures share the driver capture buffer but
//! are rejected while a WAV save is reading it.

use core::cell::UnsafeCell;

use crate::drivers::mic::{self as mic_drv, CaptureResult, SAMPLES_PER_MS};
use crate::drivers::sd_write::Found;
use crate::logic::model::{
    gain_q15_of, mic_ui_pack, shelf_add_q15_of, MonitorHandle, MIC_ACT_NONE, MIC_ACT_PLAY,
    MIC_ACT_RECORD, MIC_ACT_STOP, MIC_ST_DONE, MIC_ST_ERROR, MIC_ST_IDLE, MIC_ST_PLAYING,
    MIC_ST_RECORDING, MIC_ST_SAVED, MIC_ST_SAVING, PAGE_MIC, PAGE_PERF,
};
use crate::logic::mp3::{dsp_push, DspState, DSP_IDLE};
use crate::logic::sd_browser::SdBrowser;
use crate::logic::sd_ops::{self, SdRemote};

pub const DEFAULT_MS: u32 = 2_000;
pub const MIN_MS: u32 = 250;
pub const MAX_MS: u32 = 5_000;

/// Recording length of the MIC TEST page's REC action.
const RECORD_MS: u32 = 3_000;
const RECORD_SAMPLES: u32 = RECORD_MS * SAMPLES_PER_MS;

const WAV_PATH: &[u8] = b"MIC.WAV";
const WAV_HEADER_LEN: usize = 44;
const SAVE_CHUNK: usize = 4096;
/// S16 mono at 16 kHz: 16 samples/ms => exactly 32 B/ms.
const PCM_BYTES_PER_MS: u32 = SAMPLES_PER_MS * 2;

/// Resampler step from 16 kHz to the fixed 44.1 kHz output clock
/// (Q16 input-sample units per output frame).
const RS_STEP_Q16: u32 = ((mic_drv::SAMPLE_RATE_HZ as u64 * 65536
    + crate::drivers::audio_out::I2S_RATE_HZ as u64 / 2)
    / crate::drivers::audio_out::I2S_RATE_HZ as u64) as u32;
/// Keep at most this many committed 52 ms output slots buffered
/// while streaming so playback stays responsive and a stop/leave
/// tails out quickly.
const PLAY_QUEUE_TARGET: u32 = 4;
/// Prefill this many slots before anchoring the ring timeline so
/// `stream_begin()` primes every ring slot ahead with real audio
/// instead of zero padding.
const PLAY_PREBUFFER_SLOTS: u32 = 7;
/// SD sector fills per main-loop tick while streaming (512 B each).
const PLAY_MAX_READS_PER_TICK: u32 = 4;
/// Ring/DMA tail allowance after the string back-pressure and the
/// final queue slot drained before publishing DONE.
const PLAY_TAIL_MS: u64 = 250;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveOp {
    Begin,
    Header,
    Chunk,
    Finish,
    Abort,
}

struct SaveState {
    header: [u8; WAV_HEADER_LEN],
    samples: u32,
    pcm_total: u32,
    pcm_off: u32,
    next_op: SaveOp,
    inflight: Option<SaveOp>,
    session_open: bool,
    corrupt: bool,
}

struct PlayState {
    file: Found,
    pcm_remaining: u32,
    pcm_total: u32,
    pcm_off: u32,
    started: bool,
    begun: bool,
    started_ms: u64,
    all_pushed: bool,
    pending_lo: Option<u8>,
    rs_have_prev: bool,
    rs_prev: i16,
    rs_phase_q16: u32,
    dsp: DspState,
    queue_slot: *mut u32,
    queue_words: u16,
    overflow: bool,
}

struct Tuning {
    bass: i32,
    treble: i32,
    gain: i32,
    ceil: i32,
}

struct State {
    state: u8,
    pos_ms: u32,
    total_ms: u32,
    last_ui: u32,
    last_pub_ms: u64,
    rec_started_ms: u64,
    save: Option<SaveState>,
    play: Option<PlayState>,
}

struct StateCell(UnsafeCell<State>);
// SAFETY: touched only from the main loop (cooperative); see module docs.
unsafe impl Sync for StateCell {}
static STATE: StateCell = StateCell(UnsafeCell::new(State {
    state: MIC_ST_IDLE,
    pos_ms: 0,
    total_ms: 0,
    last_ui: 0,
    last_pub_ms: 0,
    rec_started_ms: 0,
    save: None,
    play: None,
}));

fn state() -> &'static mut State {
    // SAFETY: main-loop only, no re-entrant borrow held in this module.
    unsafe { &mut *STATE.0.get() }
}

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Canonical 44-byte PCM WAV header for mono s16le at 16 kHz.
fn build_wav_header(pcm_bytes: u32, out: &mut [u8; WAV_HEADER_LEN]) {
    out[..4].copy_from_slice(b"RIFF");
    put_u32(out, 4, 36 + pcm_bytes);
    out[8..12].copy_from_slice(b"WAVE");
    out[12..16].copy_from_slice(b"fmt ");
    put_u32(out, 16, 16);
    put_u16(out, 20, 1);
    put_u16(out, 22, 1);
    put_u32(out, 24, mic_drv::SAMPLE_RATE_HZ);
    put_u32(out, 28, mic_drv::SAMPLE_RATE_HZ * 2);
    put_u16(out, 32, 2);
    put_u16(out, 34, 16);
    out[36..40].copy_from_slice(b"data");
    put_u32(out, 40, pcm_bytes);
}

/// Validate MIC.WAV's 44-byte header and return the data byte count.
fn parse_wav_header(h: &[u8]) -> Option<u32> {
    if h.len() < WAV_HEADER_LEN
        || &h[0..4] != b"RIFF"
        || &h[8..12] != b"WAVE"
        || &h[12..16] != b"fmt "
        || le32(h, 16) != 16
        || le16(h, 20) != 1
        || le16(h, 22) != 1
        || le32(h, 24) != mic_drv::SAMPLE_RATE_HZ
        || le32(h, 28) != mic_drv::SAMPLE_RATE_HZ * 2
        || le16(h, 32) != 2
        || le16(h, 34) != 16
        || &h[36..40] != b"data"
    {
        return None;
    }
    let data = le32(h, 40);
    if data == 0
        || data > mic_drv::MAX_CAPTURE_BYTES as u32
        || (data & 1) != 0
        || le32(h, 4) != 36u32.wrapping_add(data)
    {
        return None;
    }
    Some(data)
}

fn publish(st: &mut State, handle: &MonitorHandle, force: bool) {
    let v = mic_ui_pack(st.state, st.pos_ms, st.total_ms);
    if force || v != st.last_ui {
        st.last_ui = v;
        handle.set_mic_ui(v);
    }
}

fn set_state(st: &mut State, state: u8, pos_ms: u32, total_ms: u32, handle: &MonitorHandle) {
    st.state = state;
    st.pos_ms = pos_ms.min(0x1fff);
    st.total_ms = total_ms.min(0x1fff);
    publish(st, handle, true);
}

fn error_state(st: &mut State, handle: &MonitorHandle, tag: &str) {
    if st.state == MIC_ST_PLAYING {
        crate::drivers::audio_out::drop_pending();
        crate::drivers::audio_out::stream_begin();
    }
    st.save = None;
    st.play = None;
    crate::dlog!("[MIC] {} failed", tag);
    set_state(st, MIC_ST_ERROR, 0, 0, handle);
}

/// Start a one-shot capture for normalized `ms` (used by the remote
/// debug command); false while the UI save is reading the capture
/// buffer or the driver is busy.
pub fn start(ms: u32) -> bool {
    let st = state();
    if st.state == MIC_ST_SAVING {
        return false;
    }
    mic_drv::request_capture(ms * SAMPLES_PER_MS)
}

/// Main-loop service: consume capture results (always logged for
/// `debug_mic`), handle queued MIC TEST actions, and advance the
/// record -> save -> play state machine. Must run every loop tick.
pub fn service(sd: &mut SdRemote, browser: &mut SdBrowser, handle: &MonitorHandle) {
    let st = state();

    match mic_drv::take_result() {
        Some(CaptureResult::Done(s)) => {
            crate::dlog!(
                "[MIC] done samples={} peak={} rms={} clipped={}",
                s.samples,
                s.peak,
                s.rms,
                s.clipped
            );
            if st.state == MIC_ST_RECORDING {
                begin_save(st, s.samples, handle);
            }
        }
        Some(CaptureResult::Error(code)) => {
            crate::dlog!("[MIC] err code={}", code);
            if st.state == MIC_ST_RECORDING {
                error_state(st, handle, "record");
            }
        }
        None => {}
    }

    let act = handle.take_mic_action();
    if act != MIC_ACT_NONE {
        let mounted = browser.is_mounted();
        handle_action(st, act, sd, browser, handle, mounted);
    }

    match st.state {
        MIC_ST_RECORDING => {
            let elapsed = now_ms().saturating_sub(st.rec_started_ms) as u32;
            set_pos(st, handle, elapsed.min(st.total_ms));
        }
        MIC_ST_SAVING => {
            // The bulk SD service is intentionally skipped on the
            // perf page; hold the save there without losing the
            // in-flight op until the user leaves it.
            if handle.page() != PAGE_PERF {
                save_step(st, sd, handle);
            }
        }
        MIC_ST_PLAYING => {
            if handle.page() != PAGE_MIC {
                stop_playback(st, handle);
            } else {
                play_step(st, sd, browser, handle);
            }
        }
        _ => {}
    }
}

fn set_pos(st: &mut State, handle: &MonitorHandle, pos_ms: u32) {
    let pos = pos_ms.min(st.total_ms).min(0x1fff);
    if pos == st.pos_ms {
        return;
    }
    st.pos_ms = pos;
    let now = now_ms();
    if now.saturating_sub(st.last_pub_ms) >= 100 {
        st.last_pub_ms = now;
        publish(st, handle, false);
    }
}

fn handle_action(
    st: &mut State,
    act: u32,
    sd: &mut SdRemote,
    browser: &mut SdBrowser,
    handle: &MonitorHandle,
    mounted: bool,
) {
    if act == MIC_ACT_STOP {
        if st.state == MIC_ST_PLAYING {
            stop_playback(st, handle);
        }
        return;
    }
    if matches!(st.state, MIC_ST_RECORDING | MIC_ST_SAVING | MIC_ST_PLAYING) {
        return;
    }
    match act {
        MIC_ACT_RECORD => start_record(st, handle, mounted),
        MIC_ACT_PLAY => start_play(st, sd, browser, handle),
        _ => {}
    }
}

fn start_record(st: &mut State, handle: &MonitorHandle, mounted: bool) {
    if !mounted {
        error_state(st, handle, "rec no sd");
        return;
    }
    if !mic_drv::request_capture(RECORD_SAMPLES) {
        error_state(st, handle, "rec busy");
        return;
    }
    st.play = None;
    st.save = None;
    st.state = MIC_ST_RECORDING;
    st.total_ms = RECORD_MS.min(0x1fff);
    st.pos_ms = 0;
    st.rec_started_ms = now_ms();
    st.last_pub_ms = 0;
    publish(st, handle, true);
    crate::dlog!("[MIC] rec start ms={}", RECORD_MS);
}

fn begin_save(st: &mut State, samples: u32, handle: &MonitorHandle) {
    let pcm_total = samples.saturating_mul(2);
    if pcm_total == 0
        || pcm_total > mic_drv::MAX_CAPTURE_BYTES as u32
        || (pcm_total & 1) != 0
    {
        error_state(st, handle, "save size");
        return;
    }
    let total_ms = (samples / SAMPLES_PER_MS).min(0x1fff);
    let mut header = [0u8; WAV_HEADER_LEN];
    build_wav_header(pcm_total, &mut header);
    st.save = Some(SaveState {
        header,
        samples,
        pcm_total,
        pcm_off: 0,
        next_op: SaveOp::Begin,
        inflight: None,
        session_open: false,
        corrupt: false,
    });
    st.state = MIC_ST_SAVING;
    st.pos_ms = 0;
    st.total_ms = total_ms;
    st.last_pub_ms = 0;
    publish(st, handle, true);
    crate::dlog!("[MIC] rec ok samples={} bytes={}", samples, pcm_total);
}

enum SubmitOutcome {
    Sent,
    Busy,
    CaptureLost,
}

fn submit_save_op(sv: &mut SaveState, sd: &mut SdRemote) -> SubmitOutcome {
    let op = sv.next_op;
    let sent = match op {
        SaveOp::Begin => sd.submit(sd_ops::OP_WRITE_BEGIN, WAV_PATH, &[], 0, 0),
        SaveOp::Header => sd.submit(sd_ops::OP_WRITE_CHUNK, b"", &sv.header, 0, 0),
        SaveOp::Chunk => {
            if !mic_drv::capture_ready() {
                return SubmitOutcome::CaptureLost;
            }
            let off = sv.pcm_off as usize;
            let n = (sv.pcm_total - sv.pcm_off).min(SAVE_CHUNK as u32) as usize;
            let mut fill_ok = false;
            let sent = sd.submit_with(sd_ops::OP_WRITE_CHUNK, b"", n, 0, 0, |dst| {
                fill_ok = mic_drv::capture_read(off, dst) == Some(n);
            });
            if sent && !fill_ok {
                sv.corrupt = true;
            }
            sent
        }
        SaveOp::Finish => sd.submit(sd_ops::OP_WRITE_FINISH, b"", &[], 0, 0),
        SaveOp::Abort => sd.submit(sd_ops::OP_ABORT, b"", &[], 0, 0),
    };
    if sent {
        sv.inflight = Some(op);
        SubmitOutcome::Sent
    } else {
        SubmitOutcome::Busy
    }
}

fn save_step(st: &mut State, sd: &mut SdRemote, handle: &MonitorHandle) {
    let Some(mut sv) = st.save.take() else {
        set_state(st, MIC_ST_IDLE, 0, 0, handle);
        return;
    };

    if let Some(op) = sv.inflight {
        let Some((code, _len, _epoch)) = sd.poll_result() else {
            st.save = Some(sv);
            return;
        };
        sv.inflight = None;
        if code != 0 {
            crate::dlog!("[MIC] save op={} code={}", op as u32, code);
            if sv.session_open && op != SaveOp::Abort {
                sv.next_op = SaveOp::Abort;
            } else {
                error_state(st, handle, "save");
                return;
            }
        } else {
            match op {
                SaveOp::Begin => {
                    sv.session_open = true;
                    sv.next_op = SaveOp::Header;
                }
                SaveOp::Header => {
                    sv.next_op = if sv.corrupt {
                        SaveOp::Abort
                    } else if sv.pcm_off < sv.pcm_total {
                        SaveOp::Chunk
                    } else {
                        SaveOp::Finish
                    };
                }
                SaveOp::Chunk => {
                    let n = (sv.pcm_total - sv.pcm_off).min(SAVE_CHUNK as u32);
                    sv.pcm_off += n;
                    st.pos_ms = (sv.pcm_off / PCM_BYTES_PER_MS).min(st.total_ms);
                    publish(st, handle, false);
                    sv.next_op = if sv.corrupt {
                        SaveOp::Abort
                    } else if sv.pcm_off < sv.pcm_total {
                        SaveOp::Chunk
                    } else {
                        SaveOp::Finish
                    };
                }
                SaveOp::Finish => {
                    let total = (sv.samples / SAMPLES_PER_MS).min(0x1fff);
                    st.save = None;
                    set_state(st, MIC_ST_SAVED, total, total, handle);
                    crate::dlog!(
                        "[MIC] wav saved bytes={} samples={}",
                        sv.pcm_total,
                        sv.samples
                    );
                    return;
                }
                SaveOp::Abort => {
                    error_state(st, handle, "save");
                    return;
                }
            }
        }
    }

    match submit_save_op(&mut sv, sd) {
        SubmitOutcome::Sent | SubmitOutcome::Busy => {
            st.save = Some(sv);
        }
        SubmitOutcome::CaptureLost => {
            if sv.session_open {
                sv.next_op = SaveOp::Abort;
                let _ = submit_save_op(&mut sv, sd);
                st.save = Some(sv);
            } else {
                error_state(st, handle, "save capture");
            }
        }
    }
}

fn open_mic_wav(
    sd: &mut SdRemote,
    browser: &mut SdBrowser,
) -> Result<(Found, u32), &'static str> {
    let file = sd.find_file(browser, WAV_PATH).ok_or("no file")?;
    if file.is_dir {
        return Err("dir");
    }
    if file.size < WAV_HEADER_LEN as u64 {
        return Err("short");
    }
    let mut header = [0u8; WAV_HEADER_LEN];
    let n = sd
        .read_file_at(browser, &file, 0, &mut header)
        .map_err(|_| "io")?;
    if n < WAV_HEADER_LEN {
        return Err("header");
    }
    let data_bytes = parse_wav_header(&header).ok_or("format")?;
    if u64::from(data_bytes) + WAV_HEADER_LEN as u64 > file.size {
        return Err("size");
    }
    Ok((file, data_bytes))
}

fn start_play(
    st: &mut State,
    sd: &mut SdRemote,
    browser: &mut SdBrowser,
    handle: &MonitorHandle,
) {
    // Only one producer may feed the audio_out frame queue: stop
    // MP3 first; play_step waits until the queue has fully drained.
    handle.set_mp3_state(0);
    match open_mic_wav(sd, browser) {
        Ok((file, data_bytes)) => {
            let total_ms = ((data_bytes as u64 * 1000)
                / (mic_drv::SAMPLE_RATE_HZ as u64 * 2)) as u32;
            st.save = None;
            st.play = Some(PlayState {
                file,
                pcm_remaining: data_bytes,
                pcm_total: data_bytes,
                pcm_off: 0,
                started: false,
                begun: false,
                started_ms: 0,
                all_pushed: false,
                pending_lo: None,
                rs_have_prev: false,
                rs_prev: 0,
                rs_phase_q16: 0,
                dsp: DSP_IDLE,
                queue_slot: core::ptr::null_mut(),
                queue_words: 0,
                overflow: false,
            });
            st.state = MIC_ST_PLAYING;
            st.pos_ms = 0;
            st.total_ms = total_ms.min(0x1fff);
            st.last_pub_ms = 0;
            publish(st, handle, true);
            crate::dlog!("[MIC] play start bytes={} ms={}", data_bytes, total_ms);
        }
        Err(reason) => {
            if reason == "io" {
                browser.on_card_lost(handle);
            }
            crate::dlog!("[MIC] play open failed {}", reason);
            error_state(st, handle, "play open");
        }
    }
}

fn stop_playback(st: &mut State, handle: &MonitorHandle) {
    st.play = None;
    // Discard queued slots and re-zero the ring ahead so STOP /
    // leaving the page silences playback within the current DMA slot.
    crate::drivers::audio_out::drop_pending();
    crate::drivers::audio_out::stream_begin();
    crate::dlog!("[MIC] play stop");
    if st.total_ms > 0 {
        let total = st.total_ms;
        set_state(st, MIC_ST_SAVED, total, total, handle);
    } else {
        set_state(st, MIC_ST_IDLE, 0, 0, handle);
    }
}

impl PlayState {
    fn commit_slot(&mut self) {
        if !self.queue_slot.is_null() {
            if self.queue_words > 0 {
                // SAFETY: reserved queue slot, word0 = valid word count.
                unsafe { *self.queue_slot = self.queue_words as u32 };
                crate::drivers::audio_out::queue_commit();
            }
            self.queue_slot = core::ptr::null_mut();
            self.queue_words = 0;
        }
    }

    fn push_word(&mut self, word: u32) {
        if self.overflow {
            return;
        }
        if self.queue_slot.is_null() {
            let p = crate::drivers::audio_out::queue_reserve();
            if p.is_null() {
                self.overflow = true;
                return;
            }
            self.queue_slot = p;
            self.queue_words = 0;
        }
        // SAFETY: reserved slot; queue_words < FRAME_WORDS - 1.
        unsafe {
            *self.queue_slot.add(1 + self.queue_words as usize) = word;
        }
        self.queue_words += 1;
        if self.queue_words as usize >= crate::drivers::audio_out::FRAME_WORDS - 1 {
            self.commit_slot();
        }
    }

    fn emit_sample(&mut self, x: i32, t: &Tuning) {
        let y = dsp_push(&mut self.dsp, x, t.bass, t.treble, t.gain, t.ceil);
        let word = (y as u16 as u32) | ((y as u16 as u32) << 16);
        self.push_word(word);
    }

    fn push_input_sample(&mut self, cur: i16, t: &Tuning) {
        if !self.rs_have_prev {
            self.rs_prev = cur;
            self.rs_have_prev = true;
            return;
        }
        let a = self.rs_prev as i32;
        let b = cur as i32;
        let mut phase = self.rs_phase_q16;
        while phase < 65536 {
            let v = a + ((((b - a) as i64) * phase as i64) >> 16) as i32;
            self.emit_sample(v, t);
            phase += RS_STEP_Q16;
        }
        self.rs_phase_q16 = phase - 65536;
        self.rs_prev = cur;
    }

    fn flush_tail(&mut self, t: &Tuning) {
        if !self.rs_have_prev {
            return;
        }
        let a = self.rs_prev as i32;
        while self.rs_phase_q16 < 65536 {
            self.emit_sample(a, t);
            self.rs_phase_q16 += RS_STEP_Q16;
        }
        self.rs_phase_q16 -= 65536;
    }
}

fn play_step(
    st: &mut State,
    sd: &mut SdRemote,
    browser: &mut SdBrowser,
    handle: &MonitorHandle,
) {
    let Some(mut pl) = st.play.take() else {
        set_state(st, MIC_ST_IDLE, 0, 0, handle);
        return;
    };

    // Wait for any prior MP3/WAV queue content to drain, then
    // prebuffer real audio slots before anchoring the ring timeline
    // so the feeder's `stream_begin` prime does not zero-pad.
    if !pl.started {
        if crate::drivers::audio_out::queue_depth() == 0
            && crate::drivers::audio_out::queue_free_slots() >= 2
        {
            crate::drivers::audio_out::reset_stats();
            pl.started = true;
        } else {
            st.play = Some(pl);
            return;
        }
    }
    let queue_target = if pl.begun {
        PLAY_QUEUE_TARGET
    } else {
        PLAY_PREBUFFER_SLOTS
    };

    let t = Tuning {
        bass: shelf_add_q15_of(handle.model.bass_db_x10()),
        treble: shelf_add_q15_of(handle.model.treble_db_x10()),
        gain: if handle.model.muted() {
            0
        } else {
            gain_q15_of(handle.model.gain_db_x10())
        },
        ceil: gain_q15_of(handle.model.limit_db_x10()),
    };

    let mut lost_card = false;
    let mut io_err = false;
    if !pl.all_pushed {
        let mut reads = 0u32;
        while reads < PLAY_MAX_READS_PER_TICK && !pl.all_pushed {
            if crate::drivers::audio_out::queue_depth() >= queue_target
                && pl.queue_slot.is_null()
            {
                break;
            }
            if crate::drivers::audio_out::queue_free_slots() < 2 {
                break;
            }
            if pl.pcm_remaining == 0 {
                pl.pending_lo = None;
                pl.flush_tail(&t);
                pl.commit_slot();
                pl.all_pushed = true;
                break;
            }
            let want = pl.pcm_remaining.min(512) as usize;
            let mut chunk = [0u8; 512];
            let file_off = WAV_HEADER_LEN as u32 + pl.pcm_off;
            let n = match sd.read_file_at(browser, &pl.file, file_off, &mut chunk[..want]) {
                Ok(0) => {
                    io_err = true;
                    break;
                }
                Ok(n) => n,
                Err(code) => {
                    crate::dlog!("[MIC] play read err code={}", code);
                    lost_card = true;
                    break;
                }
            };
            for &b in &chunk[..n] {
                if let Some(lo) = pl.pending_lo.take() {
                    let sample = i16::from_le_bytes([lo, b]);
                    pl.push_input_sample(sample, &t);
                } else {
                    pl.pending_lo = Some(b);
                }
            }
            pl.pcm_off += n as u32;
            pl.pcm_remaining -= n as u32;
            reads += 1;
            if pl.overflow {
                break;
            }
        }
    }

    if pl.overflow {
        crate::dlog!("[MIC] play queue overflow");
        error_state(st, handle, "play queue");
        return;
    }
    if lost_card {
        browser.on_card_lost(handle);
        error_state(st, handle, "play card");
        return;
    }
    if io_err {
        error_state(st, handle, "play io");
        return;
    }

    if !pl.begun {
        let depth = crate::drivers::audio_out::queue_depth();
        if depth >= PLAY_PREBUFFER_SLOTS || (pl.all_pushed && depth > 0) {
            crate::drivers::audio_out::stream_begin();
            pl.begun = true;
            pl.started_ms = now_ms();
        } else {
            st.play = Some(pl);
            return;
        }
    }

    let elapsed = now_ms().saturating_sub(pl.started_ms);
    let pos_ms = elapsed.min(u64::from(st.total_ms)) as u32;
    let done = pl.all_pushed
        && crate::drivers::audio_out::queue_depth() == 0
        && elapsed >= u64::from(st.total_ms) + PLAY_TAIL_MS;
    if done {
        let total = st.total_ms;
        let bytes = pl.pcm_total;
        st.play = None;
        set_state(st, MIC_ST_DONE, total, total, handle);
        crate::dlog!("[MIC] play done bytes={}", bytes);
        return;
    }
    if pos_ms != st.pos_ms {
        st.pos_ms = pos_ms;
        let now = now_ms();
        if now.saturating_sub(st.last_pub_ms) >= 100 {
            st.last_pub_ms = now;
            publish(st, handle, false);
        }
    }
    st.play = Some(pl);
}
