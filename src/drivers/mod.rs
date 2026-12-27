//! Hardware device drivers (board peripherals behind small APIs):
//! ST77916 QSPI display, CST816S touch, LEDC backlight, the
//! 1-bit SDMMC card probe, PCM5101 I2S audio output, ICS-43434 I2S1
//! microphone capture (`mic`), and the
//! PCF85063A RTC (`rtc`).
//! WiFi SoftAP/STA provisioning portal (`wifi`).
//! Copied/adapted from the wsesp32-rs mirui-core firmware drivers.

pub mod backlight;
pub mod audio_out;
pub mod display;
pub mod sd_card;
pub mod sd_fs;
pub mod sd_write;
pub mod internal_fs;
pub mod internal_flash;
pub mod wifi;
pub mod mic;
pub mod ble;
pub mod touch;
pub mod rtc;
