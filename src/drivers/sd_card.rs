//! SD card block device over SPI mode via the `embedded-sdmmc`
//! crate's `SdCard` driver (SPI3: CLK=GPIO14, DI=GPIO17, DO=GPIO16;
//! CS = TCA9554 EXIO SD_D3 held low permanently by board init —
//! see `esp::board::init`). This replaces the hand-written DW_MMC
//! register-level driver (2026-12-24): SPI has none of the DW_MMC
//! host quirks, and the crate's SdFat-derived acquire (CMD0 flush
//! retries -> CMD8 -> ACMD41 -> CMD58/CSD) proved robust across
//! boots, flashes and hot-swaps on this board. Full report:
//! `docs/sd-embedded-sdmmc-spi.md`.
//!
//! Clock discipline: acquisition always runs at the spec init
//! clock (400 kHz); the bus rises to 10 MHz only after a
//! successful probe, and every re-probe drops back to 400 kHz
//! first — a hot-inserted power-on-reset card ignores CMD0 at
//! 10 MHz (`CardNotFound` forever).
//!
//! CRC is disabled (`AcquireOpts.use_crc = false`): this
//! board/card path rejects the CMD59 CRC enable
//! (`CantEnableCRC`), so block reads skip the CRC check.
//!
//! Public surface is [`SdProbe`] (`probe`/`read_sector`);
//! capacity comes from the crate's CSD parse, free space from
//! the filesystem (FAT32 FSInfo / exFAT percent-in-use) when
//! readable. The FAT layer itself remains the hand-written
//! `sd_fs` reader over the [`crate::drivers::sd_fs::BlockDev`]
//! trait — the crate's `VolumeManager` is not used (no exFAT).

use embedded_hal::spi::{Operation, SpiDevice};
use embedded_sdmmc::{
    sdcard::spi::AcquireOpts, Block, BlockDevice, BlockIdx, SdCard, SdCardError,
};
use esp_hal::{
    delay::Delay,
    spi::master::{Config as SpiConfig, Spi},
    time::Rate,
    Blocking,
};

/// Probe failure stage, for caller-side logging/diagnosis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdFail {
    Cmd0Timeout,
    Cmd8Timeout,
    Cmd8Bad(u32),
    Cmd55Timeout,
    Acmd41Illegal,
    Acmd41Timeout,
    Acmd41NeverReady,
    Cmd2Timeout,
    Cmd3Timeout,
    BadRca,
    Cmd9Timeout,
    CsdEmpty,
    BlockRead,
    BlockWrite,
    /// Block access attempted before a successful probe.
    NotReady,
}

/// Probe result: total capacity and, when the on-card filesystem
/// exposes it (FAT32 FSInfo, exFAT percent-in-use), free space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SdInfo {
    pub total_mib: u32,
    pub free_mib: Option<u32>,
}

/// Adapts an esp-hal SPI master to embedded-hal `SpiDevice` for
/// `embedded_sdmmc::SdCard`. CS (EXIO SD_D3) is held low
/// permanently by board init, so transactions never toggle it —
/// `SdCard` frames every command with wait-not-busy 0xFF
/// polling, which keeps a permanently selected card in sync.
struct SdSpiDevice {
    spi: Spi<'static, Blocking>,
    delay: Delay,
}

impl SdSpiDevice {
    fn set_fast(&mut self) {
        let _ = self.spi.apply_config(
            &SpiConfig::default()
                .with_frequency(Rate::from_mhz(10))
                .with_mode(esp_hal::spi::Mode::_0),
        );
    }

    fn set_slow(&mut self) {
        let _ = self.spi.apply_config(
            &SpiConfig::default()
                .with_frequency(Rate::from_khz(400))
                .with_mode(esp_hal::spi::Mode::_0),
        );
    }
}

impl embedded_hal::spi::ErrorType for SdSpiDevice {
    type Error = esp_hal::spi::Error;
}

impl SpiDevice<u8> for SdSpiDevice {
    fn transaction(&mut self, ops: &mut [Operation<u8>]) -> Result<(), Self::Error> {
        for op in ops.iter_mut() {
            match op {
                Operation::Read(buf) => self.spi.read(buf)?,
                Operation::Write(buf) => self.spi.write(buf)?,
                Operation::TransferInPlace(buf) => self.spi.transfer(buf)?,
                Operation::Transfer(read, write) => {
                    // esp-hal transfer is in-place; stage via read buf.
                    let n = read.len().min(write.len());
                    read[..n].copy_from_slice(&write[..n]);
                    self.spi.transfer(&mut read[..n])?;
                    if read.len() > n {
                        self.spi.read(&mut read[n..])?;
                    }
                    if write.len() > n {
                        self.spi.write(&write[n..])?;
                    }
                }
                Operation::DelayNs(ns) => {
                    embedded_hal::delay::DelayNs::delay_ns(&mut self.delay, *ns);
                }
            }
        }
        Ok(())
    }
}

fn map_sdcard_err(e: &SdCardError) -> SdFail {
    match e {
        SdCardError::TimeoutACommand(_) => SdFail::Acmd41NeverReady,
        SdCardError::TimeoutCommand(_) => SdFail::Cmd8Timeout,
        SdCardError::CardNotFound => SdFail::NotReady,
        _ => SdFail::BlockRead,
    }
}

/// Cheap raw-SPI card presence check: 80 idle clocks, one CMD0, then
/// poll at most 32 response bytes at the 400 kHz init clock. A present
/// card answers with R1 (bit 7 clear) well within that budget; an
/// empty slot leaves MISO high and costs <1 ms.
fn card_responds(card: &SdCard<SdSpiDevice, Delay>) -> bool {
    card.spi(|dev| {
        dev.set_slow();
        let mut idle = [0xFFu8; 10];
        if dev.spi.transfer(&mut idle).is_err() {
            return false;
        }
        const CMD0: [u8; 6] = [0x40, 0, 0, 0, 0, 0x95];
        if dev.spi.write(&CMD0).is_err() {
            return false;
        }
        let mut resp = [0xFFu8; 1];
        for _ in 0..32 {
            if dev.spi.transfer(&mut resp).is_err() {
                return false;
            }
            if resp[0] & 0x80 == 0 {
                return true;
            }
        }
        false
    })
}

/// SD card session over SPI (`embedded_sdmmc::SdCard` as block
/// device): `probe` acquires the card; `read_sector` serves the
/// filesystem layer one 512 B block at a time. Re-probing calls
/// `mark_card_uninit` (and drops the bus to 400 kHz) so
/// acquisition reruns from CMD0 — the hot-swap reinsert path.
pub struct SdProbe {
    spi: Option<Spi<'static, Blocking>>,
    card: Option<SdCard<SdSpiDevice, Delay>>,
    present: bool,
}

impl SdProbe {
    pub fn new(spi: Spi<'static, Blocking>) -> Self {
        Self {
            spi: Some(spi),
            card: None,
            present: false,
        }
    }

    pub fn probe(&mut self) -> Result<SdInfo, SdFail> {
        self.present = false;
        if self.card.is_none() {
            let spi = self.spi.take().expect("spi taken once");
            let dev = SdSpiDevice {
                spi,
                delay: Delay::new(),
            };
            self.card = Some(SdCard::new_with_options(
                dev,
                Delay::new(),
                AcquireOpts {
                    use_crc: false,
                    // The main loop retries every 5 s; a small retry
                    // budget keeps a present-but-slow card bounded
                    // and avoids the default ~5 s blocking acquire.
                    acquire_retries: 2,
                    ..Default::default()
                },
            ));
        }
        // embedded-sdmmc's acquire retries CMD0 internally for
        // seconds when no card drives MISO. Poll one raw CMD0 with
        // a short bounded byte budget first so an empty slot costs
        // <1 ms instead of freezing the single-threaded UI loop.
        let card = self.card.as_ref().expect("card just set");
        if !card_responds(card) {
            return Err(SdFail::NotReady);
        }
        let total_mib = {
            card.mark_card_uninit();
            card.spi(|d| d.set_slow());
            let blocks = BlockDevice::num_blocks(card).map_err(|e| map_sdcard_err(&e))?;
            card.spi(|d| d.set_fast());
            (u64::from(blocks.0) * 512) / (1024 * 1024)
        };
        self.present = true;
        let free_mib = self.read_free_mib();
        Ok(SdInfo {
            total_mib: total_mib as u32,
            free_mib,
        })
    }

    /// Read one 512-byte sector by LBA on the probed session.
    pub fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), SdFail> {
        if !self.present {
            return Err(SdFail::NotReady);
        }
        let card = self.card.as_ref().ok_or(SdFail::NotReady)?;
        let mut blocks = [Block { contents: *buf }];
        BlockDevice::read(card, &mut blocks, BlockIdx(lba))
            .map_err(|_| SdFail::BlockRead)?;
        buf.copy_from_slice(&blocks[0].contents);
        Ok(())
    }
    /// Write one 512-byte sector by LBA on the probed session.
    pub fn write_sector(&mut self, lba: u32, buf: &[u8; 512]) -> Result<(), SdFail> {
        if !self.present {
            return Err(SdFail::NotReady);
        }
        let card = self.card.as_ref().ok_or(SdFail::NotReady)?;
        let blocks = [Block { contents: *buf }];
        BlockDevice::write(card, &blocks, BlockIdx(lba)).map_err(|_| SdFail::BlockWrite)?;
        Ok(())
    }

    /// No card clock runs in SPI mode between transactions; the
    /// bus idles on its own. Kept for caller compatibility.
    pub fn stop_card_clock(&mut self) {}

    /// Free space in MiB from the on-card filesystem, if readable:
    /// volume boot sector at LBA 0 (or behind an MBR partition),
    /// then FAT32 FSInfo or exFAT percent-in-use.
    fn read_free_mib(&mut self) -> Option<u32> {
        let mut sector0 = [0u8; 512];
        self.read_sector(0, &mut sector0).ok()?;
        let vol_lba = volume_lba(&sector0)?;
        let mut vol = [0u8; 512];
        if vol_lba == 0 {
            vol.copy_from_slice(&sector0);
        } else {
            self.read_sector(vol_lba, &mut vol).ok()?;
        }
        if &vol[3..11] == b"EXFAT   " {
            return exfat_free_mib(&vol);
        }
        if u16le(&vol, 11) != 512 {
            return None;
        }
        let fsinfo_sector = u32::from(u16le(&vol, 48));
        if fsinfo_sector == 0 || fsinfo_sector > 16 {
            return None;
        }
        let mut fsinfo = [0u8; 512];
        self.read_sector(vol_lba + fsinfo_sector, &mut fsinfo).ok()?;
        fat32_free_mib(&vol, &fsinfo)
    }
    /// Free MiB from the filesystem headers on the live session.
    pub fn free_mib(&mut self) -> Option<u32> {
        self.read_free_mib()
    }
}


impl crate::drivers::sd_fs::BlockDev for SdProbe {
    fn read_sector(&mut self, lba: u32, buf: &mut [u8; 512]) -> Result<(), crate::drivers::sd_fs::FsErr> {
        self.read_sector(lba, buf)
            .map_err(|_| crate::drivers::sd_fs::FsErr::Io)
    }
    fn write_sector(&mut self, lba: u32, buf: &[u8; 512]) -> Result<(), crate::drivers::sd_fs::FsErr> {
        self.write_sector(lba, buf)
            .map_err(|_| crate::drivers::sd_fs::FsErr::Io)
    }
}

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// LBA of the volume boot sector: 0 for a superfloppy layout, the
/// first partition's LBA start behind an MBR.
fn volume_lba(b: &[u8; 512]) -> Option<u32> {
    let bps = u16le(b, 11);
    let plausible_bpb = (b[0] == 0xEB || b[0] == 0xE9)
        && (512..=4096).contains(&bps)
        && bps.is_power_of_two()
        && b[13] != 0;
    if plausible_bpb {
        return Some(0);
    }
    if b[510] == 0x55 && b[511] == 0xAA {
        let ptype = b[446 + 4];
        let lba = u32le(b, 446 + 8);
        if ptype != 0 && lba > 0 {
            return Some(lba);
        }
    }
    None
}

/// FAT32 free MiB from the FSInfo sector (free cluster count at
/// offset 488, guarded by both signatures and the BPB cluster total).
fn fat32_free_mib(vol: &[u8; 512], fsinfo: &[u8; 512]) -> Option<u32> {
    if u32le(fsinfo, 0) != 0x4161_5252 || u32le(fsinfo, 484) != 0x6141_7272 {
        return None;
    }
    let free_clusters = u64::from(u32le(fsinfo, 488));
    if free_clusters == 0xFFFF_FFFF {
        return None;
    }
    let spc = u64::from(vol[13]);
    if spc == 0 {
        return None;
    }
    let reserved = u64::from(u16le(vol, 14));
    let nfats = u64::from(vol[16]);
    let total16 = u64::from(u16le(vol, 19));
    let total32 = u64::from(u32le(vol, 32));
    let total = if total16 > 0 { total16 } else { total32 };
    let fat_size = u64::from(u32le(vol, 36));
    let data_sectors = total.checked_sub(reserved + nfats * fat_size)?;
    let clusters = data_sectors / spc;
    if clusters == 0 || free_clusters > clusters {
        return None;
    }
    Some(((free_clusters * spc * 512) / (1024 * 1024)) as u32)
}

/// exFAT free MiB from the boot sector's PercentInUse byte
/// (offset 112) over the cluster heap.
fn exfat_free_mib(vol: &[u8; 512]) -> Option<u32> {
    let pct_in_use = u64::from(vol[112]);
    let clusters = u64::from(u32le(vol, 92));
    let shift = u32::from(vol[108]) + u32::from(vol[109]);
    if pct_in_use > 100 || clusters == 0 || shift > 31 {
        return None;
    }
    let total_mib = clusters * (1u64 << shift) / (1024 * 1024);
    Some((total_mib * (100 - pct_in_use) / 100) as u32)
}
