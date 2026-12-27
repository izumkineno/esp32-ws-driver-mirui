//! HomeAudio component: full-area sound settings page
//! (PAGE_AUDIO). Live digital-gain slider with numeric
//! readout; tap/drag handling lives in `page_audio` below.
//! Gain applies to producer samples from the next frame on.
use crate::logic::model::{
    gain_q15_of, MonitorModel, AUDIO_TRACK_X0, AUDIO_TRACK_X1, GAIN_DB_X10_MAX,
    GAIN_DB_X10_MIN, PAGE_AUDIO,
};
use crate::ui::components::{button, footer, header, slider, text::NumBuf};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area sound settings page (PAGE_AUDIO): live
/// digital-gain slider with numeric readout and steppers.
#[component]
#[derive(Default)]
pub(crate) struct HomeAudio {
    #[property]
    pub gain_db_x10: Fixed,
}

#[view(component = HomeAudio, name = "HomeAudio", priority = 60)]
pub(crate) fn home_audio_render(
    audio: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"SOUND", b"< LIST", true);

    let gain = audio.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);
    let idx = (gain - GAIN_DB_X10_MIN) / 5;

    c.stamp_centered(c.cx(), 60, b"OUTPUT GAIN", 1, p.muted);

    let mut t = NumBuf::new();
    if gain < 0 {
        t.push_byte(b'-');
    }
    let a = gain.abs();
    t.push_u32((a / 10) as u32);
    t.push_byte(b'.');
    t.push_u32((a % 10) as u32);
    t.push_str(" DB");
    c.stamp_centered(c.cx(), 78, t.as_bytes(), 3, p.primary);

    slider::draw(&mut c, &p, AUDIO_TRACK_X0, AUDIO_TRACK_X1, 146, idx, 60, p.primary);
    c.stamp(AUDIO_TRACK_X0, 170, b"-30", 1, p.muted);
    c.stamp_centered(c.cx(), 170, b"-15", 1, p.muted);
    c.stamp(
        AUDIO_TRACK_X1 - c.text_width(b"0 DB", 1),
        170,
        b"0 DB",
        1,
        p.muted,
    );

    let pct = gain_q15_of(gain) * 100 / 32768;
    let mut v = NumBuf::new();
    v.push_str("VOL ");
    v.push_u32(pct as u32);
    v.push_byte(b'%');
    c.stamp_centered(c.cx(), 194, v.as_bytes(), 2, p.text);

    // Stepper buttons [-] / [+]; tap zones stay y208..248
    // with x<130 / x>230 (see `page_audio`).
    button::draw(&mut c, &p, 44, 208, 84, 40, b"-", 2, button::ButtonKind::Tonal);
    button::draw(&mut c, &p, 232, 208, 84, 40, b"+", 2, button::ButtonKind::Tonal);

    footer::draw_hint_footer(&mut c, &p, b"DRAG SLIDER - LIVE");
}

#[compose]
pub(crate) fn page_audio(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeAudio (left: 0, top: 0, width: 360, height: 336,
                    gain_db_x10: ${ Fixed::from_int(model.gain_db_x10()) }
                ) on Tap {
                    if model.page() == PAGE_AUDIO {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if header::header_back_hit(y_local) {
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

        }
    }
}
