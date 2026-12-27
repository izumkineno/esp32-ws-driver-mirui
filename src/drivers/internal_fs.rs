//! Internal flash filesystem for the SD-card fallback route.
//!
//! A small append-only log filesystem over a raw flash partition (4 KiB
//! sectors). It is intentionally independent of `esp-hal`: the caller
//! supplies a [`FlashIo`] implementation, so the same logic is exercised
//! by the host regression test in `tests/internal_fs.rs` and by the
//! firmware wrapper in `drivers::internal_flash`.
//!
//! On-flash layout:
//! - Every sector starts with a 16-byte header:
//!   magic `"IFS1"`, version (1), sector sequence, FNV-1a32 of the first
//!   three words. A sector is only reused after a full 4 KiB erase.
//! - Records append from offset 16:
//!   `[magic "IFR1" u32][kind u8][flags u8][sid u16][path_len u16]
//!    [aux_len u16][data_len u16][reserved u64][path][aux][data][pad]
//!    [commit "IFC1" u32]`
//!   The commit word is programmed in a second write after the record
//!   body; a torn record (power loss before commit) is ignored on mount.
//!   Records are split so a single record never crosses a sector.
//! - Operations logged: begin-write, data chunk, finish-write, append,
//!   delete, rename, mkdir. Directory data is an in-RAM index rebuilt by
//!   replaying the log at mount; file bytes live only in the log.
//!
//! Two fixed PSRAM-backed arrays supplied by the caller hold the index:
//! `Entry` paths/metadata (no heap use inside this module) and extent
//! descriptors. Extents are reference-counted by ownership only: an
//! entry owns a singly linked list of extents. Overwriting a file frees
//! its old chain after the new write commits; deleting frees the chain.

use crate::drivers::sd_write::WErr;

pub const MAX_ENTRIES: usize = 128;
pub const MAX_EXTENTS: usize = 8192;
pub const PATH_MAX: usize = 160;

const SECTOR_SIZE: u32 = 4096;
const SECTOR_HEADER_WORDS: usize = 4;
const SECTOR_HEADER_BYTES: u32 = (SECTOR_HEADER_WORDS * 4) as u32;
const REC_HEADER_BYTES: usize = 24;
const MAX_RECORD_DATA: usize = 1024;
const MAX_AUX: usize = 32;
/// Worst-case record body rounded up to 4 bytes plus the commit word.
const MAX_REC_WORDS: usize =
    (REC_HEADER_BYTES + PATH_MAX + MAX_AUX + MAX_RECORD_DATA + 3) / 4 + 1;
const READ_WORDS: usize = 128; // 512 B stack staging for reads
const NO_SECTOR: u16 = u16::MAX;
const NO_EXTENT: u16 = u16::MAX;
const NO_ENTRY: u16 = u16::MAX;

const SECTOR_MAGIC: u32 = u32::from_le_bytes(*b"IFS1");
const SECTOR_VERSION: u32 = 1;
const REC_MAGIC: u32 = u32::from_le_bytes(*b"IFR1");
const COMMIT_MAGIC: u32 = u32::from_le_bytes(*b"IFC1");
const FNV_INIT: u32 = 0x811C_9DC5;

const ENTRY_USED: u8 = 1 << 0;
const ENTRY_DIR: u8 = 1 << 1;

const K_BEGIN: u8 = 1;
const K_DATA: u8 = 2;
const K_FINISH: u8 = 3;
const K_APPEND: u8 = 4;
const K_DELETE: u8 = 5;
const K_RENAME: u8 = 6;
const K_MKDIR: u8 = 7;

/// Raw flash operations, all relative to the filesystem partition start.
/// Offsets and lengths are always 4-byte aligned. `write_words` programs
/// already-erased flash (NOR semantics), `erase_sector` erases one 4 KiB
/// sector, and all returns report failure as `Err(())`.
pub trait FlashIo {
    fn capacity(&self) -> u32;
    fn read_words(&mut self, off: u32, out: &mut [u32]) -> Result<(), ()>;
    fn write_words(&mut self, off: u32, data: &[u32]) -> Result<(), ()>;
    fn erase_sector(&mut self, off: u32) -> Result<(), ()>;
}

/// Stable file handle: index into the in-RAM entry table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub id: FileId,
    pub is_dir: bool,
    pub size: u32,
}

/// Entry-table slot. The caller allocates `[Entry]` in PSRAM; contents
/// are initialized by [`InternalFs::new`]/mount.
#[derive(Clone, Copy)]
pub struct Entry {
    flags: u8,
    path_len: u16,
    first: u16,
    last: u16,
    size: u32,
    path: [u8; PATH_MAX],
}

const EMPTY_ENTRY: Entry = Entry {
    flags: 0,
    path_len: 0,
    first: NO_EXTENT,
    last: NO_EXTENT,
    size: 0,
    path: [0; PATH_MAX],
};

/// Extent descriptor: physical byte offset and length of one data run.
#[derive(Clone, Copy)]
pub struct Extent {
    off: u32,
    len: u16,
    next: u16,
}

const EMPTY_EXTENT: Extent = Extent {
    off: 0,
    len: 0,
    next: NO_EXTENT,
};

#[derive(Clone, Copy)]
struct Pending {
    path: [u8; PATH_MAX],
    path_len: u16,
    first: u16,
    last: u16,
    size: u32,
}

fn fnv1a32(mut h: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn sector_checksum(words: &[u32]) -> u32 {
    // SAFETY: words is a valid slice of initialized u32 words.
    let bytes = unsafe {
        core::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 4)
    };
    fnv1a32(FNV_INIT, bytes)
}

fn align4(v: usize) -> usize {
    (v + 3) & !3
}

/// Parse/normalize a path: `/` or `\` separators, empty and `.` skipped,
/// `..`, >8 components, empty/oversized components rejected. Output is
/// uppercase ASCII, components joined by `/` with no leading slash.
/// Returns the normalized length; `Err(BadPath)`/`Err(BadName)`.
fn normalize_path(path: &[u8], out: &mut [u8; PATH_MAX]) -> Result<usize, WErr> {
    let mut out_len = 0usize;
    let mut comps = 0usize;
    let mut i = 0usize;
    while i < path.len() {
        while i < path.len() && (path[i] == b'/' || path[i] == b'\\') {
            i += 1;
        }
        if i >= path.len() {
            break;
        }
        let start = i;
        while i < path.len() && path[i] != b'/' && path[i] != b'\\' {
            i += 1;
        }
        let comp = &path[start..i];
        if comp == b"." {
            continue;
        }
        if comp == b".." || comp.len() > 32 || comps >= 8 {
            return Err(WErr::BadPath);
        }
        if out_len > 0 {
            if out_len + 1 > PATH_MAX {
                return Err(WErr::BadPath);
            }
            out[out_len] = b'/';
            out_len += 1;
        }
        if out_len + comp.len() > PATH_MAX {
            return Err(WErr::BadPath);
        }
        for &c in comp {
            if !(0x21..=0x7E).contains(&c) {
                return Err(WErr::BadName);
            }
            out[out_len] = c.to_ascii_uppercase();
            out_len += 1;
        }
        comps += 1;
    }
    Ok(out_len)
}

fn normalize_single(path: &[u8]) -> Result<([u8; MAX_AUX], usize), WErr> {
    let mut full = [0u8; PATH_MAX];
    let n = normalize_path(path, &mut full)?;
    if n == 0 || full[..n].contains(&b'/') {
        return Err(WErr::BadPath);
    }
    if n > MAX_AUX {
        return Err(WErr::BadName);
    }
    let mut out = [0u8; MAX_AUX];
    out[..n].copy_from_slice(&full[..n]);
    Ok((out, n))
}

/// `(parent_len, comp_start)` for a normalized non-empty path.
fn split_parent(path: &[u8]) -> (usize, usize) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (i, i + 1),
        None => (0, 0),
    }
}

fn join_path(parent: &[u8], comp: &[u8], out: &mut [u8; PATH_MAX]) -> Result<usize, WErr> {
    let total = if parent.is_empty() {
        comp.len()
    } else {
        parent.len() + 1 + comp.len()
    };
    if total > PATH_MAX {
        return Err(WErr::BadPath);
    }
    let mut n = 0;
    out[..parent.len()].copy_from_slice(parent);
    n += parent.len();
    if !parent.is_empty() {
        out[n] = b'/';
        n += 1;
    }
    out[n..n + comp.len()].copy_from_slice(comp);
    n += comp.len();
    Ok(n)
}

fn is_descendant(path: &[u8], parent: &[u8]) -> bool {
    parent.is_empty() || (path.len() > parent.len() + 1
        && path.starts_with(parent)
        && path[parent.len()] == b'/')
}

fn is_direct_child(path: &[u8], parent: &[u8]) -> bool {
    if parent.is_empty() {
        return !path.is_empty() && !path.contains(&b'/');
    }
    if path.len() <= parent.len() + 1 || !path.starts_with(parent) || path[parent.len()] != b'/' {
        return false;
    }
    !path[parent.len() + 1..].contains(&b'/')
}

pub struct InternalFs<D: FlashIo> {
    dev: D,
    entries: &'static mut [Entry],
    extents: &'static mut [Extent],
    mounted: bool,
    active_sector: u16,
    write_off: u16,
    next_sector: u16,
    free_ext: u16,
    pending: Option<Pending>,
}

#[derive(Clone, Copy)]
struct RecordInfo {
    data_off: u32,
}

impl<D: FlashIo> InternalFs<D> {
    pub fn new(
        dev: D,
        entries: &'static mut [Entry],
        extents: &'static mut [Extent],
    ) -> Self {
        let mut fs = Self {
            dev,
            entries,
            extents,
            mounted: false,
            active_sector: NO_SECTOR,
            write_off: 0,
            next_sector: 0,
            free_ext: NO_EXTENT,
            pending: None,
        };
        fs.reset_index();
        fs
    }

    fn reset_index(&mut self) {
        for e in self.entries.iter_mut() {
            *e = EMPTY_ENTRY;
        }
        let n = self.extents.len().min(MAX_EXTENTS);
        for i in 0..n {
            self.extents[i] = Extent {
                off: 0,
                len: 0,
                next: if i + 1 < n {
                    (i + 1) as u16
                } else {
                    NO_EXTENT
                },
            };
        }
        for i in n..self.extents.len() {
            self.extents[i] = EMPTY_EXTENT;
        }
        self.free_ext = if n == 0 { NO_EXTENT } else { 0 };
        self.pending = None;
        self.active_sector = NO_SECTOR;
        self.write_off = 0;
        self.next_sector = 0;
    }

    pub fn is_mounted(&self) -> bool {
        self.mounted
    }

    pub fn capacity(&self) -> u32 {
        self.dev.capacity()
    }

    pub fn session_active(&self) -> bool {
        self.pending.is_some()
    }

    pub fn mount(&mut self) -> Result<(), WErr> {
        if self.mounted {
            return Ok(());
        }
        self.reset_index();
        self.scan()?;
        if let Some(p) = self.pending.take() {
            self.free_chain(p.first);
        }
        self.mounted = true;
        Ok(())
    }

    fn ensure_mounted(&mut self) -> Result<(), WErr> {
        if !self.mounted {
            self.mount()?;
        }
        Ok(())
    }

    fn find_slot(&self, path: &[u8]) -> Option<usize> {
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & ENTRY_USED != 0 && e.path[..e.path_len as usize] == *path {
                return Some(i);
            }
        }
        None
    }

    fn find_free_slot(&self) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.flags & ENTRY_USED == 0)
            .map(|(i, _)| i)
    }

    fn entry_is_dir(&self, slot: usize) -> bool {
        self.entries[slot].flags & ENTRY_DIR != 0
    }

    fn check_parent(&self, path: &[u8]) -> Result<(), WErr> {
        let (parent_len, _) = split_parent(path);
        if parent_len == 0 {
            return Ok(());
        }
        match self.find_slot(&path[..parent_len]) {
            Some(slot) if self.entry_is_dir(slot) => Ok(()),
            Some(_) => Err(WErr::NotDir),
            None => Err(WErr::NotFound),
        }
    }

    fn alloc_extent(&mut self, off: u32, len: u16) -> Result<u16, WErr> {
        let idx = self.free_ext;
        if idx == NO_EXTENT {
            return Err(WErr::NoSpace);
        }
        let i = idx as usize;
        if i >= self.extents.len() || i >= MAX_EXTENTS {
            return Err(WErr::NoSpace);
        }
        let next_free = self.extents[i].next;
        self.extents[i] = Extent {
            off,
            len,
            next: NO_EXTENT,
        };
        self.free_ext = next_free;
        Ok(idx)
    }

    fn free_chain(&mut self, mut first: u16) {
        let mut guard = 0usize;
        while first != NO_EXTENT && guard < MAX_EXTENTS {
            let i = first as usize;
            if i >= self.extents.len() {
                break;
            }
            let next = self.extents[i].next;
            self.extents[i].next = self.free_ext;
            self.free_ext = first;
            first = next;
            guard += 1;
        }
    }

    fn append_extent(&mut self, first: &mut u16, last: &mut u16, idx: u16) {
        if *last != NO_EXTENT {
            self.extents[*last as usize].next = idx;
        } else {
            *first = idx;
        }
        *last = idx;
    }

    fn read_partition_bytes(&mut self, off: u32, out: &mut [u8]) -> Result<(), WErr> {
        let mut done = 0usize;
        while done < out.len() {
            let abs = off
                .checked_add(done as u32)
                .ok_or(WErr::Io)?;
            let word_off = abs & !3;
            let skip = (abs & 3) as usize;
            let want = (out.len() - done).min(READ_WORDS * 4 - skip);
            let words = (skip + want + 3) / 4;
            let mut buf = [0u32; READ_WORDS];
            self.dev
                .read_words(word_off, &mut buf[..words])
                .map_err(|_| WErr::Io)?;
            // SAFETY: buf is READ_WORDS initialized words; bytes view <= buf size.
            let bytes = unsafe {
                core::slice::from_raw_parts(buf.as_ptr() as *const u8, words * 4)
            };
            out[done..done + want].copy_from_slice(&bytes[skip..skip + want]);
            done += want;
        }
        Ok(())
    }

    fn read_sector_header(&mut self, sector: u32) -> Result<[u32; SECTOR_HEADER_WORDS], WErr> {
        let mut w = [0u32; SECTOR_HEADER_WORDS];
        self.dev
            .read_words(sector * SECTOR_SIZE, &mut w)
            .map_err(|_| WErr::Io)?;
        Ok(w)
    }

    fn valid_sector_header(w: &[u32; SECTOR_HEADER_WORDS], sector: u32) -> bool {
        w[0] == SECTOR_MAGIC
            && w[1] == SECTOR_VERSION
            && w[2] == sector
            && w[3] == sector_checksum(&w[..3])
    }

    fn allocate_sector(&mut self) -> Result<(), WErr> {
        let total = self.dev.capacity() / SECTOR_SIZE;
        let sec = self.next_sector as u32;
        if sec >= total {
            return Err(WErr::NoSpace);
        }
        let off = sec * SECTOR_SIZE;
        self.dev.erase_sector(off).map_err(|_| WErr::Io)?;
        let mut hdr = [0u32; SECTOR_HEADER_WORDS];
        hdr[0] = SECTOR_MAGIC;
        hdr[1] = SECTOR_VERSION;
        hdr[2] = sec;
        hdr[3] = sector_checksum(&hdr[..3]);
        if self.dev.write_words(off, &hdr).is_err() {
            return Err(WErr::Io);
        }
        self.active_sector = sec as u16;
        self.write_off = SECTOR_HEADER_BYTES as u16;
        self.next_sector = self.next_sector.saturating_add(1);
        Ok(())
    }

    fn poison_active(&mut self) {
        self.active_sector = NO_SECTOR;
        self.write_off = 0;
    }

    fn write_record(
        &mut self,
        kind: u8,
        path: &[u8],
        aux: &[u8],
        data: &[u8],
    ) -> Result<RecordInfo, WErr> {
        if path.len() > PATH_MAX || aux.len() > MAX_AUX || data.len() > MAX_RECORD_DATA {
            return Err(WErr::NoSpace);
        }
        let body = REC_HEADER_BYTES + path.len() + aux.len() + data.len();
        let commit_rel = align4(body);
        let span = commit_rel + 4;
        if span > SECTOR_SIZE as usize - SECTOR_HEADER_BYTES as usize {
            return Err(WErr::NoSpace);
        }
        let total_bytes = self.dev.capacity();
        if total_bytes < SECTOR_SIZE {
            return Err(WErr::NoSpace);
        }
        if self.active_sector == NO_SECTOR
            || self.write_off as usize + span > SECTOR_SIZE as usize
        {
            self.allocate_sector()?;
        }
        let rec_off = self.active_sector as u32 * SECTOR_SIZE + self.write_off as u32;
        let commit_idx = commit_rel / 4;
        let mut buf = [0u32; MAX_REC_WORDS];
        {
            // SAFETY: buf has MAX_REC_WORDS words; byte view stays in bounds.
            let bytes = unsafe {
                core::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, MAX_REC_WORDS * 4)
            };
            put_u32(bytes, 0, REC_MAGIC);
            bytes[4] = kind;
            bytes[5] = 0;
            put_u16(bytes, 6, 0); // sid
            put_u16(bytes, 8, path.len() as u16);
            put_u16(bytes, 10, aux.len() as u16);
            put_u16(bytes, 12, data.len() as u16);
            let p = REC_HEADER_BYTES;
            bytes[p..p + path.len()].copy_from_slice(path);
            let a = p + path.len();
            bytes[a..a + aux.len()].copy_from_slice(aux);
            let d = a + aux.len();
            bytes[d..d + data.len()].copy_from_slice(data);
        }
        // The commit word shares `buf` (a stack/DRAM array filled from
        // runtime data). A separate `&[COMMIT_MAGIC]` slice is a
        // compile-time constant the linker may place in flash `.rodata`,
        // which esp-hal `Flash::write` rejects (buffer must be in DRAM).
        buf[commit_idx] = COMMIT_MAGIC;
        if self.dev.write_words(rec_off, &buf[..commit_idx]).is_err() {
            self.poison_active();
            return Err(WErr::Io);
        }
        if self
            .dev
            .write_words(rec_off + commit_rel as u32, &buf[commit_idx..commit_idx + 1])
            .is_err()
        {
            self.poison_active();
            return Err(WErr::Io);
        }
        self.write_off = (self.write_off as usize + span) as u16;
        Ok(RecordInfo {
            data_off: rec_off + (REC_HEADER_BYTES + path.len() + aux.len()) as u32,
        })
    }

    fn scan(&mut self) -> Result<(), WErr> {
        let total_sectors = self.dev.capacity() / SECTOR_SIZE;
        let mut sector = 0u32;
        // (sector index, next free offset, ended with a torn tail)
        let mut last_scanned: Option<(u32, u16, bool)> = None;
        while sector < total_sectors {
            let hdr = self.read_sector_header(sector)?;
            if !Self::valid_sector_header(&hdr, sector) {
                break;
            }
            let base = sector * SECTOR_SIZE;
            let mut rel = SECTOR_HEADER_BYTES;
            let mut torn = false;
            loop {
                if rel as usize + REC_HEADER_BYTES + 4 > SECTOR_SIZE as usize {
                    break;
                }
                let mut hw = [0u32; 6];
                self.dev
                    .read_words(base + rel, &mut hw)
                    .map_err(|_| WErr::Io)?;
                let hb = unsafe {
                    core::slice::from_raw_parts(hw.as_ptr() as *const u8, REC_HEADER_BYTES)
                };
                let magic = read_u32(hb, 0);
                if magic != REC_MAGIC {
                    // An erased tail is a clean end of sector; any
                    // other value is a torn header write.
                    if magic != 0xFFFF_FFFF {
                        torn = true;
                    }
                    break;
                }
                let kind = hb[4];
                let path_len = read_u16(hb, 8) as usize;
                let aux_len = read_u16(hb, 10) as usize;
                let data_len = read_u16(hb, 12) as usize;
                if path_len > PATH_MAX || aux_len > MAX_AUX || data_len > MAX_RECORD_DATA {
                    torn = true;
                    break;
                }
                let body = REC_HEADER_BYTES + path_len + aux_len + data_len;
                let commit_rel = align4(body);
                if rel as usize + commit_rel + 4 > SECTOR_SIZE as usize {
                    torn = true;
                    break;
                }
                let mut commit = [0u32; 1];
                self.dev
                    .read_words(base + rel + commit_rel as u32, &mut commit)
                    .map_err(|_| WErr::Io)?;
                if commit[0] != COMMIT_MAGIC {
                    torn = true;
                    break;
                }
                let mut path = [0u8; PATH_MAX];
                let mut aux = [0u8; MAX_AUX];
                if path_len > 0 {
                    self.read_partition_bytes(base + rel + REC_HEADER_BYTES as u32, &mut path[..path_len])?;
                }
                if aux_len > 0 {
                    self.read_partition_bytes(
                        base + rel + REC_HEADER_BYTES as u32 + path_len as u32,
                        &mut aux[..aux_len],
                    )?;
                }
                let data_off = base + rel + (REC_HEADER_BYTES + path_len + aux_len) as u32;
                self.apply_record(kind, &path[..path_len], &aux[..aux_len], data_off, data_len)?;
                rel += (commit_rel + 4) as u32;
            }
            // Keep scanning: a torn tail only invalidates the rest of
            // this sector. Valid later sectors (e.g. the fresh sector
            // allocated after a failed record write) still belong to
            // the log and must be replayed.
            last_scanned = Some((sector, rel as u16, torn));
            sector += 1;
        }
        self.active_sector = NO_SECTOR;
        self.write_off = 0;
        match last_scanned {
            Some((sec, rel, torn))
                if !torn
                    && rel as usize + REC_HEADER_BYTES + 4 <= SECTOR_SIZE as usize =>
            {
                self.active_sector = sec as u16;
                self.write_off = rel;
                self.next_sector = sec as u16 + 1;
            }
            Some((sec, _, _)) => {
                self.next_sector = sec as u16 + 1;
            }
            None => {
                self.next_sector = 0;
            }
        }
        Ok(())
    }

    fn apply_record(
        &mut self,
        kind: u8,
        path: &[u8],
        aux: &[u8],
        data_off: u32,
        data_len: usize,
    ) -> Result<(), WErr> {
        match kind {
            K_BEGIN => {
                if path.is_empty() || path.len() > PATH_MAX {
                    return Err(WErr::BadPath);
                }
                if let Some(p) = self.pending.take() {
                    self.free_chain(p.first);
                }
                let mut p = Pending {
                    path: [0; PATH_MAX],
                    path_len: path.len() as u16,
                    first: NO_EXTENT,
                    last: NO_EXTENT,
                    size: 0,
                };
                p.path[..path.len()].copy_from_slice(path);
                self.pending = Some(p);
            }
            K_DATA => {
                if data_len > 0 {
                    let Some(mut p) = self.pending else {
                        return Ok(());
                    };
                    let idx = self.alloc_extent(data_off, data_len as u16)?;
                    let mut first = p.first;
                    let mut last = p.last;
                    self.append_extent(&mut first, &mut last, idx);
                    p.first = first;
                    p.last = last;
                    p.size = p
                        .size
                        .checked_add(data_len as u32)
                        .ok_or(WErr::NoSpace)?;
                    self.pending = Some(p);
                }
            }
            K_FINISH => {
                if let Some(p) = self.pending.take() {
                    let path = &p.path[..p.path_len as usize];
                    if path.is_empty() {
                        self.free_chain(p.first);
                        return Ok(());
                    }
                    if self.find_slot(path).map(|s| self.entry_is_dir(s)).unwrap_or(false) {
                        self.free_chain(p.first);
                        return Ok(());
                    }
                    self.commit_entry(path, p.first, p.last, p.size)?;
                }
            }
            K_APPEND => {
                self.apply_append(path, data_off, data_len as u16)?;
            }
            K_DELETE => {
                if let Some(slot) = self.find_slot(path) {
                    let first = self.entries[slot].first;
                    self.entries[slot] = EMPTY_ENTRY;
                    self.free_chain(first);
                }
            }
            K_RENAME => {
                if path.is_empty() || aux.is_empty() || aux.len() > MAX_AUX {
                    return Ok(());
                }
                let mut parent = [0u8; PATH_MAX];
                let (parent_len, _) = split_parent(path);
                parent[..parent_len].copy_from_slice(&path[..parent_len]);
                let mut new_path = [0u8; PATH_MAX];
                let new_len = join_path(&parent[..parent_len], aux, &mut new_path)?;
                self.apply_rename(path, &new_path[..new_len])?;
            }
            K_MKDIR => {
                self.apply_mkdir(path)?;
            }
            _ => return Err(WErr::BadPath),
        }
        Ok(())
    }

    fn commit_entry(
        &mut self,
        path: &[u8],
        first: u16,
        last: u16,
        size: u32,
    ) -> Result<(), WErr> {
        let slot = match self.find_slot(path) {
            Some(i) => {
                if self.entry_is_dir(i) {
                    self.free_chain(first);
                    return Err(WErr::IsDir);
                }
                let old = self.entries[i].first;
                self.free_chain(old);
                i
            }
            None => self.find_free_slot().ok_or(WErr::NoSpace)?,
        };
        self.entries[slot] = Entry {
            flags: ENTRY_USED,
            path_len: path.len() as u16,
            first,
            last,
            size,
            path: {
                let mut p = [0u8; PATH_MAX];
                p[..path.len()].copy_from_slice(path);
                p
            },
        };
        Ok(())
    }

    fn apply_append(&mut self, path: &[u8], data_off: u32, data_len: u16) -> Result<(), WErr> {
        if path.is_empty() || path.len() > PATH_MAX {
            return Err(WErr::BadPath);
        }
        let existing = self.find_slot(path);
        if let Some(slot) = existing {
            if self.entry_is_dir(slot) {
                return Err(WErr::IsDir);
            }
        } else {
            self.check_parent(path)?;
        }
        let new_size = if let Some(slot) = existing {
            self.entries[slot]
                .size
                .checked_add(data_len as u32)
                .ok_or(WErr::NoSpace)?
        } else {
            data_len as u32
        };
        let ext = if data_len > 0 {
            Some(self.alloc_extent(data_off, data_len)?)
        } else {
            None
        };
        let slot = match existing {
            Some(s) => s,
            None => self.find_free_slot().ok_or(WErr::NoSpace)?,
        };
        if existing.is_none() {
            let mut p = [0u8; PATH_MAX];
            p[..path.len()].copy_from_slice(path);
            self.entries[slot] = Entry {
                flags: ENTRY_USED,
                path_len: path.len() as u16,
                first: NO_EXTENT,
                last: NO_EXTENT,
                size: 0,
                path: p,
            };
        }
        if let Some(ext) = ext {
            let mut first = self.entries[slot].first;
            let mut last = self.entries[slot].last;
            self.append_extent(&mut first, &mut last, ext);
            self.entries[slot].first = first;
            self.entries[slot].last = last;
            self.entries[slot].size = new_size;
        }
        Ok(())
    }

    fn apply_rename(&mut self, old_path: &[u8], new_path: &[u8]) -> Result<(), WErr> {
        // Preflight all path-length constraints before mutating anything.
        for e in self.entries.iter() {
            if e.flags & ENTRY_USED == 0 {
                continue;
            }
            let p = &e.path[..e.path_len as usize];
            if p == old_path || is_descendant(p, old_path) {
                let suffix_len = p.len() - old_path.len();
                if new_path.len() + suffix_len > PATH_MAX {
                    return Err(WErr::BadPath);
                }
            }
        }
        for e in self.entries.iter_mut() {
            if e.flags & ENTRY_USED == 0 {
                continue;
            }
            let plen = e.path_len as usize;
            let mut buf = [0u8; PATH_MAX];
            buf[..plen].copy_from_slice(&e.path[..plen]);
            if &buf[..plen] == old_path {
                e.path[..new_path.len()].copy_from_slice(new_path);
                e.path_len = new_path.len() as u16;
            } else if is_descendant(&buf[..plen], old_path) {
                let rest = &buf[old_path.len()..plen]; // starts with '/'
                let total = new_path.len() + rest.len();
                e.path[..new_path.len()].copy_from_slice(new_path);
                e.path[new_path.len()..total].copy_from_slice(rest);
                e.path_len = total as u16;
            }
        }
        Ok(())
    }

    fn apply_mkdir(&mut self, path: &[u8]) -> Result<(), WErr> {
        if path.is_empty() || path.len() > PATH_MAX {
            return Err(WErr::BadPath);
        }
        if self.find_slot(path).is_some() {
            return Err(WErr::Exists);
        }
        self.check_parent(path)?;
        let slot = self.find_free_slot().ok_or(WErr::NoSpace)?;
        let mut p = [0u8; PATH_MAX];
        p[..path.len()].copy_from_slice(path);
        self.entries[slot] = Entry {
            flags: ENTRY_USED | ENTRY_DIR,
            path_len: path.len() as u16,
            first: NO_EXTENT,
            last: NO_EXTENT,
            size: 0,
            path: p,
        };
        Ok(())
    }

    fn normalize_nonempty(
        &self,
        path: &[u8],
        out: &mut [u8; PATH_MAX],
    ) -> Result<usize, WErr> {
        let n = normalize_path(path, out)?;
        if n == 0 {
            return Err(WErr::BadPath);
        }
        Ok(n)
    }

    pub fn resolve(&mut self, path: &[u8]) -> Result<FileStat, WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let slot = self.find_slot(&norm[..n]).ok_or(WErr::NotFound)?;
        let e = self.entries[slot];
        Ok(FileStat {
            id: FileId(slot as u16),
            is_dir: e.flags & ENTRY_DIR != 0,
            size: e.size,
        })
    }

    pub fn stat_id(&mut self, id: FileId) -> Result<FileStat, WErr> {
        self.ensure_mounted()?;
        let i = id.0 as usize;
        if i >= self.entries.len() || self.entries[i].flags & ENTRY_USED == 0 {
            return Err(WErr::NotFound);
        }
        let e = self.entries[i];
        Ok(FileStat {
            id,
            is_dir: e.flags & ENTRY_DIR != 0,
            size: e.size,
        })
    }

    pub fn list_dir(
        &mut self,
        path: &[u8],
        cb: &mut dyn FnMut(&[u8], bool, u32) -> bool,
    ) -> Result<(), WErr> {
        self.list_dir_files(path, &mut |name, stat| cb(name, stat.is_dir, stat.size))
    }

    /// Detailed directory listing: callback receives the child name and
    /// its stable [`FileStat`] (including the entry [`FileId`]) so
    /// higher layers can store a unified file handle without a second
    /// resolve pass.
    pub fn list_dir_files(
        &mut self,
        path: &[u8],
        cb: &mut dyn FnMut(&[u8], FileStat) -> bool,
    ) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = normalize_path(path, &mut norm)?;
        let dir = &norm[..n];
        if !dir.is_empty() {
            let slot = self.find_slot(dir).ok_or(WErr::NotFound)?;
            if !self.entry_is_dir(slot) {
                return Err(WErr::NotDir);
            }
        }
        let prefix_len = if dir.is_empty() { 0 } else { dir.len() + 1 };
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.flags & ENTRY_USED == 0 {
                continue;
            }
            let plen = e.path_len as usize;
            let p = &e.path[..plen];
            if !is_direct_child(p, dir) {
                continue;
            }
            let child = &p[prefix_len..];
            let stat = FileStat {
                id: FileId(i as u16),
                is_dir: e.flags & ENTRY_DIR != 0,
                size: e.size,
            };
            if !cb(child, stat) {
                break;
            }
        }
        Ok(())
    }

    pub fn read_at(&mut self, id: FileId, off: u32, out: &mut [u8]) -> Result<usize, WErr> {
        self.ensure_mounted()?;
        let i = id.0 as usize;
        if i >= self.entries.len() || self.entries[i].flags & ENTRY_USED == 0 {
            return Err(WErr::NotFound);
        }
        let e = self.entries[i];
        if e.flags & ENTRY_DIR != 0 {
            return Err(WErr::IsDir);
        }
        if off >= e.size || out.is_empty() {
            return Ok(0);
        }
        let mut skip = off;
        let mut idx = e.first;
        let mut written = 0usize;
        let mut guard = 0usize;
        while idx != NO_EXTENT && written < out.len() && guard < MAX_EXTENTS {
            let ei = idx as usize;
            if ei >= self.extents.len() {
                return Err(WErr::BadChain);
            }
            let ext = self.extents[ei];
            guard += 1;
            if skip >= ext.len as u32 {
                skip -= ext.len as u32;
                idx = ext.next;
                continue;
            }
            let avail = ext.len as u32 - skip;
            let want = avail.min((out.len() - written) as u32) as usize;
            self.read_partition_bytes(ext.off + skip, &mut out[written..written + want])?;
            written += want;
            skip = 0;
            idx = ext.next;
        }
        Ok(written)
    }

    pub fn begin_write(&mut self, path: &[u8]) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let p = &norm[..n];
        self.check_parent(p)?;
        match self.find_slot(p) {
            Some(slot) if self.entry_is_dir(slot) => return Err(WErr::IsDir),
            Some(_) => {}
            None => {
                if self.find_free_slot().is_none() {
                    return Err(WErr::NoSpace);
                }
            }
        }
        if let Some(old) = self.pending.take() {
            self.free_chain(old.first);
        }
        self.write_record(K_BEGIN, p, &[], &[])?;
        let mut pend = Pending {
            path: [0; PATH_MAX],
            path_len: n as u16,
            first: NO_EXTENT,
            last: NO_EXTENT,
            size: 0,
        };
        pend.path[..n].copy_from_slice(p);
        self.pending = Some(pend);
        Ok(())
    }

    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), WErr> {
        self.ensure_mounted()?;
        if self.pending.is_none() {
            return Err(WErr::BadPath);
        }
        let mut rest = data;
        while !rest.is_empty() {
            let take = rest.len().min(MAX_RECORD_DATA);
            let chunk = &rest[..take];
            let info = self.write_record(K_DATA, &[], &[], chunk)?;
            let mut p = self.pending.ok_or(WErr::BadPath)?;
            let new_size = p
                .size
                .checked_add(take as u32)
                .ok_or(WErr::NoSpace)?;
            let idx = self.alloc_extent(info.data_off, take as u16)?;
            let mut first = p.first;
            let mut last = p.last;
            self.append_extent(&mut first, &mut last, idx);
            p.first = first;
            p.last = last;
            p.size = new_size;
            self.pending = Some(p);
            rest = &rest[take..];
        }
        Ok(())
    }

    pub fn finish_write(&mut self) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let p = self.pending.ok_or(WErr::BadPath)?;
        let path = &p.path[..p.path_len as usize];
        if let Some(slot) = self.find_slot(path) {
            if self.entry_is_dir(slot) {
                return Err(WErr::IsDir);
            }
        } else if self.find_free_slot().is_none() {
            return Err(WErr::NoSpace);
        }
        self.write_record(K_FINISH, &[], &[], &[])?;
        self.pending = None;
        self.commit_entry(path, p.first, p.last, p.size)
    }

    pub fn abort_write(&mut self) -> Result<(), WErr> {
        self.ensure_mounted()?;
        if let Some(p) = self.pending.take() {
            self.free_chain(p.first);
        }
        Ok(())
    }

    pub fn append_write(&mut self, path: &[u8], data: &[u8]) -> Result<u32, WErr> {
        self.ensure_mounted()?;
        if self.pending.is_some() {
            return Err(WErr::BadPath);
        }
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let p = &norm[..n];
        match self.find_slot(p) {
            Some(slot) if self.entry_is_dir(slot) => return Err(WErr::IsDir),
            Some(_) => {}
            None => {
                self.check_parent(p)?;
                if self.find_free_slot().is_none() {
                    return Err(WErr::NoSpace);
                }
            }
        }
        if data.is_empty() {
            let info = self.write_record(K_APPEND, p, &[], &[])?;
            let _ = info;
            self.apply_append(p, 0, 0)?;
            return Ok(0);
        }
        let mut rest = data;
        while !rest.is_empty() {
            let take = rest.len().min(MAX_RECORD_DATA);
            let chunk = &rest[..take];
            let info = self.write_record(K_APPEND, p, &[], chunk)?;
            self.apply_append(p, info.data_off, take as u16)?;
            rest = &rest[take..];
        }
        Ok(data.len() as u32)
    }

    pub fn delete(&mut self, path: &[u8]) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let p = &norm[..n];
        let slot = self.find_slot(p).ok_or(WErr::NotFound)?;
        if self.entry_is_dir(slot) {
            for e in self.entries.iter() {
                if e.flags & ENTRY_USED != 0 && is_descendant(&e.path[..e.path_len as usize], p) {
                    return Err(WErr::NotEmpty);
                }
            }
        }
        self.write_record(K_DELETE, p, &[], &[])?;
        let first = self.entries[slot].first;
        self.entries[slot] = EMPTY_ENTRY;
        self.free_chain(first);
        Ok(())
    }

    pub fn rename(&mut self, path: &[u8], new_comp: &[u8]) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let old = &norm[..n];
        if self.find_slot(old).is_none() {
            return Err(WErr::NotFound);
        }
        let (comp, clen) = normalize_single(new_comp)?;
        let (parent_len, _) = split_parent(old);
        let mut new_path = [0u8; PATH_MAX];
        let new_len = join_path(&old[..parent_len], &comp[..clen], &mut new_path)?;
        if new_path[..new_len] == *old || self.find_slot(&new_path[..new_len]).is_some() {
            return Err(WErr::Exists);
        }
        // Preflight path lengths (apply_rename repeats the check, but
        // do it before logging the record).
        for e in self.entries.iter() {
            if e.flags & ENTRY_USED == 0 {
                continue;
            }
            let p = &e.path[..e.path_len as usize];
            if p == old || is_descendant(p, old) {
                if new_len + (p.len() - old.len()) > PATH_MAX {
                    return Err(WErr::BadPath);
                }
            }
        }
        self.write_record(K_RENAME, old, &comp[..clen], &[])?;
        self.apply_rename(old, &new_path[..new_len])
    }

    pub fn mkdir(&mut self, path: &[u8]) -> Result<(), WErr> {
        self.ensure_mounted()?;
        let mut norm = [0u8; PATH_MAX];
        let n = self.normalize_nonempty(path, &mut norm)?;
        let p = &norm[..n];
        if self.find_slot(p).is_some() {
            return Err(WErr::Exists);
        }
        self.check_parent(p)?;
        if self.find_free_slot().is_none() {
            return Err(WErr::NoSpace);
        }
        self.write_record(K_MKDIR, p, &[], &[])?;
        self.apply_mkdir(p)
    }
}

// Keep these referenced so host builds do not warn about unused constants
// when assertions are compiled out in firmware.
const _: () = {
    assert!(MAX_REC_WORDS * 4 >= REC_HEADER_BYTES + PATH_MAX + MAX_AUX + MAX_RECORD_DATA + 4);
    assert!(MAX_ENTRIES <= NO_ENTRY as usize);
    assert!(MAX_EXTENTS < NO_EXTENT as usize);
    assert!(SECTOR_HEADER_BYTES as usize == SECTOR_HEADER_WORDS * 4);
};
