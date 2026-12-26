//! FAT32/exFAT write layer over a 512-byte block device — the
//! mutating counterpart of `sd_fs` (read-only). Pure logic driven
//! through [`BlockDev`]; no esp-hal dependency.
//!
//! Format branches mirror `sd_fs`: one normalized parameter set
//! (parsed again by [`SdWriter::open`], cheap) plus per-format
//! allocation (FAT32 FAT chains / exFAT allocation bitmap) and
//! directory-entry encoding. Names for created entries must be
//! 8.3-convertible ASCII (validated, upper-cased; short entries
//! only on FAT32, UTF-16 name entry on exFAT). Lookup of existing
//! entries compares case-insensitively against the same normalized
//! display names the read layer reports (LFN included), so files
//! the reader can list can also be read/deleted/renamed here.
//!
//! Safety model: overwrites allocate a fresh chain and only swing
//! the directory entry to it at finish (a failed upload leaves the
//! old file intact); power loss mid-upload can leak clusters (the
//! placeholder entry stays zero-length) but never corrupt other
//! files. Free-space bookkeeping (FAT32 FSInfo, exFAT
//! PercentInUse) is committed at the end of each mutating op.

extern crate alloc;

use alloc::boxed::Box;

use crate::drivers::sd_fs::{BlockDev, FsErr};

/// Error codes (stable discriminants; the remote-API executor maps
/// them to JSON strings 1:1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum WErr {
    Io = 1,
    NotFs = 2,
    Unsupported = 3,
    NotFound = 4,
    Exists = 5,
    BadPath = 6,
    BadName = 7,
    IsDir = 8,
    NotDir = 9,
    NoSpace = 10,
    BadChain = 11,
    NotMount = 12,
    NotEmpty = 13,
}

impl From<FsErr> for WErr {
    fn from(e: FsErr) -> Self {
        match e {
            FsErr::Io => WErr::Io,
            FsErr::NotFs => WErr::NotFs,
            FsErr::Unsupported => WErr::Unsupported,
            FsErr::BadChain => WErr::BadChain,
        }
    }
}

pub type WResult<T> = Result<T, WErr>;

#[inline]
fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
#[inline]
fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
#[inline]
fn u64le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}
#[inline]
fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
#[inline]
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Normalized byte from a UTF-16LE unit (mirrors `sd_fs::norm_unit`
/// so lookups compare equal to reader-reported names).
#[inline]
fn norm_unit(u: u16) -> u8 {
    match u {
        0x61..=0x7A => (u - 0x20) as u8,
        0x20..=0x7E => u as u8,
        _ => b'?',
    }
}

/// One directory entry location: 32-byte slot inside a directory
/// cluster chain (`group` = entry-group length, exFAT).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
    pub cluster: u32,
    pub sector_in_cluster: u32,
    pub entry: u32,
    pub group: u32,
}

/// A located file/directory (normalized display name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: [u8; 32],
    pub name_len: u8,
    pub is_dir: bool,
    pub attr: u16,
    pub first_cluster: u32,
    pub size: u64,
    pub contiguous: bool,
    pub loc: Loc,
    /// FAT32: start of this entry's LFN run (delete/rename target).
    pub lfn_loc: Option<Loc>,
}

/// Directory reference for scans/writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirRef {
    pub first: u32,
    pub contiguous: bool,
    pub size: u64,
}

const EOC32: u32 = 0x0FFF_FFFF;

struct Session {
    loc: Loc,
    lfn_loc: Option<Loc>,
    dir: DirRef,
    replace: bool,
    old_first: u32,
    old_size: u64,
    old_contiguous: bool,
    name_disp: [u8; 32],
    name_len: u8,
    is_exfat_name: bool,
    first_cluster: u32,
    tail_cluster: u32,
    sector_in_cluster: u32,
    sector_buf: [u8; 512],
    sector_used: usize,
    written: u64,
}

/// Parsed volume parameters + write state. Construct via
/// [`SdWriter::open`] (reads the boot sector like `Fs::mount`).
pub struct SdWriter {
    is_exfat: bool,
    vol_lba: u32,
    spc: u32,
    nfats: u32,
    fat_lba: u32,
    fat_sectors: u32,
    data_lba: u32,
    root_cluster: u32,
    total_clusters: u32,
    fsinfo_sector: u32,
    bitmap_first: u32,
    hint: u32,
    free_delta: i32,
    now_date: u16,
    now_time: u16,
    sector: Box<[u8; 512]>,
    fat_cache: Box<[u8; 512]>,
    fat_cache_lba: u32,
    fat_cache_valid: bool,
    fat_cache_dirty: bool,
    bm_cache: Box<[u8; 512]>,
    bm_cache_lba: u32,
    bm_cache_valid: bool,
    bm_cache_dirty: bool,
    session: Option<Session>,
}

impl SdWriter {
    pub fn new() -> Self {
        Self {
            is_exfat: false,
            vol_lba: 0,
            spc: 0,
            nfats: 0,
            fat_lba: 0,
            fat_sectors: 0,
            data_lba: 0,
            root_cluster: 0,
            total_clusters: 0,
            fsinfo_sector: 0,
            bitmap_first: 0,
            hint: 2,
            free_delta: 0,
            now_date: 0,
            now_time: 0,
            sector: Box::new([0u8; 512]),
            fat_cache: Box::new([0u8; 512]),
            fat_cache_lba: 0,
            fat_cache_valid: false,
            fat_cache_dirty: false,
            bm_cache: Box::new([0u8; 512]),
            bm_cache_lba: 0,
            bm_cache_valid: false,
            bm_cache_dirty: false,
            session: None,
        }
    }

    /// Set the DOS date/time stamped into written entries.
    pub fn set_now(&mut self, date: u16, time: u16) {
        self.now_date = date;
        self.now_time = time;
    }

    pub fn is_exfat(&self) -> bool {
        self.is_exfat
    }

    /// Whether a begin_write session is currently open (single
    /// writer: appends must not interleave with an upload session).
    pub fn session_active(&self) -> bool {
        self.session.is_some()
    }

    pub fn root(&self) -> DirRef {
        DirRef {
            first: self.root_cluster,
            contiguous: false,
            size: u64::MAX,
        }
    }

    fn cluster_ok(&self, c: u32) -> bool {
        c >= 2 && c < self.total_clusters.checked_add(2).unwrap_or(u32::MAX)
    }

    fn cluster_bytes(&self) -> u64 {
        self.spc as u64 * 512
    }

    fn cluster_lba(&self, c: u32) -> WResult<u32> {
        if !self.cluster_ok(c) || self.spc == 0 {
            return Err(WErr::BadChain);
        }
        let lba = (self.data_lba as u64)
            .checked_add((c as u64 - 2) * self.spc as u64)
            .ok_or(WErr::BadChain)?;
        u32::try_from(lba).map_err(|_| WErr::BadChain)
    }

    /// Parse the volume boot sector (LBA0 superfloppy or first MBR
    /// partition), including write-only extras `Fs` does not keep:
    /// FAT count/length, FSInfo sector, exFAT allocation bitmap.
    pub fn open(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        self.session = None;
        self.fat_cache_valid = false;
        self.bm_cache_valid = false;
        self.free_delta = 0;
        self.hint = 2;
        dev.read_sector(0, &mut self.sector)?;
        let is_fat32 = u16le(&self.sector[..], 11) == 512
            && self.sector[82..90] != *b"EXFAT   "
            && u16le(&self.sector[..], 14) != 0;
        let is_exfat = &self.sector[3..11] == b"EXFAT   ";
        let (vol_lba, exfat) = if is_exfat {
            (0, true)
        } else if is_fat32 {
            (0, false)
        } else {
            let part_lba = u32le(&self.sector[..], 446 + 8);
            if part_lba == 0 {
                return Err(WErr::NotFs);
            }
            dev.read_sector(part_lba, &mut self.sector)?;
            if &self.sector[3..11] == b"EXFAT   " {
                (part_lba, true)
            } else if u16le(&self.sector[..], 11) == 512 && u16le(&self.sector[..], 14) != 0 {
                (part_lba, false)
            } else {
                return Err(WErr::NotFs);
            }
        };
        self.vol_lba = vol_lba;
        self.is_exfat = exfat;
        if exfat {
            self.open_exfat(dev)?;
        } else {
            self.open_fat32(dev)?;
        }
        Ok(())
    }

    fn open_exfat(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        let vol: [u8; 512] = *self.sector;
        let bps_shift = u32::from(vol[108]);
        if bps_shift >= 31 || (1u32 << bps_shift) != 512 {
            return Err(WErr::Unsupported);
        }
        let spc_shift = vol[109];
        if spc_shift >= 31 {
            return Err(WErr::Unsupported);
        }
        self.spc = 1u32 << spc_shift;
        let fat_offset = u32le(&vol, 80);
        let fat_length = u32le(&vol, 84);
        let heap_offset = u32le(&vol, 88);
        let clusters = u32le(&vol, 92);
        let root = u32le(&vol, 96);
        let nfats = u32::from(vol[110]);
        if nfats == 0 || clusters == 0 || root < 2 || root >= clusters.saturating_add(2) {
            return Err(WErr::Unsupported);
        }
        self.fat_lba = self.vol_lba.checked_add(fat_offset).ok_or(WErr::Unsupported)?;
        self.fat_sectors = fat_length;
        self.data_lba = self.vol_lba.checked_add(heap_offset).ok_or(WErr::Unsupported)?;
        self.nfats = nfats;
        self.root_cluster = root;
        self.total_clusters = clusters;
        self.fsinfo_sector = 0;
        // Allocation bitmap entry (type 0x81) sits near the head of
        // the root directory: scan the first root sector chain-wise.
        let first_lba = self.cluster_lba(root)?;
        dev.read_sector(first_lba, &mut self.sector)?;
        let mut found = 0u32;
        for i in 0..16 {
            let e = &self.sector[i * 32..i * 32 + 32];
            if e[0] == 0x81 {
                found = u32le(e, 4);
                break;
            }
            if e[0] == 0x00 {
                break;
            }
        }
        if !self.cluster_ok(found) {
            return Err(WErr::Unsupported);
        }
        self.bitmap_first = found;
        Ok(())
    }

    fn open_fat32(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        let vol: [u8; 512] = *self.sector;
        let spc_b = vol[13];
        if spc_b == 0 || !spc_b.is_power_of_two() {
            return Err(WErr::Unsupported);
        }
        let reserved = u32::from(u16le(&vol, 14));
        let nfats = u32::from(vol[16]);
        let fat_size = u32le(&vol, 36);
        let root_cluster = u32le(&vol, 44);
        let fsinfo = u32::from(u16le(&vol, 48));
        if nfats == 0 || fat_size == 0 || root_cluster < 2 {
            return Err(WErr::Unsupported);
        }
        self.spc = u32::from(spc_b);
        self.fat_lba = self.vol_lba.checked_add(reserved).ok_or(WErr::Unsupported)?;
        self.fat_sectors = fat_size;
        self.nfats = nfats;
        self.root_cluster = root_cluster;
        self.fsinfo_sector = fsinfo;
        let data_lba = self
            .fat_lba
            .checked_add(fat_size.checked_mul(nfats).ok_or(WErr::Unsupported)?)
            .ok_or(WErr::Unsupported)?;
        self.data_lba = data_lba;
        // Total data sectors from BPB (32-bit total at 32; cards here
        // are >65535 sectors, but stay defensive).
        let total32 = u32le(&vol, 32);
        let total16 = u32::from(u16le(&vol, 19));
        let total_sectors = if total32 != 0 { total32 } else { total16 };
        if total_sectors == 0 {
            return Err(WErr::Unsupported);
        }
        let data_sectors = total_sectors
            .saturating_sub(reserved + fat_size * nfats);
        self.total_clusters = data_sectors / self.spc;
        if self.total_clusters == 0 || root_cluster >= self.total_clusters + 2 {
            return Err(WErr::Unsupported);
        }
        // FSInfo next-free hint (offset 492) when plausible.
        if fsinfo != 0 && fsinfo <= 16 {
            let lba = self.vol_lba + fsinfo;
            if dev.read_sector(lba, &mut self.sector).is_ok()
                && u32le(&self.sector[..], 0) == 0x4161_5252
                && u32le(&self.sector[..], 484) == 0x6141_7272
            {
                let next_free = u32le(&self.sector[..], 492);
                if next_free >= 2 && next_free < self.total_clusters + 2 {
                    self.hint = next_free;
                }
            }
        }
        Ok(())
    }

    // --- FAT sector cache (dirty write-back, flush on switch) ---

    fn flush_fat(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        if self.fat_cache_valid && self.fat_cache_dirty {
            let lba = self.fat_cache_lba;
            let buf = *self.fat_cache;
            dev.write_sector(lba, &buf)?;
        }
        self.fat_cache_dirty = false;
        Ok(())
    }

    fn fat_sector(&mut self, dev: &mut impl BlockDev, lba: u32) -> WResult<()> {
        if self.fat_cache_valid && self.fat_cache_lba == lba {
            return Ok(());
        }
        self.flush_fat(dev)?;
        dev.read_sector(lba, &mut self.fat_cache)?;
        self.fat_cache_lba = lba;
        self.fat_cache_valid = true;
        self.fat_cache_dirty = false;
        Ok(())
    }

    fn fat_get(&mut self, dev: &mut impl BlockDev, c: u32) -> WResult<u32> {
        if !self.cluster_ok(c) {
            return Err(WErr::BadChain);
        }
        let byte = c as u64 * 4;
        let lba = self
            .fat_lba
            .checked_add((byte / 512) as u32)
            .ok_or(WErr::BadChain)?;
        self.fat_sector(dev, lba)?;
        let off = (byte % 512) as usize;
        let raw = u32le(&self.fat_cache[..], off);
        Ok(if self.is_exfat { raw } else { raw & 0x0FFF_FFFF })
    }

    fn fat_set(&mut self, dev: &mut impl BlockDev, c: u32, val: u32) -> WResult<()> {
        if !self.cluster_ok(c) {
            return Err(WErr::BadChain);
        }
        let byte = c as u64 * 4;
        let sec_off = (byte / 512) as u32;
        let off = (byte % 512) as usize;
        for copy in 0..self.nfats {
            let lba = self
                .fat_lba
                .checked_add(copy * self.fat_sectors + sec_off)
                .ok_or(WErr::BadChain)?;
            self.fat_sector(dev, lba)?;
            let old = u32le(&self.fat_cache[..], off);
            let patched = if self.is_exfat {
                val
            } else {
                (old & 0xF000_0000) | (val & 0x0FFF_FFFF)
            };
            put_u32(&mut self.fat_cache[..], off, patched);
            self.fat_cache_dirty = true;
        }
        Ok(())
    }

    fn is_eoc(&self, v: u32) -> bool {
        if self.is_exfat {
            v >= 0xFFFF_FFF8
        } else {
            v >= 0x0FFF_FFF8
        }
    }

    fn eoc_value(&self) -> u32 {
        if self.is_exfat {
            0xFFFF_FFFF
        } else {
            EOC32
        }
    }

    // --- exFAT allocation bitmap cache ---

    fn bm_cluster_at(&mut self, dev: &mut impl BlockDev, sector_idx: u32) -> WResult<u32> {
        // Bitmap sectors per bitmap cluster = spc; walk the FAT chain
        // (bitmaps are far smaller than the volume; hops guarded).
        let mut c = self.bitmap_first;
        let mut steps = sector_idx / self.spc.max(1);
        let mut guard = self.total_clusters + 2;
        while steps > 0 {
            if guard == 0 {
                return Err(WErr::BadChain);
            }
            guard -= 1;
            let nxt = self.fat_get(dev, c)?;
            if self.is_eoc(nxt) || !self.cluster_ok(nxt) {
                return Err(WErr::BadChain);
            }
            c = nxt;
            steps -= 1;
        }
        Ok(c)
    }

    fn flush_bm(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        if self.bm_cache_valid && self.bm_cache_dirty {
            let lba = self.bm_cache_lba;
            let buf = *self.bm_cache;
            dev.write_sector(lba, &buf)?;
        }
        self.bm_cache_dirty = false;
        Ok(())
    }

    fn bm_sector(&mut self, dev: &mut impl BlockDev, sector_idx: u32) -> WResult<()> {
        let c = self.bm_cluster_at(dev, sector_idx)?;
        let lba = self.cluster_lba(c)? + (sector_idx % self.spc.max(1));
        if self.bm_cache_valid && self.bm_cache_lba == lba {
            return Ok(());
        }
        self.flush_bm(dev)?;
        dev.read_sector(lba, &mut self.bm_cache)?;
        self.bm_cache_lba = lba;
        self.bm_cache_valid = true;
        self.bm_cache_dirty = false;
        Ok(())
    }

    fn bm_bit(&mut self, dev: &mut impl BlockDev, cluster: u32) -> WResult<bool> {
        let bit = cluster.wrapping_sub(2);
        let byte_idx = bit / 8;
        self.bm_sector(dev, byte_idx / 512)?;
        let b = self.bm_cache[(byte_idx % 512) as usize];
        Ok((b >> (bit % 8)) & 1 == 1)
    }

    fn bm_set(&mut self, dev: &mut impl BlockDev, cluster: u32, used: bool) -> WResult<()> {
        let bit = cluster.wrapping_sub(2);
        let byte_idx = bit / 8;
        self.bm_sector(dev, byte_idx / 512)?;
        let off = (byte_idx % 512) as usize;
        if used {
            self.bm_cache[off] |= 1u8 << (bit % 8);
        } else {
            self.bm_cache[off] &= !(1u8 << (bit % 8));
        }
        self.bm_cache_dirty = true;
        Ok(())
    }

    // --- allocation ---

    fn alloc_cluster(&mut self, dev: &mut impl BlockDev) -> WResult<u32> {
        let total = self.total_clusters;
        if total == 0 {
            return Err(WErr::NoSpace);
        }
        let start = if self.hint >= 2 && self.hint < total + 2 {
            self.hint
        } else {
            2
        };
        for i in 0..total {
            let c = 2 + (start - 2 + i) % total;
            let free = if self.is_exfat {
                !self.bm_bit(dev, c)?
            } else {
                self.fat_get(dev, c)? == 0
            };
            if free {
                if self.is_exfat {
                    self.bm_set(dev, c, true)?;
                }
                self.fat_set(dev, c, self.eoc_value())?;
                self.free_delta -= 1;
                self.hint = if c + 1 < total + 2 { c + 1 } else { 2 };
                return Ok(c);
            }
        }
        Err(WErr::NoSpace)
    }

    /// Free a whole chain (or a contiguous run of
    /// ceil(size/cluster_bytes) clusters). Returns freed count.
    fn free_chain(
        &mut self,
        dev: &mut impl BlockDev,
        first: u32,
        contiguous: bool,
        size: u64,
    ) -> WResult<u32> {
        if first < 2 {
            return Ok(0);
        }
        let mut count = 0u32;
        if contiguous {
            let n = ((size + self.cluster_bytes() - 1) / self.cluster_bytes().max(1)) as u32;
            for i in 0..n {
                let c = first + i;
                if !self.cluster_ok(c) {
                    break;
                }
                if self.is_exfat {
                    self.bm_set(dev, c, false)?;
                }
                count += 1;
            }
        } else {
            let mut c = first;
            let mut guard = self.total_clusters + 2;
            loop {
                if guard == 0 || !self.cluster_ok(c) {
                    return Err(WErr::BadChain);
                }
                guard -= 1;
                let nxt = self.fat_get(dev, c)?;
                self.fat_set(dev, c, 0)?;
                if self.is_exfat {
                    self.bm_set(dev, c, false)?;
                }
                count += 1;
                if self.is_eoc(nxt) {
                    break;
                }
                c = nxt;
            }
        }
        self.free_delta += count as i32;
        Ok(count)
    }

    /// Flush caches and reconcile FSInfo (FAT32) / PercentInUse
    /// (exFAT) with the accumulated free_delta.
    fn commit(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        self.flush_fat(dev)?;
        self.flush_bm(dev)?;
        if self.free_delta == 0 {
            return Ok(());
        }
        if self.is_exfat {
            let mut used: u64 = 0;
            for i in 0..self.total_clusters {
                if self.bm_bit(dev, 2 + i)? {
                    used += 1;
                }
            }
            let pct = if self.total_clusters == 0 {
                0
            } else {
                ((used * 100 + self.total_clusters as u64 - 1) / self.total_clusters as u64)
                    .min(100) as u8
            };
            dev.read_sector(self.vol_lba, &mut self.sector)?;
            self.sector[112] = pct;
            let buf = *self.sector;
            dev.write_sector(self.vol_lba, &buf)?;
            self.flush_bm(dev)?;
            // bm cache may hold the boot-sector read? No: bm uses its
            // own buffer; nothing to redo. Dirty flags already clear.
        } else if self.fsinfo_sector != 0 && self.fsinfo_sector <= 16 {
            for sec in [self.fsinfo_sector, 6] {
                if sec == 0 || sec > 16 {
                    continue;
                }
                let lba = self.vol_lba + sec;
                if dev.read_sector(lba, &mut self.sector).is_err() {
                    continue;
                }
                if u32le(&self.sector[..], 0) != 0x4161_5252
                    || u32le(&self.sector[..], 484) != 0x6141_7272
                {
                    continue;
                }
                let cur = u32le(&self.sector[..], 488);
                let new_free = (cur as i64 + self.free_delta as i64)
                    .clamp(0, self.total_clusters as i64) as u32;
                put_u32(&mut self.sector[..], 488, new_free);
                put_u32(&mut self.sector[..], 492, self.hint);
                let buf = *self.sector;
                dev.write_sector(lba, &buf)?;
            }
        }
        self.free_delta = 0;
        Ok(())
    }

    fn zero_cluster(&mut self, dev: &mut impl BlockDev, c: u32) -> WResult<()> {
        let base = self.cluster_lba(c)?;
        let zeros = [0u8; 512];
        for s in 0..self.spc {
            dev.write_sector(base + s, &zeros)?;
        }
        Ok(())
    }
}

/// Directory walk state (one normalized entry position).
struct Walk {
    cluster: u32,
    sector_in_cluster: u32,
    entry: u32,
    contiguous: bool,
    sectors_left: u32,
    hops: u32,
    loaded: bool,
    done: bool,
}

impl Walk {
    fn new(w: &SdWriter, dir: DirRef) -> Self {
        let sectors_left = if dir.contiguous {
            let s = dir.size / 512 + 1;
            u32::try_from(s).unwrap_or(u32::MAX)
        } else {
            u32::MAX
        };
        Self {
            cluster: dir.first,
            sector_in_cluster: 0,
            entry: 0,
            contiguous: dir.contiguous,
            sectors_left,
            hops: w.total_clusters + 2,
            loaded: false,
            done: dir.first < 2 || sectors_left == 0,
        }
    }
}

/// Slot found for a new directory entry (or entry group).
#[derive(Clone, Copy)]
pub struct SlotFound {
    pub loc: Loc,
    pub terminator: bool,
}

fn build_83_name(e: &[u8; 32]) -> ([u8; 32], u8) {
    let mut out = [0u8; 32];
    let mut len = 0u8;
    for &b in &e[0..8] {
        if b == b' ' {
            break;
        }
        if len < 32 {
            out[len as usize] = norm_unit(b as u16);
            len += 1;
        }
    }
    let mut ext_at = 0usize;
    let mut ext_len = 0usize;
    for (i, &b) in e[8..11].iter().enumerate() {
        if b == b' ' {
            break;
        }
        ext_at = i;
        ext_len = i + 1;
        let _ = ext_at;
    }
    if ext_len > 0 {
        if len < 32 {
            out[len as usize] = b'.';
            len += 1;
        }
        for &b in &e[8..8 + ext_len] {
            if len < 32 {
                out[len as usize] = norm_unit(b as u16);
                len += 1;
            }
        }
    }
    (out, len)
}

impl SdWriter {
    fn walk_load(&mut self, dev: &mut impl BlockDev, w: &mut Walk) -> bool {
        if w.done || w.sectors_left == 0 {
            return false;
        }
        if w.loaded {
            return true;
        }
        if !self.cluster_ok(w.cluster) {
            w.done = true;
            return false;
        }
        let lba = match self.cluster_lba(w.cluster) {
            Ok(l) => match l.checked_add(w.sector_in_cluster) {
                Some(v) => v,
                None => {
                    w.done = true;
                    return false;
                }
            },
            Err(_) => {
                w.done = true;
                return false;
            }
        };
        if dev.read_sector(lba, &mut self.sector).is_err() {
            w.done = true;
            return false;
        }
        if w.sectors_left != u32::MAX {
            w.sectors_left -= 1;
        }
        w.loaded = true;
        true
    }

    fn walk_advance(&mut self, dev: &mut impl BlockDev, w: &mut Walk) {
        w.entry += 1;
        if w.entry < 16 {
            return;
        }
        w.entry = 0;
        w.loaded = false;
        if w.sector_in_cluster + 1 < self.spc {
            w.sector_in_cluster += 1;
            return;
        }
        w.sector_in_cluster = 0;
        if w.contiguous {
            w.cluster = w.cluster.saturating_add(1);
        } else {
            if w.hops == 0 {
                w.done = true;
                return;
            }
            w.hops -= 1;
            let cur = w.cluster;
            match self.fat_get(dev, cur) {
                Ok(v) if !self.is_eoc(v) && self.cluster_ok(v) => w.cluster = v,
                _ => w.done = true,
            }
        }
    }

    /// Iterate reportable entries of a directory; `cb` returning
    /// false stops the scan early (used by lookups).
    pub fn scan_entries(
        &mut self,
        dev: &mut impl BlockDev,
        dir: DirRef,
        cb: &mut dyn FnMut(&Found) -> bool,
    ) -> WResult<()> {
        if self.is_exfat {
            self.scan_exfat(dev, dir, cb)
        } else {
            self.scan_fat32(dev, dir, cb)
        }
    }

    fn scan_fat32(
        &mut self,
        dev: &mut impl BlockDev,
        dir: DirRef,
        cb: &mut dyn FnMut(&Found) -> bool,
    ) -> WResult<()> {
        let mut w = Walk::new(self, dir);
        let mut lfn_units = [0u16; 64];
        let mut lfn_valid = false;
        let mut lfn_expected: u8 = 0;
        let mut lfn_start: Option<Loc> = None;
        while self.walk_load(dev, &mut w) {
            let off = w.entry as usize * 32;
            let mut e = [0u8; 32];
            e.copy_from_slice(&self.sector[off..off + 32]);
            let loc = Loc {
                cluster: w.cluster,
                sector_in_cluster: w.sector_in_cluster,
                entry: w.entry,
                group: 1,
            };
            self.walk_advance(dev, &mut w);
            if e[0] == 0x00 {
                break;
            }
            if e[0] == 0xE5 {
                lfn_valid = false;
                lfn_expected = 0;
                lfn_start = None;
                continue;
            }
            let attr = e[11];
            if attr & 0x0F == 0x0F {
                let seq = e[0] & 0x1F;
                let last = e[0] & 0x40 != 0;
                if seq == 0 || seq > 20 {
                    lfn_valid = false;
                    lfn_expected = 0;
                    lfn_start = None;
                    continue;
                }
                if last {
                    lfn_units = [0u16; 64];
                    lfn_expected = seq;
                    lfn_start = Some(loc);
                } else if lfn_start.is_none() {
                    lfn_start = Some(loc);
                }
                if seq == lfn_expected {
                    let base = (seq as usize - 1) * 13;
                    let chunks: [(usize, usize); 3] = [(1, 5), (14, 6), (28, 2)];
                    let mut p = base;
                    for (start, count) in chunks {
                        for i in 0..count {
                            if p < 64 {
                                lfn_units[p] = u16le(&e, start + i * 2);
                                p += 1;
                            }
                        }
                    }
                    lfn_valid = true;
                    lfn_expected = seq - 1;
                } else {
                    lfn_valid = false;
                }
                continue;
            }
            if attr & 0x08 != 0 {
                lfn_valid = false;
                lfn_expected = 0;
                lfn_start = None;
                continue;
            }
            let (name, name_len) = if lfn_valid && lfn_expected == 0 && lfn_units[0] != 0 {
                let mut out = [0u8; 32];
                let mut len = 0u8;
                for &u in &lfn_units {
                    if u == 0 {
                        break;
                    }
                    if len < 32 {
                        out[len as usize] = norm_unit(u);
                        len += 1;
                    }
                }
                (out, len)
            } else {
                build_83_name(&e)
            };
            let found = Found {
                name,
                name_len,
                is_dir: attr & 0x10 != 0,
                attr: attr as u16,
                first_cluster: ((u16le(&e, 20) as u32) << 16) | u16le(&e, 26) as u32,
                size: u32le(&e, 28) as u64,
                contiguous: false,
                loc,
                lfn_loc: lfn_start,
            };
            lfn_valid = false;
            lfn_expected = 0;
            lfn_start = None;
            if !cb(&found) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn scan_exfat(
        &mut self,
        dev: &mut impl BlockDev,
        dir: DirRef,
        cb: &mut dyn FnMut(&Found) -> bool,
    ) -> WResult<()> {
        let mut w = Walk::new(self, dir);
        let mut in_group = false;
        let mut remaining: u32 = 0;
        let mut group_loc = Loc {
            cluster: 0,
            sector_in_cluster: 0,
            entry: 0,
            group: 0,
        };
        let mut file_attr: u16 = 0;
        let mut stream: Option<(u32, u64, bool)> = None;
        let mut name_declared: u32 = 0;
        let mut name_units = [0u16; 64];
        let mut name_filled: u32 = 0;
        while self.walk_load(dev, &mut w) {
            let off = w.entry as usize * 32;
            let mut e = [0u8; 32];
            e.copy_from_slice(&self.sector[off..off + 32]);
            let loc = Loc {
                cluster: w.cluster,
                sector_in_cluster: w.sector_in_cluster,
                entry: w.entry,
                group: 1,
            };
            self.walk_advance(dev, &mut w);
            if !in_group {
                if e[0] == 0x00 {
                    break;
                }
                if e[0] == 0xE5 {
                    continue;
                }
                if e[0] == 0x85 && e[1] > 0 {
                    in_group = true;
                    remaining = e[1] as u32;
                    group_loc = loc;
                    group_loc.group = 1 + remaining;
                    file_attr = u16le(&e, 4);
                    stream = None;
                    name_declared = 0;
                    name_units = [0u16; 64];
                    name_filled = 0;
                }
                continue;
            }
            remaining = remaining.saturating_sub(1);
            if e[0] == 0xC0 && stream.is_none() {
                let flags = e[1];
                name_declared = e[3] as u32;
                stream = Some((u32le(&e, 12), u64le(&e, 16), flags & 0x02 != 0));
            } else if e[0] == 0xC1 {
                for i in 0..15 {
                    if name_filled < 64 {
                        name_units[name_filled as usize] = u16le(&e, 2 + i * 2);
                        name_filled += 1;
                    }
                }
            }
            if remaining == 0 {
                in_group = false;
                if let Some((first, size, contiguous)) = stream {
                    if name_declared > 0 {
                        let take = (name_declared as usize).min(64);
                        let mut out = [0u8; 32];
                        let mut len = 0u8;
                        for &u in &name_units[..take] {
                            if len < 32 {
                                out[len as usize] = norm_unit(u);
                                len += 1;
                            }
                        }
                        let found = Found {
                            name: out,
                            name_len: len,
                            is_dir: file_attr & 0x10 != 0,
                            attr: file_attr,
                            first_cluster: first,
                            size,
                            contiguous,
                            loc: group_loc,
                            lfn_loc: None,
                        };
                        if !cb(&found) {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn find_named(
        &mut self,
        dev: &mut impl BlockDev,
        dir: DirRef,
        name: &[u8],
    ) -> WResult<Option<Found>> {
        let mut hit: Option<Found> = None;
        self.scan_entries(dev, dir, &mut |f| {
            let n = &f.name[..f.name_len as usize];
            if n.len() == name.len() && n.eq_ignore_ascii_case(name) {
                hit = Some(*f);
                false
            } else {
                true
            }
        })?;
        Ok(hit)
    }

    /// First free slot (FAT32: one entry; exFAT: `need` consecutive
    /// free entries), extending the chain when the directory is
    /// full. Contiguous exFAT directories cannot grow this way.
    pub fn find_slot(
        &mut self,
        dev: &mut impl BlockDev,
        dir: DirRef,
        need: u32,
    ) -> WResult<SlotFound> {
        let mut w = Walk::new(self, dir);
        let mut tail: u32 = 0;
        let mut skip: u32 = 0;
        let mut run_start: Option<Loc> = None;
        let mut run_len: u32 = 0;
        while self.walk_load(dev, &mut w) {
            tail = w.cluster;
            let off = w.entry as usize * 32;
            let first = self.sector[off];
            let second = self.sector[off + 1];
            let loc = Loc {
                cluster: w.cluster,
                sector_in_cluster: w.sector_in_cluster,
                entry: w.entry,
                group: need,
            };
            self.walk_advance(dev, &mut w);
            if skip > 0 {
                skip -= 1;
                run_start = None;
                run_len = 0;
                continue;
            }
            match first {
                0x00 => {
                    return Ok(match run_start {
                        Some(s) => SlotFound {
                            loc: s,
                            terminator: false,
                        },
                        None => SlotFound {
                            loc,
                            terminator: true,
                        },
                    });
                }
                0xE5 => {
                    if run_start.is_none() {
                        run_start = Some(loc);
                        run_len = 1;
                    } else {
                        run_len += 1;
                    }
                    if run_len >= need {
                        return Ok(SlotFound {
                            loc: run_start.expect("run start"),
                            terminator: false,
                        });
                    }
                }
                0x85 if self.is_exfat => {
                    run_start = None;
                    run_len = 0;
                    skip = second as u32;
                }
                _ => {
                    run_start = None;
                    run_len = 0;
                }
            }
        }
        if dir.contiguous {
            return Err(WErr::Unsupported);
        }
        if tail < 2 && dir.first >= 2 {
            tail = dir.first;
        }
        if tail < 2 {
            return Err(WErr::BadPath);
        }
        let c = self.alloc_cluster(dev)?;
        self.fat_set(dev, tail, c)?;
        self.zero_cluster(dev, c)?;
        Ok(SlotFound {
            loc: Loc {
                cluster: c,
                sector_in_cluster: 0,
                entry: 0,
                group: need,
            },
            terminator: false,
        })
    }

    fn entry_lba(&self, loc: &Loc) -> WResult<u32> {
        Ok(self.cluster_lba(loc.cluster)? + loc.sector_in_cluster)
    }

    pub fn read_entry_at(&mut self, dev: &mut impl BlockDev, loc: &Loc) -> WResult<[u8; 32]> {
        let lba = self.entry_lba(loc)?;
        dev.read_sector(lba, &mut self.sector)?;
        let off = loc.entry as usize * 32;
        let mut e = [0u8; 32];
        e.copy_from_slice(&self.sector[off..off + 32]);
        Ok(e)
    }

    pub fn write_entry_at(
        &mut self,
        dev: &mut impl BlockDev,
        loc: &Loc,
        bytes: &[u8; 32],
    ) -> WResult<()> {
        let lba = self.entry_lba(loc)?;
        dev.read_sector(lba, &mut self.sector)?;
        let off = loc.entry as usize * 32;
        self.sector[off..off + 32].copy_from_slice(bytes);
        let buf = *self.sector;
        dev.write_sector(lba, &buf).map_err(WErr::from)
    }

    /// Advance a location to the next 32-byte slot, extending the
    /// directory chain on the fly when a group written at the
    /// terminator crosses into a fresh cluster.
    pub fn loc_next(
        &mut self,
        dev: &mut impl BlockDev,
        contiguous: bool,
        loc: &mut Loc,
    ) -> WResult<()> {
        loc.entry += 1;
        if loc.entry < 16 {
            return Ok(());
        }
        loc.entry = 0;
        loc.sector_in_cluster += 1;
        if loc.sector_in_cluster < self.spc {
            return Ok(());
        }
        loc.sector_in_cluster = 0;
        if contiguous {
            loc.cluster += 1;
            if !self.cluster_ok(loc.cluster) {
                return Err(WErr::BadChain);
            }
        } else {
            let v = self.fat_get(dev, loc.cluster)?;
            if self.is_eoc(v) {
                let c = self.alloc_cluster(dev)?;
                self.fat_set(dev, loc.cluster, c)?;
                self.zero_cluster(dev, c)?;
                loc.cluster = c;
            } else {
                loc.cluster = v;
            }
        }
        Ok(())
    }

    pub fn write_group_at(
        &mut self,
        dev: &mut impl BlockDev,
        contiguous: bool,
        loc: Loc,
        group: &[[u8; 32]],
    ) -> WResult<Loc> {
        let mut cur = loc;
        for (i, e) in group.iter().enumerate() {
            if i > 0 {
                self.loc_next(dev, contiguous, &mut cur)?;
            }
            self.write_entry_at(dev, &cur, e)?;
        }
        Ok(cur)
    }

    /// After writing a group over a 0x00 terminator slot, the entry
    /// following the group must read 0x00 (end-of-dir) again.
    pub fn ensure_zero_first_byte(&mut self, dev: &mut impl BlockDev, loc: &Loc) -> WResult<()> {
        if !self.cluster_ok(loc.cluster) {
            return Ok(());
        }
        let lba = self.entry_lba(loc)?;
        dev.read_sector(lba, &mut self.sector)?;
        let off = loc.entry as usize * 32;
        if self.sector[off] != 0 {
            self.sector[off] = 0;
            let buf = *self.sector;
            dev.write_sector(lba, &buf)?;
        }
        Ok(())
    }

    /// Split a `/`-separated path into components (empty and `.`
    /// skipped, `..` rejected).
    pub fn parse_path(path: &[u8]) -> WResult<([[u8; 32]; 8], [u8; 8], usize)> {
        let mut parts = [[0u8; 32]; 8];
        let mut lens = [0u8; 8];
        let mut n = 0usize;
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
            if comp == b".." || comp.len() > 32 || n >= 8 {
                return Err(WErr::BadPath);
            }
            parts[n][..comp.len()].copy_from_slice(comp);
            lens[n] = comp.len() as u8;
            n += 1;
        }
        Ok((parts, lens, n))
    }

    pub fn resolve(&mut self, dev: &mut impl BlockDev, path: &[u8]) -> WResult<Found> {
        let (parts, lens, n) = Self::parse_path(path)?;
        if n == 0 {
            return Err(WErr::BadPath);
        }
        let mut dir = self.root();
        for i in 0..n {
            let name = &parts[i][..lens[i] as usize];
            let found = self
                .find_named(dev, dir, name)?
                .ok_or(WErr::NotFound)?;
            if i + 1 == n {
                return Ok(found);
            }
            if !found.is_dir {
                return Err(WErr::NotDir);
            }
            dir = DirRef {
                first: found.first_cluster,
                contiguous: found.contiguous,
                size: found.size,
            };
        }
        Err(WErr::NotFound)
    }

    pub fn resolve_dir(&mut self, dev: &mut impl BlockDev, path: &[u8]) -> WResult<DirRef> {
        let (_, _, n) = Self::parse_path(path)?;
        if n == 0 {
            return Ok(self.root());
        }
        let f = self.resolve(dev, path)?;
        if !f.is_dir {
            return Err(WErr::NotDir);
        }
        Ok(DirRef {
            first: f.first_cluster,
            contiguous: f.contiguous,
            size: f.size,
        })
    }

    /// Parent directory + final component + parent-is-root flag.
    pub fn resolve_parent(
        &mut self,
        dev: &mut impl BlockDev,
        path: &[u8],
    ) -> WResult<(DirRef, [u8; 32], u8, bool)> {
        let (parts, lens, n) = Self::parse_path(path)?;
        if n == 0 {
            return Err(WErr::BadPath);
        }
        let mut dir = self.root();
        let mut parent_is_root = true;
        for i in 0..n - 1 {
            let name = &parts[i][..lens[i] as usize];
            let found = self
                .find_named(dev, dir, name)?
                .ok_or(WErr::NotFound)?;
            if !found.is_dir {
                return Err(WErr::NotDir);
            }
            dir = DirRef {
                first: found.first_cluster,
                contiguous: found.contiguous,
                size: found.size,
            };
            parent_is_root = false;
        }
        Ok((dir, parts[n - 1], lens[n - 1], parent_is_root))
    }
}

fn valid_83_char(b: u8) -> bool {
    matches!(b,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'
        | b'_' | b'-' | b'~' | b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'(' | b')' | b'@'
        | b'^' | b'`' | b'{' | b'}')
}

/// Validate + convert a single path component to 8.3: returns the
/// raw 11-byte name and the display form (`NAME.EXT`).
pub fn to_83(comp: &[u8]) -> WResult<([u8; 11], [u8; 32], u8)> {
    if comp.is_empty() || comp == b"." || comp == b".." {
        return Err(WErr::BadName);
    }
    let dot = comp.iter().position(|&b| b == b'.');
    let (base, ext): (&[u8], &[u8]) = match dot {
        Some(d) => (&comp[..d], &comp[d + 1..]),
        None => (comp, b""),
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return Err(WErr::BadName);
    }
    if !base.iter().all(|&b| valid_83_char(b)) || !ext.iter().all(|&b| valid_83_char(b)) {
        return Err(WErr::BadName);
    }
    let mut name11 = [b' '; 11];
    let mut disp = [0u8; 32];
    let mut len = 0u8;
    for &b in base {
        let u = b.to_ascii_uppercase();
        name11[len as usize] = u;
        disp[len as usize] = u;
        len += 1;
    }
    if !ext.is_empty() {
        disp[len as usize] = b'.';
        len += 1;
        for (i, &b) in ext.iter().enumerate() {
            let u = b.to_ascii_uppercase();
            name11[8 + i] = u;
            disp[len as usize] = u;
            len += 1;
        }
    }
    Ok((name11, disp, len))
}

fn exfat_name_hash(units: &[u16]) -> u16 {
    let mut h: u16 = 0;
    for &u in units {
        h = (((h & 1) << 15) | (h >> 1)).wrapping_add(u);
    }
    h
}

impl SdWriter {
    fn build_fat32_entry(&self, name11: &[u8; 11], attr: u8, first: u32, size: u64) -> [u8; 32] {
        let mut e = [0u8; 32];
        e[0..11].copy_from_slice(name11);
        e[11] = attr;
        put_u16(&mut e, 14, self.now_time);
        put_u16(&mut e, 16, self.now_date);
        put_u16(&mut e, 18, self.now_date);
        put_u16(&mut e, 20, (first >> 16) as u16);
        put_u16(&mut e, 22, self.now_time);
        put_u16(&mut e, 24, self.now_date);
        put_u16(&mut e, 26, first as u16);
        put_u32(&mut e, 28, size.min(0xFFFF_FFFF) as u32);
        e
    }

    /// exFAT File+StreamExtension+Name(s) group; returns entries
    /// and count (3 for names up to 15 chars, more beyond).
    fn build_exfat_group(
        &self,
        disp: &[u8],
        attr: u16,
        first: u32,
        size: u64,
        contiguous: bool,
    ) -> ([[u8; 32]; 5], usize) {
        let mut group = [[0u8; 32]; 5];
        let name_len = disp.len();
        let name_entries = ((name_len + 14) / 15).max(1);
        let count = 2 + name_entries;
        let mut units: [u16; 45] = [0; 45];
        for (i, &b) in disp.iter().enumerate() {
            units[i] = b as u16;
        }
        let dt = ((self.now_date as u32) << 16) | self.now_time as u32;
        group[0][0] = 0x85;
        group[0][1] = (count - 1) as u8;
        put_u16(&mut group[0], 4, attr);
        put_u32(&mut group[0], 8, dt);
        put_u32(&mut group[0], 12, dt);
        put_u32(&mut group[0], 16, dt);
        group[1][0] = 0xC0;
        group[1][1] = if contiguous { 0x02 } else { 0x00 };
        group[1][3] = name_len as u8;
        put_u16(&mut group[1], 4, exfat_name_hash(&units[..name_len]));
        put_u16(&mut group[1], 6, size.min(0xFFFF) as u16);
        put_u32(&mut group[1], 12, first);
        put_u64(&mut group[1], 16, size);
        for ne in 0..name_entries {
            let slot = &mut group[2 + ne];
            slot[0] = 0xC1;
            for i in 0..15 {
                let idx = ne * 15 + i;
                if idx < units.len() {
                    put_u16(slot, 2 + i * 2, units[idx]);
                }
            }
        }
        // SetChecksum over the group (checksum field zeroed).
        let mut sum: u16 = 0;
        for e in group[..count].iter() {
            for &b in e.iter() {
                sum = ((sum & 1) << 15) | (sum >> 1);
                sum = sum.wrapping_add(b as u16);
            }
        }
        put_u16(&mut group[0], 2, sum);
        (group, count)
    }

    fn mark_deleted(
        &mut self,
        dev: &mut impl BlockDev,
        contiguous: bool,
        loc: Loc,
        count: u32,
    ) -> WResult<()> {
        let deleted: [u8; 32] = {
            let mut e = [0u8; 32];
            e[0] = 0xE5;
            e
        };
        let mut cur = loc;
        for i in 0..count {
            if i > 0 {
                self.loc_next(dev, contiguous, &mut cur)?;
            }
            self.write_entry_at(dev, &cur, &deleted)?;
        }
        Ok(())
    }

    /// Start an upload to `path`: creates the entry (placeholder,
    /// zero length) or remembers the old chain for atomic replace.
    /// Feed [`Self::write_chunk`], then [`Self::finish_write`] or
    /// [`Self::abort_write`].
    pub fn begin_write(&mut self, dev: &mut impl BlockDev, path: &[u8]) -> WResult<()> {
        if self.session.is_some() {
            self.abort_write(dev)?;
        }
        let (parent, comp, clen, _is_root) = self.resolve_parent(dev, path)?;
        let comp = &comp[..clen as usize];
        let (name11, disp, dlen) = to_83(comp)?;
        let existing = match self.find_named(dev, parent, comp)? {
            Some(f) => Some(f),
            None => self.find_named(dev, parent, &disp[..dlen as usize])?,
        };
        let mut sess = Session {
            loc: Loc {
                cluster: 0,
                sector_in_cluster: 0,
                entry: 0,
                group: 0,
            },
            lfn_loc: None,
            dir: parent,
            replace: false,
            old_first: 0,
            old_size: 0,
            old_contiguous: false,
            name_disp: disp,
            name_len: dlen,
            is_exfat_name: self.is_exfat,
            first_cluster: 0,
            tail_cluster: 0,
            sector_in_cluster: 0,
            sector_buf: [0u8; 512],
            sector_used: 0,
            written: 0,
        };
        if let Some(f) = existing {
            if f.is_dir {
                return Err(WErr::IsDir);
            }
            sess.loc = f.loc;
            sess.lfn_loc = f.lfn_loc;
            sess.replace = true;
            sess.old_first = f.first_cluster;
            sess.old_size = f.size;
            sess.old_contiguous = f.contiguous;
            if self.is_exfat {
                // Rebuild uses the existing (normalized) name so the
                // group layout survives the rewrite.
                sess.name_disp = f.name;
                sess.name_len = f.name_len;
            }
        } else if self.is_exfat {
            let slot = self.find_slot(dev, parent, 3)?;
            let (group, count) = self.build_exfat_group(&disp[..dlen as usize], 0x20, 0, 0, false);
            sess.loc = slot.loc;
            sess.loc.group = count as u32;
            let last = self.write_group_at(dev, parent.contiguous, slot.loc, &group[..count])?;
            if slot.terminator {
                let mut after = last;
                self.loc_next(dev, parent.contiguous, &mut after)?;
                self.ensure_zero_first_byte(dev, &after)?;
            }
        } else {
            let slot = self.find_slot(dev, parent, 1)?;
            let e = self.build_fat32_entry(&name11, 0x20, 0, 0);
            sess.loc = slot.loc;
            self.write_entry_at(dev, &slot.loc, &e)?;
            if slot.terminator {
                let mut after = slot.loc;
                self.loc_next(dev, parent.contiguous, &mut after)?;
                self.ensure_zero_first_byte(dev, &after)?;
            }
        }
        self.session = Some(sess);
        Ok(())
    }

    fn flush_session_sector(&mut self, dev: &mut impl BlockDev, sess: &mut Session) -> WResult<()> {
        if sess.tail_cluster == 0 {
            let c = self.alloc_cluster(dev)?;
            sess.first_cluster = c;
            sess.tail_cluster = c;
            sess.sector_in_cluster = 0;
        } else if sess.sector_in_cluster >= self.spc {
            let c = self.alloc_cluster(dev)?;
            self.fat_set(dev, sess.tail_cluster, c)?;
            sess.tail_cluster = c;
            sess.sector_in_cluster = 0;
        }
        let lba = self.cluster_lba(sess.tail_cluster)? + sess.sector_in_cluster;
        let buf = sess.sector_buf;
        dev.write_sector(lba, &buf)?;
        sess.sector_in_cluster += 1;
        sess.sector_used = 0;
        Ok(())
    }

    pub fn write_chunk(&mut self, dev: &mut impl BlockDev, mut data: &[u8]) -> WResult<()> {
        let mut sess = self.session.take().ok_or(WErr::BadPath)?;
        let result = (|| {
            while !data.is_empty() {
                if sess.sector_used == 512 {
                    self.flush_session_sector(dev, &mut sess)?;
                }
                let take = (512 - sess.sector_used).min(data.len());
                sess.sector_buf[sess.sector_used..sess.sector_used + take]
                    .copy_from_slice(&data[..take]);
                sess.sector_used += take;
                sess.written += take as u64;
                data = &data[take..];
            }
            Ok(())
        })();
        self.session = Some(sess);
        result
    }

    pub fn finish_write(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        let mut sess = self.session.take().ok_or(WErr::BadPath)?;
        let mut finish = |w: &mut SdWriter, sess: &mut Session| -> WResult<()> {
            if sess.sector_used > 0 {
                for b in &mut sess.sector_buf[sess.sector_used..] {
                    *b = 0;
                }
                w.flush_session_sector(dev, sess)?;
            }
            if w.is_exfat {
                let (group, count) = w.build_exfat_group(
                    &sess.name_disp[..sess.name_len as usize],
                    0x20,
                    sess.first_cluster,
                    sess.written,
                    false,
                );
                let last = w.write_group_at(dev, sess.dir.contiguous, sess.loc, &group[..count])?;
                if sess.replace && sess.loc.group > count as u32 {
                    let extra = sess.loc.group - count as u32;
                    let mut cur = last;
                    let deleted: [u8; 32] = {
                        let mut e = [0u8; 32];
                        e[0] = 0xE5;
                        e
                    };
                    for _ in 0..extra {
                        w.loc_next(dev, sess.dir.contiguous, &mut cur)?;
                        w.write_entry_at(dev, &cur, &deleted)?;
                    }
                }
            } else {
                let mut e = w.read_entry_at(dev, &sess.loc)?;
                put_u16(&mut e, 20, (sess.first_cluster >> 16) as u16);
                put_u16(&mut e, 22, w.now_time);
                put_u16(&mut e, 24, w.now_date);
                put_u16(&mut e, 26, sess.first_cluster as u16);
                put_u32(&mut e, 28, sess.written.min(0xFFFF_FFFF) as u32);
                w.write_entry_at(dev, &sess.loc, &e)?;
            }
            if sess.replace && sess.old_first >= 2 {
                w.free_chain(dev, sess.old_first, sess.old_contiguous, sess.old_size)?;
            }
            w.commit(dev)
        };
        finish(self, &mut sess)
    }

    pub fn abort_write(&mut self, dev: &mut impl BlockDev) -> WResult<()> {
        let Some(sess) = self.session.take() else {
            return Ok(());
        };
        if sess.first_cluster >= 2 {
            self.free_chain(dev, sess.first_cluster, false, 0)?;
        }
        if !sess.replace {
            self.mark_deleted(dev, sess.dir.contiguous, sess.loc, sess.loc.group)?;
        }
        self.commit(dev)
    }

    /// Append `data` at the end of `path` in one open-write-close:
    /// an existing file keeps its chain (walk `first_cluster` to the
    /// tail cluster, preload the partial tail sector so whole-sector
    /// flushes preserve the bytes before EOF), a missing file is
    /// created with begin_write semantics. Returns bytes written.
    /// Contiguous (exFAT NoFatChain) non-empty files are rejected:
    /// extending them needs physically adjacent clusters this
    /// allocator cannot guarantee (our own files are always chained).
    pub fn append_write(
        &mut self,
        dev: &mut impl BlockDev,
        path: &[u8],
        data: &[u8],
    ) -> WResult<u32> {
        if self.session.is_some() {
            return Err(WErr::BadPath);
        }
        let found = match self.resolve(dev, path) {
            Ok(f) => f,
            Err(WErr::NotFound) => {
                self.begin_write(dev, path)?;
                self.write_chunk(dev, data)?;
                self.finish_write(dev)?;
                return Ok(data.len() as u32);
            }
            Err(e) => return Err(e),
        };
        if found.is_dir {
            return Err(WErr::IsDir);
        }
        if found.contiguous && found.size > 0 {
            return Err(WErr::Unsupported);
        }
        let (dir, _, _, _) = self.resolve_parent(dev, path)?;
        let cb = self.cluster_bytes();
        let mut tail = found.first_cluster;
        let mut sector_in_cluster = 0u32;
        let mut sector_used = 0usize;
        let mut sector_buf = [0u8; 512];
        if found.size > 0 {
            if tail < 2 {
                return Err(WErr::BadChain);
            }
            let last_byte = found.size - 1;
            let hops = (last_byte / cb) as u32;
            let mut guard = self.total_clusters + 2;
            for _ in 0..hops {
                if guard == 0 {
                    return Err(WErr::BadChain);
                }
                guard -= 1;
                let v = self.fat_get(dev, tail)?;
                if self.is_eoc(v) {
                    return Err(WErr::BadChain);
                }
                tail = v;
            }
            // Full tail must keep sector_in_cluster == spc so flush_session_sector extends the chain.
            let tail_bytes = last_byte % cb + 1;
            sector_in_cluster = (tail_bytes / 512) as u32;
            sector_used = (tail_bytes % 512) as usize;
            if sector_used > 0 {
                let lba = self.cluster_lba(tail)? + sector_in_cluster;
                dev.read_sector(lba, &mut sector_buf)?;
            }
        }
        self.session = Some(Session {
            loc: found.loc,
            lfn_loc: found.lfn_loc,
            dir,
            replace: false,
            old_first: 0,
            old_size: 0,
            old_contiguous: false,
            name_disp: found.name,
            name_len: found.name_len,
            is_exfat_name: self.is_exfat,
            first_cluster: found.first_cluster,
            tail_cluster: tail,
            sector_in_cluster,
            sector_buf,
            sector_used,
            written: found.size,
        });
        if let Err(e) = self.write_chunk(dev, data) {
            // Drop the session WITHOUT abort_write: its first_cluster
            // is the pre-existing chain, which abort would free. The
            // directory size is unchanged, so any already-flushed
            // sectors stay beyond EOF (invisible, not corrupt).
            self.session.take();
            return Err(e);
        }
        self.finish_write(dev)?;
        Ok(data.len() as u32)
    }
}

impl SdWriter {
    /// Read `out.len()` bytes (clamped to the file) at `offset`.
    pub fn read_range(
        &mut self,
        dev: &mut impl BlockDev,
        f: &Found,
        offset: u64,
        out: &mut [u8],
    ) -> WResult<usize> {
        if f.is_dir {
            return Err(WErr::IsDir);
        }
        if offset >= f.size || out.is_empty() {
            return Ok(0);
        }
        let want = ((f.size - offset).min(out.len() as u64)) as usize;
        let cb = self.cluster_bytes();
        let mut c = f.first_cluster;
        if c < 2 {
            return Err(WErr::BadChain);
        }
        if !f.contiguous {
            let hops = (offset / cb) as u32;
            let mut guard = self.total_clusters + 2;
            for _ in 0..hops {
                if guard == 0 {
                    return Err(WErr::BadChain);
                }
                guard -= 1;
                let v = self.fat_get(dev, c)?;
                if self.is_eoc(v) {
                    return Ok(0);
                }
                c = v;
            }
        } else {
            c += (offset / cb) as u32;
        }
        let mut sector_in = ((offset / 512) % self.spc as u64) as u32;
        let mut byte_off = (offset % 512) as usize;
        let mut filled = 0usize;
        while filled < want {
            let lba = self.cluster_lba(c)? + sector_in;
            dev.read_sector(lba, &mut self.sector)?;
            let take = (512 - byte_off).min(want - filled);
            out[filled..filled + take]
                .copy_from_slice(&self.sector[byte_off..byte_off + take]);
            filled += take;
            byte_off = 0;
            if filled < want {
                sector_in += 1;
                if sector_in >= self.spc {
                    sector_in = 0;
                    if f.contiguous {
                        c += 1;
                    } else {
                        let v = self.fat_get(dev, c)?;
                        if self.is_eoc(v) {
                            break;
                        }
                        c = v;
                    }
                }
            }
        }
        Ok(filled)
    }

    pub fn delete(&mut self, dev: &mut impl BlockDev, path: &[u8]) -> WResult<()> {
        let f = self.resolve(dev, path)?;
        let (parent, _, _, _) = self.resolve_parent(dev, path)?;
        if f.is_dir {
            let dir = DirRef {
                first: f.first_cluster,
                contiguous: f.contiguous,
                size: f.size,
            };
            let mut nonempty = false;
            self.scan_entries(dev, dir, &mut |e| {
                let n = &e.name[..e.name_len as usize];
                if n == b"." || n == b".." {
                    return true;
                }
                nonempty = true;
                false
            })?;
            if nonempty {
                return Err(WErr::NotEmpty);
            }
        }
        // Mark entries first (a crash leaks clusters; freeing first
        // could leave a live entry pointing at recycled clusters).
        if self.is_exfat {
            self.mark_deleted(dev, parent.contiguous, f.loc, f.loc.group)?;
        } else {
            let start = f.lfn_loc.unwrap_or(f.loc);
            let mut cur = start;
            let deleted: [u8; 32] = {
                let mut e = [0u8; 32];
                e[0] = 0xE5;
                e
            };
            let mut guard = 0u32;
            loop {
                self.write_entry_at(dev, &cur, &deleted)?;
                if cur == f.loc || guard > 40 {
                    break;
                }
                guard += 1;
                self.loc_next(dev, parent.contiguous, &mut cur)?;
            }
        }
        self.free_chain(dev, f.first_cluster, f.contiguous, f.size)?;
        self.commit(dev)
    }

    /// Rename within the same directory (`new_comp` is a single
    /// 8.3 component; FAT32 LFN entries are dropped).
    pub fn rename(&mut self, dev: &mut impl BlockDev, path: &[u8], new_comp: &[u8]) -> WResult<()> {
        if Self::parse_path(new_comp)?.2 != 1 {
            return Err(WErr::BadPath);
        }
        let (parent, comp, clen, _) = self.resolve_parent(dev, path)?;
        let comp = &comp[..clen as usize];
        let f = self
            .find_named(dev, parent, comp)?
            .ok_or(WErr::NotFound)?;
        let (name11, disp, dlen) = to_83(new_comp)?;
        if self
            .find_named(dev, parent, &disp[..dlen as usize])?
            .is_some()
        {
            return Err(WErr::Exists);
        }
        if self.is_exfat {
            let (group, count) = self.build_exfat_group(
                &disp[..dlen as usize],
                f.attr,
                f.first_cluster,
                f.size,
                f.contiguous,
            );
            let last = self.write_group_at(dev, parent.contiguous, f.loc, &group[..count])?;
            if f.loc.group > count as u32 {
                let mut cur = last;
                let deleted: [u8; 32] = {
                    let mut e = [0u8; 32];
                    e[0] = 0xE5;
                    e
                };
                for _ in 0..(f.loc.group - count as u32) {
                    self.loc_next(dev, parent.contiguous, &mut cur)?;
                    self.write_entry_at(dev, &cur, &deleted)?;
                }
            }
        } else {
            let mut e = self.read_entry_at(dev, &f.loc)?;
            e[0..11].copy_from_slice(&name11);
            put_u16(&mut e, 22, self.now_time);
            put_u16(&mut e, 24, self.now_date);
            self.write_entry_at(dev, &f.loc, &e)?;
            if let Some(start) = f.lfn_loc {
                let deleted: [u8; 32] = {
                    let mut x = [0u8; 32];
                    x[0] = 0xE5;
                    x
                };
                let mut cur = start;
                let mut guard = 0u32;
                while cur != f.loc && guard <= 40 {
                    guard += 1;
                    self.write_entry_at(dev, &cur, &deleted)?;
                    self.loc_next(dev, parent.contiguous, &mut cur)?;
                }
            }
        }
        self.commit(dev)
    }

    pub fn mkdir(&mut self, dev: &mut impl BlockDev, path: &[u8]) -> WResult<()> {
        let (parent, comp, clen, parent_is_root) = self.resolve_parent(dev, path)?;
        let comp = &comp[..clen as usize];
        let (name11, disp, dlen) = to_83(comp)?;
        if self.find_named(dev, parent, comp)?.is_some()
            || self
                .find_named(dev, parent, &disp[..dlen as usize])?
                .is_some()
        {
            return Err(WErr::Exists);
        }
        let need = if self.is_exfat { 3 } else { 1 };
        let slot = self.find_slot(dev, parent, need)?;
        let c = self.alloc_cluster(dev)?;
        let result = (|| {
            self.zero_cluster(dev, c)?;
            if self.is_exfat {
                let cb = self.cluster_bytes();
                let (group, count) =
                    self.build_exfat_group(&disp[..dlen as usize], 0x10, c, cb, true);
                let last = self.write_group_at(dev, parent.contiguous, slot.loc, &group[..count])?;
                if slot.terminator {
                    let mut after = last;
                    self.loc_next(dev, parent.contiguous, &mut after)?;
                    self.ensure_zero_first_byte(dev, &after)?;
                }
                let dot_loc = Loc {
                    cluster: c,
                    sector_in_cluster: 0,
                    entry: 0,
                    group: 3,
                };
                let (dot, dcount) = self.build_exfat_group(b".", 0x10, c, cb, true);
                self.write_group_at(dev, true, dot_loc, &dot[..dcount])?;
                let up_loc = Loc {
                    cluster: c,
                    sector_in_cluster: 0,
                    entry: dcount as u32,
                    group: 3,
                };
                let (up, ucount) =
                    self.build_exfat_group(b"..", 0x10, parent.first, cb, true);
                self.write_group_at(dev, true, up_loc, &up[..ucount])?;
            } else {
                let e = self.build_fat32_entry(&name11, 0x10, c, 0);
                self.write_entry_at(dev, &slot.loc, &e)?;
                if slot.terminator {
                    let mut after = slot.loc;
                    self.loc_next(dev, parent.contiguous, &mut after)?;
                    self.ensure_zero_first_byte(dev, &after)?;
                }
                let mut dot = [b' '; 32];
                dot[0] = b'.';
                for b in &mut dot[1..11] {
                    *b = b' ';
                }
                let dot_entry = self.build_fat32_entry(
                    &{
                        let mut n = [b' '; 11];
                        n[0] = b'.';
                        n
                    },
                    0x10,
                    c,
                    0,
                );
                let _ = dot;
                let up_first = if parent_is_root { 0 } else { parent.first };
                let up_entry = self.build_fat32_entry(
                    &{
                        let mut n = [b' '; 11];
                        n[0] = b'.';
                        n[1] = b'.';
                        n
                    },
                    0x10,
                    up_first,
                    0,
                );
                self.write_entry_at(
                    dev,
                    &Loc {
                        cluster: c,
                        sector_in_cluster: 0,
                        entry: 0,
                        group: 1,
                    },
                    &dot_entry,
                )?;
                self.write_entry_at(
                    dev,
                    &Loc {
                        cluster: c,
                        sector_in_cluster: 0,
                        entry: 1,
                        group: 1,
                    },
                    &up_entry,
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.commit(dev),
            Err(e) => {
                let _ = self.free_chain(dev, c, false, 0);
                let _ = self.commit(dev);
                Err(e)
            }
        }
    }
}
