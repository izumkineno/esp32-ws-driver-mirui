//! SD file browser state machine: probe + mount, directory listing
//! (depth-4 DirCursor stack) and a text-file paging window.
//!
//! Directory entries and the text window are mirrored into
//! PSRAM-backed static buffers (CPU0 single-threaded writer/reader,
//! mirroring the row-texture cache precedent in `ui::components::list`; the two
//! large mirrors are lazily PSRAM-allocated to free .bss) so paint
//! code can read names/window
//! bytes without borrowing the browser. The mirrors hold *copies*, so
//! they stay valid across `Fs` sector-buffer reuse.
//!
//! Borrow discipline: `Fs` owns a single 512 B sector buffer shared by
//! directory enumeration and `fill` chunks. `load_text_window` copies
//! each chunk out before the next `fill`, and listing consumes each
//! `DirEntry` (Copy) before the next `next_entry` call.

extern crate alloc;

use alloc::boxed::Box;

use crate::drivers::sd_card::{SdFail, SdInfo, SdProbe};
use crate::drivers::sd_fs::{DirCursor, FileCursor, FileRef, Fs};
use crate::logic::model::{
    MonitorHandle, SD_ACT_ACTIVATE, SD_ACT_BACK, SD_ACT_MOUNT, SD_ACT_MP3_STOP,
    SD_ACT_MP3_TOGGLE, SD_ACT_TEXT_NEXT, SD_ACT_TEXT_PREV,
};

pub const ENTRY_KIND_TXT: u8 = 0;
pub const ENTRY_KIND_MP3: u8 = 1;
pub const ENTRY_KIND_DIR: u8 = 2;

pub const TEXT_PAGE_BYTES: u64 = 800;

const MAX_ENTRIES: usize = 64;
const NAME_MAX: usize = 24;
const TEXT_NAME_MAX: usize = 32;
const TEXT_WIN_MAX: usize = 2048;
const DIR_STACK_DEPTH: usize = 4;

#[derive(Clone, Copy)]
struct EntryMeta {
    name: [u8; NAME_MAX],
    len: u8,
    kind: u8,
}

const EMPTY_META: EntryMeta = EntryMeta {
    name: [0; NAME_MAX],
    len: 0,
    kind: ENTRY_KIND_TXT,
};

static mut ENTRY_COUNT: u32 = 0;
static mut DEPTH_MIRROR: u32 = 0;
/// Entry mirror, PSRAM-backed (CPU-only access via `entries_mut`,
/// lazily allocated after board heap registration) to free .bss.
static mut ENTRIES_PTR: *mut EntryMeta = core::ptr::null_mut();
static mut TEXT_NAME_BUF: [u8; TEXT_NAME_MAX] = [0; TEXT_NAME_MAX];
static mut TEXT_NAME_LEN: u8 = 0;
/// Text window mirror, PSRAM-backed (see `ENTRIES_PTR`).
static mut TEXT_WIN_PTR: *mut u8 = core::ptr::null_mut();
static mut TEXT_WIN_LEN: usize = 0;
static mut TEXT_WIN_POS: u64 = 0;
static mut TEXT_FILE_SIZE: u64 = 0;

/// Lazily PSRAM-allocated entry mirror (CPU0-only single accessor,
/// like `display::chunk_buf`): the first call allocates zero-filled
/// PSRAM via `alloc_psram_slice`, matching the former all-zero
/// `[EMPTY_META; MAX_ENTRIES]` static (EMPTY_META is all zero bytes).
fn entries_mut() -> &'static mut [EntryMeta; MAX_ENTRIES] {
    // SAFETY: CPU0-only; the pointer is set once and never freed.
    unsafe {
        let slot = core::ptr::addr_of_mut!(ENTRIES_PTR);
        if (*slot).is_null() {
            *slot = crate::esp::board::alloc_psram_slice::<EntryMeta>(MAX_ENTRIES).as_mut_ptr();
        }
        &mut *(*slot).cast::<[EntryMeta; MAX_ENTRIES]>()
    }
}

/// Lazily PSRAM-allocated text window mirror; see [`entries_mut`]
/// for the pattern. The helper zero-fills, matching the former
/// `[0; TEXT_WIN_MAX]` static.
fn text_win_mut() -> &'static mut [u8; TEXT_WIN_MAX] {
    // SAFETY: CPU0-only; the pointer is set once and never freed.
    unsafe {
        let slot = core::ptr::addr_of_mut!(TEXT_WIN_PTR);
        if (*slot).is_null() {
            *slot = crate::esp::board::alloc_psram_slice::<u8>(TEXT_WIN_MAX).as_mut_ptr();
        }
        &mut *(*slot).cast::<[u8; TEXT_WIN_MAX]>()
    }
}

/// Number of entries in the current directory listing (0 when unmounted).
pub fn entry_count() -> u32 {
    // SAFETY: CPU0-only access; writer is SdBrowser on the same thread.
    unsafe { core::ptr::addr_of!(ENTRY_COUNT).read() }
}

/// Directory depth (0 = root), mirrored for paint-side tap code.
pub fn dir_depth() -> u32 {
    // SAFETY: CPU0-only access; writer is SdBrowser on the same thread.
    unsafe { core::ptr::addr_of!(DEPTH_MIRROR).read() }
}

fn sync_depth_mirror(depth: usize) {
    // SAFETY: CPU0-only writer.
    unsafe { core::ptr::addr_of_mut!(DEPTH_MIRROR).write(depth as u32) }
}

/// Normalized ASCII name bytes of entry `i` (empty when out of range).
pub fn entry_name(i: u32) -> &'static [u8] {
    if i as usize >= MAX_ENTRIES {
        return &[];
    }
    // SAFETY: CPU0-only; entries buffer outlives the firmware.
    unsafe {
        let entries = entries_mut();
        let meta = &entries[i as usize];
        core::slice::from_raw_parts(meta.name.as_ptr(), meta.len as usize)
    }
}

/// Kind (`ENTRY_KIND_*`) of entry `i`; TXT for out-of-range.
pub fn entry_kind(i: u32) -> u8 {
    if i as usize >= MAX_ENTRIES {
        return ENTRY_KIND_TXT;
    }
    // SAFETY: CPU0-only access.
    unsafe {
        entries_mut()[i as usize].kind
    }
}

/// Name of the currently open text file (empty when none).
pub fn text_name() -> &'static [u8] {
    // SAFETY: CPU0-only access.
    unsafe {
        let len = core::ptr::addr_of!(TEXT_NAME_LEN).read() as usize;
        let ptr = core::ptr::addr_of!(TEXT_NAME_BUF) as *const u8;
        core::slice::from_raw_parts(ptr, len)
    }
}

/// (window bytes, window start offset, total file size) of the open text.
pub fn text_window() -> (&'static [u8], u64, u64) {
    // SAFETY: CPU0-only access.
    unsafe {
        let len = core::ptr::addr_of!(TEXT_WIN_LEN).read();
        let pos = core::ptr::addr_of!(TEXT_WIN_POS).read();
        let size = core::ptr::addr_of!(TEXT_FILE_SIZE).read();
        let ptr = text_win_mut().as_ptr();
        (core::slice::from_raw_parts(ptr, len), pos, size)
    }
}

fn set_entry_count(n: u32) {
    // SAFETY: CPU0-only writer.
    unsafe { core::ptr::addr_of_mut!(ENTRY_COUNT).write(n) }
}

fn clear_mirror() {
    // SAFETY: CPU0-only writer.
    unsafe {
        *entries_mut() = [EMPTY_META; MAX_ENTRIES];
        core::ptr::addr_of_mut!(ENTRY_COUNT).write(0);
    }
}

fn clamp_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn kind_of(name: &[u8], is_dir: bool) -> u8 {
    if is_dir {
        return ENTRY_KIND_DIR;
    }
    if name.len() >= 4 && &name[name.len() - 4..] == b".MP3" {
        ENTRY_KIND_MP3
    } else {
        ENTRY_KIND_TXT
    }
}

pub struct SdBrowser {
    probe: SdProbe,
    fs: Option<Fs>,
    mounted: bool,
    /// Bumped on every (re)probe attempt; remote-op executor uses
    /// it to drop write sessions tied to a previous card/mount.
    mount_epoch: u32,
    last_info: Option<SdInfo>,
    entries: [Option<FileRef>; MAX_ENTRIES],
    dir_stack: [Option<DirCursor>; DIR_STACK_DEPTH],
    depth: usize,
    cur_dir: Option<DirCursor>,
    mp3_pending: Option<FileRef>,
    text_cur: Option<FileCursor>,
    text_size: u64,
    win_pos: u64,
    loaded_pos: u64,
}

impl SdBrowser {
    pub fn new(probe: SdProbe) -> Self {
        Self {
            probe,
            fs: None,
            mounted: false,
            mount_epoch: 0,
            last_info: None,
            entries: [None; MAX_ENTRIES],
            dir_stack: [None, None, None, None],
            depth: 0,
            cur_dir: None,
            mp3_pending: None,
            text_cur: None,
            text_size: 0,
            win_pos: 0,
            loaded_pos: u64::MAX,
        }
    }

    /// Probe the card; on success mount the volume and list the root
    /// directory into the static mirror. Mount failure keeps the
    /// capacity info but leaves the browser unmounted (0 entries).
    pub fn boot_probe(&mut self) -> Result<SdInfo, SdFail> {
        self.mount_epoch = self.mount_epoch.wrapping_add(1);
        let info = match self.probe.probe() {
            Ok(info) => info,
            Err(e) => {
                self.mounted = false;
                self.entries = [None; MAX_ENTRIES];
                self.cur_dir = None;
                self.depth = 0;
                self.dir_stack = [None, None, None, None];
                clear_mirror();
                sync_depth_mirror(0);
                return Err(e);
            }
        };
        self.last_info = Some(info);
        if self.fs.is_none() {
            self.fs = Some(Fs::new(Box::new([0u8; 512])));
        }
        let mount_ok = {
            let fs = self.fs.as_mut().expect("fs just constructed");
            fs.mount(&mut self.probe).is_ok()
        };
        self.mounted = mount_ok;
        self.depth = 0;
        self.dir_stack = [None, None, None, None];
        if mount_ok {
            let root = self.fs.as_ref().expect("fs present").root_cursor();
            self.cur_dir = Some(root);
            self.list_current(None);
        } else {
            self.entries = [None; MAX_ENTRIES];
            self.cur_dir = None;
            clear_mirror();
            sync_depth_mirror(0);
        }
        Ok(info)
    }

    /// Retry entry point used while no card is present. When already
    /// mounted this returns the cached info without probing (probing
    /// would reset the card session and void every live cursor).
    pub fn ensure_present(&mut self) -> Result<SdInfo, SdFail> {
        if self.mounted {
            if let Some(info) = self.last_info {
                return Ok(info);
            }
        }
        self.boot_probe()
    }

    pub fn is_mounted(&self) -> bool {
        self.mounted
    }

    /// One-sector liveness probe for the mounted card (root dir
    /// first sector). On failure the mount is invalidated so the
    /// main loop's 5 s retry reprobes on reinsertion. Called
    /// periodically from the 1 Hz snapshot block while mounted.
    pub fn verify_alive(&mut self, handle: &MonitorHandle) -> bool {
        if !self.mounted {
            return false;
        }
        let alive = match self.fs_probe() {
            Some((fs, probe)) => {
                let rl = fs.root_lba();
                let mut b = [0u8; 512];
                let ok = probe.read_sector(rl, &mut b).is_ok();
                if !ok {
                    // Fail fast: further 20 MHz samples only extend
                    // the window where a pulled-then-reinserted
                    // (POR-ing) card receives operating-speed
                    // frames. invalidate() stops the clock; the
                    // 400 kHz probe path re-detects/remounts. A
                    // transient glitch costs one remount cycle.
                    probe.stop_card_clock();
                }
                ok
            }
            None => false,
        };
        if !alive {
            self.invalidate(handle);
        }
        alive
    }

    /// Drop all mounted state after a card IO failure (card pulled
    /// or unreadable): clears mirrors/cursors so the main loop's
    /// 5 s ensure_present retry reprobes on reinsertion.
    fn invalidate(&mut self, handle: &MonitorHandle) {
        self.mounted = false;
        self.probe.stop_card_clock();
        self.fs = None;
        self.last_info = None;
        self.entries = [None; MAX_ENTRIES];
        for s in self.dir_stack.iter_mut() {
            *s = None;
        }
        self.depth = 0;
        self.cur_dir = None;
        self.mp3_pending = None;
        self.text_cur = None;
        self.loaded_pos = u64::MAX;
        clear_mirror();
        sync_depth_mirror(0);
        // SAFETY: CPU0-only writer.
        unsafe {
            core::ptr::addr_of_mut!(TEXT_WIN_LEN).write(0);
            core::ptr::addr_of_mut!(TEXT_NAME_LEN).write(0);
        }
        handle.set_sd_count(0);
        handle.set_text_info(0, 0);
        handle.set_mp3_state(4);
    }

    /// Report a card IO failure from outside (mp3 tick).
    pub fn on_card_lost(&mut self, handle: &MonitorHandle) {
        crate::dlog!("[SD] card lost -> invalidate");
        self.invalidate(handle);
    }

    /// Enumerate `cur_dir` (via a clone, leaving `cur_dir` pristine at
    /// the directory start so it can be pushed for BACK) into
    /// `entries` + the static mirror. At most 64 entries; `.`/`..`
    /// skipped. When `handle` is given, publish the count and reset
    /// the SD scroll position.
    fn list_current(&mut self, handle: Option<&MonitorHandle>) {
        self.entries = [None; MAX_ENTRIES];
        let mut metas = [EMPTY_META; MAX_ENTRIES];
        let mut count: usize = 0;
        if self.mounted && self.cur_dir.is_some() {
            let mut cur = self.cur_dir.clone().expect("checked above");
            let probe = &mut self.probe;
            if let Some(fs) = self.fs.as_mut() {
                while count < MAX_ENTRIES {
                    let Some(entry) = fs.next_entry(probe, &mut cur) else {
                        break;
                    };
                    let nlen = entry.name_len as usize;
                    let name = &entry.name[..nlen.min(32)];
                    if (nlen == 1 && name == b".") || (nlen == 2 && name == b"..") {
                        continue;
                    }
                    let kind = kind_of(name, entry.file.is_dir);
                    let keep = nlen.min(NAME_MAX);
                    let mut meta = EMPTY_META;
                    meta.name[..keep].copy_from_slice(&name[..keep]);
                    meta.len = keep as u8;
                    meta.kind = kind;
                    metas[count] = meta;
                    self.entries[count] = Some(entry.file);
                    count += 1;
                }
            }
        }
        // SAFETY: CPU0-only writer; mirror fully rebuilt before publish.
        unsafe {
            *entries_mut() = metas;
            core::ptr::addr_of_mut!(ENTRY_COUNT).write(count as u32);
        }
        sync_depth_mirror(self.depth);
        if let Some(h) = handle {
            h.set_sd_count(count as u32);
            h.set_sd_scroll(0);
        }
    }

    fn open_text(&mut self, file: FileRef, idx: u32, handle: &MonitorHandle) {
        let cur = match self.fs.as_ref() {
            Some(fs) => fs.open(&file),
            None => return,
        };
        self.text_cur = Some(cur);
        self.text_size = file.size;
        self.win_pos = 0;
        self.loaded_pos = u64::MAX;
        let name = entry_name(idx);
        let keep = name.len().min(TEXT_NAME_MAX);
        // SAFETY: CPU0-only writer.
        unsafe {
            let buf = &mut *core::ptr::addr_of_mut!(TEXT_NAME_BUF);
            buf[..keep].copy_from_slice(&name[..keep]);
            core::ptr::addr_of_mut!(TEXT_NAME_LEN).write(keep as u8);
            core::ptr::addr_of_mut!(TEXT_FILE_SIZE).write(file.size);
        }
        let ok = self.load_text_window();
        if !ok && self.mounted {
            self.invalidate(handle);
            return;
        }
        handle.set_text_info(0, clamp_u32(file.size));
    }

    /// (Re)load the static text window at `win_pos`: seek, then up to
    /// 4 sector fills copied into `text_win_mut()` before each reuse of the
    /// shared sector buffer. Errors/zero fills leave a short window.
    fn load_text_window(&mut self) -> bool {
        let loaded = self.loaded_pos == self.win_pos && self.text_cur.is_some();
        // SAFETY: CPU0-only writers/readers.
        unsafe {
            core::ptr::addr_of_mut!(TEXT_WIN_POS).write(self.win_pos);
        }
        if loaded {
            return true;
        }
        if self.text_cur.is_none() || self.fs.is_none() {
            // SAFETY: CPU0-only writer.
            unsafe { core::ptr::addr_of_mut!(TEXT_WIN_LEN).write(0) };
            self.loaded_pos = u64::MAX;
            return true;
        }
        let probe = &mut self.probe;
        let fs = self.fs.as_mut().expect("checked above");
        let cur = self.text_cur.as_mut().expect("checked above");
        let mut win = [0u8; TEXT_WIN_MAX];
        let mut len: usize = 0;
        let mut ok = fs.seek(probe, cur, self.win_pos).is_ok();
        if ok {
            for _ in 0..4 {
                if len >= TEXT_WIN_MAX {
                    break;
                }
                match fs.fill(probe, cur) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = fs.chunk();
                        let take = n.min(chunk.len()).min(TEXT_WIN_MAX - len);
                        win[len..len + take].copy_from_slice(&chunk[..take]);
                        len += take;
                        if take == 0 {
                            break;
                        }
                    }
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if !ok {
            len = 0;
        }
        // SAFETY: CPU0-only writer; window slice published after copy.
        unsafe {
            let buf = text_win_mut();
            buf[..len].copy_from_slice(&win[..len]);
            core::ptr::addr_of_mut!(TEXT_WIN_LEN).write(len);
        }
        // Only a fully successful load may be treated as cached;
        // on failure keep the impossible offset so the next call
        // retries instead of serving the empty window forever.
        self.loaded_pos = if ok { self.win_pos } else { u64::MAX };
        ok
    }

    /// Consume one queued SD action. Never probes while mounted
    /// (probing would void live cursors); the MOUNT action only
    /// probes when unmounted. Unmounted non-MOUNT actions are no-ops.
    pub fn do_action(&mut self, act: u32, idx: u32, handle: &MonitorHandle) {
        match act {
            SD_ACT_MOUNT => {
                if self.mounted {
                    // Re-entering the SD page verifies the card is
                    // still there (it may have been pulled).
                    let alive = match self.fs_probe() {
                        Some((fs, probe)) => {
                            let rl = fs.root_lba();
                            let mut b = [0u8; 512];
                            probe.read_sector(rl, &mut b).is_ok()
                        }
                        None => false,
                    };
                    if !alive {
                        self.invalidate(handle);
                    }
                }
                if !self.mounted {
                    let _ = self.boot_probe();
                }
                handle.set_sd_count(entry_count());
            }
            SD_ACT_ACTIVATE => {
                if !self.mounted {
                    return;
                }
                let Some(file) = self.file_ref(idx) else {
                    return;
                };
                match entry_kind(idx) {
                    ENTRY_KIND_DIR => {
                        if self.depth >= DIR_STACK_DEPTH {
                            return;
                        }
                        let sub = match self.fs.as_ref() {
                            Some(fs) => fs.subdir_cursor(&file),
                            None => return,
                        };
                        self.dir_stack[self.depth] = self.cur_dir.clone();
                        self.depth += 1;
                        self.cur_dir = Some(sub);
                        self.list_current(Some(handle));
                    }
                    ENTRY_KIND_MP3 => {
                        self.mp3_pending = Some(file);
                    }
                    _ => {
                        self.open_text(file, idx, handle);
                    }
                }
            }
            SD_ACT_BACK => {
                if !self.mounted {
                    return;
                }
                if self.depth > 0 {
                    self.depth -= 1;
                    self.cur_dir = self.dir_stack[self.depth].take();
                } else {
                    self.cur_dir = match self.fs.as_ref() {
                        Some(fs) => Some(fs.root_cursor()),
                        None => None,
                    };
                }
                self.list_current(Some(handle));
            }
            SD_ACT_TEXT_NEXT => {
                if self.text_cur.is_none() {
                    return;
                }
                let size = self.text_size;
                let next = if size == 0 {
                    0
                } else {
                    (self.win_pos + TEXT_PAGE_BYTES).min(size - 1)
                };
                self.win_pos = next;
                let ok = self.load_text_window();
                if !ok && self.mounted {
                    self.invalidate(handle);
                    return;
                }
                handle.set_text_info(clamp_u32(self.win_pos), clamp_u32(size));
            }
            SD_ACT_TEXT_PREV => {
                if self.text_cur.is_none() {
                    return;
                }
                self.win_pos = self.win_pos.saturating_sub(TEXT_PAGE_BYTES);
                let ok = self.load_text_window();
                if !ok && self.mounted {
                    self.invalidate(handle);
                    return;
                }
                handle.set_text_info(clamp_u32(self.win_pos), clamp_u32(self.text_size));
            }
            SD_ACT_MP3_TOGGLE => {
                // Playing -> Paused; anything else -> Playing. The
                // mp3 tick restarts a Finished/Error stream from the
                // saved FileRef when the expected state is Playing.
                let next = if handle.model.mp3_state() == 1 { 2 } else { 1 };
                handle.set_mp3_state(next);
            }
            SD_ACT_MP3_STOP => {
                handle.set_mp3_state(0);
            }
            // LEAVE only changes the page (UI side).
            _ => {}
        }
    }

    /// Take a pending MP3 playback request (set by ACTIVATE on .MP3).
    pub fn take_mp3_request(&mut self) -> Option<FileRef> {
        self.mp3_pending.take()
    }


    /// Split borrow of the mounted volume + probe for the mp3 decoder.
    /// `None` until a successful mount.
    pub fn fs_probe(&mut self) -> Option<(&mut Fs, &mut SdProbe)> {
        if !self.mounted {
            return None;
        }
        let fs = self.fs.as_mut()?;
        Some((fs, &mut self.probe))
    }

    pub fn file_ref(&self, idx: u32) -> Option<FileRef> {
        self.entries.get(idx as usize).copied().flatten()
    }

    /// Current mount generation (see `mount_epoch`).
    pub fn mount_epoch(&self) -> u32 {
        self.mount_epoch
    }

    /// Re-probe + remount + relist root after a remote write so
    /// every cursor/mirror reflects the mutated volume. Live text
    /// and pending MP3 state are dropped (their FileRefs may point
    /// at recycled clusters now).
    pub fn refresh_after_write(&mut self) -> Option<SdInfo> {
        self.text_cur = None;
        self.mp3_pending = None;
        self.win_pos = 0;
        self.loaded_pos = u64::MAX;
        self.mount_epoch = self.mount_epoch.wrapping_add(1);
        // Fast path: the card session is still valid (we just used
        // it) — remount + relist without re-acquiring the card,
        // which takes seconds at the 400 kHz probe clock and would
        // outlast the HTTP client's patience.
        if self.fs.is_some() {
            let ok = {
                let fs = self.fs.as_mut().expect("fs checked above");
                fs.mount(&mut self.probe).is_ok()
            };
            if ok {
                self.mounted = true;
                self.depth = 0;
                self.dir_stack = [None, None, None, None];
                let root = self.fs.as_ref().expect("fs present").root_cursor();
                self.cur_dir = Some(root);
                self.list_current(None);
                if let Some(info) = &mut self.last_info {
                    info.free_mib = self.probe.free_mib();
                }
                return self.last_info;
            }
        }
        self.boot_probe().ok()
    }
}
