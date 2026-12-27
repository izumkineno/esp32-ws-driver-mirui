//! HomeText component: full-area text reader page
//! (PAGE_TEXT). Header title is the truncated open-file
//! name; the body shows 20 rows x 40 cols from the
//! `text_window()` mirror at a 12 px pitch, and the footer
//! shows `offset/size` between `<` / `>` paging hints.
//! Tap/drag handling lives in `page_text` below.
use crate::logic::model::{
    MonitorModel, PAGE_TEXT, SD_ACT_LEAVE, SD_ACT_TEXT_NEXT, SD_ACT_TEXT_PREV,
};
use crate::logic::sd_browser::{text_name, text_window};
use crate::ui::components::{footer, header, text::NumBuf};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area text reader page (PAGE_TEXT): filename header,
/// text window body, offset/size paging footer.
#[component]
#[derive(Default)]
pub(crate) struct HomeText {
    #[property]
    pub text_offset: Fixed,
    #[property]
    pub text_size: Fixed,
}

#[view(component = HomeText, name = "HomeText", priority = 60)]
pub(crate) fn home_text_render(
    txt: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);

    // Title: open filename truncated to the chord-safe title
    // width at scale 2 (12 px pitch per char); fallback label
    // when no file is open.
    let name = text_name();
    let (_tx, tw) = c.safe_x(HEADER_TITLE_Y, 14, 8);
    let max_chars = (((tw + 2) / 12).max(0)) as usize;
    let show = name.len().min(max_chars);
    let title: &[u8] = if show == 0 { b"TEXT VIEWER" } else { &name[..show] };
    header::draw_page_header(&mut c, &p, title, b"< FILES", true);

    let offset = txt.text_offset.to_int().max(0) as u32;
    let size = txt.text_size.to_int().max(0) as u32;
    let mut pos = NumBuf::new();
    pos.push_u32(offset);
    pos.push_byte(b'/');
    pos.push_u32(size);

    let (win, _win_pos, _win_size) = text_window();
    c.clip_local(56, 316);
    for r in 0..20i32 {
        let start = (r * 40) as usize;
        if start >= win.len() {
            break;
        }
        let end = (start + 40).min(win.len());
        let y = 60 + r * 12;
        c.stamp(60, y, &win[start..end], 1, p.text);
    }
    c.clear_clip();

    // Footer: paging hints at the chord-safe bounds, position
    // centered between them.
    let (fx, fw) = c.safe_x(FOOTER_HINT_Y, 7, 8);
    if fw > 0 {
        c.stamp(fx + 2, FOOTER_HINT_Y, b"<", 1, p.muted);
        c.stamp(fx + fw - 7, FOOTER_HINT_Y, b">", 1, p.muted);
    }
    footer::draw_hint_footer(&mut c, &p, pos.as_bytes());
}

#[compose]
pub(crate) fn page_text(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeText (left: 0, top: 0, width: 360, height: 336,
                    text_offset: ${ Fixed::from_int(model.text_offset() as i32) },
                    text_size: ${ Fixed::from_int(model.text_size() as i32) }
                ) on Tap {
                    if model.page() == PAGE_TEXT {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if header::header_back_hit(y_local) {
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

        }
    }
}
