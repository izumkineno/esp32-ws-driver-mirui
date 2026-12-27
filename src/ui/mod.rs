//! UI layer: the home screen (paint-only mirui band
//! components in `home`), hosted one page at a time by a
//! `PageView` so only the selected page's subtree is
//! resident, its 5x7 bitmap text helpers (`text`), and the
//! app-facing install entry points (`install`, `font_manager`).

pub mod home;
pub mod text;

use mirui::core::cache::MaxSize;
use mirui::core::resource::ResourceManager;
use mirui::prelude::*;
use mirui::render::font::{Font, FontManager};

use crate::logic::model::{MonitorHandle, MonitorModel, MonitorSnapshot};


/// Bounded font manager (32 KiB byte bound), copied from
/// `app-mirui-core`: registered for parity with the demo shell;
/// the single view draws bitmap glyphs and never shapes text, so
/// the cache stays empty.
pub fn font_manager() -> FontManager {
    ResourceManager::new(MaxSize::Bytes(32 * 1024), Font::default())
}

/// Register the model seeded with `initial`, register the
/// `PageView<u8>` widget plus the home band views, and
/// compose `build_home`. Returns the model handle (the main
/// loop's write path for snapshots and page changes); the
/// perf bar entity is resolved live via `home::perf_bar_entity`
/// because PageView may destroy and recreate the perf page.
pub fn install<B: Surface, F: RendererFactory<B>>(
    app: &mut App<B, F>,
    initial: MonitorSnapshot,
) -> MonitorHandle {
    let handle = app.add_model(MonitorModel::from_snapshot(&initial)).finish();
    app.with_widget(home::home_header_render::view());
    app.with_widget(home::home_list_render::view());
    app.with_widget(home::home_footer_render::view());
    app.with_widget(home::home_monitor_render::view());
    app.with_widget(home::home_sd_render::view());
    app.with_widget(home::home_text_render::view());
    app.with_widget(home::home_mp3_render::view());
    app.with_widget(home::home_audio_render::view());
    app.with_widget(home::home_fx_render::view());
    app.with_widget(home::home_wifi_render::view());
    app.with_widget(home::home_screen_test_render::view());
    app.with_widget(home::home_perf_stats_render::view());
    app.with_widget(home::home_perf_bar_render::view());
    app.with_widget(home::home_perf_quad_render::view());
    app.with_widget(mirui::ui::widgets::page_view::view::<u8>());
    let root = app.spawn_root().id();
    app.compose(root, home::build_home(handle.clone()));
    MonitorHandle { model: handle }
}
