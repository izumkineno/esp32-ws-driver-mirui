//! HomeMp3 component (split from home.rs).
use super::*;
/// Full-area MP3 player page (PAGE_MP3): title + back hint,
/// state/time/rate/frames lines, PLAY/PAUSE button box
/// 264..316 (tap handled in `build_home`).
#[component]
#[derive(Default)]
pub(super) struct HomeMp3 {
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
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
    let subtext = ThemedColor::Token(ColorToken::OnSurfaceVariant).resolve_in(&theme, state);
    let outline = ThemedColor::Token(ColorToken::Outline).resolve_in(&theme, state);
    let cx = 180 - x0;
    let cy = 180 - y0;
    let clip_y0: i32 = 0;
    let clip_y1: i32 = h;

    macro_rules! fill_rect {
        ($x:expr, $y:expr, $w:expr, $h:expr, $color:expr, $radius:expr) => {{
            let (cx0, cy0, fw) = ($x, $y, $w);
            let top = cy0.max(clip_y0);
            let bottom = (cy0 + $h).min(clip_y1);
            let fh = bottom - top;
            if fw > 0 && fh > 0 {
                paint.draw(&DrawCommand::Fill {
                    area: Rect {
                        x: Fixed::from_int(x0 + cx0),
                        y: Fixed::from_int(y0 + top),
                        w: Fixed::from_int(fw),
                        h: Fixed::from_int(fh),
                    },
                    transform: paint.transform(),
                    quad: None,
                    color: $color,
                    radius: Fixed::from_int($radius),
                    opa: 255,
                });
            }
        }};
    }
    macro_rules! stamp {
        ($x:expr, $y:expr, $bytes:expr, $scale:expr, $color:expr $(,)?) => {{
            let mut sx = $x;
            for &raw in $bytes.iter() {
                let c = norm_byte(raw);
                let rows = glyph(c);
                for (row, bits) in rows.iter().enumerate() {
                    let mut col = 0i32;
                    while col < 5 {
                        if bits & (1u8 << (4 - col)) == 0 {
                            col += 1;
                            continue;
                        }
                        let run_start = col;
                        while col < 5 && (bits & (1u8 << (4 - col))) != 0 {
                            col += 1;
                        }
                        let run = col - run_start;
                        fill_rect!(sx + run_start * $scale, $y + row as i32 * $scale, run * $scale, $scale, $color, 0);
                    }
                }
                sx += 6 * $scale;
            }
        }};
    }
    let text_w = |bytes: &[u8], scale: i32| -> i32 {
        if bytes.is_empty() { 0 } else { bytes.len() as i32 * 6 * scale - scale }
    };

    fill_rect!(0, 0, w, h, bg, 0);

    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx - hw_back + 8, 8, b"< LIST", 1, subtext);
    stamp!(cx - text_w(b"MP3 PLAYER", 2) / 2, 26, b"MP3 PLAYER", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let mp3_state = mp3.mp3_state.to_int().max(0);
    let pos_s = mp3.mp3_pos_s.to_int().max(0) as u32;
    let rate = mp3.mp3_rate.to_int().max(0) as u32;
    let frames = mp3.mp3_frames.to_int().max(0) as u32;
    let total_s = mp3.mp3_total_s.to_int().max(0) as u32;
    let gain_db = mp3.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);

    let state_label: &[u8] = match mp3_state {
        1 => b"PLAYING",
        2 => b"PAUSED",
        3 => b"DONE",
        4 => b"ERROR",
        _ => b"STOPPED",
    };
    let state_c = if mp3_state == 1 { accent } else { text_c };
    stamp!(cx - text_w(state_label, 2) / 2, 64, state_label, 2, state_c);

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
    let tb = t.as_bytes();
    stamp!(cx - text_w(tb, 2) / 2, 106, tb, 2, text_c);

    if rate == 0 {
        stamp!(cx - text_w(b"RATE --", 2) / 2, 148, b"RATE --", 2, subtext);
    } else {
        let tenths = rate / 100;
        let mut r = NumBuf::new();
        r.push_str("RATE ");
        r.push_u32(tenths / 10);
        r.push_byte(b'.');
        r.push_u32(tenths % 10);
        r.push_str("KHZ");
        let rb = r.as_bytes();
        stamp!(cx - text_w(rb, 2) / 2, 148, rb, 2, text_c);
    }

    let mut f = NumBuf::new();
    f.push_str("FRAMES ");
    f.push_u32(frames);
    let fb = f.as_bytes();
    stamp!(cx - text_w(fb, 2) / 2, 190, fb, 2, text_c);
    // VOL button box (tap opens the sound page; handled in build_home).
    let hw_vol = chord_hw(cy, 232, 16);
    let vx = cx - hw_vol + 8;
    let vw = (2 * hw_vol - 16).max(0);
    if vw > 0 {
        fill_rect!(vx, 216, vw, 2, outline, 0);
        fill_rect!(vx, 246, vw, 2, outline, 0);
        fill_rect!(vx, 216, 2, 32, outline, 0);
        fill_rect!(vx + vw - 2, 216, 2, 32, outline, 0);
    }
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
    let vb2 = vt.as_bytes();
    stamp!(cx - text_w(vb2, 2) / 2, 225, vb2, 2, text_c);

    let hw_btn = chord_hw(cy, 290, 26);
    let bx = cx - hw_btn + 8;
    let bw = (2 * hw_btn - 16).max(0);
    if bw > 0 {
        fill_rect!(bx, 264, bw, 2, outline, 0);
        fill_rect!(bx, 314, bw, 2, outline, 0);
        fill_rect!(bx, 264, 2, 52, outline, 0);
        fill_rect!(bx + bw - 2, 264, 2, 52, outline, 0);
    }
    let btn_label: &[u8] = if mp3_state == 1 { b"PAUSE" } else { b"PLAY" };
    stamp!(cx - text_w(btn_label, 2) / 2, 283, btn_label, 2, if mp3_state == 1 { accent } else { text_c });
}

