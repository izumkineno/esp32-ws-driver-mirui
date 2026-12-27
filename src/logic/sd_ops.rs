//! Remote SD operations bridge between the WiFi HTTP tasks and
//! the main loop.
//!
//! The SD card (probe + `Fs`) is owned by `SdBrowser` and only
//! ever touched from the main loop, so HTTP tasks never touch the
//! card directly: they claim the single request slot (CAS
//! IDLE->FILLING), copy parameters in, publish PENDING, and poll
//! for DONE. [`SdRemote::service`] runs one op per main-loop tick
//! between frames; after a successful mutation the browser mirror
//! is refreshed (`refresh_after_write`) so the on-device UI shows
//! the new volume state. Uploads stream over multiple chunk ops
//! (begin/chunk*/finish, one ≤4 KiB `POST` each — portal JS
//! slices files accordingly); downloads use bounded `OP_READ`
//! windows so no whole-file buffering exists anywhere.

extern crate alloc;

use alloc::string::String;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use embassy_time::Timer;

use crate::drivers::sd_card::SdInfo;
use crate::drivers::sd_write::{Found, SdWriter, WErr};
use crate::logic::model::MonitorHandle;
use crate::logic::sd_browser::SdBrowser;

pub const OP_LIST: u32 = 1;
pub const OP_READ: u32 = 2;
pub const OP_WRITE_BEGIN: u32 = 3;
pub const OP_WRITE_CHUNK: u32 = 4;
pub const OP_WRITE_FINISH: u32 = 5;
pub const OP_DELETE: u32 = 6;
pub const OP_RENAME: u32 = 7;
pub const OP_MKDIR: u32 = 8;
pub const OP_ABORT: u32 = 9;
pub const OP_APPEND: u32 = 10;

/// Executor-visible response codes beyond `WErr` discriminants.
pub const RESP_OK: u32 = 0;
pub const RESP_BUSY: u32 = 240;
pub const RESP_TIMEOUT: u32 = 241;

const ST_IDLE: u32 = 0;
const ST_FILLING: u32 = 1;
const ST_PENDING: u32 = 2;
const ST_DONE: u32 = 3;

const CHUNK_MAX: usize = 4096;
const READ_MAX: usize = 8192;
const LIST_MAX: usize = 16384;
const PATH_MAX: usize = 160;

static REQ_STATE: AtomicU32 = AtomicU32::new(ST_IDLE);
static REQ_OP: AtomicU32 = AtomicU32::new(0);
static REQ_OFF: AtomicU32 = AtomicU32::new(0);
static REQ_LEN: AtomicU32 = AtomicU32::new(0);
static REQ_PATH_LEN: AtomicU32 = AtomicU32::new(0);
static REQ_PATH2_LEN: AtomicU32 = AtomicU32::new(0);
static RESP_CODE: AtomicU32 = AtomicU32::new(0);
static RESP_LEN: AtomicU32 = AtomicU32::new(0);
/// Mailbox owner tag: 0 = async `execute` (WiFi tasks), 1 =
/// main-loop `submit` (debug_log/doro/theme). Keeps
/// `poll_result` from consuming an FM op's DONE before its
/// waiter reads it, and keeps `execute` from stealing a
/// main-loop DONE: it waits (bounded) while the slot is owned
/// and may only claim a DONE with SRC == 0 (left by a timed-out
/// async waiter).
static REQ_SRC: AtomicU32 = AtomicU32::new(0);

static BUF_IN: AtomicUsize = AtomicUsize::new(0);
static BUF_OUT: AtomicUsize = AtomicUsize::new(0);
static BUF_LIST: AtomicUsize = AtomicUsize::new(0);

static mut REQ_PATH: [u8; PATH_MAX] = [0; PATH_MAX];
static mut REQ_PATH2: [u8; 64] = [0; 64];

fn alloc_psram(len: usize) -> *mut u8 {
    let layout = alloc::alloc::Layout::array::<u8>(len).expect("layout");
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    } as *mut u8;
    assert!(!ptr.is_null(), "sd_ops psram alloc failed");
    ptr
}

fn ensure_buffers() {
    if BUF_IN.load(Ordering::Relaxed) == 0 {
        BUF_IN.store(alloc_psram(CHUNK_MAX) as usize, Ordering::Relaxed);
        BUF_OUT.store(alloc_psram(READ_MAX) as usize, Ordering::Relaxed);
        BUF_LIST.store(alloc_psram(LIST_MAX) as usize, Ordering::Relaxed);
    }
}

fn buf_in() -> &'static mut [u8] {
    let p = BUF_IN.load(Ordering::Relaxed);
    unsafe { core::slice::from_raw_parts_mut(p as *mut u8, CHUNK_MAX) }
}
fn buf_out() -> &'static mut [u8] {
    let p = BUF_OUT.load(Ordering::Relaxed);
    unsafe { core::slice::from_raw_parts_mut(p as *mut u8, READ_MAX) }
}
fn buf_list() -> &'static mut [u8] {
    let p = BUF_LIST.load(Ordering::Relaxed);
    unsafe { core::slice::from_raw_parts_mut(p as *mut u8, LIST_MAX) }
}

/// Submit one op and wait for the main loop to run it. Returns
/// `(response_code, response_len)`; the response bytes stay valid
/// in the buffers until [`release_result`].
pub async fn execute(
    op: u32,
    path: &[u8],
    path2: &[u8],
    off: u32,
    data: &[u8],
    want: u32,
) -> (u32, u32) {
    if path.len() > PATH_MAX || path2.len() > 64 || data.len() > CHUNK_MAX {
        return (WErr::BadPath as u32, 0);
    }
    if BUF_IN.load(Ordering::Relaxed) == 0 {
        return (RESP_BUSY, 0);
    }
    // Claim the slot, waiting (bounded, ~2 s) while a main-loop
    // submit or another async op owns it. The main loop drains
    // the slot independently (`service` + `poll_result`), so a
    // waited-for slot frees up without this task holding any
    // lock; only a DONE tagged SRC == 1 must never be stolen,
    // because the main-loop poller still needs its result.
    let mut claimed = false;
    for _ in 0..2000 {
        match REQ_STATE.load(Ordering::Acquire) {
            ST_IDLE => {
                if REQ_STATE
                    .compare_exchange(ST_IDLE, ST_FILLING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    claimed = true;
                    break;
                }
            }
            ST_DONE if REQ_SRC.load(Ordering::Acquire) == 0 => {
                if REQ_STATE
                    .compare_exchange(ST_DONE, ST_FILLING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // Re-check after the claim: if SRC flipped
                    // to 1 between the check above and the CAS
                    // (a full submit cycle landed in between),
                    // hand the DONE back untouched and wait.
                    // Nothing has been overwritten yet.
                    if REQ_SRC.load(Ordering::Acquire) == 1 {
                        REQ_STATE.store(ST_DONE, Ordering::Release);
                    } else {
                        claimed = true;
                        break;
                    }
                }
            }
            _ => {}
        }
        Timer::after_millis(1).await;
    }
    if !claimed {
        return (RESP_BUSY, 0);
    }
    // SAFETY: we hold the only claim; the executor reads only
    // after it observes ST_PENDING (release store below).
    unsafe {
        REQ_PATH[..path.len()].copy_from_slice(path);
        REQ_PATH2[..path2.len()].copy_from_slice(path2);
    }
    REQ_PATH_LEN.store(path.len() as u32, Ordering::Relaxed);
    REQ_PATH2_LEN.store(path2.len() as u32, Ordering::Relaxed);
    REQ_OFF.store(off, Ordering::Relaxed);
    REQ_LEN.store(if op == OP_WRITE_CHUNK || op == OP_APPEND { data.len() as u32 } else { want }, Ordering::Relaxed);
    if op == OP_WRITE_CHUNK || op == OP_APPEND {
        buf_in()[..data.len()].copy_from_slice(data);
    }
    REQ_SRC.store(0, Ordering::Relaxed);
    REQ_OP.store(op, Ordering::Relaxed);
    REQ_STATE.store(ST_PENDING, Ordering::Relaxed);
    for _ in 0..4000 {
        if REQ_STATE.load(Ordering::Relaxed) == ST_DONE {
            crate::dlog!(
                "[SDOP] op={} code={} len={}",
                op,
                RESP_CODE.load(Ordering::Relaxed),
                RESP_LEN.load(Ordering::Relaxed)
            );
            return (
                RESP_CODE.load(Ordering::Relaxed),
                RESP_LEN.load(Ordering::Relaxed),
            );
        }
        Timer::after_millis(5).await;
    }
    let _ = REQ_STATE.compare_exchange(ST_PENDING, ST_IDLE, Ordering::Relaxed, Ordering::Relaxed);
    (RESP_TIMEOUT, 0)
}

/// Release the result slot after the caller consumed the bytes.
pub fn release_result() {
    let _ = REQ_STATE.compare_exchange(ST_DONE, ST_IDLE, Ordering::Relaxed, Ordering::Relaxed);
}

/// Serializes multi-op sequences (upload begin/chunk/finish,
/// credential save to SD) between the HTTP task and the WiFi
/// controller: the single request slot only excludes concurrent
/// single ops, not interleaved sequences sharing one writer
/// session. Held across a whole sequence by its owner.
static SEQ_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub async fn acquire_seq() {
    while SEQ_LOCK.swap(true, Ordering::Relaxed) {
        Timer::after_millis(2).await;
    }
}

pub fn release_seq() {
    SEQ_LOCK.store(false, Ordering::Relaxed);
}

/// Response byte slices (valid until [`release_result`]).
pub fn response_bytes(len: u32) -> &'static [u8] {
    let n = (len as usize).min(READ_MAX);
    let p = BUF_OUT.load(Ordering::Relaxed);
    unsafe { core::slice::from_raw_parts(p as *const u8, n) }
}

pub fn response_list(len: u32) -> &'static [u8] {
    let n = (len as usize).min(LIST_MAX);
    let p = BUF_LIST.load(Ordering::Relaxed);
    unsafe { core::slice::from_raw_parts(p as *const u8, n) }
}

fn dos_now(uptime_s: u32) -> (u16, u16) {
    // Base epoch 2025-01-01 00:00:00 (no RTC on this board; uptime
    // ticks from boot, so timestamps stay plausible ordering-wise).
    let mut days = (uptime_s / 86_400) as i64;
    let sod = uptime_s % 86_400;
    let time = ((sod % 60) / 2) as u16 | (((sod / 60) % 60) as u16) << 5 | ((sod / 3600) as u16) << 11;
    let mut year: i64 = 2025;
    loop {
        let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
        let dy = if leap { 366 } else { 365 };
        if days < dy {
            break;
        }
        days -= dy;
        year += 1;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days: [i64; 12] = [
        31,
        if leap { 29 } else { 28 },
        31, 30, 31, 30, 31, 31, 30, 31, 30, 31,
    ];
    let mut month: i64 = 1;
    for &md in &month_days {
        if days < md {
            break;
        }
        days -= md;
        month += 1;
    }
    let y = (year - 1980).clamp(0, 127) as u16;
    let date = ((days + 1) as u16) | ((month as u16) << 5) | (y << 9);
    (date, time)
}

fn json_escape(out: &mut String, bytes: &[u8]) {
    for &b in bytes {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7E => out.push(b as char),
            _ => {
                let _ = write!(out, "\\u{:04x}", b as u32);
            }
        }
    }
}

/// Executor state owned by the main loop.
pub struct SdRemote {
    writer: SdWriter,
    writer_open: bool,
    writer_epoch: u32,
    /// Mount epoch of the most recently executed op (for
    /// `poll_result` card-swap detection by submit-side callers).
    last_epoch: u32,
    /// Browser/handle pointers refreshed by every `service` call;
    /// used only by `drive_cached` (debug_log `flush_now` drives
    /// the executor from the main-loop tick, where both are owned
    /// by the main loop frame for the program's lifetime).
    tick_browser: *mut SdBrowser,
    tick_handle: *const MonitorHandle,
}

impl SdRemote {
    pub fn new() -> Self {
        Self {
            writer: SdWriter::new(),
            writer_open: false,
            writer_epoch: 0,
            last_epoch: 0,
            tick_browser: core::ptr::null_mut(),
            tick_handle: core::ptr::null(),
        }
    }

    /// Resolve an arbitrary file path (not limited to the browser's
    /// reportable TXT/MP3 filter) through the mounted writer.
    /// Main-loop only; leaves the mailbox slot untouched.
    pub fn find_file(&mut self, browser: &mut SdBrowser, path: &[u8]) -> Option<Found> {
        let epoch = browser.mount_epoch();
        let (_, probe) = browser.fs_probe()?;
        if !self.writer_open || self.writer_epoch != epoch {
            if self.writer.open(probe).is_err() {
                self.writer_open = false;
                return None;
            }
            self.writer_open = true;
            self.writer_epoch = epoch;
        }
        self.writer.resolve(probe, path).ok()
    }

    /// Read bytes from a file resolved by [`Self::find_file`].
    /// Main-loop only; returns the SD error discriminant on failure.
    pub fn read_file_at(
        &mut self,
        browser: &mut SdBrowser,
        f: &Found,
        offset: u32,
        out: &mut [u8],
    ) -> Result<usize, u32> {
        let epoch = browser.mount_epoch();
        let (_, probe) = browser.fs_probe().ok_or(WErr::NotMount as u32)?;
        if !self.writer_open || self.writer_epoch != epoch {
            return Err(WErr::NotMount as u32);
        }
        self.writer
            .read_range(probe, f, u64::from(offset), out)
            .map_err(|e| e as u32)
    }

    /// Run at most one queued op. Returns fresh card info when a
    /// mutation forced a browser refresh.
    pub fn service(
        &mut self,
        browser: &mut SdBrowser,
        handle: &MonitorHandle,
    ) -> Option<SdInfo> {
        ensure_buffers();
        self.tick_browser = browser as *mut SdBrowser;
        self.tick_handle = handle as *const MonitorHandle;
        if REQ_STATE.load(Ordering::Relaxed) != ST_PENDING {
            return None;
        }
        let op = REQ_OP.load(Ordering::Relaxed);
        let off = REQ_OFF.load(Ordering::Relaxed);
        let len = REQ_LEN.load(Ordering::Relaxed) as usize;
        let path_len = REQ_PATH_LEN.load(Ordering::Relaxed) as usize;
        let path2_len = REQ_PATH2_LEN.load(Ordering::Relaxed) as usize;
        let mut path = [0u8; PATH_MAX];
        let mut path2 = [0u8; 64];
        // SAFETY: producer wrote these before publishing PENDING;
        // claim state guarantees no concurrent writer.
        unsafe {
            path[..path_len].copy_from_slice(&REQ_PATH[..path_len]);
            path2[..path2_len].copy_from_slice(&REQ_PATH2[..path2_len]);
        }
        let epoch = browser.mount_epoch();
        self.last_epoch = epoch;
        if self.writer_open && epoch != self.writer_epoch {
            // Card swapped/remounted under an open session: drop
            // it; the placeholder entry dies with the old card.
            self.writer_open = false;
        }
        let (code, resp_len, mutated) = self.run_op(browser, op, &path[..path_len], &path2[..path2_len], off, len, epoch, handle);
        RESP_CODE.store(code, Ordering::Relaxed);
        RESP_LEN.store(resp_len, Ordering::Relaxed);
        let _ = REQ_STATE.compare_exchange(ST_PENDING, ST_DONE, Ordering::Relaxed, Ordering::Relaxed);
        if mutated {
            handle.set_mp3_state(0);
            browser.refresh_after_write()
        } else {
            None
        }
    }

    /// Non-blocking submit for main-loop callers (debug_log):
    /// claims the single mailbox slot only from IDLE (an unconsumed
    /// DONE or an in-flight FM op rejects), copies `data` into the
    /// in-buffer for chunk/append ops, and publishes PENDING. The
    /// op executes on a later `service` tick; collect it with
    /// `poll_result`.
    pub fn submit(&mut self, op: u32, path: &[u8], data: &[u8], off: u32, want: u32) -> bool {
        self.submit_with(op, path, data.len(), off, want, |dst| dst.copy_from_slice(data))
    }

    pub(super) fn submit_with(&mut self, op: u32, path: &[u8], data_len: usize, off: u32, want: u32, fill: impl FnOnce(&mut [u8])) -> bool {
        if path.len() > PATH_MAX || data_len > CHUNK_MAX {
            return false;
        }
        ensure_buffers();
        if REQ_STATE
            .compare_exchange(ST_IDLE, ST_FILLING, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        // SAFETY: we hold the only claim; executor reads only
        // after observing ST_PENDING (release store below).
        unsafe {
            REQ_PATH[..path.len()].copy_from_slice(path);
        }
        REQ_PATH_LEN.store(path.len() as u32, Ordering::Relaxed);
        REQ_PATH2_LEN.store(0, Ordering::Relaxed);
        REQ_OFF.store(off, Ordering::Relaxed);
        let is_data_op = op == OP_WRITE_CHUNK || op == OP_APPEND;
        REQ_LEN.store(if is_data_op { data_len as u32 } else { want }, Ordering::Relaxed);
        if is_data_op && data_len != 0 {
            fill(&mut buf_in()[..data_len]);
        }
        REQ_SRC.store(1, Ordering::Relaxed);
        REQ_OP.store(op, Ordering::Relaxed);
        REQ_STATE.store(ST_PENDING, Ordering::Relaxed);
        true
    }

    /// Collect a `submit` result once the executor finished it:
    /// `(code, len, epoch)` with code 0 = OK else a
    /// `WErr`/`RESP_*` discriminant, len = response/write bytes,
    /// epoch = card mount generation the op ran against. Only
    /// consumes mailbox DONE owned by `submit` (REQ_SRC == 1);
    /// FM results are left for their `execute` waiter.
    pub fn poll_result(&mut self) -> Option<(i32, u32, u32)> {
        if REQ_SRC.load(Ordering::Relaxed) != 1 {
            return None;
        }
        if REQ_STATE.load(Ordering::Relaxed) != ST_DONE {
            return None;
        }
        let code = RESP_CODE.load(Ordering::Relaxed);
        let len = RESP_LEN.load(Ordering::Relaxed);
        let _ = REQ_STATE.compare_exchange(ST_DONE, ST_IDLE, Ordering::Relaxed, Ordering::Relaxed);
        Some((code as i32, len, self.last_epoch))
    }

    /// Run one pending op using the browser/handle captured by
    /// the most recent `service` call. For `debug_log::flush_now`,
    /// which must drive the executor synchronously from the
    /// main-loop tick (both pointees are main-loop owned; no
    /// `await` happens between capture and use).
    pub fn drive_cached(&mut self) -> Option<SdInfo> {
        if self.tick_browser.is_null() || self.tick_handle.is_null() {
            return None;
        }
        // SAFETY: pointers refreshed at the top of every
        // `service` call (main loop, same tick, before any
        // debug_log/debug_ops service runs); the pointees outlive
        // the program. flush_now calls this synchronously.
        let browser = unsafe { &mut *self.tick_browser };
        let handle = unsafe { &*self.tick_handle };
        self.service(browser, handle)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_op(
        &mut self,
        browser: &mut SdBrowser,
        op: u32,
        path: &[u8],
        path2: &[u8],
        off: u32,
        len: usize,
        epoch: u32,
        handle: &MonitorHandle,
    ) -> (u32, u32, bool) {
        let Some((_fs, probe)) = browser.fs_probe() else {
            self.writer_open = false;
            return (WErr::NotMount as u32, 0, false);
        };
        if !self.writer_open {
            match self.writer.open(probe) {
                Ok(()) => {
                    self.writer_open = true;
                    self.writer_epoch = epoch;
                }
                Err(e) => return (e as u32, 0, false),
            }
        }
        let (date, time) = dos_now(handle.model.uptime_s());
        self.writer.set_now(date, time);
        let w = &mut self.writer;
        // Single writer: an append must never interleave with an
        // open upload session; report busy so the caller retries
        // after the session finishes (FM paths unaffected).
        if op == OP_APPEND && w.session_active() {
            return (RESP_BUSY, 0, false);
        }
        let mut mutated = false;
        let result: Result<u32, WErr> = match op {
            OP_LIST => match w.resolve_dir(probe, path) {
                Ok(dir) => {
                    let mut json = alloc::format!("{{\"ok\":true,\"exfat\":{},\"items\":[", w.is_exfat() as u8);
                    let mut first = true;
                    let scan = w.scan_entries(probe, dir, &mut |f: &Found| {
                        let name = &f.name[..f.name_len as usize];
                        if name == b"." || name == b".." {
                            return true;
                        }
                        if !first {
                            json.push(',');
                        }
                        first = false;
                        json.push_str("{\"name\":\"");
                        json_escape(&mut json, name);
                        let _ = write!(json, "\",\"dir\":{},\"size\":{}}}", f.is_dir as u8, f.size);
                        true
                    });
                    match scan {
                        Ok(()) => {
                            json.push_str("]}");
                            let bytes = json.as_bytes();
                            let n = bytes.len().min(LIST_MAX);
                            buf_list()[..n].copy_from_slice(&bytes[..n]);
                            Ok(n as u32)
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            },
            OP_READ => match w.resolve(probe, path) {
                Ok(f) => {
                    let want = len.min(READ_MAX);
                    match w.read_range(probe, &f, off as u64, &mut buf_out()[..want]) {
                        Ok(n) => Ok(n as u32),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            },
            OP_WRITE_BEGIN => w.begin_write(probe, path).map(|_| 0),
            OP_APPEND => {
                let n = len.min(CHUNK_MAX);
                // mutated stays false: appends are frequent log
                // writes; skipping the browser refresh (and its
                // mp3-state reset) keeps them off the FM path.
                w.append_write(probe, path, &buf_in()[..n])
            }
            OP_WRITE_CHUNK => {
                let n = len.min(CHUNK_MAX);
                w.write_chunk(probe, &buf_in()[..n]).map(|_| 0)
            }
            OP_WRITE_FINISH => {
                let r = w.finish_write(probe).map(|_| 0);
                if r.is_ok() {
                    mutated = true;
                }
                r
            }
            OP_DELETE => {
                let r = w.delete(probe, path).map(|_| 0);
                if r.is_ok() {
                    mutated = true;
                }
                r
            }
            OP_RENAME => {
                let r = w.rename(probe, path, path2).map(|_| 0);
                if r.is_ok() {
                    mutated = true;
                }
                r
            }
            OP_MKDIR => {
                let r = w.mkdir(probe, path).map(|_| 0);
                if r.is_ok() {
                    mutated = true;
                }
                r
            }
            OP_ABORT => w.abort_write(probe).map(|_| 0),
            _ => Err(WErr::BadPath),
        };
        match result {
            Ok(n) => (RESP_OK, n, mutated),
            Err(e) => (e as u32, 0, false),
        }
    }
}
