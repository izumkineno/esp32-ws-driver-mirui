//! Internal-SRAM dump to SD (`MEMDUMP.BIN`), triggered via the WiFi
//! debug mailbox and driven one step per main-loop tick.
//!
//! All SD access goes through the `sd_ops` single mailbox
//! (`SdRemote::submit`/`poll_result`, same discipline as
//! `debug_log`): each [`DumpSession::service`] call either polls
//! the in-flight op or submits the next one, so a call never
//! blocks and never writes more than one 512 B chunk.
//!
//! File layout (all little-endian, overwritten every run):
//! - offset 0: magic `"MDMP"`, version u16 = 1, region_count u16,
//!   uptime_ms u32, image_start u32 = 0, image_end u32 = 0 (20 B)
//! - region table, 20 B each: addr u32, len u32, name 12 B NUL-padded
//! - per region in table order: `data[len]`, then FNV-1a32 u32
//!   (init 0x811C9DC5, prime 0x01000193, xor-then-multiply per byte)
//!
//! Only internal SRAM is dumped (never PSRAM): the continuous
//! range bracketed by the linker symbols `_data_start` through
//! `_stack_start_cpu0` (`dram_data`, `dram_wifi`, `dram_bss`,
//! `dram_noinit`, then `cpu0_stack`), plus `dram2` and `dram_dcache`,
//! the reclaimed and D-cache arenas from
//! `crate::esp::board::internal_heaps()`. The ordinary arena sits
//! inside `dram_bss` and is not dumped twice.

use crate::drivers::sd_write::WErr;
use crate::logic::sd_ops::{self, SdRemote};

const PATH: &[u8] = b"MEMDUMP.BIN";
const CHUNK: usize = 512;
const INFLIGHT_TIMEOUT_MS: u64 = 2000;
const FNV_INIT: u32 = 0x811C_9DC5;
const FNV_PRIME: u32 = 0x0100_0193;
const REGION_COUNT: usize = 7;
const HEADER_LEN: usize = 20 * (1 + REGION_COUNT);

extern "C" {
    static _data_start: u8;
    static _data_end: u8;
    static _bss_start: u8;
    static _bss_end: u8;
    static _stack_end_cpu0: u8;
    static _stack_start_cpu0: u8;
}

#[derive(Clone, Copy)]
struct Region {
    addr: u32,
    len: u32,
    name: [u8; 12],
}

fn sym_addr(sym: *const u8) -> u32 {
    sym as u32
}

fn regions(
    dram2_addr: u32,
    dram2_len: u32,
    dcache_addr: u32,
    dcache_len: u32,
) -> [Region; REGION_COUNT] {
    let data_start = sym_addr(core::ptr::addr_of!(_data_start));
    let data_end = sym_addr(core::ptr::addr_of!(_data_end));
    let bss_start = sym_addr(core::ptr::addr_of!(_bss_start));
    let bss_end = sym_addr(core::ptr::addr_of!(_bss_end));
    let stack_end = sym_addr(core::ptr::addr_of!(_stack_end_cpu0));
    let stack_start = sym_addr(core::ptr::addr_of!(_stack_start_cpu0));
    let make = |addr: u32, end: u32, name: &[u8]| Region {
        addr,
        len: end - addr,
        name: {
            let mut n = [0u8; 12];
            n[..name.len()].copy_from_slice(name);
            n
        },
    };
    let named = |addr: u32, len: u32, name: &[u8]| Region {
        addr,
        len,
        name: {
            let mut n = [0u8; 12];
            n[..name.len()].copy_from_slice(name);
            n
        },
    };
    [
        make(data_start, data_end, b"dram_data"),
        make(data_end, bss_start, b"dram_wifi"),
        make(bss_start, bss_end, b"dram_bss"),
        make(bss_end, stack_end, b"dram_noinit"),
        make(stack_end, stack_start, b"cpu0_stack"),
        named(dram2_addr, dram2_len, b"dram2"),
        named(dcache_addr, dcache_len, b"dram_dcache"),
    ]
}

/// Region label from its fixed table name (NUL-trimmed).
fn region_name(r: &Region) -> &str {
    let end = r.name.iter().position(|&b| b == 0).unwrap_or(12);
    core::str::from_utf8(&r.name[..end]).unwrap_or("?")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Delete,
    Header,
    RegionData,
    RegionFnv,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InflightKind {
    Delete,
    Header,
    Data,
    Fnv,
}

#[derive(Clone, Copy)]
struct Inflight {
    kind: InflightKind,
    /// Bytes in the submitted Data chunk; FNV advances to
    /// `next_fnv` on OK.
    chunk_len: usize,
    next_fnv: u32,
    since_ms: u64,
}

fn now_ms() -> u64 {
    embassy_time::Instant::now().as_millis()
}

fn fnv1a32(mut h: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// One dump run. Not `Sync`-shared: owned by the main loop.
pub struct DumpSession {
    regions: [Region; REGION_COUNT],
    header: [u8; HEADER_LEN],
    phase: Phase,
    inflight: Option<Inflight>,
    region_idx: usize,
    region_off: u32,
    fnv: u32,
    bytes_written: u32,
    errors: u32,
    region_logged: bool,
}

impl DumpSession {
    pub fn new() -> Self {
        let [(reclaimed, r_len), (bss, b_len), (dcache, d_len)] =
            crate::esp::board::internal_heaps();
        let regs = regions(
            reclaimed as u32,
            r_len as u32,
            dcache as u32,
            d_len as u32,
        );
        let uptime_ms = now_ms() as u32;
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(b"MDMP");
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        header[6..8].copy_from_slice(&(regs.len() as u16).to_le_bytes());
        header[8..12].copy_from_slice(&uptime_ms.to_le_bytes());
        // image_start/image_end unknown: left 0 per format spec.
        for (i, r) in regs.iter().enumerate() {
            let off = 20 + i * 20;
            header[off..off + 4].copy_from_slice(&r.addr.to_le_bytes());
            header[off + 4..off + 8].copy_from_slice(&r.len.to_le_bytes());
            header[off + 8..off + 20].copy_from_slice(&r.name);
        }
        let stats = esp_alloc::HEAP.stats();
        let dram2_free = stats.region_stats[0].as_ref().unwrap().free;
        let dram_bss_free = stats.region_stats[1].as_ref().unwrap().free;
        let dram_dcache_free = stats.region_stats[2].as_ref().unwrap().free;
        crate::dlog!(
            "[MEMDUMP] start regions={} ms={} dram2=0x{:08x},{},{} dram_bss=0x{:08x},{},{} dram_dcache=0x{:08x},{},{}",
            REGION_COUNT,
            uptime_ms,
            reclaimed as u32,
            r_len,
            dram2_free,
            bss as u32,
            b_len,
            dram_bss_free,
            dcache as u32,
            d_len,
            dram_dcache_free
        );
        Self {
            regions: regs,
            header,
            phase: Phase::Delete,
            inflight: None,
            region_idx: 0,
            region_off: 0,
            fnv: FNV_INIT,
            bytes_written: 0,
            errors: 0,
            region_logged: false,
        }
    }

    /// Advance the dump by one mailbox step. Returns `true` once
    /// finished (done or aborted); `false` while more steps remain.
    pub fn service(&mut self, sd: &mut SdRemote) -> bool {
        if self.phase == Phase::Done {
            return true;
        }
        if let Some(inf) = self.inflight {
            match sd.poll_result() {
                Some((code, _len, _epoch)) => {
                    self.inflight = None;
                    self.on_op_done(inf, code);
                }
                None => {
                    if now_ms().saturating_sub(inf.since_ms) >= INFLIGHT_TIMEOUT_MS {
                        self.inflight = None;
                        self.errors += 1;
                        crate::dlog!(
                            "[MEMDUMP] err timeout kind={} region={}",
                            inf.kind as u8,
                            self.region_idx
                        );
                        self.finish();
                    }
                }
            }
            return self.phase == Phase::Done;
        }
        self.submit_next(sd);
        self.phase == Phase::Done
    }

    fn submit_next(&mut self, sd: &mut SdRemote) {
        let mut next_fnv = self.fnv;
        let (kind, chunk_len, submitted) = match self.phase {
            Phase::Delete => (
                InflightKind::Delete,
                0,
                sd.submit(sd_ops::OP_DELETE, PATH, &[], 0, 0),
            ),
            Phase::Header => (
                InflightKind::Header,
                0,
                sd.submit(sd_ops::OP_APPEND, PATH, &self.header, 0, 0),
            ),
            Phase::RegionData => {
                let r = self.regions[self.region_idx];
                if !self.region_logged {
                    crate::dlog!(
                        "[MEMDUMP] region {} addr=0x{:08x} len={}",
                        region_name(&r),
                        r.addr,
                        r.len
                    );
                    self.region_logged = true;
                }
                let remaining = r.len - self.region_off;
                let n = remaining.min(CHUNK as u32) as usize;
                if n == 0 {
                    self.phase = Phase::RegionFnv;
                    return;
                }
                let addr = r.addr + self.region_off;
                // SAFETY: `addr..addr+n` lies in a linked DRAM
                // range or the registered reclaimed arena, `n` is
                // clamped to the remaining region length, and
                // `dst` is the disjoint external PSRAM mailbox
                // buffer claimed by `submit_with`.
                let submitted = sd.submit_with(sd_ops::OP_APPEND, PATH, n, 0, 0, |dst| {
                    unsafe { crate::esp::board::sample_sram(addr, dst) };
                    next_fnv = fnv1a32(self.fnv, dst);
                });
                (InflightKind::Data, n, submitted)
            }
            Phase::RegionFnv => (
                InflightKind::Fnv,
                0,
                sd.submit(sd_ops::OP_APPEND, PATH, &self.fnv.to_le_bytes(), 0, 0),
            ),
            Phase::Done => return,
        };
        if submitted {
            self.inflight = Some(Inflight {
                kind,
                chunk_len,
                next_fnv,
                since_ms: now_ms(),
            });
        }
        // Else mailbox slot busy (another op in flight): retry next tick.
    }

    fn on_op_done(&mut self, inf: Inflight, code: i32) {
        const OK: i32 = 0;
        const BUSY: i32 = sd_ops::RESP_BUSY as i32;
        if code == BUSY {
            // Another writer session owns the card (e.g. an upload):
            // retry the same step next tick without counting an error.
            return;
        }
        match inf.kind {
            InflightKind::Delete => {
                if code == OK || code == WErr::NotFound as i32 {
                    self.phase = Phase::Header;
                } else {
                    self.abort_op(inf.kind, code);
                }
            }
            InflightKind::Header => {
                if code == OK {
                    self.bytes_written += self.header.len() as u32;
                    self.enter_region(0);
                } else {
                    self.abort_op(inf.kind, code);
                }
            }
            InflightKind::Data => {
                if code == OK {
                    let r = self.regions[self.region_idx];
                    self.fnv = inf.next_fnv;
                    self.region_off += inf.chunk_len as u32;
                    self.bytes_written += inf.chunk_len as u32;
                    if self.region_off >= r.len {
                        self.phase = Phase::RegionFnv;
                    }
                } else {
                    self.abort_op(inf.kind, code);
                }
            }
            InflightKind::Fnv => {
                if code == OK {
                    self.bytes_written += 4;
                    let next = self.region_idx + 1;
                    if next >= self.regions.len() {
                        self.finish();
                    } else {
                        self.enter_region(next);
                    }
                } else {
                    self.abort_op(inf.kind, code);
                }
            }
        }
    }

    fn enter_region(&mut self, idx: usize) {
        self.region_idx = idx;
        self.region_off = 0;
        self.fnv = FNV_INIT;
        self.region_logged = false;
        self.phase = Phase::RegionData;
    }

    fn abort_op(&mut self, kind: InflightKind, code: i32) {
        self.errors += 1;
        crate::dlog!(
            "[MEMDUMP] err op kind={} code={} region={} off={}",
            kind as u8,
            code,
            self.region_idx,
            self.region_off
        );
        self.finish();
    }

    fn finish(&mut self) {
        self.phase = Phase::Done;
        crate::dlog!(
            "[MEMDUMP] done bytes={} errors={}",
            self.bytes_written,
            self.errors
        );
    }
}

impl Default for DumpSession {
    fn default() -> Self {
        Self::new()
    }
}
