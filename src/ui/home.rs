//! Two-page home UI split into four paint-only band components
//! stacked in one area: `HomeHeader` (FUNCTIONS title), `HomeList`
//! (scrollable function list), `HomeFooter` (drag hint) and
//! `HomeMonitor` (resource monitor page). List bands are visible
//! on page 0, the monitor on page 1. Splitting by band bounds the
//! repaint damage to the band whose props changed (e.g. only the
//! 240 px list band while scrolling) instead of the whole 336 px
//! widget. All text is stamped from a 5x7 bitmap font (the
//! `app-mirui-core` CoreDemo technique); no Text widgets exist.
//! Metric props are gated to `Fixed::ZERO` while the list page is
//! showing, mirroring the CoreDemo compose bindings.

use mirui::prelude::draw::*;
use mirui::prelude::backend::{ColorFormat, Texture};
use mirui::prelude::*;
use mirui::ui::theme::{ColorToken, ThemedColor};
use crate::logic::model::{
    MonitorModel, BATTERY_STATE_CHARGING, BATTERY_STATE_DISCHARGING,
    BATTERY_STATE_FULL, BATTERY_STATE_NONE, LIST_ITEM_COUNT, LIST_MAX_SCROLL,
    LIST_ROW_H, LIST_VIEWPORT_H, PAGE_LIST, PAGE_MONITOR, PAGE_MP3, PAGE_SD,
    PAGE_TEXT, SD_ACT_ACTIVATE, SD_ACT_AUDIO, SD_ACT_BACK, SD_ACT_LEAVE, SD_ACT_MOUNT, SD_ACT_MP3_STOP,
    SD_ACT_MP3_TOGGLE, SD_ACT_TEXT_NEXT, SD_ACT_TEXT_PREV, SD_ROW_H, SD_VIEW_H,
};
use crate::logic::model::{
    gain_q15_of, AUDIO_TRACK_X0, AUDIO_TRACK_X1, FX_TRACK_X0, FX_TRACK_X1, GAIN_DB_X10_MAX,
    GAIN_DB_X10_MIN, PAGE_AUDIO, PAGE_FX, PAGE_PERF, PAGE_SCREEN_TEST, PAGE_WIFI,
    SCREEN_MODE_BACKLIGHT, SCREEN_MODE_DEAD_PIXEL, SCREEN_MODE_MENU, SCREEN_MODE_TOUCH,
    screen_ui_mode, WIFI_ACT_START, WIFI_ACT_STOP,
};
use crate::logic::sd_browser::{
    dir_depth, entry_count, entry_kind, entry_name, text_name, text_window, ENTRY_KIND_DIR,
    ENTRY_KIND_MP3, ENTRY_KIND_TXT,
};
use super::text::{glyph, norm_byte, NumBuf};

/// Re-exported so callers can name the install return type here or
/// via `crate::logic::model` interchangeably (same item).
pub use crate::logic::model::MonitorHandle;

mod audio;
mod footer;
mod fx;
mod header;
mod list;
mod monitor;
mod mp3;
mod sd;
mod text_reader;
mod wifi;
mod perf;
mod screen_test;
use perf::{HomePerfBar, HomePerfQuad, HomePerfStats, quadrant_overlap};
use screen_test::HomeScreenTest;

use audio::HomeAudio;
use footer::HomeFooter;
use fx::HomeFx;
use header::HomeHeader;
use list::HomeList;
use monitor::HomeMonitor;
use mp3::HomeMp3;
use sd::HomeSd;
use text_reader::HomeText;
use wifi::HomeWifi;

pub(crate) use audio::home_audio_render;
pub(crate) use footer::home_footer_render;
pub(crate) use fx::home_fx_render;
pub(crate) use header::home_header_render;
pub(crate) use list::home_list_render;
pub(crate) use monitor::home_monitor_render;
pub(crate) use mp3::home_mp3_render;
pub(crate) use sd::home_sd_render;
pub(crate) use text_reader::home_text_render;
pub(crate) use wifi::home_wifi_render;
pub(crate) use perf::{home_perf_bar_render, home_perf_quad_render, home_perf_stats_render, perf_bar_entity, poke_perf_bar};
pub(crate) use screen_test::{dead_pixel_color, home_screen_test_render};

/// List row pitch (px) and viewport height re-typed for paint math.
const LIST_ROW_H_PX: i32 = LIST_ROW_H as i32;
const LIST_VIEWPORT_H_PX: i32 = LIST_VIEWPORT_H as i32;

/// Top of the list band inside the 360x336 stack area (below the
/// 54 px header band). Tap events arrive surface-absolute; the
/// stack top sits at the surface safe-area top inset, so a tap on
/// HomeList converts as `event.y - TAP_TOP_INSET - LIST_BAND_TOP`.
const LIST_BAND_TOP: i32 = 54;

/// Tap events carry surface-absolute coordinates (the recognizer's
/// raw pointer position), while paint coordinates are widget-local.
/// The widget sits at the top of the root content area, whose top
/// is the surface's safe-area top inset below the panel edge, so
/// local y = event y - this inset. Keep in sync with the surface's
/// `safe_area_insets().top`.
const TAP_TOP_INSET: i32 = 12;

/// Monitor metric rows: first row top and row pitch (label+value
/// line plus bar inside the pitch).
const MONITOR_ROW_Y0: i32 = 58;
const MONITOR_ROW_H: i32 = 36;

/// Integer square root (Newton), for the round-panel chord math.
fn isqrt_u32(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x.max(1)) / 2;
    }
    x
}

/// Half-width of the round panel's usable chord (radius 180 minus
/// a 6 px safety margin) at a widget-local y center, worst-case
/// over +/- half_h. `cy` is the panel center in widget-local
/// coordinates. Content is laid out inside [cx-hw, cx+hw] per row
/// so nothing draws into the clipped corners.
fn chord_hw(cy: i32, y_center: i32, half_h: i32) -> i32 {
    const R: i32 = 174;
    let worst = (y_center - cy).abs() + half_h;
    if worst >= R {
        0
    } else {
        isqrt_u32((R * R - worst * worst) as u32) as i32
    }
}

/// Four paint-only bands inside one 360x336 stack. Metric props
/// are gated to ZERO while the list page shows (CoreDemo idiom)
/// so a snapshot publish does not churn bindings for a page that
/// never paints them.
///
/// Tap routing: `event` is the injected `Tap` payload (x/y are
/// surface-absolute Fixed coords). Events hang on the leaf bands
/// (no container-handler precedent in mirui): on the list band,
/// row hit-testing goes through the scroll offset (only item 0
/// opens the monitor); anywhere on the monitor returns to the
/// list. DragStart/DragMove/DragEnd drive phone-style list
/// scrolling: 1:1 finger-following in bounds, rubber-band
/// resistance past the edges, and a fling on release (physics in
/// `logic::model::tick_scroll`, driven from the main loop).
#[compose]
pub(crate) fn build_home(model: model!(MonitorModel)) {
    ui! {
        Column (grow: 1.0) {
            Stack (width: 360, height: 336) {
                HomeHeader (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 0, width: 360, height: 54)
                HomeList (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 54, width: 360, height: 240,
                    list_scroll: ${ Fixed::from_int(model.list_scroll()) }
                ) on Tap {
                    if model.page() == PAGE_LIST {
                        let tap_y = event.y.to_int() - TAP_TOP_INSET - LIST_BAND_TOP;
                        if tap_y >= 0 && tap_y < LIST_VIEWPORT_H_PX {
                            let content_y = tap_y + model.list_scroll();
                            if content_y >= 0 {
                                let row = content_y / LIST_ROW_H_PX;
                                if row == 0 {
                                    model.goto_monitor();
                                } else if row == 2 {
                                    model.goto_sd();
                                    model.queue_sd_action(SD_ACT_MOUNT, 0);
                                } else if row == 3 {
                                    model.goto_screen_test();
                                } else if row == 5 {
                                    model.goto_fx();
                                } else if row == 6 {
                                    model.goto_wifi();
                                    model.queue_wifi_action(WIFI_ACT_START);
                                } else if row == 7 {
                                    model.queue_sd_action(SD_ACT_AUDIO, 0);
                                } else if row == 8 {
                                    model.goto_perf();
                                }
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_LIST {
                        model.begin_drag(event.y.to_int());
                    }
                } on DragMove {
                    if model.page() == PAGE_LIST {
                        model.drag_move(event.y.to_int());
                    }
                } on DragEnd {
                    if model.page() == PAGE_LIST {
                        model.end_drag(event.vy.to_int());
                    }
                } on DragCancel {
                    if model.page() == PAGE_LIST {
                        model.cancel_drag();
                    }
                }
                HomeFooter (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 294, width: 360, height: 42)
                HomeMonitor (visible: ${ model.page() == PAGE_MONITOR }, left: 0, top: 0, width: 360, height: 336,
                    cpu0: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.cpu0_pct())) } },
                    cpu1: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.cpu1_pct())) } },
                    sram_used10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sram_used_kib10() as i32) } },
                    sram_max10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sram_max_kib10() as i32) } },
                    sram_total10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sram_total_kib10() as i32) } },
                    sram_nonheap10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sram_nonheap_kib10() as i32) } },
                    sram_free10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sram_free_kib10() as i32) } },
                    stack0_used10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.stack0_used_kib10() as i32) } },
                    stack0_cap10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.stack0_cap_kib10() as i32) } },
                    stack1_used10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.stack1_used_kib10() as i32) } },
                    stack1_cap10: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.stack1_cap_kib10() as i32) } },
                    psram_used: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.psram_used_kib() as i32) } },
                    psram_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.psram_total_kib() as i32) } },
                    flash_used: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.flash_used_kib() as i32) } },
                    flash_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.flash_total_kib() as i32) } },
                    sd_present: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(if model.sd_present() { 1 } else { 0 }) } },
                    sd_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sd_total_mib() as i32) } },
                    sd_free: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sd_free_mib() as i32) } },
                    sd_free_known: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(if model.sd_free_known() { 1 } else { 0 }) } },
                    battery_mv: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_mv())) } },
                    battery_pct: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_pct())) } },
                    battery_state: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_state())) } },
                    uptime_s: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.uptime_s() as i32) } }
                ) on Tap { model.goto_list(); }
                HomeSd (visible: ${ model.page() == PAGE_SD }, left: 0, top: 0, width: 360, height: 336,
                    sd_scroll: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_scroll()) } else { Fixed::ZERO } },
                    sd_count: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_count() as i32) } else { Fixed::ZERO } },
                    sd_pressed: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_pressed()) } else { Fixed::from_int(-1) } }
                ) on Tap {
                    if model.page() == PAGE_SD {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            if dir_depth() > 0 {
                                model.queue_sd_action(SD_ACT_BACK, 0);
                            } else {
                                model.goto_list();
                            }
                        } else if y_local >= 56 && y_local < 56 + SD_VIEW_H {
                            let content_y = y_local - 56 + model.sd_scroll();
                            if content_y >= 0 {
                                let idx = (content_y / SD_ROW_H) as u32;
                                if idx < model.sd_count() && idx < entry_count() {
                                    match entry_kind(idx) {
                                        ENTRY_KIND_DIR => {
                                            model.press_sd_row(idx as i32, PAGE_SD);
                                        }
                                        ENTRY_KIND_TXT => {
                                            model.press_sd_row(idx as i32, PAGE_TEXT);
                                        }
                                        ENTRY_KIND_MP3 => {
                                            model.press_sd_row(idx as i32, PAGE_MP3);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_SD {
                        model.cancel_sd_press();
                        model.begin_sd_drag(event.y.to_int());
                    }
                } on DragMove {
                    if model.page() == PAGE_SD {
                        model.sd_drag_to(event.y.to_int());
                    }
                }
                on DragEnd {
                    if model.page() == PAGE_SD {
                        model.end_sd_drag(event.vy.to_int());
                    }
                } on DragCancel {
                    if model.page() == PAGE_SD {
                        model.cancel_sd_drag();
                    }
                }
                HomeText (visible: ${ model.page() == PAGE_TEXT }, left: 0, top: 0, width: 360, height: 336,
                    text_offset: ${ if model.page() == PAGE_TEXT { Fixed::from_int(model.text_offset() as i32) } else { Fixed::ZERO } },
                    text_size: ${ if model.page() == PAGE_TEXT { Fixed::from_int(model.text_size() as i32) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_TEXT {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.goto_sd();
                            model.queue_sd_action(SD_ACT_LEAVE, 0);
                        } else if x >= 180 {
                            model.queue_sd_action(SD_ACT_TEXT_NEXT, 0);
                        } else {
                            model.queue_sd_action(SD_ACT_TEXT_PREV, 0);
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_TEXT {
                        model.begin_sd_drag(event.y.to_int());
                    }
                } on DragEnd {
                    if model.page() == PAGE_TEXT {
                        let dy = event.y.to_int() - model.sd_drag_last_y();
                        if dy <= -48 {
                            model.queue_sd_action(SD_ACT_TEXT_NEXT, 0);
                        } else if dy >= 48 {
                            model.queue_sd_action(SD_ACT_TEXT_PREV, 0);
                        }
                    }
                }
                HomeMp3 (visible: ${ model.page() == PAGE_MP3 }, left: 0, top: 0, width: 360, height: 336,
                    mp3_state: ${ if model.page() == PAGE_MP3 { Fixed::from_int(i32::from(model.mp3_state())) } else { Fixed::ZERO } },
                    mp3_pos_s: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_pos_s() as i32) } else { Fixed::ZERO } },
                    mp3_rate: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_rate() as i32) } else { Fixed::ZERO } },
                    mp3_frames: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_frames() as i32) } else { Fixed::ZERO } },
                    mp3_total_s: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_total_s() as i32) } else { Fixed::ZERO } },
                    gain_db_x10: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.gain_db_x10()) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_MP3 {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.queue_sd_action(SD_ACT_MP3_STOP, 0);
                            model.goto_sd();
                        } else if y_local >= 216 && y_local < 248 {
                            model.queue_sd_action(SD_ACT_AUDIO, 0);
                        } else if y_local >= 264 {
                            model.queue_sd_action(SD_ACT_MP3_TOGGLE, 0);
                        }
                    }
                }
                HomeFx (visible: ${ model.page() == PAGE_FX }, left: 0, top: 0, width: 360, height: 336,
                    bass_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.bass_db_x10()) } else { Fixed::ZERO } },
                    treble_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.treble_db_x10()) } else { Fixed::ZERO } },
                    limit_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.limit_db_x10()) } else { Fixed::ZERO } },
                    chan_mode: ${ if model.page() == PAGE_FX { Fixed::from_int(i32::from(model.chan_mode())) } else { Fixed::ZERO } },
                    muted: ${ if model.page() == PAGE_FX { Fixed::from_int(if model.muted() { 1 } else { 0 }) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.goto_audio();
                        } else if (196..=228).contains(&y_local) {
                            if x < 132 {
                                model.set_chan_mode(0);
                            } else if x < 228 {
                                model.set_chan_mode(1);
                            } else {
                                model.set_chan_mode(2);
                            }
                        } else if (240..=272).contains(&y_local) {
                            model.toggle_mute();
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        match y_local {
                            62..=92 => model.set_bass_from_x(event.x.to_int()),
                            110..=140 => model.set_treble_from_x(event.x.to_int()),
                            158..=188 => model.set_limit_from_x(event.x.to_int()),
                            _ => {}
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        match y_local {
                            62..=92 => model.set_bass_from_x(event.x.to_int()),
                            110..=140 => model.set_treble_from_x(event.x.to_int()),
                            158..=188 => model.set_limit_from_x(event.x.to_int()),
                            _ => {}
                        }
                    }
                }
                HomeAudio (visible: ${ model.page() == PAGE_AUDIO }, left: 0, top: 0, width: 360, height: 336,
                    gain_db_x10: ${ if model.page() == PAGE_AUDIO { Fixed::from_int(model.gain_db_x10()) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_AUDIO {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if y_local < 48 && event.x.to_int() < 150 {
                            model.goto_list();
                        } else if y_local >= 208 && y_local < 248 && event.x.to_int() < 130 {
                            model.adjust_gain(-10);
                        } else if y_local >= 208 && y_local < 248 && event.x.to_int() > 230 {
                            model.adjust_gain(10);
                        } else if (136..=164).contains(&y_local) {
                            model.set_gain_from_x(event.x.to_int());
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_AUDIO {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if (128..=172).contains(&y_local) {
                            model.set_gain_from_x(event.x.to_int());
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_AUDIO {
                        model.set_gain_from_x(event.x.to_int());
                    }
                }
                HomePerfStats (visible: ${ model.page() == PAGE_PERF }, left: 0, top: 0, width: 360, height: 336,
                    perf_fps: ${ if model.page() == PAGE_PERF { Fixed::from_int(model.perf_fps() as i32) } else { Fixed::ZERO } },
                    perf_ms10: ${ if model.page() == PAGE_PERF { Fixed::from_int(model.perf_ms10() as i32) } else { Fixed::ZERO } },
                    perf_ring: ${ if model.page() == PAGE_PERF { Fixed::from_int(if model.perf_ring() { 1 } else { 0 }) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_PERF {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if y_local < 48 && event.x.to_int() < 150 {
                            model.goto_list();
                        } else if y_local >= 288 {
                            model.toggle_perf_mode();
                        }
                    }
                }
                HomePerfBar (visible: ${ model.page() == PAGE_PERF && !model.perf_ring() }, left: 52, top: 196, width: 256, height: 14,
                    anim: ${ Fixed::ZERO }
                )
                HomePerfQuad (visible: ${ model.page() == PAGE_PERF && model.perf_ring() }, left: 65, top: 53, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(270) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 270).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 270).1 }
                )
                HomePerfQuad (visible: ${ model.page() == PAGE_PERF && model.perf_ring() }, left: 180, top: 53, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(0) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 0).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 0).1 }
                )
                HomePerfQuad (visible: ${ model.page() == PAGE_PERF && model.perf_ring() }, left: 65, top: 168, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(180) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 180).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 180).1 }
                )
                HomePerfQuad (visible: ${ model.page() == PAGE_PERF && model.perf_ring() }, left: 180, top: 168, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(90) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 90).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 90).1 }
                )
                HomeWifi (visible: ${ model.page() == PAGE_WIFI }, left: 0, top: 0, width: 360, height: 336,
                    wifi_state: ${ if model.page() == PAGE_WIFI { Fixed::from_int(i32::from(model.wifi_state())) } else { Fixed::ZERO } },
                    wifi_ip: ${ if model.page() == PAGE_WIFI { Fixed::from_bits(model.wifi_ip() as i32) } else { Fixed::ZERO } },
                    wifi_token: ${ if model.page() == PAGE_WIFI { Fixed::from_int(model.wifi_token() as i32) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_WIFI {
                        model.queue_wifi_action(WIFI_ACT_STOP);
                        model.goto_list();
                    }
                }
                HomeScreenTest (visible: ${ model.page() == PAGE_SCREEN_TEST }, left: 0, top: 0, width: 360, height: 336,
                    state: ${ if model.page() == PAGE_SCREEN_TEST { Fixed::from_bits(model.screen_ui() as i32) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_MENU {
                            if screen_test::back_hit(x, y_local) {
                                model.goto_list();
                            } else if let Some(item) = screen_test::menu_hit(x, y_local) {
                                if item == 0 {
                                    model.enter_screen_mode(SCREEN_MODE_DEAD_PIXEL);
                                } else if item == 1 {
                                    screen_test::reset_touch_trail();
                                    model.enter_screen_mode(SCREEN_MODE_TOUCH);
                                } else {
                                    model.enter_screen_mode(SCREEN_MODE_BACKLIGHT);
                                }
                            }
                        } else if screen_test::back_hit(x, y_local) {
                            model.goto_screen_menu();
                        } else if mode == SCREEN_MODE_DEAD_PIXEL {
                            model.next_dead_pixel_color();
                        } else if mode == SCREEN_MODE_TOUCH {
                            let (tx, ty) = screen_test::touch_local(x, y);
                            if screen_test::record_touch(tx, ty, false) {
                                model.screen_touch_tick();
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            if screen_test::slider_hit(y_local) {
                                model.set_backlight_from_x(x);
                            } else if let Some(pct) = screen_test::light_preset_hit(x, y_local) {
                                model.set_backlight_pct(pct);
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH && !screen_test::back_hit(x, y_local) {
                            let (tx, ty) = screen_test::touch_local(x, y);
                            if screen_test::record_touch(tx, ty, true) {
                                model.screen_touch_tick();
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT && screen_test::slider_hit(y_local) {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH {
                            if screen_test::touch_is_down() && !screen_test::back_hit(x, y_local) {
                                let (tx, ty) = screen_test::touch_local(x, y);
                                if screen_test::record_touch(tx, ty, true) {
                                    model.screen_touch_tick();
                                }
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragEnd {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH {
                            if screen_test::touch_is_down() {
                                if !screen_test::back_hit(x, y_local) {
                                    let (tx, ty) = screen_test::touch_local(x, y);
                                    if screen_test::record_touch(tx, ty, false) {
                                        model.screen_touch_tick();
                                    }
                                } else if screen_test::cancel_touch() {
                                    model.screen_touch_tick();
                                }
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragCancel {
                    if model.page() == PAGE_SCREEN_TEST
                        && screen_ui_mode(model.screen_ui()) == SCREEN_MODE_TOUCH
                        && screen_test::cancel_touch()
                    {
                        model.screen_touch_tick();
                    }
                }
            }
        }
    };
}
