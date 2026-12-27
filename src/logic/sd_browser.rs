//! Storage file browser state: directory listing, text-file paging,
//! and MP3 playback handoff.
//!
//! Backend access (SD card preferred, internal-flash fallback) goes
//! exclusively through [`Storage`]; this module owns only UI/navigation
//! state and the static mirrors read by paint code. Directory entries
//! are backend-neutral [`StorageFile`] handles.
//!
//! Borrow discipline: directory-name/text-window mirrors are copied
//! into PSRAM-backed statics before returning, so paint/tap code never
//! borrows the storage device or live cursors.

extern crate alloc;

use crate::drivers::internal_fs::PATH_MAX as STORAGE_PATH_MAX;
use crate::logic::model::{
    MonitorHandle, SD_ACT_ACTIVATE, SD_ACT_BACK, SD_ACT_MOUNT, SD_ACT_MP3_STOP,
    SD_ACT_MP3_TOGGLE, SD_ACT_TEXT_NEXT, SD_ACT_TEXT_PREV,
};
use crate::logic::storage::{Storage, StorageCursor, StorageFile};

pub const ENTRY_KIND_TXT: u8 = 0;
pub const ENTRY_KIND_MP3: u8 = 1;
pub const ENTRY_KIND_DIR: u8 = 2;

pub const TEXT_PAGE_BYTES: u64 = 800;

const MAX_ENTRIES: usize = 64;
const NAME_MAX: usize = 24;
const TEXT_NAME_MAX: usize = 32;
const TEXT_WIN_MAX: usize = 2048;
const DIR_STACK_DEPTH: usize = 4;
const PATH_MAX: usize = STORAGE_PATH_MAX;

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

/// Number of entries in the current directory listing (0 when unavailable).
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
    entries_mut()[i as usize].kind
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
    entries: [Option<StorageFile>; MAX_ENTRIES],
    depth: usize,
    cur_path: [u8; PATH_MAX],
    cur_len: usize,
    path_stack: [[u8; PATH_MAX]; DIR_STACK_DEPTH],
    path_stack_len: [usize; DIR_STACK_DEPTH],
    mp3_pending: Option<StorageFile>,
    text_cur: Option<StorageCursor>,
    text_size: u64,
    win_pos: u64,
    loaded_pos: u64,
    loaded_epoch: u32,
    loaded: bool,
}

impl SdBrowser {
    pub fn new() -> Self {
        Self {
            entries: [None; MAX_ENTRIES],
            depth: 0,
            cur_path: [0; PATH_MAX],
            cur_len: 0,
            path_stack: [[0; PATH_MAX]; DIR_STACK_DEPTH],
            path_stack_len: [0; DIR_STACK_DEPTH],
            mp3_pending: None,
            text_cur: None,
            text_size: 0,
            win_pos: 0,
            loaded_pos: u64::MAX,
            loaded_epoch: 0,
            loaded: false,
        }
    }

    fn reset_navigation(&mut self) {
        self.cur_len = 0;
        self.depth = 0;
        self.mp3_pending = None;
        self.text_cur = None;
        self.win_pos = 0;
        self.loaded_pos = u64::MAX;
    }

    /// Main-loop hook: refresh the listing whenever the active storage
    /// route changes (SD inserted/removed or internal fallback promoted).
    pub fn tick(&mut self, storage: &mut Storage, handle: &MonitorHandle) {
        if !self.loaded || self.loaded_epoch != storage.route_epoch() {
            self.reset_navigation();
            self.list_current(storage, Some(handle));
        }
    }

    /// Refresh the visible listing after a remote/API mutation.
    pub fn refresh_after_mutation(&mut self, storage: &mut Storage, handle: &MonitorHandle) {
        self.reset_navigation();
        self.list_current(storage, Some(handle));
    }

    /// Drop all mounted state after a card IO failure and relist the
    /// active fallback backend.
    pub fn on_card_lost(&mut self, storage: &mut Storage, handle: &MonitorHandle) {
        crate::dlog!("[SD] card lost -> invalidate");
        storage.invalidate_sd();
        self.reset_navigation();
        unsafe {
            core::ptr::addr_of_mut!(TEXT_WIN_LEN).write(0);
            core::ptr::addr_of_mut!(TEXT_NAME_LEN).write(0);
        }
        handle.set_text_info(0, 0);
        handle.set_mp3_state(4);
        self.list_current(storage, Some(handle));
    }

    /// Enumerate the current directory into `entries` + the static
    /// mirror. At most 64 entries; `.`/`..` skipped. When `handle` is
    /// given, publish the count and reset the SD scroll position.
    fn list_current(&mut self, storage: &mut Storage, handle: Option<&MonitorHandle>) {
        let mut entries = [None; MAX_ENTRIES];
        let mut metas = [EMPTY_META; MAX_ENTRIES];
        let mut count: usize = 0;
        let mut path = [0u8; PATH_MAX];
        let plen = self.cur_len.min(PATH_MAX);
        path[..plen].copy_from_slice(&self.cur_path[..plen]);
        let res = storage.list_dir(&path[..plen], &mut |name, file| {
            if count >= MAX_ENTRIES {
                return false;
            }
            let nlen = name.len().min(NAME_MAX);
            let mut meta = EMPTY_META;
            meta.name[..nlen].copy_from_slice(&name[..nlen]);
            meta.len = nlen as u8;
            meta.kind = kind_of(&name[..nlen], file.is_dir());
            metas[count] = meta;
            entries[count] = Some(file);
            count += 1;
            true
        });
        if res.is_err() {
            if plen > 0 {
                // Current directory vanished (remote delete/rename):
                // fall back to the root and retry.
                self.cur_len = 0;
                self.depth = 0;
                self.list_current(storage, handle);
                return;
            }
            count = 0;
            entries = [None; MAX_ENTRIES];
            metas = [EMPTY_META; MAX_ENTRIES];
        }
        self.entries = entries;
        // SAFETY: CPU0-only writer; mirror fully rebuilt before publish.
        unsafe {
            *entries_mut() = metas;
            core::ptr::addr_of_mut!(ENTRY_COUNT).write(count as u32);
        }
        sync_depth_mirror(self.depth);
        self.loaded = true;
        self.loaded_epoch = storage.route_epoch();
        if let Some(h) = handle {
            h.set_sd_count(count as u32);
            h.set_sd_scroll(0);
        }
    }

    fn open_text(
        &mut self,
        file: StorageFile,
        idx: u32,
        storage: &mut Storage,
        handle: &MonitorHandle,
    ) {
        let cur = match storage.open_cursor(&file) {
            Ok(c) => c,
            Err(_) => {
                if storage.sd_mounted() {
                    self.on_card_lost(storage, handle);
                }
                return;
            }
        };
        self.text_cur = Some(cur);
        self.text_size = file.size();
        self.win_pos = 0;
        self.loaded_pos = u64::MAX;
        let name = entry_name(idx);
        let keep = name.len().min(TEXT_NAME_MAX);
        // SAFETY: CPU0-only writer.
        unsafe {
            let buf = &mut *core::ptr::addr_of_mut!(TEXT_NAME_BUF);
            buf[..keep].copy_from_slice(&name[..keep]);
            core::ptr::addr_of_mut!(TEXT_NAME_LEN).write(keep as u8);
            core::ptr::addr_of_mut!(TEXT_FILE_SIZE).write(file.size());
        }
        let ok = self.load_text_window(storage);
        if !ok {
            if storage.sd_mounted() {
                self.on_card_lost(storage, handle);
            }
            return;
        }
        handle.set_text_info(0, clamp_u32(file.size()));
    }

    /// (Re)load the static text window at `win_pos`: seek, then read
    /// into the window mirror before publishing.
    fn load_text_window(&mut self, storage: &mut Storage) -> bool {
        let loaded = self.loaded_pos == self.win_pos && self.text_cur.is_some();
        // SAFETY: CPU0-only writers/readers.
        unsafe {
            core::ptr::addr_of_mut!(TEXT_WIN_POS).write(self.win_pos);
        }
        if loaded {
            return true;
        }
        if self.text_cur.is_none() {
            // SAFETY: CPU0-only writer.
            unsafe { core::ptr::addr_of_mut!(TEXT_WIN_LEN).write(0) };
            self.loaded_pos = u64::MAX;
            return true;
        }
        let mut win = [0u8; TEXT_WIN_MAX];
        let mut len: usize = 0;
        let mut ok = true;
        if let Some(cur) = self.text_cur.as_mut() {
            if storage.cursor_seek(cur, self.win_pos).is_err() {
                ok = false;
            }
            while ok && len < TEXT_WIN_MAX {
                match storage.cursor_read(cur, &mut win[len..]) {
                    Ok(0) => break,
                    Ok(n) => len += n,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
            }
        } else {
            ok = false;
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
        // Only a fully successful load may be treated as cached.
        self.loaded_pos = if ok { self.win_pos } else { u64::MAX };
        ok
    }

    fn join_child(&self, name: &[u8], out: &mut [u8; PATH_MAX]) -> Option<usize> {
        let name_len = name.len();
        if name_len == 0 || name_len > 32 {
            return None;
        }
        let sep = usize::from(self.cur_len > 0);
        let total = self.cur_len.checked_add(sep)?.checked_add(name_len)?;
        if total > PATH_MAX {
            return None;
        }
        out[..self.cur_len].copy_from_slice(&self.cur_path[..self.cur_len]);
        if sep != 0 {
            out[self.cur_len] = b'/';
        }
        out[self.cur_len + sep..total].copy_from_slice(name);
        Some(total)
    }

    /// Consume one queued SD/browser action.
    pub fn do_action(
        &mut self,
        act: u32,
        idx: u32,
        storage: &mut Storage,
        handle: &MonitorHandle,
    ) {
        match act {
            SD_ACT_MOUNT => {
                if storage.sd_mounted() {
                    if !storage.verify_sd_alive() {
                        crate::dlog!("[SD] card lost (liveness check failed)");
                    }
                } else {
                    let _ = storage.ensure_sd_present();
                }
                if self.loaded_epoch != storage.route_epoch() {
                    self.reset_navigation();
                }
                self.list_current(storage, Some(handle));
            }
            SD_ACT_ACTIVATE => {
                let Some(file) = self.entries.get(idx as usize).and_then(|f| *f) else {
                    return;
                };
                match entry_kind(idx) {
                    ENTRY_KIND_DIR => {
                        if self.depth >= DIR_STACK_DEPTH {
                            return;
                        }
                        let name = file.name();
                        let mut new_path = [0u8; PATH_MAX];
                        let Some(new_len) = self.join_child(name, &mut new_path) else {
                            return;
                        };
                        self.path_stack[self.depth][..self.cur_len]
                            .copy_from_slice(&self.cur_path[..self.cur_len]);
                        self.path_stack_len[self.depth] = self.cur_len;
                        self.depth += 1;
                        self.cur_path = new_path;
                        self.cur_len = new_len;
                        self.list_current(storage, Some(handle));
                    }
                    ENTRY_KIND_MP3 => {
                        self.mp3_pending = Some(file);
                    }
                    _ => {
                        self.open_text(file, idx, storage, handle);
                    }
                }
            }
            SD_ACT_BACK => {
                if self.depth > 0 {
                    self.depth -= 1;
                    let prev_len = self.path_stack_len[self.depth];
                    self.cur_path[..prev_len]
                        .copy_from_slice(&self.path_stack[self.depth][..prev_len]);
                    self.cur_len = prev_len;
                } else {
                    self.cur_len = 0;
                }
                self.list_current(storage, Some(handle));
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
                let ok = self.load_text_window(storage);
                if !ok {
                    if storage.sd_mounted() {
                        self.on_card_lost(storage, handle);
                    }
                    return;
                }
                handle.set_text_info(clamp_u32(self.win_pos), clamp_u32(size));
            }
            SD_ACT_TEXT_PREV => {
                if self.text_cur.is_none() {
                    return;
                }
                self.win_pos = self.win_pos.saturating_sub(TEXT_PAGE_BYTES);
                let ok = self.load_text_window(storage);
                if !ok {
                    if storage.sd_mounted() {
                        self.on_card_lost(storage, handle);
                    }
                    return;
                }
                handle.set_text_info(clamp_u32(self.win_pos), clamp_u32(self.text_size));
            }
            SD_ACT_MP3_TOGGLE => {
                let next = if handle.model.mp3_state() == 1 { 2 } else { 1 };
                handle.set_mp3_state(next);
            }
            SD_ACT_MP3_STOP => {
                handle.set_mp3_state(0);
            }
            _ => {}
        }
    }

    /// Take a pending MP3 playback request (set by ACTIVATE on .MP3).
    pub fn take_mp3_request(&mut self) -> Option<StorageFile> {
        self.mp3_pending.take()
    }
}
