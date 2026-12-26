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
//! Only internal SRAM is dumped (never PSRAM): the `.data` and
//! `.bss` ranges bracketed by the linker symbols `_data_start`/
//! `_data_end` and `_bss_start`/`_bss_end` (verified in the current
//! release ELF), plus the fixed dram2 window
//! `0x3FF80000..0x3FF92000` (no linker boundary symbol exists for
//! it; `_dram2_uninit_bss_*` brackets an empty range in this build).

use crate::drivers::sd_write::WErr;
use crate::logic::sd_ops::{self, SdRemote};

const PATH: &[u8] = b"MEMDUMP.BIN";
const CHUNK: usize = 512;
const INFLIGHT_TIMEOUT_MS: u64 = 2000;
const FNV_INIT: u32 = 0x811C_9DC5;
const FNV_PRIME: u32 = 0x0100_0193;

extern "C" {
    static _data_start: u8;
    static _data_end: u8;
    static _bss_start: u8;
    static _bss_end: u8;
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

fn regions() -> [Region; 3] {
    let data_start = sym_addr(core::ptr::addr_of!(_data_start));
    let data_end = sym_addr(core::ptr::addr_of!(_data_end));
    let bss_start = sym_addr(core::ptr::addr_of!(_bss_start));
    let bss_end = sym_addr(core::ptr::addr_of!(_bss_end));
    let mut make = |addr: u32, end: u32, name: &[u8]| Region {
        addr,
        len: end.wrapping_sub(addr),
        name: {
            let mut n = [0u8; 12];
            n[..name.len()].copy_from_slice(name);
            n
        },
    };
    [
        make(data_start, data_end, b"dram_data"),
        make(bss_start, bss_end, b"dram_bss"),
        make(0x3FF8_0000, 0x3FF9_2000, b"dram2"),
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
    /// Bytes in `buf` for a Data op (FNV advances by these on OK).
    chunk_len: usize,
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
    regions: [Region; 3],
    header: [u8; 20 + 3 * 20],
    buf: [u8; CHUNK],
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
        let regs = regions();
        let mut header = [0u8; 20 + 3 * 20];
        header[0..4].copy_from_slice(b"MDMP");
        header[4..6].copy_from_slice(&1u16.to_le_bytes());
        header[6..8].copy_from_slice(&(regs.len() as u16).to_le_bytes());
        header[8..12].copy_from_slice(&(now_ms() as u32).to_le_bytes());
        // image_start/image_end unknown: left 0 per format spec.
        for (i, r) in regs.iter().enumerate() {
            let off = 20 + i * 20;
            header[off..off + 4].copy_from_slice(&r.addr.to_le_bytes());
            header[off + 4..off + 8].copy_from_slice(&r.len.to_le_bytes());
            header[off + 8..off + 20].copy_from_slice(&r.name);
        }
        crate::dlog!("[MEMDUMP] start regions={}", regs.len());
        Self {
            regions: regs,
            header,
            buf: [0; CHUNK],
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

    fn submit_op(&mut self, sd: &mut SdRemote, op: u32, data: &[u8], kind: InflightKind, chunk_len: usize) -> bool {
        if sd.submit(op, PATH, data, 0, 0) {
            self.inflight = Some(Inflight {
                kind,
                chunk_len,
                since_ms: now_ms(),
            });
            true
        } else {
            // Mailbox slot busy (another op in flight): retry next tick.
            false
        }
    }

    fn submit_next(&mut self, sd: &mut SdRemote) {
        match self.phase {
            Phase::Delete => {
                self.submit_op(sd, sd_ops::OP_DELETE, &[], InflightKind::Delete, 0);
            }
            Phase::Header => {
                let header = self.header;
                self.submit_op(sd, sd_ops::OP_APPEND, &header, InflightKind::Header, 0);
            }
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
                // SAFETY: region ranges are internal SRAM; the copy
                // is bounded by the region length computed from the
                // linker symbols / fixed dram2 window.
                let src = unsafe {
                    core::slice::from_raw_parts((r.addr + self.region_off) as *const u8, n)
                };
                self.buf[..n].copy_from_slice(src);
                let ptr = self.buf.as_ptr();
                let data = unsafe { core::slice::from_raw_parts(ptr, n) };
                self.submit_op(sd, sd_ops::OP_APPEND, data, InflightKind::Data, n);
            }
            Phase::RegionFnv => {
                let tail = self.fnv.to_le_bytes();
                self.submit_op(sd, sd_ops::OP_APPEND, &tail, InflightKind::Fnv, 0);
            }
            Phase::Done => {}
        }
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
                    // buf still holds the chunk that was submitted.
                    let chunk: [u8; CHUNK] = self.buf;
                    self.fnv = fnv1a32(self.fnv, &chunk[..inf.chunk_len]);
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
