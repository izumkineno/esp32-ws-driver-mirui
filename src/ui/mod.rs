//! UI layer: paint-only mirui band components (`components`),
//! one folder per page (`pages`), the shared design system
//! (`theme`), and the `PageView` shell (`shell`) that hosts a
//! single page at a time so only the selected page's subtree is
//! resident. App-facing entry points: `install`, `font_manager`,
//! `app_theme`, and the perf-bar/dead-pixel helpers re-exported
//! here for the main loop.

pub(crate) mod theme;
mod components;
mod pages;
mod shell;

use mirui::core::cache::MaxSize;
use mirui::core::resource::ResourceManager;
use mirui::prelude::*;
use mirui::render::font::{Font, FontManager};

use crate::logic::model::{MonitorModel, MonitorSnapshot};

/// Re-exported so callers can name the install return type here or
/// via `crate::logic::model` interchangeably (same item).
pub use crate::logic::model::MonitorHandle;

pub(crate) use components::perf_bar::{perf_bar_entity, poke_perf_bar};
pub(crate) use pages::dead_pixel_color;
pub(crate) use theme::app_theme;

/// Bounded font manager (32 KiB byte bound), copied from
/// `app-mirui-core`: registered for parity with the demo shell;
/// the single view draws bitmap glyphs and never shapes text, so
/// the cache stays empty.
pub fn font_manager() -> FontManager {
    ResourceManager::new(MaxSize::Bytes(32 * 1024), Font::default())
}

/// Register the model seeded with `initial`, register the
/// `PageView<u8>` widget plus every band/page view, and compose
/// `build_home`. Returns the model handle (the main loop's write
/// path for snapshots and page changes); the perf bar entity is
/// resolved live via `perf_bar_entity` because PageView may
/// destroy and recreate the perf page.
pub fn install<B: Surface, F: RendererFactory<B>>(
    app: &mut App<B, F>,
    initial: MonitorSnapshot,
) -> MonitorHandle {
    let handle = app.add_model(MonitorModel::from_snapshot(&initial)).finish();
    app.with_widget(components::header::home_header_render::view());
    app.with_widget(components::footer::home_footer_render::view());
    app.with_widget(components::list::home_list_render::view());
    app.with_widget(pages::home_battery_render::view());
    app.with_widget(pages::home_system_render::view());
    app.with_widget(pages::clock_background_render::view());
    app.with_widget(pages::clock_header_render::view());
    app.with_widget(pages::clock_halo_small_render::view());
    app.with_widget(pages::clock_doro_small_render::view());
    app.with_widget(pages::clock_halo_focus_render::view());
    app.with_widget(pages::clock_doro_focus_render::view());
    app.with_widget(pages::clock_big_render::view());
    app.with_widget(pages::clock_focus_time_render::view());
    app.with_widget(pages::clock_bubble_render::view());
    app.with_widget(pages::clock_hints_render::view());
    app.with_widget(pages::home_monitor_render::view());
    app.with_widget(pages::home_sd_render::view());
    app.with_widget(pages::home_text_render::view());
    app.with_widget(pages::home_mp3_render::view());
    app.with_widget(pages::home_audio_render::view());
    app.with_widget(pages::home_fx_render::view());
    app.with_widget(pages::home_wifi_render::view());
    app.with_widget(pages::home_ble_render::view());
    app.with_widget(pages::home_mic_render::view());
    app.with_widget(pages::home_screen_test_render::view());
    app.with_widget(pages::perf_background_render::view());
    app.with_widget(pages::perf_header_render::view());
    app.with_widget(pages::perf_stats_bar_render::view());
    app.with_widget(pages::perf_stats_ring_render::view());
    app.with_widget(pages::perf_button_render::view());
    app.with_widget(components::perf_bar::home_perf_bar_render::view());
    app.with_widget(components::perf_quad::home_perf_quad_render::view());
    app.with_widget(mirui::ui::widgets::page_view::view::<u8>());
    let root = app.spawn_root().id();
    app.compose(root, shell::build_home(handle.clone()));
    MonitorHandle { model: handle }
}
