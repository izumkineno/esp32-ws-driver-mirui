// Standalone host regression for the real FAT32 append path
// (SdWriter::append_write) against an in-memory block device.
// Build/run: rustc +stable --edition=2021 --test tests/sd_append.rs -o target/sd_append_tests.exe

#[path = "../src/drivers"]
mod drivers {
    pub mod sd_fs;
    pub mod sd_write;
}

use drivers::sd_fs::{BlockDev, FsErr};
use drivers::sd_write::{SdWriter, WErr};

struct MemDev {
    sectors: Vec<[u8; 512]>,
}

impl BlockDev for MemDev {
    fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), FsErr> {
        match self.sectors.get(lba as usize) {
            Some(s) => {
                buf.copy_from_slice(s);
                Ok(())
            }
            None => Err(FsErr::Io),
        }
    }
    fn write_sector(&mut self, lba: u32, buf: &[u8; 512]) -> Result<(), FsErr> {
        match self.sectors.get_mut(lba as usize) {
            Some(s) => {
                s.copy_from_slice(buf);
                Ok(())
            }
            None => Err(FsErr::Io),
        }
    }
}

/// FAT32 volume: sector 0 BPB, sector 1 FAT (cluster 2 root = EOC),
/// sector 2+ data (zero). reserved=1, nfats=1, fat_size32=1, root=2,
/// fsinfo=0, total32 = 2 + spc*cluster_count.
fn make_dev(spc: u32, cluster_count: u32) -> MemDev {
    let total_sectors = 2 + spc * cluster_count;
    let mut dev = MemDev {
        sectors: vec![[0u8; 512]; total_sectors as usize],
    };
    let b = &mut dev.sectors[0];
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = spc as u8;
    b[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    b[16] = 1; // nfats
    b[32..36].copy_from_slice(&total_sectors.to_le_bytes()); // total32
    b[36..40].copy_from_slice(&1u32.to_le_bytes()); // fat_size32
    b[44..48].copy_from_slice(&2u32.to_le_bytes()); // root cluster
    dev.sectors[1][8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    dev
}

fn writer(dev: &mut MemDev) -> SdWriter {
    let mut w = SdWriter::new();
    w.open(dev).unwrap();
    w
}

/// Remount with a NEW writer, resolve, and read the whole file back;
/// returns (directory-reported size, bytes) with the read count checked
/// against the reported size by the caller via assert_file.
fn read_file(dev: &mut MemDev, path: &[u8]) -> (u64, Vec<u8>) {
    let mut w = SdWriter::new();
    w.open(dev).unwrap();
    let f = w.resolve(dev, path).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut off = 0u64;
    loop {
        let n = w.read_range(dev, &f, off, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        off += n as u64;
    }
    (f.size, out)
}

fn assert_file(dev: &mut MemDev, path: &[u8], expected: &[u8]) {
    let (size, data) = read_file(dev, path);
    assert_eq!(size as usize, expected.len(), "size mismatch for {path:?}");
    assert_eq!(data.len(), expected.len(), "read count mismatch for {path:?}");
    assert_eq!(data.as_slice(), expected, "bytes mismatch for {path:?}");
}

fn sector_payload(i: u32) -> [u8; 512] {
    let mut b = [0u8; 512];
    for (j, x) in b.iter_mut().enumerate() {
        *x = ((i * 31 + j as u32) % 251) as u8;
    }
    b
}

fn fill_pattern(seed: u32, n: usize) -> Vec<u8> {
    (0..n).map(|j| ((seed * 17 + j as u32) % 251) as u8).collect()
}

fn memdump_chunks_and_trailer(spc: u32) {
    let mut dev = make_dev(spc, 16);
    let mut w = writer(&mut dev);
    let mut expected = Vec::new();
    for i in 0..5u32 {
        let p = sector_payload(i);
        assert_eq!(w.append_write(&mut dev, b"MEMDUMP.BIN", &p).unwrap(), 512);
        expected.extend_from_slice(&p);
    }
    assert_eq!(
        w.append_write(&mut dev, b"MEMDUMP.BIN", &[0xDE, 0xAD, 0xBE, 0xEF]).unwrap(),
        4
    );
    expected.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    assert_file(&mut dev, b"MEMDUMP.BIN", &expected);
}

#[test]
fn memdump_512_chunks_and_4byte_trailer_spc1() {
    memdump_chunks_and_trailer(1);
}

#[test]
fn memdump_512_chunks_and_4byte_trailer_spc4() {
    memdump_chunks_and_trailer(4);
}

#[test]
fn memdump_32768_tail_two_separate_512_appends() {
    // spc=64: reach exactly 9 full 32768-byte clusters, then the real
    // failure point at 294912+512, with a second separate append after.
    let mut dev = make_dev(64, 32);
    let mut w = writer(&mut dev);
    let mut expected = Vec::with_capacity(9 * 32768 + 1024);
    for i in 0..576u32 {
        let p = sector_payload(i);
        assert_eq!(w.append_write(&mut dev, b"MEMDUMP.BIN", &p).unwrap(), 512);
        expected.extend_from_slice(&p);
    }
    assert_eq!(expected.len(), 9 * 32768);
    for i in 576..578u32 {
        let p = sector_payload(i);
        assert_eq!(w.append_write(&mut dev, b"MEMDUMP.BIN", &p).unwrap(), 512);
        expected.extend_from_slice(&p);
    }
    assert_eq!(expected.len(), 295936);
    assert_file(&mut dev, b"MEMDUMP.BIN", &expected);
}

#[test]
fn debug_log_partial_writes_fill_tail_then_append() {
    // spc=4 (2048-byte clusters): partial writes fill the tail cluster
    // exactly, then non-sector append data follows.
    let mut dev = make_dev(4, 16);
    let mut w = writer(&mut dev);
    let mut expected = Vec::new();
    for (seed, n) in [(1u32, 300usize), (2, 512), (3, 699), (4, 537)] {
        let data = fill_pattern(seed, n);
        assert_eq!(
            w.append_write(&mut dev, b"DEBUG.LOG", &data).unwrap(),
            n as u32
        );
        expected.extend_from_slice(&data);
    }
    assert_eq!(expected.len(), 2048);
    let tail = fill_pattern(9, 777);
    assert_eq!(w.append_write(&mut dev, b"DEBUG.LOG", &tail).unwrap(), 777);
    expected.extend_from_slice(&tail);
    assert_file(&mut dev, b"DEBUG.LOG", &expected);
}

#[test]
fn append_no_space_keeps_original_file() {
    // spc=1, 2 clusters total: root (cluster 2) + one data cluster (3).
    let mut dev = make_dev(1, 2);
    let mut w = writer(&mut dev);
    let first = sector_payload(7);
    assert_eq!(w.append_write(&mut dev, b"MEMDUMP.BIN", &first).unwrap(), 512);
    let res = w.append_write(&mut dev, b"MEMDUMP.BIN", &sector_payload(8));
    assert_eq!(res, Err(WErr::NoSpace));
    assert_file(&mut dev, b"MEMDUMP.BIN", &first);
}
