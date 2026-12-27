//! One folder per page: each module owns its band component(s),
//! `#[view]` render, and `#[compose]` page constructor. This
//! module re-exports the compose fns for the shell router and the
//! render fns for `install` registration.

pub(crate) mod audio;
pub(crate) mod battery;
pub(crate) mod fx;
pub(crate) mod list;
pub(crate) mod monitor;
pub(crate) mod mp3;
pub(crate) mod perf;
pub(crate) mod screen_test;
pub(crate) mod sd;
pub(crate) mod system;
pub(crate) mod text_reader;
pub(crate) mod wifi;

pub(crate) use audio::{home_audio_render, page_audio};
pub(crate) use battery::{home_battery_render, page_battery};
pub(crate) use fx::{home_fx_render, page_fx};
pub(crate) use list::page_list;
pub(crate) use monitor::{home_monitor_render, page_monitor};
pub(crate) use mp3::{home_mp3_render, page_mp3};
pub(crate) use perf::{home_perf_stats_render, page_perf};
pub(crate) use screen_test::{dead_pixel_color, home_screen_test_render, page_screen_test};
pub(crate) use sd::{home_sd_render, page_sd};
pub(crate) use system::{home_system_render, page_system};
pub(crate) use text_reader::{home_text_render, page_text};
pub(crate) use wifi::{home_wifi_render, page_wifi};
