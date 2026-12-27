//! Hardware device drivers (board peripherals behind small APIs):
//! ST77916 QSPI display, CST816S touch, LEDC backlight, the
//! 1-bit SDMMC card probe, and PCM5101 I2S audio output.
//! WiFi SoftAP/STA provisioning portal (`wifi`).
//! Copied/adapted from the wsesp32-rs mirui-core firmware drivers.

pub mod backlight;
pub mod audio_out;
pub mod display;
pub mod sd_card;
pub mod sd_fs;
pub mod sd_write;
pub mod wifi;
pub mod ble;
pub mod touch;
