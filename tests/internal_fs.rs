// Standalone host regression for the internal flash log filesystem
// (drivers::internal_fs) against an in-memory NOR-flash device.
// Build/run: rustc +stable --edition=2021 --test tests/internal_fs.rs -o target/internal_fs_tests.exe && target/internal_fs_tests.exe

#[path = "../src/drivers"]
mod drivers {
    pub mod sd_fs;
    pub mod sd_write;
    pub mod internal_fs;
}

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use drivers::internal_fs::{
    Entry, Extent, FileId, FileStat, FlashIo, InternalFs, MAX_ENTRIES, MAX_EXTENTS,
};
use drivers::sd_write::WErr;

const SECTOR: usize = 4096;

/// In-memory NOR flash: initial contents 0xFF, `write_words` only clears
/// bits (`byte &= value`), `erase_sector` fills a 4 KiB sector with 0xFF.
/// Clones share the same backing bytes and counters so a remount sees the
/// exact flash image left behind by a previous mount while getting fresh
/// in-RAM index arrays.
#[derive(Clone)]
struct MemFlash {
    data: Rc<RefCell<Vec<u8>>>,
    writes: Rc<Cell<u32>>,
    erases: Rc<Cell<u32>>,
}

impl MemFlash {
    fn new(sectors: usize) -> Self {
        assert!(sectors > 0);
        Self {
            data: Rc::new(RefCell::new(vec![0xFFu8; sectors * SECTOR])),
            writes: Rc::new(Cell::new(0)),
            erases: Rc::new(Cell::new(0)),
        }
    }

    fn writes(&self) -> u32 {
        self.writes.get()
    }

    fn erases(&self) -> u32 {
        self.erases.get()
    }
}

impl FlashIo for MemFlash {
    fn capacity(&self) -> u32 {
        self.data.borrow().len() as u32
    }

    fn read_words(&mut self, off: u32, out: &mut [u32]) -> Result<(), ()> {
        assert_eq!(off % 4, 0, "read_words off must be word aligned");
        let d = self.data.borrow();
        let start = off as usize;
        let end = start + out.len() * 4;
        assert!(end <= d.len(), "read_words out of range");
        for (i, word) in out.iter_mut().enumerate() {
            let p = start + i * 4;
            *word = u32::from_le_bytes([d[p], d[p + 1], d[p + 2], d[p + 3]]);
        }
        Ok(())
    }

    fn write_words(&mut self, off: u32, data: &[u32]) -> Result<(), ()> {
        assert_eq!(off % 4, 0, "write_words off must be word aligned");
        let mut d = self.data.borrow_mut();
        let start = off as usize;
        let end = start + data.len() * 4;
        assert!(end <= d.len(), "write_words out of range");
        for (i, word) in data.iter().enumerate() {
            let bytes = word.to_le_bytes();
            let p = start + i * 4;
            for k in 0..4 {
                d[p + k] &= bytes[k];
            }
        }
        self.writes.set(self.writes.get() + 1);
        Ok(())
    }

    fn erase_sector(&mut self, off: u32) -> Result<(), ()> {
        assert_eq!(off % SECTOR as u32, 0, "erase_sector must be sector aligned");
        let mut d = self.data.borrow_mut();
        let start = off as usize;
        let end = start + SECTOR;
        assert!(end <= d.len(), "erase_sector out of range");
        d[start..end].fill(0xFF);
        self.erases.set(self.erases.get() + 1);
        Ok(())
    }
}

/// Construct an `InternalFs` using leaked fixed index arrays, mirroring the
/// firmware's PSRAM-backed arrays.
fn make_fs(flash: MemFlash) -> InternalFs<MemFlash> {
    let entries_arr: &'static mut [Entry; MAX_ENTRIES] =
        Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let extents_arr: &'static mut [Extent; MAX_EXTENTS] =
        Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let entries: &'static mut [Entry] = entries_arr;
    let extents: &'static mut [Extent] = extents_arr;
    InternalFs::new(flash, entries, extents)
}

/// Fresh mount over the same flash bytes with fresh index arrays.
fn remount(flash: &MemFlash) -> InternalFs<MemFlash> {
    make_fs(flash.clone())
}

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let x = (i as u32).wrapping_mul(37)
                .wrapping_add((seed as u32).wrapping_mul(131))
                .wrapping_add((i as u32) >> 3);
            (x & 0xFF) as u8
        })
        .collect()
}

fn stat(fs: &mut InternalFs<MemFlash>, path: &[u8]) -> FileStat {
    fs.resolve(path).unwrap()
}

fn read_id(fs: &mut InternalFs<MemFlash>, id: FileId) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 137];
    let mut off = 0u32;
    loop {
        let n = fs.read_at(id, off, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        off += n as u32;
    }
    out
}

fn read_path(fs: &mut InternalFs<MemFlash>, path: &[u8]) -> Vec<u8> {
    let s = fs.resolve(path).unwrap_or_else(|e| {
        panic!(
            "resolve {:?} failed: {:?}",
            String::from_utf8_lossy(path),
            e
        )
    });
    assert!(!s.is_dir, "expected file at {:?}", path);
    let got = read_id(fs, s.id);
    assert_eq!(got.len(), s.size as usize);
    got
}

fn write_file(fs: &mut InternalFs<MemFlash>, path: &[u8], data: &[u8]) {
    fs.begin_write(path).unwrap();
    for chunk in data.chunks(777) {
        fs.write_chunk(chunk).unwrap();
    }
    fs.finish_write().unwrap();
}

fn list(fs: &mut InternalFs<MemFlash>, path: &[u8]) -> Result<Vec<(Vec<u8>, bool, u32)>, WErr> {
    let mut out = Vec::new();
    fs.list_dir(path, &mut |name, is_dir, size| {
        out.push((name.to_vec(), is_dir, size));
        true
    })?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn commit_offsets(data: &[u8]) -> Vec<usize> {
    data.windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"IFC1")
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn write_read_overwrite_roundtrip() {
    let flash = MemFlash::new(32);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();
    assert!(fs.is_mounted());
    assert_eq!(list(&mut fs, b"/").unwrap(), Vec::new());

    fs.mkdir(b"DORO").unwrap();
    // > 3 KiB, written in chunks that exceed the 1024-byte record data
    // capacity and force rollover into a second flash sector.
    let data = pattern(1, 5000);
    write_file(&mut fs, b"DORO/DORO.BIN", &data);
    assert!(
        flash.erases() >= 2,
        "expected multi-sector write, erases={}",
        flash.erases()
    );
    assert!(flash.writes() > 0);

    let st = stat(&mut fs, b"/doro/doro.bin");
    assert!(!st.is_dir);
    assert_eq!(st.size, data.len() as u32);
    assert_eq!(read_id(&mut fs, st.id), data);

    assert_eq!(
        list(&mut fs, b"/").unwrap(),
        vec![(b"DORO".to_vec(), true, 0)]
    );
    assert_eq!(
        list(&mut fs, b"doro").unwrap(),
        vec![(b"DORO.BIN".to_vec(), false, 5000)]
    );

    // Full and unaligned read_at offsets/ranges, including sector and
    // record boundaries.
    let id = st.id;
    let mut out = vec![0xAAu8; data.len()];
    assert_eq!(fs.read_at(id, 0, &mut out).unwrap(), data.len());
    assert_eq!(out, data);

    for &(off, len) in &[
        (0u32, 1usize),
        (3, 17),
        (13, 777),
        (777, 1000),
        (2048, 137),
        (4095, 2),
        (4900, 500),
        (4999, 10),
    ] {
        let mut buf = vec![0u8; len];
        let n = fs.read_at(id, off, &mut buf).unwrap();
        let expected = if off as usize >= data.len() {
            0
        } else {
            len.min(data.len() - off as usize)
        };
        assert_eq!(n, expected, "off={off} len={len}");
        assert_eq!(&buf[..n], &data[off as usize..off as usize + n]);
        assert!(buf[n..].iter().all(|&b| b == 0), "read_at wrote past n");
    }

    // Past EOF and zero-length output.
    let mut small = [0u8; 8];
    assert_eq!(fs.read_at(id, data.len() as u32, &mut small).unwrap(), 0);
    assert_eq!(fs.read_at(id, 9999, &mut small).unwrap(), 0);
    assert_eq!(fs.read_at(id, 100, &mut []).unwrap(), 0);

    // Overwrite with shorter, different bytes: old tail must not leak.
    let data2 = pattern(9, 2500);
    write_file(&mut fs, b"DORO/DORO.BIN", &data2);
    let st2 = stat(&mut fs, b"DORO/DORO.BIN");
    assert!(!st2.is_dir);
    assert_eq!(st2.size, data2.len() as u32);
    let got = read_id(&mut fs, st2.id);
    assert_eq!(got, data2);
    assert_ne!(got, data[..data2.len()]);
}

#[test]
fn remount_persists_index_and_discards_uncommitted() {
    let flash = MemFlash::new(16);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();

    fs.mkdir(b"DORO").unwrap();
    fs.mkdir(b"DORO/SUB").unwrap();
    write_file(&mut fs, b"DORO/A.BIN", b"hello-old");
    write_file(&mut fs, b"DORO/B.BIN", b"bee");
    // Committed overwrite replaces the old contents.
    write_file(&mut fs, b"DORO/A.BIN", b"NEW-DATA");

    // Uncommitted new file: Begin + Data without Finish.
    fs.begin_write(b"DORO/C.BIN").unwrap();
    fs.write_chunk(b"ghost").unwrap();
    // Uncommitted overwrite: old A must survive on remount.
    fs.begin_write(b"DORO/A.BIN").unwrap();
    fs.write_chunk(b"BAD").unwrap();

    // Pre-remount in-RAM view still has old A / no C.
    assert_eq!(read_path(&mut fs, b"DORO/A.BIN"), b"NEW-DATA");
    assert_eq!(fs.resolve(b"DORO/C.BIN"), Err(WErr::NotFound));

    // Remount without finishing anything: pending Begin+Data discarded.
    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    assert_eq!(list(&mut fs2, b"/").unwrap(), vec![(b"DORO".to_vec(), true, 0)]);
    assert_eq!(
        list(&mut fs2, b"DORO").unwrap(),
        vec![
            (b"A.BIN".to_vec(), false, 8),
            (b"B.BIN".to_vec(), false, 3),
            (b"SUB".to_vec(), true, 0),
        ]
    );
    assert_eq!(read_path(&mut fs2, b"DORO/A.BIN"), b"NEW-DATA");
    assert_eq!(read_path(&mut fs2, b"DORO/B.BIN"), b"bee");
    assert_eq!(fs2.resolve(b"DORO/C.BIN"), Err(WErr::NotFound));

    // Aborted write leaves old file intact both in RAM and after remount.
    fs2.begin_write(b"DORO/A.BIN").unwrap();
    fs2.write_chunk(b"aborted").unwrap();
    fs2.abort_write().unwrap();
    assert_eq!(read_path(&mut fs2, b"DORO/A.BIN"), b"NEW-DATA");

    // Follow-up uncommitted write against the aborted path.
    fs2.begin_write(b"DORO/A.BIN").unwrap();
    fs2.write_chunk(b"tail").unwrap();
    let mut fs3 = remount(&flash);
    fs3.mount().unwrap();
    assert_eq!(read_path(&mut fs3, b"DORO/A.BIN"), b"NEW-DATA");
    assert_eq!(read_path(&mut fs3, b"DORO/B.BIN"), b"bee");
    assert_eq!(fs3.resolve(b"DORO/C.BIN"), Err(WErr::NotFound));

    // A committed overwrite after all that still persists.
    write_file(&mut fs3, b"DORO/A.BIN", b"FINAL");
    let mut fs4 = remount(&flash);
    fs4.mount().unwrap();
    assert_eq!(read_path(&mut fs4, b"DORO/A.BIN"), b"FINAL");
}

#[test]
fn append_write_chunks_empty_and_remount() {
    let flash = MemFlash::new(16);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();
    fs.mkdir(b"DIR").unwrap();

    let part1 = pattern(2, 2200);
    let part2 = pattern(3, 300);
    assert_eq!(fs.append_write(b"/dir/new.bin", &part1).unwrap(), 2200);
    let st = stat(&mut fs, b"DIR/NEW.BIN");
    assert!(!st.is_dir);
    assert_eq!(st.size, 2200);
    assert_eq!(read_id(&mut fs, st.id), part1);

    assert_eq!(fs.append_write(b"DIR/NEW.BIN", &part2).unwrap(), 300);
    let st2 = stat(&mut fs, b"DIR/NEW.BIN");
    assert_eq!(st2.size, 2500);
    assert_eq!(read_id(&mut fs, st2.id), [part1.clone(), part2.clone()].concat());

    // Empty append to an existing file is a no-op.
    assert_eq!(fs.append_write(b"DIR/NEW.BIN", b"").unwrap(), 0);
    assert_eq!(stat(&mut fs, b"DIR/NEW.BIN").size, 2500);

    // Empty append creates an empty file.
    assert_eq!(fs.append_write(b"EMPTY.BIN", b"").unwrap(), 0);
    let empty = stat(&mut fs, b"EMPTY.BIN");
    assert!(!empty.is_dir);
    assert_eq!(empty.size, 0);
    let mut buf = [0x55u8; 4];
    assert_eq!(fs.read_at(empty.id, 0, &mut buf).unwrap(), 0);
    assert_eq!(read_id(&mut fs, empty.id), Vec::<u8>::new());

    // Same empty append to an existing file that already exists is no-op.
    assert_eq!(fs.append_write(b"EMPTY.BIN", b"").unwrap(), 0);
    assert_eq!(stat(&mut fs, b"EMPTY.BIN").size, 0);

    // Persistence across remount (all records still in sector 0).
    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    assert_eq!(
        list(&mut fs2, b"DIR").unwrap(),
        vec![(b"NEW.BIN".to_vec(), false, 2500)]
    );
    assert_eq!(
        read_path(&mut fs2, b"DIR/NEW.BIN"),
        [part1, part2].concat()
    );
    assert_eq!(stat(&mut fs2, b"EMPTY.BIN").size, 0);
    assert_eq!(fs2.resolve(b"MISSING.BIN"), Err(WErr::NotFound));
}

#[test]
fn error_semantics_and_rename() {
    let flash = MemFlash::new(8);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();

    fs.mkdir(b"DIR").unwrap();
    assert_eq!(fs.mkdir(b"dir"), Err(WErr::Exists));
    assert_eq!(fs.mkdir(b"/DIR/"), Err(WErr::Exists));
    assert_eq!(fs.mkdir(b"MISSING/CHILD"), Err(WErr::NotFound));
    assert_eq!(fs.mkdir(b""), Err(WErr::BadPath));
    assert_eq!(fs.mkdir(b"/"), Err(WErr::BadPath));
    assert_eq!(fs.mkdir(b"../X"), Err(WErr::BadPath));
    assert_eq!(fs.mkdir(b"A/../B"), Err(WErr::BadPath));

    write_file(&mut fs, b"DIR/FILE", b"abc");
    assert_eq!(fs.begin_write(b"MISSING/F.BIN"), Err(WErr::NotFound));
    assert_eq!(fs.mkdir(b"DIR/FILE/SUB"), Err(WErr::NotDir));
    assert_eq!(fs.begin_write(b"DIR/FILE/X"), Err(WErr::NotDir));
    assert_eq!(fs.append_write(b"DIR/FILE/X", b"x"), Err(WErr::NotDir));
    assert_eq!(fs.mkdir(b"DIR/FILE"), Err(WErr::Exists));
    assert_eq!(fs.begin_write(b"DIR"), Err(WErr::IsDir));
    assert_eq!(fs.append_write(b"DIR", b"x"), Err(WErr::IsDir));
    let dir_id = stat(&mut fs, b"DIR").id;
    let mut tmp = [0u8; 4];
    assert_eq!(fs.read_at(dir_id, 0, &mut tmp), Err(WErr::IsDir));

    assert_eq!(fs.delete(b"NOPE"), Err(WErr::NotFound));
    assert_eq!(fs.delete(b"DIR"), Err(WErr::NotEmpty));
    assert_eq!(fs.delete(b"DIR/FILE"), Ok(()));
    assert_eq!(fs.resolve(b"DIR/FILE"), Err(WErr::NotFound));
    assert_eq!(fs.delete(b"DIR/FILE"), Err(WErr::NotFound));

    // Case-insensitive paths, leading/double slashes, dot components.
    fs.mkdir(b"case").unwrap();
    write_file(&mut fs, b"//CASE//Mixed.TXT", b"payload");
    let st = stat(&mut fs, b"case/mixed.txt");
    assert!(!st.is_dir);
    assert_eq!(st.size, 7);
    assert_eq!(read_id(&mut fs, st.id), b"payload");
    assert_eq!(stat(&mut fs, b"/Case/Mixed.Txt").id, st.id);
    assert_eq!(stat(&mut fs, b"./CASE/./MIXED.TXT").id, st.id);
    assert_eq!(fs.resolve(b"../CASE/MIXED.TXT"), Err(WErr::BadPath));

    write_file(&mut fs, b"CASE/OTHER.TXT", b"other");
    assert_eq!(fs.rename(b"NOPE/FILE", b"NEW.TXT"), Err(WErr::NotFound));
    assert_eq!(fs.rename(b"CASE/MIXED.TXT", b"OTHER.TXT"), Err(WErr::Exists));
    assert_eq!(fs.rename(b"CASE/MIXED.TXT", b"mixed.txt"), Err(WErr::Exists));
    assert_eq!(fs.rename(b"CASE/MIXED.TXT", b"bad/name"), Err(WErr::BadPath));
    assert_eq!(fs.rename(b"CASE/MIXED.TXT", b"RENAMED.TXT"), Ok(()));
    assert_eq!(fs.resolve(b"CASE/MIXED.TXT"), Err(WErr::NotFound));
    assert_eq!(read_path(&mut fs, b"case/renamed.txt"), b"payload");
    assert_eq!(read_path(&mut fs, b"CASE/OTHER.TXT"), b"other");

    // Directory rename updates all descendants.
    fs.mkdir(b"OLD").unwrap();
    fs.mkdir(b"OLD/SUB").unwrap();
    write_file(&mut fs, b"OLD/SUB/F.BIN", b"kids");
    assert_eq!(fs.rename(b"/old/", b"new"), Ok(()));
    assert_eq!(fs.resolve(b"OLD"), Err(WErr::NotFound));
    assert_eq!(fs.resolve(b"OLD/SUB/F.BIN"), Err(WErr::NotFound));
    assert!(stat(&mut fs, b"NEW").is_dir);
    assert!(stat(&mut fs, b"NEW/SUB").is_dir);
    assert_eq!(read_path(&mut fs, b"new/sub/f.bin"), b"kids");
    assert_eq!(
        list(&mut fs, b"NEW").unwrap(),
        vec![(b"SUB".to_vec(), true, 0)]
    );
    assert_eq!(
        list(&mut fs, b"NEW/SUB").unwrap(),
        vec![(b"F.BIN".to_vec(), false, 4)]
    );
    // Listing a file as a directory is NotDir, missing is NotFound.
    assert_eq!(list(&mut fs, b"NEW/SUB/F.BIN"), Err(WErr::NotDir));
    assert_eq!(list(&mut fs, b"NEW/NOPE"), Err(WErr::NotFound));

    // All of the above still fits in sector 0; verify replay.
    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    assert_eq!(read_path(&mut fs2, b"case/renamed.txt"), b"payload");
    assert_eq!(read_path(&mut fs2, b"NEW/SUB/F.BIN"), b"kids");
    assert_eq!(fs2.resolve(b"OLD"), Err(WErr::NotFound));
}

#[test]
fn rollover_multiple_sectors_persists_across_remount() {
    let flash = MemFlash::new(16);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();
    fs.mkdir(b"DORO").unwrap();

    let data = pattern(5, 15000);
    write_file(&mut fs, b"DORO/BIG.DAT", &data);
    let sectors_used = flash.erases();
    assert!(
        sectors_used >= 4,
        "expected several sectors, got {sectors_used}"
    );
    assert_eq!(read_path(&mut fs, b"DORO/BIG.DAT"), data);

    // Remount must replay all sectors, not only the first non-full one.
    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    let st = fs2.resolve(b"DORO/BIG.DAT").unwrap();
    assert!(!st.is_dir);
    assert_eq!(st.size, data.len() as u32);
    assert_eq!(read_id(&mut fs2, st.id), data);
}

#[test]
fn capacity_exhaustion_returns_no_space() {
    let flash = MemFlash::new(1);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();
    fs.mkdir(b"DORO").unwrap();

    let mut expected = Vec::new();
    let mut success = 0usize;
    let mut err = None;
    for i in 0..32u8 {
        let chunk = pattern(i, 512);
        match fs.append_write(b"DORO/BIG.BIN", &chunk) {
            Ok(n) => {
                assert_eq!(n, 512);
                expected.extend_from_slice(&chunk);
                success += 1;
            }
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    assert!(success > 0, "should fit some data in one sector");
    assert_eq!(err, Some(WErr::NoSpace));
    assert_eq!(flash.erases(), 1, "must not erase a sector past capacity");
    assert_eq!(read_path(&mut fs, b"DORO/BIG.BIN"), expected);

    // The surviving committed records still replay after remount.
    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    assert_eq!(read_path(&mut fs2, b"DORO/BIG.BIN"), expected);
}

#[test]
fn torn_record_is_ignored_and_recovery_write_persists() {
    let flash = MemFlash::new(16);
    let mut fs = make_fs(flash.clone());
    fs.mount().unwrap();
    fs.mkdir(b"T").unwrap();
    assert_eq!(fs.append_write(b"T/A.BIN", b"AAA").unwrap(), 3);
    assert_eq!(fs.append_write(b"T/B.BIN", b"BBB").unwrap(), 3);

    let commits = commit_offsets(&flash.data.borrow());
    assert_eq!(commits.len(), 3, "expected mkdir + 2 append commits");
    let last = *commits.last().unwrap();
    // Tear the last record (B.BIN) by restoring its commit word to 0xFF.
    flash.data.borrow_mut()[last..last + 4].fill(0xFF);

    let mut fs2 = remount(&flash);
    fs2.mount().unwrap();
    assert_eq!(read_path(&mut fs2, b"T/A.BIN"), b"AAA");
    assert_eq!(fs2.resolve(b"T/B.BIN"), Err(WErr::NotFound));

    // A new write after recovery must go to a fresh sector.
    let erases_before = flash.erases();
    assert_eq!(fs2.append_write(b"T/C.BIN", b"CCC").unwrap(), 3);
    assert_eq!(flash.erases(), erases_before + 1);
    assert_eq!(read_path(&mut fs2, b"T/A.BIN"), b"AAA");
    assert_eq!(read_path(&mut fs2, b"T/C.BIN"), b"CCC");
    assert_eq!(fs2.resolve(b"T/B.BIN"), Err(WErr::NotFound));

    // Both the pre-tear content and the recovery write must survive a
    // later remount.
    let mut fs3 = remount(&flash);
    fs3.mount().unwrap();
    assert_eq!(read_path(&mut fs3, b"T/A.BIN"), b"AAA");
    assert_eq!(read_path(&mut fs3, b"T/C.BIN"), b"CCC");
    assert_eq!(fs3.resolve(b"T/B.BIN"), Err(WErr::NotFound));
}
