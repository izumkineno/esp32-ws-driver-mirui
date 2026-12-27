//! ESP platform data sources for the monitor page: battery voltage
//! via the GPIO8 BAT_ADC divider (x3) and the firmware's flash
//! partition size.
//!
//! [`BatteryReader::read_mv`] averages 16 calibrated oneshot
//! readings (curve scheme, returns pin mV directly) and scales by
//! the x3 divider. Percentage and charge state are application
//! logic, handled by `logic::monitor::BatteryGauge`.
//!
//! Flash: partition-table read once at boot (flash IO, cached by the
//! caller). Any failure yields 0.

use esp_hal::{
    analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation},
    peripherals::{ADC1, GPIO8},
    Blocking,
};

/// Battery voltage reader over ADC1 + GPIO8. Call
/// [`BatteryReader::read_mv`] at 1 Hz; each call performs a
/// 16-sample average and returns the divided-out terminal voltage.
pub struct BatteryReader<'d> {
    adc: Adc<'d, ADC1<'d>, Blocking>,
    pin: AdcPin<GPIO8<'d>, ADC1<'d>, AdcCalCurve<ADC1<'d>>>,
}

impl<'d> BatteryReader<'d> {
    /// Configure ADC1 channel for GPIO8 at 11 dB attenuation with
    /// curve calibration (readings come back as pin millivolts).
    pub fn new(adc1: ADC1<'d>, gpio8: GPIO8<'d>) -> Self {
        let mut config = AdcConfig::<ADC1<'d>>::new();
        let pin = config
            .enable_pin_with_cal::<_, AdcCalCurve<ADC1<'d>>>(gpio8, Attenuation::_11dB)
            .expect("battery ADC pin init failed");
        let adc = Adc::new(adc1, config).expect("battery ADC init failed");
        Self { adc, pin }
    }

    /// Sample the battery terminal voltage once (x3 divider
    /// applied). Values below `logic::monitor::BATTERY_ABSENT_MV`
    /// indicate no battery / deeply discharged.
    pub fn read_mv(&mut self) -> u16 {
        // 16-sample average of calibrated pin millivolts.
        let mut sum: u32 = 0;
        for _ in 0..16 {
            sum += u32::from(self.adc.read_blocking(&mut self.pin).unwrap_or(0));
        }
        let vadc_mv = sum / 16;
        (vadc_mv * 3).min(u32::from(u16::MAX)) as u16
    }
}

/// (offset, size) of the first APP partition (the bootloader boots
/// it), parsed from the ESP partition table at flash offset 0x8000
/// via the ROM spiflash reader. `(0, 0)` on any failure. No
/// esp-storage dependency: esp-storage 0.10 pairs with a newer
/// esp-hal than 1.1.1 (requires Rust 1.95), so the table is parsed
/// directly — entry layout: magic u16 (0x50AA), type u8, subtype u8,
/// offset u32 LE, size u32 LE, 32 bytes each.
pub fn flash_partition() -> (u32, u32) {
    const TABLE_OFFSET: u32 = 0x8000;
    const ENTRY_LEN: usize = 32;
    let mut buf = [0u8; 1024];
    if !read_flash(TABLE_OFFSET, &mut buf) {
        return (0, 0);
    }
    for i in 0..buf.len() / ENTRY_LEN {
        let e = &buf[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
        let magic = u16::from_le_bytes([e[0], e[1]]);
        if magic != 0x50AA {
            break;
        }
        if e[2] == 0x00 {
            let offset = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
            let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]);
            return (offset, size);
        }
    }
    (0, 0)
}

/// `(offset, size)` of the `storage` data partition (internal-flash
/// fallback filesystem) from the same ROM-parsed partition table.
/// `(0, 0)` when absent or malformed.
pub fn storage_partition() -> (u32, u32) {
    const TABLE_OFFSET: u32 = 0x8000;
    const ENTRY_LEN: usize = 32;
    let mut buf = [0u8; 1024];
    if !read_flash(TABLE_OFFSET, &mut buf) {
        return (0, 0);
    }
    for i in 0..buf.len() / ENTRY_LEN {
        let e = &buf[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
        if u16::from_le_bytes([e[0], e[1]]) != 0x50AA {
            break;
        }
        let label = b"storage";
        let name = &e[12..28];
        if name.len() >= label.len()
            && &name[..label.len()] == label
            && name[label.len()..].iter().all(|&b| b == 0)
        {
            let offset = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
            let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]);
            return (offset, size);
        }
    }
    (0, 0)
}

fn read_flash(offset: u32, buf: &mut [u8]) -> bool {
    let rc = unsafe {
        esp_hal::rom::spiflash::esp_rom_spiflash_read(
            offset,
            buf.as_mut_ptr() as *const u32,
            buf.len() as u32,
        )
    };
    rc == 0
}

/// Running firmware image size in KiB (ceil): parses the ESP image
/// at the APP partition offset — 24-byte header (magic 0xE9, segment
/// count at byte 1), 8-byte segment headers (load addr, data len),
/// then padding to 16 bytes plus the appended 32-byte SHA-256.
/// Validated byte-exact against the espflash-produced .bin (this is
/// the *used* figure; the partition size is the capacity). 0 on any
/// parse failure.
pub fn flash_used_kib() -> u32 {
    let (offset, size) = flash_partition();
    if size == 0 {
        return 0;
    }
    let mut hdr = [0u8; 24];
    if !read_flash(offset, &mut hdr) || hdr[0] != 0xE9 {
        return 0;
    }
    let mut pos = 24u32;
    for _ in 0..u32::from(hdr[1]) {
        let mut seg = [0u8; 8];
        if !read_flash(offset + pos, &mut seg) {
            return 0;
        }
        let len = u32::from_le_bytes([seg[4], seg[5], seg[6], seg[7]]);
        pos = pos.checked_add(8 + len).unwrap_or(u32::MAX);
        if pos >= size {
            return 0;
        }
    }
    // Pad to 16-byte boundary, then the 32-byte appended hash.
    let total = pos.div_ceil(16) * 16 + 32;
    total.div_ceil(1024)
}
