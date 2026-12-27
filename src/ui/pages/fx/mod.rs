//! HomeFx component: full-area AUDIO FX page (PAGE_FX) with
//! bass/treble shelves, limiter ceiling, channel select and
//! mute. Tap/drag handling lives in `page_fx` below; DSP runs
//! in the mp3 producer.
use crate::logic::model::{MonitorModel, FX_TRACK_X0, FX_TRACK_X1, PAGE_FX};
use crate::ui::components::header::header_back_hit;
use crate::ui::components::text::NumBuf;
use crate::ui::components::{button, card, footer, header, slider};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area AUDIO FX page (PAGE_FX): bass/treble shelves,
/// limiter ceiling, channel select and mute.
#[component]
#[derive(Default)]
pub(crate) struct HomeFx {
    #[property]
    pub bass_db_x10: Fixed,
    #[property]
    pub treble_db_x10: Fixed,
    #[property]
    pub limit_db_x10: Fixed,
    #[property]
    pub chan_mode: Fixed,
    #[property]
    pub muted: Fixed,
}

/// Append a signed dB value (`+1.5 DB` / `-0.5 DB` / `0.0 DB`)
/// to a stack buffer; `show_plus` controls the explicit `+`
/// (the limiter ceiling never shows one, as before).
fn push_db(buf: &mut NumBuf, val: i32, show_plus: bool) {
    if val < 0 {
        buf.push_byte(b'-');
    } else if show_plus && val > 0 {
        buf.push_byte(b'+');
    }
    let a = val.abs();
    buf.push_u32((a / 10) as u32);
    buf.push_byte(b'.');
    buf.push_u32((a % 10) as u32);
    buf.push_str(" DB");
}

/// One slider card: rounded card at `card_y` (h=42), caption
/// left and value right on the card's top line, unified slider
/// with its track at `slider_y` (the card's lower line).
fn draw_fx_row(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    label: &[u8],
    value: &[u8],
    card_y: i32,
    slider_y: i32,
    idx: i32,
) {
    let (x, w) = c.safe_x(card_y, 42, 1);
    card::draw(c, p, x, card_y, w, 42);
    c.stamp(x + 10, card_y + 6, label, 1, p.text);
    let vw = c.text_width(value, 1);
    c.stamp(x + w - 10 - vw, card_y + 6, value, 1, p.primary);
    slider::draw(c, p, FX_TRACK_X0, FX_TRACK_X1, slider_y, idx, 48, p.primary);
}

#[view(component = HomeFx, name = "HomeFx", priority = 60)]
pub(crate) fn home_fx_render(
    fx: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"AUDIO FX", b"< SOUND", true);

    let bass = fx.bass_db_x10.to_int().clamp(-120, 120);
    let treb = fx.treble_db_x10.to_int().clamp(-120, 120);
    let limit = fx.limit_db_x10.to_int().clamp(-240, 0);
    let chan = fx.chan_mode.to_int().clamp(0, 2);
    let muted = fx.muted.to_int() != 0;

    let mut b1 = NumBuf::new();
    push_db(&mut b1, bass, true);
    let mut b2 = NumBuf::new();
    push_db(&mut b2, treb, true);
    let mut b3 = NumBuf::new();
    push_db(&mut b3, limit, false);

    draw_fx_row(&mut c, &p, b"BASS", b1.as_bytes(), 56, 78, (bass + 120) / 5);
    draw_fx_row(&mut c, &p, b"TREBLE", b2.as_bytes(), 104, 126, (treb + 120) / 5);
    draw_fx_row(&mut c, &p, b"LIMITER", b3.as_bytes(), 152, 174, (limit + 240) / 5);

    // Channel segmented buttons: L / MIX / R.
    let segs: [(i32, &[u8]); 3] = [(82, b"L"), (180, b"MIX"), (278, b"R")];
    for (i, (scx, label)) in segs.iter().enumerate() {
        let kind = if chan == i as i32 {
            button::ButtonKind::Primary
        } else {
            button::ButtonKind::Outline
        };
        button::draw(&mut c, &p, scx - 42, 196, 84, 32, label, 2, kind);
    }

    // Mute toggle button.
    let (mx, mw) = c.safe_x(240, 32, 6);
    let (mute_label, mute_kind): (&[u8], button::ButtonKind) = if muted {
        (b"MUTED", button::ButtonKind::Primary)
    } else {
        (b"MUTE", button::ButtonKind::Tonal)
    };
    button::draw(&mut c, &p, mx, 240, mw, 32, mute_label, 2, mute_kind);

    footer::draw_hint_footer(&mut c, &p, b"DRAG - TAP - LIVE");
}

#[compose]
pub(crate) fn page_fx(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeFx (left: 0, top: 0, width: 360, height: 336,
                    bass_db_x10: ${ Fixed::from_int(model.bass_db_x10()) },
                    treble_db_x10: ${ Fixed::from_int(model.treble_db_x10()) },
                    limit_db_x10: ${ Fixed::from_int(model.limit_db_x10()) },
                    chan_mode: ${ Fixed::from_int(i32::from(model.chan_mode())) },
                    muted: ${ Fixed::from_int(if model.muted() { 1 } else { 0 }) }
                ) on Tap {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if header_back_hit(y_local) {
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

        }
    }
}
