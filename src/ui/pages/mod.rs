//! One folder per page: each module owns its band component(s),
//! `#[view]` render, and `#[compose]` page constructor. This
//! module re-exports the compose fns for the shell router and the
//! render fns for `install` registration.

pub(crate) mod audio;
pub(crate) mod battery;
pub(crate) mod ble;
pub(crate) mod clock;
pub(crate) mod fx;
pub(crate) mod list;
pub(crate) mod mic;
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
pub(crate) use ble::{home_ble_render, page_ble};
pub(crate) use clock::{
    clock_background_render, clock_big_render, clock_bubble_render, clock_doro_focus_render,
    clock_doro_small_render, clock_focus_time_render, clock_halo_focus_render,
    clock_halo_small_render, clock_header_render, clock_hints_render, page_clock,
};
pub(crate) use fx::{home_fx_render, page_fx};
pub(crate) use list::page_list;
pub(crate) use mic::{home_mic_render, page_mic};
pub(crate) use monitor::{home_monitor_render, page_monitor};
pub(crate) use mp3::{home_mp3_render, page_mp3};
pub(crate) use perf::{
    page_perf, perf_background_render, perf_button_render, perf_header_render,
    perf_stats_bar_render, perf_stats_ring_render,
};
pub(crate) use screen_test::{dead_pixel_color, home_screen_test_render, page_screen_test};
pub(crate) use sd::{home_sd_render, page_sd};
pub(crate) use system::{home_system_render, page_system};
pub(crate) use text_reader::{home_text_render, page_text};
pub(crate) use wifi::{home_wifi_render, page_wifi};
