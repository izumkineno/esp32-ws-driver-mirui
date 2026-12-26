//! ESP32-S3 platform glue: peripheral/heap init (`board`), the
//! mirui `Surface` binding display+touch+backlight drivers
//! (`surface`), and esp-hal data sources (battery ADC, flash
//! partition table) in `power`.

pub mod board;
pub mod dbglog;
pub mod power;
pub mod surface;
