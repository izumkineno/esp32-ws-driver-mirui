//! PCF85063A real-time clock driver (I2C address 0x51) on the shared
//! I2C0 bus (`crate::esp::i2c_bus`, also used by the CST816S touch
//! sampler on CPU1).
//!
//! Only the time-of-day/date registers are used: no alarm, timer, or
//! interrupt output support.

use crate::esp::i2c_bus::{write, write_read};

const ADDRESS: u8 = 0x51;
const REG_CONTROL_1: u8 = 0x00;
/// Seconds register; minute/hour/day/weekday/month/year follow it
/// contiguously, so time transfers are single bursts from here.
const REG_SECONDS: u8 = 0x04;
const CONTROL_1_STOP: u8 = 0x20;
const SECONDS_OSCILLATOR_STOPPED: u8 = 0x80;
const EPOCH_YEAR: u16 = 1970;
const MAX_YEAR: u16 = 2069;
const SECONDS_PER_DAY: u64 = 86_400;

/// Broken-down calendar time in UTC, 24-hour mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DateTime {
    pub year: u16,    // 1970..=2069
    pub month: u8,    // 1..=12
    pub day: u8,      // 1..=days_in_month
    pub weekday: u8,  // 0=Sunday .. 6=Saturday
    pub hour: u8,     // 0..=23 (24h mode)
    pub minute: u8,   // 0..=59
    pub second: u8,   // 0..=59
}

impl DateTime {
    pub fn is_valid(self) -> bool {
        (EPOCH_YEAR..=MAX_YEAR).contains(&self.year)
            && (1..=12).contains(&self.month)
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.weekday <= 6
            && self.hour <= 23
            && self.minute <= 59
            && self.second <= 59
    }

    /// Converts a Unix timestamp (seconds since 1970-01-01T00:00:00Z) to
    /// broken-down UTC. Returns `None` outside 1970..=2069.
    pub fn from_unix_seconds(timestamp: u64) -> Option<Self> {
        let mut days = timestamp / SECONDS_PER_DAY;
        let secs_of_day = timestamp % SECONDS_PER_DAY;
        // 1970-01-01 was a Thursday (weekday 4, with 0=Sunday).
        let weekday = ((days + 4) % 7) as u8;

        let mut year = EPOCH_YEAR;
        while year <= MAX_YEAR {
            let year_days = if is_leap_year(year) { 366 } else { 365 };
            if days < year_days {
                break;
            }
            days -= year_days;
            year += 1;
        }
        if year > MAX_YEAR {
            return None;
        }

        let mut month = 1u8;
        while month <= 12 {
            let month_days = u64::from(days_in_month(year, month));
            if days < month_days {
                break;
            }
            days -= month_days;
            month += 1;
        }
        // `days` is now the 0-based day within `month` (< 31); the loops
        // above guarantee year/month are in range.
        Some(Self {
            year,
            month,
            day: (days + 1) as u8,
            weekday,
            hour: (secs_of_day / 3_600) as u8,
            minute: ((secs_of_day % 3_600) / 60) as u8,
            second: (secs_of_day % 60) as u8,
        })
    }

    /// Inverse of [`DateTime::from_unix_seconds`]; `None` unless
    /// [`DateTime::is_valid`].
    pub fn to_unix_seconds(self) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        let mut days: u64 = 0;
        for year in EPOCH_YEAR..self.year {
            days += if is_leap_year(year) { 366 } else { 365 };
        }
        for month in 1..self.month {
            days += u64::from(days_in_month(self.year, month));
        }
        days += u64::from(self.day - 1);
        Some(
            days * SECONDS_PER_DAY
                + u64::from(self.hour) * 3_600
                + u64::from(self.minute) * 60
                + u64::from(self.second),
        )
    }
}

/// One RTC reading: the decoded time plus the oscillator-stopped flag.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Reading {
    pub datetime: DateTime,
    pub oscillator_stopped: bool,
}

impl Reading {
    pub fn is_valid(&self) -> bool {
        !self.oscillator_stopped && self.datetime.is_valid()
    }
}

#[derive(Debug)]
pub enum RtcError {
    I2c(#[allow(dead_code)] esp_hal::i2c::master::Error),
    InvalidDateTime,
    InvalidData,
}

impl From<esp_hal::i2c::master::Error> for RtcError {
    fn from(error: esp_hal::i2c::master::Error) -> Self {
        Self::I2c(error)
    }
}

fn is_leap_year(year: u16) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Checked BCD decode: both nibbles must be decimal digits.
fn decode_bcd(value: u8) -> Result<u8, RtcError> {
    let tens = value >> 4;
    let ones = value & 0x0f;
    if tens > 9 || ones > 9 {
        return Err(RtcError::InvalidData);
    }
    Ok(tens * 10 + ones)
}

/// BCD encode; callers only pass values already range-checked <= 99.
fn encode_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

/// Configures Control_1: CAP_SEL=1 (12.5 pF load capacitance), 24-hour
/// mode (12_24=0), oscillator running (STOP=0). Reads Control_1 back
/// and logs it.
pub fn init() -> Result<(), RtcError> {
    write(ADDRESS, &[REG_CONTROL_1, 0x01])?;
    let mut control_1 = [0u8; 1];
    write_read(ADDRESS, &[REG_CONTROL_1], &mut control_1)?;
    crate::dlog!(
        "[INFO][{}] RTC: PCF85063A initialized control_1=0x{:02X}",
        module_path!(),
        control_1[0]
    );
    Ok(())
}

/// Reads seconds..year (registers 0x04..=0x0A) in one burst.
///
/// A semantically out-of-range calendar value (e.g. month 0) is returned
/// as-is in the [`Reading`] — check [`Reading::is_valid`] — but a BCD
/// digit above 9 is [`RtcError::InvalidData`]. The weekday register is
/// binary (masked raw value), not BCD.
pub fn read_time() -> Result<Reading, RtcError> {
    let mut raw = [0u8; 7];
    write_read(ADDRESS, &[REG_SECONDS], &mut raw)?;
    Ok(Reading {
        oscillator_stopped: (raw[0] & SECONDS_OSCILLATOR_STOPPED) != 0,
        datetime: DateTime {
            year: EPOCH_YEAR + u16::from(decode_bcd(raw[6])?),
            month: decode_bcd(raw[5] & 0x1f)?,
            day: decode_bcd(raw[3] & 0x3f)?,
            weekday: raw[4] & 0x07,
            hour: decode_bcd(raw[2] & 0x3f)?,
            minute: decode_bcd(raw[1] & 0x7f)?,
            second: decode_bcd(raw[0] & 0x7f)?,
        },
    })
}

/// Sets the RTC time. The oscillator is stopped (Control_1 STOP bit)
/// while the registers are written so the new time lands on an exact
/// seconds boundary, and is always restarted afterwards — even when a
/// write fails, in which case the first error is returned.
pub fn write_time(datetime: DateTime) -> Result<(), RtcError> {
    if !datetime.is_valid() {
        return Err(RtcError::InvalidDateTime);
    }

    let mut control_1 = [0u8; 1];
    write_read(ADDRESS, &[REG_CONTROL_1], &mut control_1)?;
    let running = control_1[0] & !CONTROL_1_STOP;

    // Seconds with the OS bit cleared (writing seconds clears OS);
    // weekday is a raw binary value, the other fields are BCD.
    let burst = [
        REG_SECONDS,
        encode_bcd(datetime.second) & 0x7f,
        encode_bcd(datetime.minute),
        encode_bcd(datetime.hour),
        encode_bcd(datetime.day),
        datetime.weekday & 0x07,
        encode_bcd(datetime.month),
        encode_bcd((datetime.year - EPOCH_YEAR) as u8),
    ];

    let mut first_error: Option<RtcError> = None;
    if let Err(error) = write(ADDRESS, &[REG_CONTROL_1, control_1[0] | CONTROL_1_STOP]) {
        first_error = Some(error.into());
    } else if let Err(error) = write(ADDRESS, &burst) {
        first_error = Some(error.into());
    }
    // Always clear STOP (restoring the other Control_1 bits as read),
    // even when an earlier write failed.
    if let Err(error) = write(ADDRESS, &[REG_CONTROL_1, running]) {
        if first_error.is_none() {
            first_error = Some(error.into());
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
