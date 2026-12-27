//! Function-list page: header / list / footer bands in one stack.
//! Tap/drag handlers are copied verbatim from the old `page_list`
//! in `src/ui/home.rs`; only the band components moved.
use mirui::prelude::*;

use crate::logic::model::{
    MonitorModel, LIST_ROW_H, LIST_VIEWPORT_H, PAGE_LIST, SD_ACT_AUDIO, SD_ACT_MOUNT,
    WIFI_ACT_START,
};
use crate::ui::components::footer::HomeFooter;
use crate::ui::components::header::HomeHeader;
use crate::ui::components::list::HomeList;
use crate::ui::theme::*;

/// List row pitch (px) and viewport height re-typed for paint math.
const LIST_ROW_H_PX: i32 = LIST_ROW_H as i32;
const LIST_VIEWPORT_H_PX: i32 = LIST_VIEWPORT_H as i32;

#[compose]
pub(crate) fn page_list(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeHeader (left: 0, top: 0, width: 360, height: 54)
                HomeList (left: 0, top: 54, width: 360, height: 240,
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
                                } else if row == 1 {
                                    model.goto_battery();
                                } else if row == 2 {
                                    model.goto_sd();
                                    model.queue_sd_action(SD_ACT_MOUNT, 0);
                                } else if row == 3 {
                                    model.goto_screen_test();
                                } else if row == 4 {
                                    model.goto_system();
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
                HomeFooter (left: 0, top: 294, width: 360, height: 42)

        }
    }
}
