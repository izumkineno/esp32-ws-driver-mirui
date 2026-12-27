//! Home shell: a `PageView` driven by `model.page()` constructs
//! only the selected page's subtree and despawns the retired
//! page, so inactive pages stay non-resident (no entities,
//! bindings, or prop churn). `create_home_page` routes each
//! `PAGE_*` route to its page compose fn in `pages`.

use mirui::prelude::*;
use mirui::ui::widgets::page_view::CreatePage;

use crate::logic::model::{
    MonitorModel, PAGE_AUDIO, PAGE_BATTERY, PAGE_BLE, PAGE_CLOCK, PAGE_FX, PAGE_LIST, PAGE_MIC,
    PAGE_MONITOR, PAGE_MP3, PAGE_PERF, PAGE_SCREEN_TEST, PAGE_SD, PAGE_SYSTEM, PAGE_TEXT, PAGE_WIFI,
};

use super::pages::{
    page_audio, page_battery, page_ble, page_clock, page_fx, page_list, page_mic, page_monitor,
    page_mp3, page_perf, page_screen_test, page_sd, page_system, page_text, page_wifi,
};

#[compose]
pub(crate) fn build_home(model: model!(MonitorModel)) {
    ui! {
        Column (grow: 1.0) {
            PageView (page: ${ model.page() }, width: 360, height: 336) on CreatePage(create_home_page::callback(model))
        }
    };
}

#[event]
pub(crate) fn create_home_page(
    event: event!(CreatePage<u8>),
    model: model!(MonitorModel),
) -> Entity {
    match *event.route() {
        PAGE_LIST => ui! { page_list(model) },
        PAGE_MONITOR => ui! { page_monitor(model) },
        PAGE_BATTERY => ui! { page_battery(model) },
        PAGE_SD => ui! { page_sd(model) },
        PAGE_TEXT => ui! { page_text(model) },
        PAGE_MP3 => ui! { page_mp3(model) },
        PAGE_AUDIO => ui! { page_audio(model) },
        PAGE_FX => ui! { page_fx(model) },
        PAGE_WIFI => ui! { page_wifi(model) },
        PAGE_PERF => ui! { page_perf(model) },
        PAGE_SCREEN_TEST => ui! { page_screen_test(model) },
        PAGE_SYSTEM => ui! { page_system(model) },
        PAGE_CLOCK => ui! { page_clock(model) },
        PAGE_BLE => ui! { page_ble(model) },
        PAGE_MIC => ui! { page_mic(model) },
        _ => ui! { page_list(model) },
    }
}
