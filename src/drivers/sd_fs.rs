//! Read-only FAT32/exFAT volume layer over a 512-byte block device.
//! Zero esp-hal dependency: pure logic driven through [`BlockDev`].
//! One normalized [`Fs`] (vol/fat/data LBAs, clusters-per-sector,
//! total clusters, root cluster); per-format branches live only in
//! boot-sector parsing and directory-entry decoding.

extern crate alloc;

use alloc::boxed::Box;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRef {
    pub first_cluster: u32,
    pub size: u64,
    pub contiguous: bool,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: [u8; 32],
    pub name_len: u8,
    pub file: FileRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsErr {
    Io,
    NotFs,
    Unsupported,
    BadChain,
}

pub trait BlockDev {
    fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), FsErr>;
    /// Write one 512-byte sector (write layer; read-only devices
    /// keep the default error).
    fn write_sector(&mut self, _lba: u32, _buf: &[u8; 512]) -> Result<(), FsErr> {
        Err(FsErr::Io)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub total_clusters: u32,
    pub spc: u32,
    pub free_mib: Option<u32>,
}

const SECTOR: u64 = 512;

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
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

/// One normalized byte from a UTF-16LE unit or an 8.3 byte.
#[inline]
fn norm_unit(u: u16) -> u8 {
    match u {
        0x61..=0x7A => (u - 0x20) as u8,
        0x20..=0x7E => u as u8,
        _ => b'?',
    }
}

#[inline]
fn push_norm(out: &mut [u8; 32], len: &mut u8, u: u16) {
    if *len < 32 {
        out[*len as usize] = norm_unit(u);
        *len += 1;
    }
}

fn is_reportable(name: &[u8; 32], name_len: u8, is_dir: bool) -> bool {
    if is_dir {
        return true;
    }
    let n = &name[..name_len as usize];
    n.len() >= 4 && (&n[n.len() - 4..] == b".TXT" || &n[n.len() - 4..] == b".MP3")
}

#[derive(Clone)]
pub struct DirCursor {
    current_cluster: u32,
    sector_in_cluster: u32,
    entry_index: u32,
    hops_left: u32,
    sectors_left: u32, // u32::MAX = unlimited (chain-terminated)
    contiguous: bool,
    loaded: bool,
    done: bool,
    // FAT32 LFN stash (units placed by segment sequence).
    lfn_units: [u16; 64],
    lfn_valid: bool,
    lfn_next_expected: u8, // seq expected next; 0 once seq 1 consumed (complete)
    // exFAT entry-group state.
    ex_in_group: bool,
    ex_remaining: u8,
    ex_bad: bool,
    ex_stream_seen: bool,
    ex_is_dir: bool,
    ex_contiguous: bool,
    ex_first_cluster: u32,
    ex_data_len: u64,
    ex_name_declared: u32,
    ex_name_units: [u16; 64],
    ex_name_pos: u32, // units received so far (capped storage at 64)
}

impl DirCursor {
    fn resets_lfn(&mut self) {
        self.lfn_valid = false;
        self.lfn_next_expected = 0;
    }
    fn reset_ex_group(&mut self) {
        self.ex_in_group = false;
        self.ex_remaining = 0;
        self.ex_bad = false;
        self.ex_stream_seen = false;
        self.ex_name_declared = 0;
        self.ex_name_pos = 0;
    }
}

#[derive(Clone)]
pub struct FileCursor {
    pub pos: u64,
    file: FileRef,
    cur_cluster: u32,
    sector_in_cluster: u32,
    hops_left: u32,
}

pub struct Fs {
    sector: Box<[u8; 512]>,
    chunk_len: usize,
    chunk_off: usize,
    mounted: bool,
    is_exfat: bool,
    vol_lba: u32,
    spc: u32,
    fat_lba: u32,
    data_lba: u32,
    root_cluster: u32,
    total_clusters: u32,
    free_mib_cached: Option<u32>,
}

impl Fs {
    pub fn new(buf: Box<[u8; 512]>) -> Self {
        Self {
            sector: buf,
            chunk_len: 0,
            chunk_off: 0,
            mounted: false,
            is_exfat: false,
            vol_lba: 0,
            spc: 0,
            fat_lba: 0,
            data_lba: 0,
            root_cluster: 0,
            total_clusters: 0,
            free_mib_cached: None,
        }
    }

    pub fn free_mib(&self) -> Option<u32> {
        self.free_mib_cached
    }

    /// First sector LBA of the root directory (0 when unmounted).
    pub fn root_lba(&self) -> u32 {
        if !self.mounted || self.root_cluster < 2 {
            return 0;
        }
        let lba = (self.root_cluster as u64 - 2)
            .checked_mul(self.spc as u64)
            .and_then(|off| (self.data_lba as u64).checked_add(off));
        lba.and_then(|v| u32::try_from(v).ok()).unwrap_or(u32::MAX)
    }

    /// Whether the mounted volume is exFAT (false when unmounted).
    pub fn is_exfat(&self) -> bool {
        self.mounted && self.is_exfat
    }


    fn cluster_ok(&self, c: u32) -> bool {
        c >= 2 && c < self.total_clusters.checked_add(2).unwrap_or(u32::MAX)
    }

    fn cluster_lba(&self, c: u32) -> Result<u32, FsErr> {
        if !self.cluster_ok(c) || self.spc == 0 {
            return Err(FsErr::BadChain);
        }
        let lba = (self.data_lba as u64)
            .checked_add((c as u64 - 2) * self.spc as u64)
            .ok_or(FsErr::BadChain)?;
        u32::try_from(lba).map_err(|_| FsErr::BadChain)
    }

    /// Next cluster in chain: Ok(None) = end-of-chain.
    fn next_cluster(&mut self, dev: &mut impl BlockDev, c: u32) -> Result<Option<u32>, FsErr> {
        if !self.cluster_ok(c) {
            return Err(FsErr::BadChain);
        }
        let fat_byte = (c as u64) * 4;
        let fat_sector = (self.fat_lba as u64)
            .checked_add(fat_byte / SECTOR)
            .ok_or(FsErr::BadChain)?;
        let fat_sector = u32::try_from(fat_sector).map_err(|_| FsErr::BadChain)?;
        dev.read_sector(fat_sector, &mut self.sector)?;
        let off = (fat_byte % SECTOR) as usize;
        let raw = u32le(&self.sector[..], off);
        let (eoc_min, bad): (u32, u32) = if self.is_exfat {
            (0xFFFF_FFF8, 0xFFFF_FFF7)
        } else {
            (0x0FFF_FFF8, 0x0FFF_FFF7)
        };
        let v = if self.is_exfat { raw } else { raw & 0x0FFF_FFFF };
        if v == bad || v == 0 {
            return Err(FsErr::BadChain);
        }
        if v >= eoc_min {
            return Ok(None);
        }
        if !self.cluster_ok(v) {
            return Err(FsErr::BadChain);
        }
        Ok(Some(v))
    }

    pub fn mount(&mut self, dev: &mut impl BlockDev) -> Result<VolumeInfo, FsErr> {
        self.mounted = false;
        self.chunk_len = 0;
        self.chunk_off = 0;
        // LBA0: superfloppy volume, else MBR partition 1 re-verified.
        dev.read_sector(0, &mut self.sector)?;
        let kind0 = classify(&self.sector);
        let (vol_lba, kind) = match kind0 {
            Kind::Fat32 | Kind::Exfat => (0, kind0),
            Kind::NotFs => {
                let part_lba = u32le(&self.sector[..], 446 + 8);
                if part_lba == 0 {
                    return Err(FsErr::NotFs);
                }
                dev.read_sector(part_lba, &mut self.sector)?;
                match classify(&self.sector) {
                    Kind::NotFs => return Err(FsErr::NotFs),
                    k => (part_lba, k),
                }
            }
        };
        self.vol_lba = vol_lba;
        match kind {
            Kind::Exfat => self.mount_exfat(dev),
            Kind::Fat32 => self.mount_fat32(dev),
            Kind::NotFs => Err(FsErr::NotFs),
        }
    }

    fn mount_exfat(&mut self, dev: &mut impl BlockDev) -> Result<VolumeInfo, FsErr> {
        let vol: &[u8] = &self.sector[..];
        let bps_shift = u32::from(vol[108]);
        if bps_shift >= 31 || (1u32 << bps_shift) != 512 {
            return Err(FsErr::Unsupported);
        }
        let spc_shift = vol[109];
        if spc_shift >= 31 {
            return Err(FsErr::Unsupported);
        }
        let spc: u32 = 1u32 << spc_shift;
        let fat_offset = u32le(vol, 80);
        let heap_offset = u32le(vol, 88);
        let clusters = u32le(vol, 92);
        let root = u32le(vol, 96);
        let nfats = u32::from(vol[110]);
        if nfats == 0 || clusters == 0 || root < 2 || root >= clusters.saturating_add(2) {
            return Err(FsErr::Unsupported);
        }
        let fat_lba = self
            .vol_lba
            .checked_add(fat_offset)
            .ok_or(FsErr::Unsupported)?;
        let data_lba = self
            .vol_lba
            .checked_add(heap_offset)
            .ok_or(FsErr::Unsupported)?;
        // PercentInUse at 112 (the pre-existing helper read 110 =
        // NumberOfFats; sd_card::exfat_free_mib is corrected likewise).
        let free = exfat_free_from(vol, clusters, bps_shift + u32::from(spc_shift));
        self.is_exfat = true;
        self.spc = spc;
        self.fat_lba = fat_lba;
        self.data_lba = data_lba;
        self.root_cluster = root;
        self.total_clusters = clusters;
        self.free_mib_cached = free;
        self.mounted = true;
        let _ = dev;
        Ok(VolumeInfo {
            total_clusters: clusters,
            spc,
            free_mib: free,
        })
    }

    fn mount_fat32(&mut self, dev: &mut impl BlockDev) -> Result<VolumeInfo, FsErr> {
        let vol: &[u8] = &self.sector[..];
        if u16le(vol, 11) != 512 {
            return Err(FsErr::Unsupported);
        }
        let spc_b = vol[13];
        if spc_b == 0 || !spc_b.is_power_of_two() {
            return Err(FsErr::Unsupported);
        }
        let spc = u32::from(spc_b);
        let reserved = u32::from(u16le(vol, 14));
        let nfats = u32::from(vol[16]);
        let fat_size = u32le(vol, 36);
        let root = u32le(vol, 44);
        let total16 = u64::from(u16le(vol, 19));
        let total32 = u64::from(u32le(vol, 32));
        let total = if total16 > 0 { total16 } else { total32 };
        if nfats == 0 || fat_size == 0 || total == 0 || root < 2 {
            return Err(FsErr::Unsupported);
        }
        let overhead = reserved as u64 + nfats as u64 * fat_size as u64;
        let data_sectors = total.checked_sub(overhead).ok_or(FsErr::Unsupported)?;
        if data_sectors == 0 {
            return Err(FsErr::Unsupported);
        }
        let clusters64 = data_sectors / spc as u64;
        if clusters64 <= 65525 || clusters64 > u32::MAX as u64 {
            return Err(FsErr::Unsupported);
        }
        let clusters = clusters64 as u32;
        if root >= clusters.saturating_add(2) {
            return Err(FsErr::Unsupported);
        }
        let fat_lba = self.vol_lba.checked_add(reserved).ok_or(FsErr::Unsupported)?;
        let data_lba = fat_lba
            .checked_add(nfats.checked_mul(fat_size).ok_or(FsErr::Unsupported)?)
            .ok_or(FsErr::Unsupported)?;

        // Free MiB via FSInfo, mirroring sd_card::fat32_free_mib
        // (signatures + free<=clusters guard; failure -> None).
        let free = self.fat32_free(dev, clusters, spc);

        self.is_exfat = false;
        self.spc = spc;
        self.fat_lba = fat_lba;
        self.data_lba = data_lba;
        self.root_cluster = root;
        self.total_clusters = clusters;
        self.free_mib_cached = free;
        self.mounted = true;
        Ok(VolumeInfo {
            total_clusters: clusters,
            spc,
            free_mib: free,
        })
    }

    fn fat32_free(&mut self, dev: &mut impl BlockDev, clusters: u32, spc: u32) -> Option<u32> {
        // `self.sector` currently holds the boot sector.
        let fsinfo_sector = u32::from(u16le(&self.sector[..], 48));
        if fsinfo_sector == 0 || fsinfo_sector > 16 {
            return None;
        }
        let lba = self.vol_lba.checked_add(fsinfo_sector)?;
        let mut fsinfo = [0u8; 512];
        dev.read_sector(lba, &mut fsinfo).ok()?;
        if u32le(&fsinfo, 0) != 0x4161_5252 || u32le(&fsinfo, 484) != 0x6141_7272 {
            return None;
        }
        let free_clusters = u64::from(u32le(&fsinfo, 488));
        if free_clusters == 0xFFFF_FFFF || free_clusters > clusters as u64 {
            return None;
        }
        Some(((free_clusters * spc as u64 * 512) / (1024 * 1024)) as u32)
    }

    fn hops(&self) -> u32 {
        self.total_clusters.saturating_add(1)
    }

    pub fn root_cursor(&self) -> DirCursor {
        self.make_cursor(self.root_cluster, false, u32::MAX)
    }

    pub fn subdir_cursor(&self, f: &FileRef) -> DirCursor {
        if f.contiguous {
            let bytes = f.size.checked_add(511).unwrap_or(u64::MAX);
            let sectors = u32::try_from(bytes / 512).unwrap_or(u32::MAX);
            self.make_cursor(f.first_cluster, true, sectors)
        } else {
            self.make_cursor(f.first_cluster, false, u32::MAX)
        }
    }

    fn make_cursor(&self, start: u32, contiguous: bool, sectors_left: u32) -> DirCursor {
        DirCursor {
            current_cluster: start,
            sector_in_cluster: 0,
            entry_index: 0,
            hops_left: self.hops(),
            sectors_left,
            contiguous,
            loaded: false,
            done: start == 0 || sectors_left == 0,
            lfn_units: [0; 64],
            lfn_valid: false,
            lfn_next_expected: 0,
            ex_in_group: false,
            ex_remaining: 0,
            ex_bad: false,
            ex_stream_seen: false,
            ex_is_dir: false,
            ex_contiguous: false,
            ex_first_cluster: 0,
            ex_data_len: 0,
            ex_name_declared: 0,
            ex_name_units: [0; 64],
            ex_name_pos: 0,
        }
    }

    fn ensure_dir_sector(&mut self, dev: &mut impl BlockDev, cur: &mut DirCursor) -> bool {
        if cur.loaded {
            return true;
        }
        if cur.done || !self.mounted || cur.sectors_left == 0 {
            return false;
        }
        if !self.cluster_ok(cur.current_cluster) {
            cur.done = true;
            return false;
        }
        let lba = match self.cluster_lba(cur.current_cluster) {
            Ok(mut l) => {
                l = match l.checked_add(cur.sector_in_cluster) {
                    Some(v) => v,
                    None => {
                        cur.done = true;
                        return false;
                    }
                };
                l
            }
            Err(_) => {
                cur.done = true;
                return false;
            }
        };
        if dev.read_sector(lba, &mut self.sector).is_err() {
            cur.done = true;
            return false;
        }
        if cur.sectors_left != u32::MAX {
            cur.sectors_left -= 1;
        }
        cur.loaded = true;
        true
    }

    fn advance_dir_sector(&mut self, dev: &mut impl BlockDev, cur: &mut DirCursor) -> bool {
        cur.loaded = false;
        cur.entry_index = 0;
        if cur.sector_in_cluster + 1 < self.spc {
            cur.sector_in_cluster += 1;
        } else {
            cur.sector_in_cluster = 0;
            if cur.contiguous {
                match cur.current_cluster.checked_add(1) {
                    Some(n) => cur.current_cluster = n,
                    None => {
                        cur.done = true;
                        return false;
                    }
                }
            } else {
                if cur.hops_left == 0 {
                    cur.done = true;
                    return false;
                }
                cur.hops_left -= 1;
                let c = cur.current_cluster;
                match self.next_cluster(dev, c) {
                    Ok(Some(n)) => cur.current_cluster = n,
                    _ => {
                        cur.done = true;
                        return false;
                    }
                }
            }
        }
        self.ensure_dir_sector(dev, cur)
    }

    pub fn next_entry(&mut self, dev: &mut impl BlockDev, cur: &mut DirCursor) -> Option<DirEntry> {
        if !self.mounted {
            return None;
        }
        loop {
            if cur.done {
                return None;
            }
            if cur.entry_index >= 16 {
                if !self.advance_dir_sector(dev, cur) {
                    return None;
                }
            }
            if !self.ensure_dir_sector(dev, cur) {
                return None;
            }
            let off = cur.entry_index as usize * 32;
            let mut e = [0u8; 32];
            e.copy_from_slice(&self.sector[off..off + 32]);
            cur.entry_index += 1;

            if self.is_exfat {
                if let Some(found) = self.exfat_entry(cur, &e) {
                    return Some(found);
                }
                if cur.done {
                    return None;
                }
                continue;
            }
            // FAT32
            if e[0] == 0x00 {
                cur.done = true;
                return None;
            }
            if e[0] == 0xE5 {
                cur.resets_lfn();
                continue;
            }
            let attr = e[11];
            if attr & 0x0F == 0x0F {
                self.fat_lfn_push(cur, &e);
                continue;
            }
            if attr & 0x08 != 0 {
                cur.resets_lfn();
                continue;
            }
            let is_dir = attr & 0x10 != 0;
            let (name, name_len) = if cur.lfn_valid && cur.lfn_next_expected == 0 && cur.lfn_units[0] != 0 {
                build_lfn_name(&cur.lfn_units)
            } else {
                // No LFN, or its first unit is a 0 hole left by an
                // over-long LFN truncation: fall back to the 8.3 name.
                build_83_name(&e)
            };
            cur.resets_lfn();
            let entry = DirEntry {
                name,
                name_len,
                file: FileRef {
                    first_cluster: (u32::from(u16le(&e, 20)) << 16) | u32::from(u16le(&e, 26)),
                    size: u64::from(u32le(&e, 28)),
                    contiguous: false,
                    is_dir,
                },
            };
            if is_reportable(&entry.name, entry.name_len, is_dir) {
                return Some(entry);
            }
        }
    }

    fn fat_lfn_push(&self, cur: &mut DirCursor, e: &[u8; 32]) {
        const OFFS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        let seq_raw = e[0];
        let seq = seq_raw & 0x3F;
        if seq_raw & 0x40 != 0 {
            cur.lfn_units = [0; 64];
            cur.lfn_valid = seq != 0;
            cur.lfn_next_expected = seq.wrapping_sub(1);
        } else if !cur.lfn_valid || seq == 0 || seq != cur.lfn_next_expected {
            cur.lfn_valid = false;
            cur.lfn_next_expected = 0;
            return;
        } else {
            cur.lfn_next_expected = seq.wrapping_sub(1);
        }
        if !cur.lfn_valid {
            return;
        }
        let base = (seq as usize - 1) * 13;
        for (i, &o) in OFFS.iter().enumerate() {
            let p = base + i;
            if p < 64 {
                cur.lfn_units[p] = u16le(e, o);
            }
        }
    }

    /// Returns Some(reportable) when a group completes and passes
    /// the filter; sets cur.done on exFAT end-of-directory.
    fn exfat_entry(&mut self, cur: &mut DirCursor, e: &[u8; 32]) -> Option<DirEntry> {
        if cur.ex_in_group {
            if !cur.ex_stream_seen {
                if e[0] == 0xC0 {
                    cur.ex_stream_seen = true;
                    cur.ex_contiguous = e[1] & 0x02 != 0;
                    cur.ex_name_declared = u32::from(e[3]);
                    let valid_len = u64le(e, 8);
                    cur.ex_first_cluster = u32le(e, 20);
                    cur.ex_data_len = u64le(e, 24);
                    if valid_len > cur.ex_data_len {
                        cur.ex_bad = true;
                    }
                } else {
                    cur.ex_bad = true;
                }
            } else if e[0] == 0xC1 {
                for i in 0..15 {
                    let u = u16le(e, 2 + i * 2);
                    if (cur.ex_name_pos as usize) < 64 {
                        cur.ex_name_units[cur.ex_name_pos as usize] = u;
                    }
                    cur.ex_name_pos = cur.ex_name_pos.saturating_add(1);
                }
            } else {
                cur.ex_bad = true;
            }
            cur.ex_remaining = cur.ex_remaining.saturating_sub(1);
            if cur.ex_remaining > 0 {
                return None;
            }
            // Group complete.
            let bad = cur.ex_bad || !cur.ex_stream_seen;
            let (is_dir, first, size, contig, units, declared) = (
                cur.ex_is_dir,
                cur.ex_first_cluster,
                cur.ex_data_len,
                cur.ex_contiguous,
                cur.ex_name_units,
                cur.ex_name_declared,
            );
            cur.reset_ex_group();
            if bad {
                return None;
            }
            let (name, name_len) = if units[0] == 0 {
                // Empty name (no 8.3 fallback exists on exFAT): the
                // reportable filter below drops files; directories
                // stay nameless as before. Never panic on it.
                ([0u8; 32], 0)
            } else {
                build_utf16_name(&units, declared)
            };
            let entry = DirEntry {
                name,
                name_len,
                file: FileRef {
                    first_cluster: first,
                    size,
                    contiguous: contig,
                    is_dir,
                },
            };
            if is_reportable(&entry.name, entry.name_len, is_dir) {
                return Some(entry);
            }
            return None;
        }
        // Not in a group.
        if e[0] & 0x80 == 0 {
            cur.done = true;
            return None;
        }
        if e[0] == 0x85 {
            let secondary = e[1];
            if secondary == 0 {
                return None; // malformed primary without stream entry: skip it
            }
            cur.ex_in_group = true;
            cur.ex_remaining = secondary;
            cur.ex_bad = false;
            cur.ex_stream_seen = false;
            cur.ex_is_dir = u16le(e, 4) & 0x10 != 0;
            cur.ex_first_cluster = 0;
            cur.ex_data_len = 0;
            cur.ex_contiguous = false;
            cur.ex_name_declared = 0;
            cur.ex_name_units = [0; 64];
            cur.ex_name_pos = 0;
        }
        // 0x83 volume label and stray entries: skip.
        None
    }

    pub fn open(&self, f: &FileRef) -> FileCursor {
        FileCursor {
            pos: 0,
            file: *f,
            cur_cluster: f.first_cluster,
            sector_in_cluster: 0,
            hops_left: self.hops(),
        }
    }

    fn move_next_cluster_file(
        &mut self,
        dev: &mut impl BlockDev,
        c: &mut FileCursor,
    ) -> Result<(), FsErr> {
        if c.file.contiguous {
            c.cur_cluster = c.cur_cluster.checked_add(1).ok_or(FsErr::BadChain)?;
        } else {
            if c.hops_left == 0 {
                return Err(FsErr::BadChain);
            }
            c.hops_left -= 1;
            match self.next_cluster(dev, c.cur_cluster)? {
                Some(n) => c.cur_cluster = n,
                None => return Err(FsErr::BadChain),
            }
        }
        c.sector_in_cluster = 0;
        Ok(())
    }

    pub fn fill(&mut self, dev: &mut impl BlockDev, c: &mut FileCursor) -> Result<usize, FsErr> {
        self.chunk_len = 0;
        self.chunk_off = 0;
        if c.pos >= c.file.size {
            return Ok(0);
        }
        if !self.mounted {
            return Err(FsErr::NotFs);
        }
        if c.file.first_cluster == 0 {
            return Err(FsErr::BadChain);
        }
        if c.sector_in_cluster >= self.spc {
            self.move_next_cluster_file(dev, c)?;
        }
        let base = self.cluster_lba(c.cur_cluster)?;
        let lba = base
            .checked_add(c.sector_in_cluster)
            .ok_or(FsErr::BadChain)?;
        dev.read_sector(lba, &mut self.sector)?;
        // `pos` may sit mid-sector (non-aligned seek): hand back
        // only the bytes from that offset to the sector end (or
        // EOF), so the sector head is never replayed.
        let off = (c.pos % SECTOR) as usize;
        let remaining = c.file.size - c.pos;
        let valid = remaining.min(SECTOR - off as u64) as usize;
        self.chunk_off = off;
        self.chunk_len = valid;
        c.pos += valid as u64;
        if off + valid >= 512 {
            c.sector_in_cluster += 1;
        }
        Ok(valid)
    }

    pub fn chunk(&self) -> &[u8] {
        let end = (self.chunk_off + self.chunk_len).min(512);
        &self.sector[self.chunk_off.min(512)..end]
    }

    pub fn seek(&mut self, dev: &mut impl BlockDev, c: &mut FileCursor, pos: u64) -> Result<(), FsErr> {
        if pos == c.pos {
            return Ok(());
        }
        if pos > c.file.size {
            // Beyond EOF: fill() returns 0; a later backward seek
            // re-derives the cursor from open().
            c.pos = pos;
            return Ok(());
        }
        if pos < c.pos {
            *c = self.open(&c.file);
        }
        if c.file.size == 0 || pos == 0 {
            c.pos = pos;
            return Ok(());
        }
        if c.file.first_cluster == 0 {
            return Err(FsErr::BadChain);
        }
        if !self.mounted {
            return Err(FsErr::NotFs);
        }
        if c.file.contiguous {
            let target_sector = pos / SECTOR;
            let cluster_idx = target_sector / self.spc as u64;
            let first = c.file.first_cluster as u64;
            let cur = first
                .checked_add(cluster_idx)
                .ok_or(FsErr::BadChain)?;
            c.cur_cluster = u32::try_from(cur).map_err(|_| FsErr::BadChain)?;
            c.sector_in_cluster = (target_sector % self.spc as u64) as u32;
            c.pos = pos;
            return Ok(());
        }
        // FAT chain: step forward from the current cursor.
        let mut delta = pos / SECTOR - c.pos / SECTOR;
        while delta > 0 {
            let space = self.spc - c.sector_in_cluster.min(self.spc);
            if delta < space as u64 {
                c.sector_in_cluster += delta as u32;
                delta = 0;
            } else {
                delta -= space as u64;
                if delta == 0 {
                    c.sector_in_cluster = self.spc; // exhausted, advance lazily
                } else {
                    c.sector_in_cluster = self.spc;
                    self.move_next_cluster_file(dev, c)?;
                }
            }
        }
        c.pos = pos;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fat32,
    Exfat,
    NotFs,
}

fn classify(vol: &[u8; 512]) -> Kind {
    if &vol[3..11] == b"EXFAT   " {
        return Kind::Exfat;
    }
    if (vol[0] == 0xEB || vol[0] == 0xE9) && u16le(vol, 11) == 512 && vol[13] != 0 {
        return Kind::Fat32;
    }
    Kind::NotFs
}

fn exfat_free_from(vol: &[u8], clusters: u32, total_shift: u32) -> Option<u32> {
    let pct_in_use = u64::from(vol[112]);
    if pct_in_use > 100 || clusters == 0 || total_shift > 31 {
        return None;
    }
    let total_mib = clusters as u64 * (1u64 << total_shift) / (1024 * 1024);
    Some((total_mib * (100 - pct_in_use) / 100) as u32)
}

fn build_lfn_name(units: &[u16; 64]) -> ([u8; 32], u8) {
    let mut name = [0u8; 32];
    let mut len = 0u8;
    for &u in units.iter() {
        if u == 0x0000 || u == 0xFFFF {
            break;
        }
        push_norm(&mut name, &mut len, u);
    }
    (name, len)
}

fn build_utf16_name(units: &[u16; 64], declared: u32) -> ([u8; 32], u8) {
    let mut name = [0u8; 32];
    let mut len = 0u8;
    let n = (declared as usize).min(64);
    for &u in units[..n].iter() {
        push_norm(&mut name, &mut len, u);
    }
    (name, len)
}

fn build_83_name(e: &[u8; 32]) -> ([u8; 32], u8) {
    let mut name = [0u8; 32];
    let mut len = 0u8;
    let mut name_end = 8;
    while name_end > 0 && e[name_end - 1] == b' ' {
        name_end -= 1;
    }
    for &b in &e[..name_end] {
        push_norm(&mut name, &mut len, u16::from(b));
    }
    let mut ext_end = 11;
    while ext_end > 8 && e[ext_end - 1] == b' ' {
        ext_end -= 1;
    }
    if ext_end > 8 {
        push_norm(&mut name, &mut len, u16::from(b'.'));
        for &b in &e[8..ext_end] {
            push_norm(&mut name, &mut len, u16::from(b));
        }
    }
    (name, len)
}
