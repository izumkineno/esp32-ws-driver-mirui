//! HomeSd component: full-area SD file browser page
//! (PAGE_SD). Scrollable entry rows are drawn as adaptive
//! chord-safe rounded cards (drag/tap handled in `page_sd`
//! below); names/kinds come from the `sd_browser` static
//! mirror. Header back pill is `< UP` inside a directory,
//! `< LIST` at the root.
use crate::logic::model::{
    MonitorModel, PAGE_MP3, PAGE_SD, PAGE_TEXT, SD_ACT_BACK, SD_ROW_H, SD_VIEW_H,
};
use crate::logic::sd_browser::{
    dir_depth, entry_count, entry_kind, entry_name, ENTRY_KIND_DIR, ENTRY_KIND_MP3,
    ENTRY_KIND_TXT,
};
use crate::ui::components::{footer, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area SD file browser page (PAGE_SD): scrollable entry
/// cards inside the 44 px row pitch, drag hint footer.
#[component]
#[derive(Default)]
pub(crate) struct HomeSd {
    #[property]
    pub sd_scroll: Fixed,
    #[property]
    pub sd_count: Fixed,
    #[property]
    pub sd_pressed: Fixed,
}

#[view(component = HomeSd, name = "HomeSd", priority = 60)]
pub(crate) fn home_sd_render(
    sd: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);

    let top_label: &[u8] = if dir_depth() > 0 { b"< UP" } else { b"< LIST" };
    header::draw_page_header(&mut c, &p, b"SD FILES", top_label, true);

    let scroll = sd.sd_scroll.to_int();
    let count = sd.sd_count.to_int().max(0) as u32;
    let pressed = sd.sd_pressed.to_int();

    c.clip_local(56, 56 + SD_VIEW_H);
    if count == 0 {
        let label: &[u8] = if entry_count() == 0 { b"NO SD" } else { b"EMPTY" };
        let (x, w) = c.safe_x(160, 32, 6);
        if w > 0 {
            c.card(x, 160, w, 32, p.card, p.border, RADIUS_CARD);
            c.stamp_centered(c.cx(), 160 + 12, label, 1, p.muted);
        }
    } else {
        for i in 0..count {
            let ry = 56 + i as i32 * SD_ROW_H - scroll;
            if ry + SD_ROW_H <= 56 || ry >= 56 + SD_VIEW_H {
                continue;
            }
            // Card (38 px) sits inside the 44 px row pitch and
            // shrinks to the round-panel chord at this row.
            let card_y = ry + 3;
            let card_h = 38;
            let (x, w) = c.safe_x(card_y, card_h, 6);
            if w <= 0 {
                continue;
            }
            let kind = entry_kind(i);
            let is_pressed = pressed == i as i32;
            let fill_c = if is_pressed { p.primary } else { p.card };
            let border_c = if is_pressed { p.primary } else { p.border };
            let text_c = if is_pressed { p.on_primary } else { p.text };
            c.card(x, card_y, w, card_h, fill_c, border_c, RADIUS_CARD);
            let accent = if is_pressed {
                p.on_primary
            } else {
                match kind {
                    ENTRY_KIND_DIR => p.primary,
                    ENTRY_KIND_MP3 => p.secondary,
                    _ => p.tertiary,
                }
            };
            c.fill(x + 8, card_y + 10, 3, 18, accent, 1);

            let mut buf = [0u8; 28];
            let mut n = 0usize;
            for &b in entry_name(i) {
                if n < buf.len() {
                    buf[n] = b;
                    n += 1;
                }
            }
            match kind {
                ENTRY_KIND_DIR => {
                    if n < buf.len() {
                        buf[n] = b'/';
                        n += 1;
                    }
                }
                ENTRY_KIND_MP3 => {
                    if n < buf.len() {
                        buf[n] = b' ';
                        n += 1;
                    }
                    if n < buf.len() {
                        buf[n] = b'>';
                        n += 1;
                    }
                }
                _ => {}
            }
            // Truncate to the card width (name at x+18, 8 px
            // right inset) on top of the 28-char buffer cap.
            let max_chars = ((w - 26).max(0) / 6) as usize;
            let show = n.min(max_chars);
            if show > 0 {
                c.stamp(x + 18, card_y + 15, &buf[..show], 1, text_c);
            }
        }
    }
    c.clear_clip();

    footer::draw_hint_footer(&mut c, &p, b"DRAG  TAP OPEN");
}

#[compose]
pub(crate) fn page_sd(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeSd (left: 0, top: 0, width: 360, height: 336,
                    sd_scroll: ${ Fixed::from_int(model.sd_scroll()) },
                    sd_count: ${ Fixed::from_int(model.sd_count() as i32) },
                    sd_pressed: ${ Fixed::from_int(model.sd_pressed()) }
                ) on Tap {
                    if model.page() == PAGE_SD {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if header::header_back_hit(y_local) {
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

        }
    }
}
