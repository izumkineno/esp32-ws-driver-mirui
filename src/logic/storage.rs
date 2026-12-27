//! Unified storage facade: SD card preferred, internal flash fallback.
//!
//! All application-level file access (mailbox ops, UI browser, MP3,
//! microphone WAV, config assets) goes through [`Storage`]. The
//! SD-card-first / internal-flash-fallback decision lives exclusively
//! in [`Storage::route`] here; callers never branch on which backend is
//! active.
//!
//! Internal fallback details (`FirmwareFs`, `InternalFs`,
//! `PartitionFlash`) stay behind this facade. Cursors, directory
//! listings, reads, writes, and mutations accept/return
//! backend-neutral [`StorageFile`] handles.

use alloc::boxed::Box;

use crate::drivers::internal_fs::{FileId, FileStat};
use crate::drivers::internal_flash::FirmwareFs;
use crate::drivers::sd_card::{SdFail, SdInfo, SdProbe};
use crate::drivers::sd_fs::{FileCursor, FileRef, Fs};
use crate::drivers::sd_write::{Found, Loc, SdWriter, WErr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Sd,
    Internal,
}

/// Unified routing rule: mounted SD card first, internal flash when the
/// card is absent, `None` when neither backend exists.
pub fn select(sd_mounted: bool, internal_available: bool) -> Option<Route> {
    if sd_mounted {
        Some(Route::Sd)
    } else if internal_available {
        Some(Route::Internal)
    } else {
        None
    }
}

/// Backend-neutral file handle. Carries the last path component (up to
/// 32 normalized bytes, matching both backend name limits) so the UI
/// can navigate without re-querying the backend.
#[derive(Clone, Copy)]
pub struct StorageFile {
    kind: StorageFileKind,
    name: [u8; 32],
    name_len: u8,
}

#[derive(Clone, Copy)]
pub(crate) enum StorageFileKind {
    Sd(FileRef),
    Internal(FileStat),
}

impl StorageFile {
    fn sd(file: FileRef, name: &[u8]) -> Self {
        let mut n = [0u8; 32];
        let len = name.len().min(32);
        n[..len].copy_from_slice(&name[..len]);
        Self {
            kind: StorageFileKind::Sd(file),
            name: n,
            name_len: len as u8,
        }
    }

    fn internal(stat: FileStat, name: &[u8]) -> Self {
        let mut n = [0u8; 32];
        let len = name.len().min(32);
        n[..len].copy_from_slice(&name[..len]);
        Self {
            kind: StorageFileKind::Internal(stat),
            name: n,
            name_len: len as u8,
        }
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }

    pub fn is_dir(&self) -> bool {
        match self.kind {
            StorageFileKind::Sd(f) => f.is_dir,
            StorageFileKind::Internal(f) => f.is_dir,
        }
    }

    pub fn size(&self) -> u64 {
        match self.kind {
            StorageFileKind::Sd(f) => f.size,
            StorageFileKind::Internal(f) => u64::from(f.size),
        }
    }
}

/// Sequential reader state for MP3 / text / WAV streaming.
pub enum StorageCursor {
    Sd { file: FileRef, cur: FileCursor },
    Internal { id: FileId, pos: u32 },
}

fn file_ref_of(f: &Found) -> FileRef {
    FileRef {
        first_cluster: f.first_cluster,
        size: f.size,
        contiguous: f.contiguous,
        is_dir: f.is_dir,
    }
}

/// `SdWriter::read_range` only inspects these four metadata fields;
/// the rest is carried for delete/rename/scan callers.
fn found_of(f: &FileRef) -> Found {
    Found {
        name: [0; 32],
        name_len: 0,
        is_dir: f.is_dir,
        attr: 0,
        first_cluster: f.first_cluster,
        size: f.size,
        contiguous: f.contiguous,
        loc: Loc {
            cluster: 0,
            sector_in_cluster: 0,
            entry: 0,
            group: 1,
        },
        lfn_loc: None,
    }
}

fn last_component(path: &[u8]) -> ([u8; 32], u8) {
    let mut end = path.len();
    while end > 0 && (path[end - 1] == b'/' || path[end - 1] == b'\\') {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && path[start - 1] != b'/' && path[start - 1] != b'\\' {
        start -= 1;
    }
    let mut out = [0u8; 32];
    let len = (end - start).min(32);
    out[..len].copy_from_slice(&path[start..start + len]);
    (out, len as u8)
}

pub struct Storage {
    probe: SdProbe,
    fs: Option<Fs>,
    writer: SdWriter,
    writer_open: bool,
    internal: Option<FirmwareFs>,
    sd_mounted: bool,
    sd_probed: bool,
    mount_epoch: u32,
    last_info: Option<SdInfo>,
    last_route: Option<Route>,
    route_epoch: u32,
    /// One-operation backend override set by the mailbox executor for
    /// explicit web file-manager requests (`src=sd` / `src=flash`).
    /// Never touches the active route or `route_epoch`.
    prefer: Option<Route>,
}

impl Storage {
    pub fn new(probe: SdProbe, internal: Option<FirmwareFs>) -> Self {
        Self {
            probe,
            fs: None,
            writer: SdWriter::new(),
            writer_open: false,
            internal,
            sd_mounted: false,
            sd_probed: false,
            mount_epoch: 0,
            last_info: None,
            last_route: None,
            route_epoch: 0,
            prefer: None,
        }
    }

    fn route(&self) -> Option<Route> {
        // Until the first SD probe finishes, do not expose the
        // internal fallback yet: consumers that load a config once
        // (WiFi WIFI.CFG, THEME.CFG, DEBUG.CFG) must see NotMount and
        // retry, otherwise they would cache "missing" from internal
        // flash before a present SD card gets its first 5 s probe.
        if self.sd_mounted {
            Some(Route::Sd)
        } else if self.sd_probed {
            select(false, self.internal.is_some())
        } else {
            None
        }
    }

    fn observe_route(&mut self) -> Option<Route> {
        let route = self.route();
        if route != self.last_route {
            self.last_route = route;
            self.route_epoch = self.route_epoch.wrapping_add(1);
        }
        route
    }

    /// Refresh the route epoch on a main-loop tick (even when no
    /// mailbox op is pending), so config/log consumers observe SD
    /// insertion/removal promptly.
    pub fn tick(&mut self) {
        self.observe_route();
    }

    fn route_or_err(&mut self) -> Result<Route, WErr> {
        let _ = self.observe_route();
        self.effective_route().ok_or(WErr::NotMount)
    }

    /// Apply a one-operation backend override (`Some(Sd)`/`Some(Internal)`),
    /// or clear it with `None`. Explicit targets are only valid when that
    /// backend exists; the override does not change the active route.
    pub fn set_prefer(&mut self, route: Option<Route>) {
        self.prefer = route;
    }

    /// Route operations resolve to under the current override, or the
    /// normal SD-first / internal-fallback active route.
    pub fn effective_route(&self) -> Option<Route> {
        match self.prefer {
            Some(Route::Sd) => {
                if self.sd_mounted {
                    Some(Route::Sd)
                } else {
                    None
                }
            }
            Some(Route::Internal) => {
                if self.internal.is_some() {
                    Some(Route::Internal)
                } else {
                    None
                }
            }
            None => self.route(),
        }
    }

    /// Current backend route (`Sd` preferred when mounted).
    pub fn active_route(&self) -> Option<Route> {
        self.route()
    }

    pub fn storage_ready(&self) -> bool {
        self.route().is_some()
    }

    /// Monotonic generation of the active route; bumps on SD <-> internal
    /// switches (and None transitions).
    pub fn route_epoch(&self) -> u32 {
        self.route_epoch
    }

    pub fn sd_mounted(&self) -> bool {
        self.sd_mounted
    }

    pub fn mount_epoch(&self) -> u32 {
        self.mount_epoch
    }

    pub fn sd_is_exfat(&self) -> bool {
        if !matches!(self.effective_route(), Some(Route::Sd)) {
            return false;
        }
        self.fs.as_ref().map(|fs| fs.is_exfat()).unwrap_or(false)
    }

    pub fn sd_info(&self) -> Option<SdInfo> {
        self.last_info
    }

    pub fn set_sd_now(&mut self, date: u16, time: u16) {
        self.writer.set_now(date, time);
    }

    fn clear_sd_state(&mut self) {
        if self.sd_mounted {
            self.mount_epoch = self.mount_epoch.wrapping_add(1);
        }
        self.sd_mounted = false;
        self.fs = None;
        self.writer_open = false;
        self.last_info = None;
    }

    /// Probe the card and mount both the read-only view and writer.
    /// On any mount failure returns an error and leaves the fallback
    /// route active.
    pub fn probe_sd(&mut self) -> Result<SdInfo, SdFail> {
        // The probe has now settled whether an SD card is present;
        // a failed/missing card makes the internal fallback eligible.
        self.sd_probed = true;
        let info = match self.probe.probe() {
            Ok(info) => info,
            Err(e) => {
                self.clear_sd_state();
                self.observe_route();
                return Err(e);
            }
        };
        if self.fs.is_none() {
            self.fs = Some(Fs::new(Box::new([0u8; 512])));
        }
        let mount_ok = match self.fs.as_mut() {
            Some(fs) => fs.mount(&mut self.probe).is_ok(),
            None => false,
        };
        if !mount_ok {
            self.clear_sd_state();
            self.observe_route();
            return Err(SdFail::NotReady);
        }
        if self.writer.open(&mut self.probe).is_err() {
            self.clear_sd_state();
            self.observe_route();
            return Err(SdFail::NotReady);
        }
        self.writer_open = true;
        self.sd_mounted = true;
        self.last_info = Some(info);
        self.mount_epoch = self.mount_epoch.wrapping_add(1);
        self.observe_route();
        Ok(info)
    }

    /// Retry entry point while no card is mounted. Returns cached card
    /// info when already mounted.
    pub fn ensure_sd_present(&mut self) -> Result<SdInfo, SdFail> {
        if self.sd_mounted {
            if let Some(info) = self.last_info {
                return Ok(info);
            }
        }
        self.probe_sd()
    }

    /// One-sector liveness probe for the mounted card. On failure the
    /// mount is invalidated so the 5 s retry can re-probe on reinsertion.
    pub fn verify_sd_alive(&mut self) -> bool {
        if !self.sd_mounted {
            return false;
        }
        let rl = match self.fs.as_ref() {
            Some(fs) => fs.root_lba(),
            None => 0,
        };
        let mut b = [0u8; 512];
        let alive = rl != 0 && self.probe.read_sector(rl, &mut b).is_ok();
        if !alive {
            self.invalidate_sd();
        }
        alive
    }

    pub fn invalidate_sd(&mut self) {
        self.probe.stop_card_clock();
        self.clear_sd_state();
        self.observe_route();
    }

    /// Re-open the read-only view after a remote/API mutation and
    /// refresh the cached free-space figure.
    pub fn refresh_after_mutation(&mut self) -> Option<SdInfo> {
        self.observe_route();
        if self.route() != Some(Route::Sd) {
            return None;
        }
        let ok = match self.fs.as_mut() {
            Some(fs) => fs.mount(&mut self.probe).is_ok(),
            None => false,
        };
        if !ok {
            self.invalidate_sd();
            return None;
        }
        if let Some(info) = self.last_info.as_mut() {
            info.free_mib = self.probe.free_mib();
        }
        self.last_info
    }

    fn ensure_sd_open(&mut self) -> Result<(), WErr> {
        if !self.sd_mounted {
            return Err(WErr::NotMount);
        }
        if !self.writer_open {
            self.writer.open(&mut self.probe)?;
            self.writer_open = true;
        }
        Ok(())
    }

    // --- Unified read API -------------------------------------------

    pub fn resolve(&mut self, path: &[u8]) -> Result<StorageFile, WErr> {
        let (name, name_len) = last_component(path);
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                let f = self.writer.resolve(&mut self.probe, path)?;
                Ok(StorageFile::sd(file_ref_of(&f), &name[..name_len as usize]))
            }
            Route::Internal => {
                let fs = self.internal.as_mut().ok_or(WErr::NotMount)?;
                let st = fs.resolve(path)?;
                Ok(StorageFile::internal(st, &name[..name_len as usize]))
            }
        }
    }

    pub fn list_dir(
        &mut self,
        path: &[u8],
        cb: &mut dyn FnMut(&[u8], StorageFile) -> bool,
    ) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                let dir = self.writer.resolve_dir(&mut self.probe, path)?;
                self.writer
                    .scan_entries(&mut self.probe, dir, &mut |f: &Found| {
                        let name = &f.name[..f.name_len as usize];
                        if name == b"." || name == b".." {
                            return true;
                        }
                        cb(name, StorageFile::sd(file_ref_of(f), name))
                    })
            }
            Route::Internal => {
                let fs = self.internal.as_mut().ok_or(WErr::NotMount)?;
                fs.list_dir_files(path, &mut |name, stat| {
                    cb(name, StorageFile::internal(stat, name))
                })
            }
        }
    }

    pub fn read_file_at(
        &mut self,
        file: &StorageFile,
        offset: u32,
        out: &mut [u8],
    ) -> Result<usize, WErr> {
        match file.kind {
            StorageFileKind::Sd(fref) => {
                if !self.sd_mounted {
                    return Err(WErr::NotMount);
                }
                self.ensure_sd_open()?;
                let found = found_of(&fref);
                self.writer
                    .read_range(&mut self.probe, &found, u64::from(offset), out)
            }
            StorageFileKind::Internal(stat) => {
                let fs = self.internal.as_mut().ok_or(WErr::NotMount)?;
                fs.read_at(stat.id, offset, out)
            }
        }
    }

    pub fn open_cursor(&self, file: &StorageFile) -> Result<StorageCursor, WErr> {
        match file.kind {
            StorageFileKind::Sd(fref) => {
                if !self.sd_mounted {
                    return Err(WErr::NotMount);
                }
                if fref.is_dir {
                    return Err(WErr::IsDir);
                }
                let fs = self.fs.as_ref().ok_or(WErr::NotMount)?;
                Ok(StorageCursor::Sd {
                    file: fref,
                    cur: fs.open(&fref),
                })
            }
            StorageFileKind::Internal(stat) => {
                if self.internal.is_none() {
                    return Err(WErr::NotMount);
                }
                if stat.is_dir {
                    return Err(WErr::IsDir);
                }
                Ok(StorageCursor::Internal {
                    id: stat.id,
                    pos: 0,
                })
            }
        }
    }

    pub fn cursor_seek(&mut self, cur: &mut StorageCursor, pos: u64) -> Result<(), WErr> {
        match cur {
            StorageCursor::Sd { cur: c, .. } => {
                let fs = self.fs.as_mut().ok_or(WErr::NotMount)?;
                fs.seek(&mut self.probe, c, pos).map_err(WErr::from)
            }
            StorageCursor::Internal { pos: p, .. } => {
                *p = u32::try_from(pos).map_err(|_| WErr::BadPath)?;
                Ok(())
            }
        }
    }

    pub fn cursor_read(
        &mut self,
        cur: &mut StorageCursor,
        out: &mut [u8],
    ) -> Result<usize, WErr> {
        if out.is_empty() {
            return Ok(0);
        }
        match cur {
            StorageCursor::Sd { file, cur: c } => {
                let fs = self.fs.as_mut().ok_or(WErr::NotMount)?;
                let old_pos = c.pos;
                let n = fs.fill(&mut self.probe, c).map_err(WErr::from)?;
                if n == 0 {
                    return Ok(0);
                }
                let take;
                {
                    let chunk = fs.chunk();
                    take = n.min(chunk.len()).min(out.len());
                    out[..take].copy_from_slice(&chunk[..take]);
                }
                if take < n {
                    let mut nc = fs.open(file);
                    fs.seek(&mut self.probe, &mut nc, old_pos + take as u64)
                        .map_err(WErr::from)?;
                    *c = nc;
                }
                Ok(take)
            }
            StorageCursor::Internal { id, pos } => {
                let fs = self.internal.as_mut().ok_or(WErr::NotMount)?;
                let n = fs.read_at(*id, *pos, out)?;
                *pos = pos.saturating_add(n as u32);
                Ok(n)
            }
        }
    }

    // --- Unified write/mutation API ---------------------------------

    pub fn session_active(&mut self) -> bool {
        match self.route_or_err() {
            Ok(Route::Sd) => self.writer.session_active(),
            Ok(Route::Internal) => self
                .internal
                .as_ref()
                .map(|fs| fs.session_active())
                .unwrap_or(false),
            Err(_) => false,
        }
    }

    pub fn begin_write(&mut self, path: &[u8]) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.begin_write(&mut self.probe, path)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .begin_write(path),
        }
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.write_chunk(&mut self.probe, data)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .write_chunk(data),
        }
    }

    pub fn finish_write(&mut self) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.finish_write(&mut self.probe)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .finish_write(),
        }
    }

    pub fn abort_write(&mut self) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.abort_write(&mut self.probe)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .abort_write(),
        }
    }

    pub fn append_write(&mut self, path: &[u8], data: &[u8]) -> Result<u32, WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.append_write(&mut self.probe, path, data)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .append_write(path, data),
        }
    }

    pub fn delete(&mut self, path: &[u8]) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.delete(&mut self.probe, path)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .delete(path),
        }
    }

    pub fn rename(&mut self, path: &[u8], new_comp: &[u8]) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.rename(&mut self.probe, path, new_comp)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .rename(path, new_comp),
        }
    }

    pub fn mkdir(&mut self, path: &[u8]) -> Result<(), WErr> {
        match self.route_or_err()? {
            Route::Sd => {
                self.ensure_sd_open()?;
                self.writer.mkdir(&mut self.probe, path)
            }
            Route::Internal => self
                .internal
                .as_mut()
                .ok_or(WErr::NotMount)?
                .mkdir(path),
        }
    }
}
