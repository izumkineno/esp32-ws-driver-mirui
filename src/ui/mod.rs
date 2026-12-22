//! UI layer: the two-page home screen (function list + resource
//! monitor) as one paint-only mirui component (`home`), its 5x7
//! bitmap text helpers (`text`), and the app-facing install entry
//! points (`install`, `font_manager`).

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

/// Register the model seeded with `initial`, register the single
/// home view, and compose it full-area. Returns the model handle
/// (the main loop's write path for snapshots and page changes).
pub fn install<B: Surface, F: RendererFactory<B>>(
    app: &mut App<B, F>,
    initial: MonitorSnapshot,
) -> MonitorHandle {
    let handle = app.add_model(MonitorModel::from_snapshot(&initial)).finish();
    app.with_widget(home::home_demo_render::view());
    let root = app.spawn_root().id();
    app.compose(root, home::build_home(handle.clone()));
    MonitorHandle { model: handle }
}
