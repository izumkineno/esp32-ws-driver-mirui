//! HomeMp3 component: full-area MP3 player page
//! (PAGE_MP3). State pill, big time readout, progress bar,
//! rate/frames mini cards and VOL / PLAY-PAUSE buttons;
//! tap zones are handled in `page_mp3` below.
use crate::logic::model::{
    MonitorModel, PAGE_MP3, SD_ACT_AUDIO, SD_ACT_MP3_STOP, SD_ACT_MP3_TOGGLE,
    GAIN_DB_X10_MAX, GAIN_DB_X10_MIN,
};
use crate::ui::components::{button, card, footer, header, text::NumBuf};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area MP3 player page (PAGE_MP3): state/time/rate/
/// frames readouts plus VOL (216..248) and PLAY/PAUSE
/// (>=264) button boxes.
#[component]
#[derive(Default)]
pub(crate) struct HomeMp3 {
    #[property]
    pub mp3_state: Fixed,
    #[property]
    pub mp3_pos_s: Fixed,
    #[property]
    pub mp3_rate: Fixed,
    #[property]
    pub mp3_frames: Fixed,
    #[property]
    pub mp3_total_s: Fixed,
    #[property]
    pub gain_db_x10: Fixed,
}

#[view(component = HomeMp3, name = "HomeMp3", priority = 60)]
pub(crate) fn home_mp3_render(
    mp3: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"MP3 PLAYER", b"< FILES", true);

    let mp3_state = mp3.mp3_state.to_int().max(0);
    let pos_s = mp3.mp3_pos_s.to_int().max(0) as u32;
    let rate = mp3.mp3_rate.to_int().max(0) as u32;
    let frames = mp3.mp3_frames.to_int().max(0) as u32;
    let total_s = mp3.mp3_total_s.to_int().max(0) as u32;
    let gain_db = mp3.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);

    let (state_label, state_c): (&[u8], _) = match mp3_state {
        1 => (b"PLAYING", p.primary),
        2 => (b"PAUSED", p.warning),
        3 => (b"DONE", p.success),
        4 => (b"ERROR", p.error),
        _ => (b"STOPPED", p.muted),
    };

    // Big time readout `m:ss/m:ss` (total omitted when 0).
    let mut t = NumBuf::new();
    t.push_u32(pos_s / 60);
    t.push_byte(b':');
    let sec = pos_s % 60;
    t.push_byte(b'0' + (sec / 10) as u8);
    t.push_byte(b'0' + (sec % 10) as u8);
    if total_s > 0 {
        t.push_byte(b'/');
        t.push_u32(total_s / 60);
        t.push_byte(b':');
        let tsec = total_s % 60;
        t.push_byte(b'0' + (tsec / 10) as u8);
        t.push_byte(b'0' + (tsec % 10) as u8);
    }

    // Rate value (caption `RATE` sits on the card): tenths
    // formatting as before, `--` when no rate is known.
    let mut r = NumBuf::new();
    if rate == 0 {
        r.push_str("--");
    } else {
        let tenths = rate / 100;
        r.push_u32(tenths / 10);
        r.push_byte(b'.');
        r.push_u32(tenths % 10);
        r.push_str("KHZ");
    }

    let mut f = NumBuf::new();
    f.push_u32(frames);

    // VOL button label `VOL <+-x.x> DB` (opens the sound page).
    let mut vt = NumBuf::new();
    vt.push_str("VOL ");
    if gain_db < 0 {
        vt.push_byte(b'-');
    }
    let ga = gain_db.abs();
    vt.push_u32((ga / 10) as u32);
    vt.push_byte(b'.');
    vt.push_u32((ga % 10) as u32);
    vt.push_str(" DB");

    // State pill centered at y=58 h=30.
    let pill_w = c.text_width(state_label, 2) + 24;
    let pill_x = c.cx() - pill_w / 2;
    c.card(pill_x, 58, pill_w, 30, p.card, p.border, RADIUS_PILL);
    c.stamp_centered(c.cx(), 66, state_label, 2, state_c);

    c.stamp_centered(c.cx(), 96, t.as_bytes(), 3, p.text);

    // Progress bar at y=128 h=6 (fill = pos/total when known).
    let (bx, bw) = c.safe_x(128, 6, 8);
    if bw > 0 {
        c.fill(bx, 128, bw, 6, p.track, 3);
        if total_s > 0 {
            let filled =
                ((bw as i64 * pos_s as i64) / total_s as i64).clamp(0, bw as i64) as i32;
            if filled > 0 {
                c.fill(bx, 128, filled, 6, p.primary, 3);
            }
        }
    }

    // RATE / FRAMES mini cards at y=148 h=34, split via safe_x.
    let (mx, mw) = c.safe_x(148, 34, 6);
    let half = (mw - 6) / 2;
    if half > 0 {
        let x1 = mx + half + 6;
        card::draw(&mut c, &p, mx, 148, half, 34);
        c.stamp(mx + 8, 152, b"RATE", 1, p.muted);
        c.stamp(mx + 8, 164, r.as_bytes(), 2, p.text);
        card::draw(&mut c, &p, x1, 148, half, 34);
        c.stamp(x1 + 8, 152, b"FRAMES", 1, p.muted);
        c.stamp(x1 + 8, 164, f.as_bytes(), 2, p.text);
    }

    // VOL button; tap band 216..248 opens the audio page.
    let (vx, vw) = c.safe_x(216, 32, 6);
    if vw > 0 {
        button::draw(
            &mut c,
            &p,
            vx,
            216,
            vw,
            32,
            vt.as_bytes(),
            2,
            button::ButtonKind::Tonal,
        );
    }

    // PLAY/PAUSE owes its label to the transport state; tap
    // zone y>=264 toggles playback.
    let btn_label: &[u8] = if mp3_state == 1 { b"PAUSE" } else { b"PLAY" };
    let (px, pw) = c.safe_x(264, 48, 6);
    if pw > 0 {
        button::draw(
            &mut c,
            &p,
            px,
            264,
            pw,
            48,
            btn_label,
            2,
            button::ButtonKind::Primary,
        );
    }

    footer::draw_hint_footer(&mut c, &p, b"TAP TO CONTROL");
}

#[compose]
pub(crate) fn page_mp3(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeMp3 (left: 0, top: 0, width: 360, height: 336,
                    mp3_state: ${ Fixed::from_int(i32::from(model.mp3_state())) },
                    mp3_pos_s: ${ Fixed::from_int(model.mp3_pos_s() as i32) },
                    mp3_rate: ${ Fixed::from_int(model.mp3_rate() as i32) },
                    mp3_frames: ${ Fixed::from_int(model.mp3_frames() as i32) },
                    mp3_total_s: ${ Fixed::from_int(model.mp3_total_s() as i32) },
                    gain_db_x10: ${ Fixed::from_int(model.gain_db_x10()) }
                ) on Tap {
                    if model.page() == PAGE_MP3 {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if header::header_back_hit(y_local) {
                            model.queue_sd_action(SD_ACT_MP3_STOP, 0);
                            model.goto_sd();
                        } else if y_local >= 216 && y_local < 248 {
                            model.queue_sd_action(SD_ACT_AUDIO, 0);
                        } else if y_local >= 264 {
                            model.queue_sd_action(SD_ACT_MP3_TOGGLE, 0);
                        }
                    }
                }

        }
    }
}
