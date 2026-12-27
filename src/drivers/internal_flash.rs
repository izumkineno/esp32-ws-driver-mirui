//! Internal-flash storage device for the `storage` partition.
//!
//! Adapts the pure [`crate::drivers::internal_fs::FlashIo`] interface to
//! `esp-hal`'s `Flash` driver. The filesystem lives in its own data
//! partition (see `partitions.csv`), so writes/erases never touch mapped
//! code or `.rodata`. All metadata buffers are PSRAM-backed slices.

use esp_hal::flash::{Config as FlashConfig, Flash};
use esp_hal::peripherals::FLASH;
use esp_hal::Blocking;

use crate::drivers::internal_fs::{
    Entry, Extent, FlashIo, InternalFs, MAX_ENTRIES, MAX_EXTENTS,
};

const SECTOR_SIZE: u32 = 4096;

pub struct PartitionFlash {
    flash: Flash<'static, Blocking>,
    base: u32,
    size: u32,
}

impl PartitionFlash {
    fn new(token: FLASH<'static>) -> Option<Self> {
        let (base, size) = crate::esp::power::storage_partition();
        if base == 0 || size < SECTOR_SIZE || size % SECTOR_SIZE != 0 {
            return None;
        }
        let flash = Flash::new(token, FlashConfig::default()).ok()?;
        if base.checked_add(size)? as usize > flash.capacity() {
            return None;
        }
        Some(Self { flash, base, size })
    }

    fn check(&self, off: u32, len: u32) -> Result<u32, ()> {
        let abs = self.base.checked_add(off).ok_or(())?;
        let end = abs.checked_add(len).ok_or(())?;
        let part_end = self.base.checked_add(self.size).ok_or(())?;
        if end > part_end {
            return Err(());
        }
        Ok(abs)
    }
}

impl FlashIo for PartitionFlash {
    fn capacity(&self) -> u32 {
        self.size
    }

    fn read_words(&mut self, off: u32, out: &mut [u32]) -> Result<(), ()> {
        let abs = self.check(off, (out.len() as u32).saturating_mul(4))?;
        self.flash.read(abs, out).map_err(|_| ())
    }

    fn write_words(&mut self, off: u32, data: &[u32]) -> Result<(), ()> {
        let abs = self.check(off, (data.len() as u32).saturating_mul(4))?;
        // SAFETY: the range lies inside the dedicated `storage` data
        // partition, which is not mapped as code/immutable data.
        unsafe { self.flash.write(abs, data) }.map_err(|_| ())
    }

    fn erase_sector(&mut self, off: u32) -> Result<(), ()> {
        let abs = self.check(off, SECTOR_SIZE)?;
        // SAFETY: same unmapped storage-partition guarantee as write.
        unsafe { self.flash.erase(abs, abs + SECTOR_SIZE) }.map_err(|_| ())
    }
}

pub type FirmwareFs = InternalFs<PartitionFlash>;

/// Construct the internal fallback filesystem when the `storage` partition
/// exists. Mounting is deferred to the first routed operation so boot cost
/// is paid only when the SD card is actually absent.
pub fn new_firmware_fs(flash: FLASH<'static>) -> Option<FirmwareFs> {
    let dev = PartitionFlash::new(flash)?;
    let entries = crate::esp::board::alloc_psram_slice::<Entry>(MAX_ENTRIES);
    let extents = crate::esp::board::alloc_psram_slice::<Extent>(MAX_EXTENTS);
    Some(InternalFs::new(dev, entries, extents))
}
