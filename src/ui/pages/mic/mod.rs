//! HomeMic component: full-area MIC TEST page (PAGE_MIC).
//! Record 3 s from the ICS-43434 into `/MIC.WAV` on SD (via the
//! UI/main-loop mailbox state machine) and play it back through
//! the PCM5101 speaker path to close the mic -> SD -> speaker
//! test loop. All state is packed into one `mic_ui` prop.
use crate::logic::model::{
    mic_ui_pos_ms, mic_ui_state, mic_ui_total_ms, MonitorModel, MIC_ACT_PLAY, MIC_ACT_RECORD,
    MIC_ACT_STOP, MIC_ST_DONE, MIC_ST_ERROR, MIC_ST_IDLE, MIC_ST_PLAYING, MIC_ST_RECORDING,
    MIC_ST_SAVED, MIC_ST_SAVING, PAGE_MIC,
};
use crate::ui::components::text::NumBuf;
use crate::ui::components::{button, card, footer, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Bottom transport buttons (page-local y, matching `page_mic`
/// hit routing): two equal halves split at the panel center x.
const MIC_BTN_Y0: i32 = 264;
const MIC_BTN_Y1: i32 = 312;
const MIC_BTN_SPLIT_X: i32 = 180;
const MIC_BTN_H: i32 = 48;

fn push_time(out: &mut NumBuf, ms: u32) {
    let sec = ms / 1000;
    out.push_u32(sec / 60);
    out.push_byte(b':');
    let s = sec % 60;
    out.push_byte(b'0' + (s / 10) as u8);
    out.push_byte(b'0' + (s % 10) as u8);
}

/// Full-area mic loop-test page (PAGE_MIC).
#[component]
#[derive(Default)]
pub(crate) struct HomeMic {
    /// Packed `mic_ui` (state, position ms, total ms).
    #[property]
    pub mic_ui: Fixed,
}

#[view(component = HomeMic, name = "HomeMic", priority = 60)]
pub(crate) fn home_mic_render(
    mic: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"MIC TEST", b"< LIST", true);

    let packed = mic.mic_ui.to_bits() as u32;
    let st = mic_ui_state(packed);
    let pos_ms = mic_ui_pos_ms(packed);
    let total_ms = mic_ui_total_ms(packed);

    let (state_label, state_c, detail): (&[u8], Color, &[u8]) = match st {
        x if x == MIC_ST_RECORDING => (b"RECORDING", p.error, b"CAPTURING..."),
        x if x == MIC_ST_SAVING => (b"SAVING", p.warning, b"SAVING TO SD"),
        x if x == MIC_ST_SAVED => (b"SAVED", p.success, b"READY TO PLAY"),
        x if x == MIC_ST_PLAYING => (b"PLAYING", p.primary, b"PLAYING BACK"),
        x if x == MIC_ST_DONE => (b"DONE", p.success, b"LOOP COMPLETE"),
        x if x == MIC_ST_ERROR => (b"ERROR", p.error, b"FAILED - SEE LOG"),
        x if x == MIC_ST_IDLE => (b"READY", p.muted, b"TAP REC"),
        _ => (b"READY", p.muted, b"TAP REC"),
    };

    // State pill centered at y=58 h=30 (same geometry as MP3 page).
    let pill_w = c.text_width(state_label, 2) + 24;
    let pill_x = c.cx() - pill_w / 2;
    c.card(pill_x, 58, pill_w, 30, p.card, p.border, RADIUS_PILL);
    c.stamp_centered(c.cx(), 66, state_label, 2, state_c);

    // Big time readout `m:ss/m:ss` (total omitted until a file/record).
    let mut t = NumBuf::new();
    push_time(&mut t, pos_ms);
    if total_ms > 0 {
        t.push_byte(b'/');
        push_time(&mut t, total_ms);
    }
    c.stamp_centered(c.cx(), 98, t.as_bytes(), 3, p.text);

    // Progress bar at y=130 h=6.
    let (bx, bw) = c.safe_x(130, 6, 8);
    if bw > 0 {
        c.fill(bx, 130, bw, 6, p.track, 3);
        if total_ms > 0 {
            let filled = ((bw as i64 * pos_ms.min(total_ms) as i64) / total_ms as i64)
                .clamp(0, bw as i64) as i32;
            if filled > 0 {
                c.fill(bx, 130, filled, 6, state_c, 3);
            }
        }
    }

    // FORMAT / FILE mini cards at y=148 h=38.
    let (mx, mw) = c.safe_x(148, 38, 8);
    let gap = 6;
    let half = (mw - gap) / 2;
    if half > 0 {
        let x1 = mx + half + gap;
        card::draw(&mut c, &p, mx, 148, half, 38);
        c.stamp(mx + 10, 154, b"FORMAT", 1, p.muted);
        c.stamp(mx + 10, 168, b"16K MONO", 2, p.text);
        card::draw(&mut c, &p, x1, 148, half, 38);
        c.stamp(x1 + 10, 154, b"FILE", 1, p.muted);
        c.stamp(x1 + 10, 168, b"MIC.WAV", 2, p.text);
    }

    // Loop detail card at y=198 h=48.
    let (dx, dw) = c.safe_x(198, 48, 8);
    if dw > 0 {
        card::draw(&mut c, &p, dx, 198, dw, 48);
        c.stamp(dx + 12, 206, b"SD LOOP", 1, p.muted);
        let right = b"MIC > SPEAKER";
        c.stamp(
            dx + dw - 12 - c.text_width(right, 1),
            206,
            right,
            1,
            p.muted,
        );
        c.stamp_centered(c.cx(), 224, detail, 2, state_c);
    }

    // Transport buttons at y=264 h=48, split into REC | PLAY/STOP.
    let (row_x, row_w) = c.safe_x(MIC_BTN_Y0, MIC_BTN_H, 6);
    let btn_gap = 8;
    let btn_w = (row_w - btn_gap) / 2;
    if btn_w > 0 {
        let busy = matches!(
            st,
            x if x == MIC_ST_RECORDING || x == MIC_ST_SAVING || x == MIC_ST_PLAYING
        );
        let rec_kind = if busy {
            button::ButtonKind::Tonal
        } else {
            button::ButtonKind::Primary
        };
        button::draw(
            &mut c,
            &p,
            row_x,
            MIC_BTN_Y0,
            btn_w,
            MIC_BTN_H,
            b"REC",
            2,
            rec_kind,
        );

        let play_label: &[u8] = if st == MIC_ST_PLAYING { b"STOP" } else { b"PLAY" };
        let play_busy = st == MIC_ST_RECORDING || st == MIC_ST_SAVING;
        let play_kind = if play_busy {
            button::ButtonKind::Tonal
        } else {
            button::ButtonKind::Primary
        };
        button::draw(
            &mut c,
            &p,
            row_x + btn_w + btn_gap,
            MIC_BTN_Y0,
            btn_w,
            MIC_BTN_H,
            play_label,
            2,
            play_kind,
        );
    }

    footer::draw_hint_footer(&mut c, &p, b"TAP REC / PLAY - SD LOOP");
}

#[compose]
pub(crate) fn page_mic(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
            HomeMic (left: 0, top: 0, width: 360, height: 336,
                mic_ui: ${ Fixed::from_bits(model.mic_ui() as i32) }
            ) on Tap {
                if model.page() == PAGE_MIC {
                    let y_local = event.y.to_int() - TAP_TOP_INSET;
                    let x = event.x.to_int();
                    if header::header_back_hit(y_local) {
                        model.queue_mic_action(MIC_ACT_STOP);
                        model.goto_list();
                    } else if y_local >= MIC_BTN_Y0 && y_local < MIC_BTN_Y1 {
                        if x < MIC_BTN_SPLIT_X {
                            model.queue_mic_action(MIC_ACT_RECORD);
                        } else if mic_ui_state(model.mic_ui()) == MIC_ST_PLAYING {
                            model.queue_mic_action(MIC_ACT_STOP);
                        } else {
                            model.queue_mic_action(MIC_ACT_PLAY);
                        }
                    }
                }
            }
        }
    }
}
