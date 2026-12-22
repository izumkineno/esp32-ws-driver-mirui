//! Pure monitor calculations (no hardware access): CPU busy
//! percentage and the battery gauge. Hardware samples arrive as
//! plain values from `esp::power`; this module turns them into
//! display quantities.

use crate::logic::model::{BATTERY_STATE_CHARGING, BATTERY_STATE_DISCHARGING, BATTERY_STATE_FULL, BATTERY_STATE_NONE};

/// CPU busy percentage over a sampling window: busy microseconds
/// (default rate) divided by elapsed microseconds, clamped to 100.
pub fn cpu_pct(busy_us: u64, elapsed_us: u64) -> u8 {
    if elapsed_us == 0 {
        return 0;
    }
    ((busy_us * 100 / elapsed_us).min(100)) as u8
}

/// Battery-absent threshold on the divided (x3-scaled) terminal
/// voltage: below this the cell is considered absent or deeply
/// discharged (also covers the floating-ADC no-battery case).
pub const BATTERY_ABSENT_MV: u16 = 2500;

/// Li-ion percentage from terminal voltage, quadratic discharge
/// fit `pct = (-v^2 + 9016*v - 19189000) / 10000`, clamped 0..=100.
/// The board has no fuel gauge (ETA6098 charger only), so this is
/// an estimate, biased optimistic under load.
pub fn battery_pct(battery_mv: u16) -> u8 {
    let v = i64::from(battery_mv);
    let pct_raw = (-(v * v) + 9016 * v - 19_189_000) / 10_000;
    pct_raw.clamp(0, 100) as u8
}

/// Stateful battery gauge: percentage from the voltage curve plus
/// a charge state inferred from the voltage trend between 1 Hz
/// samples (no charge-status signal reaches the ESP32 — the
/// ETA6098 STAT pin drives only the CHG LED).
#[derive(Default)]
pub struct BatteryGauge {
    prev_mv: Option<u16>,
}

impl BatteryGauge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one terminal-voltage sample. Returns `(pct, state)`
    /// with state 0 = none/unknown, 1 = discharging,
    /// 2 = charging (rising >= 60 mV/sample), 3 = full (>= 4080 mV).
    pub fn update(&mut self, battery_mv: u16) -> (u8, u8) {
        if battery_mv < BATTERY_ABSENT_MV {
            self.prev_mv = Some(battery_mv);
            return (0, BATTERY_STATE_NONE);
        }
        let pct = battery_pct(battery_mv);
        let state = if battery_mv >= 4080 {
            BATTERY_STATE_FULL
        } else {
            match self.prev_mv {
                Some(prev) if i32::from(battery_mv) - i32::from(prev) >= 60 => {
                    BATTERY_STATE_CHARGING
                }
                _ => BATTERY_STATE_DISCHARGING,
            }
        };
        self.prev_mv = Some(battery_mv);
        (pct, state)
    }
}
