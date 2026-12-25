//! HomeAudio component (split from home.rs).
use super::*;
/// Full-area sound settings page (PAGE_AUDIO): live digital-gain
/// slider with numeric readout. Tap/drag handled in `build_home`;
/// gain applies to producer samples from the next frame on.
#[component]
#[derive(Default)]
pub(super) struct HomeAudio {
    #[property]
    pub gain_db_x10: Fixed,
}

#[view(component = HomeAudio, name = "HomeAudio", priority = 60)]
pub(crate) fn home_audio_render(
    audio: component!(),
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
    stamp!(cx - text_w(b"SOUND", 2) / 2, 26, b"SOUND", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let gain = audio.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);
    let idx = (gain - GAIN_DB_X10_MIN) / 5;
    stamp!(cx - text_w(b"OUTPUT GAIN", 1) / 2, 62, b"OUTPUT GAIN", 1, subtext);
    let mut t = NumBuf::new();
    if gain < 0 {
        t.push_byte(b'-');
    }
    let a = gain.abs();
    t.push_u32((a / 10) as u32);
    t.push_byte(b'.');
    t.push_u32((a % 10) as u32);
    t.push_str(" DB");
    let tb = t.as_bytes();
    stamp!(cx - text_w(tb, 2) / 2, 84, tb, 2, accent);
    let thumb_x = AUDIO_TRACK_X0 + idx * (AUDIO_TRACK_X1 - AUDIO_TRACK_X0) / 60;
    fill_rect!(AUDIO_TRACK_X0, 146, AUDIO_TRACK_X1 - AUDIO_TRACK_X0, 8, outline, 0);
    if thumb_x > AUDIO_TRACK_X0 {
        fill_rect!(AUDIO_TRACK_X0, 146, thumb_x - AUDIO_TRACK_X0, 8, accent, 0);
    }
    fill_rect!(thumb_x - 6, 136, 12, 28, accent, 0);
    fill_rect!(thumb_x - 2, 136, 4, 28, bg, 0);
    stamp!(AUDIO_TRACK_X0, 170, b"-30", 1, subtext);
    stamp!(cx - text_w(b"-15", 1) / 2, 170, b"-15", 1, subtext);
    stamp!(AUDIO_TRACK_X1 - text_w(b"0 DB", 1), 170, b"0 DB", 1, subtext);
    let pct = gain_q15_of(gain) * 100 / 32768;
    let mut v = NumBuf::new();
    v.push_str("VOL ");
    v.push_u32(pct as u32);
    v.push_byte(b'%');
    let vb = v.as_bytes();
    stamp!(cx - text_w(vb, 2) / 2, 198, vb, 2, text_c);
    // Stepper buttons: [-] ... [+]
    fill_rect!(40, 212, 72, 2, outline, 0);
    fill_rect!(40, 242, 72, 2, outline, 0);
    fill_rect!(40, 212, 2, 32, outline, 0);
    fill_rect!(110, 212, 2, 32, outline, 0);
    stamp!(76 - text_w(b"-", 2) / 2, 221, b"-", 2, accent);
    fill_rect!(248, 212, 72, 2, outline, 0);
    fill_rect!(248, 242, 72, 2, outline, 0);
    fill_rect!(248, 212, 2, 32, outline, 0);
    fill_rect!(318, 212, 2, 32, outline, 0);
    stamp!(284 - text_w(b"+", 2) / 2, 221, b"+", 2, accent);
    stamp!(cx - text_w(b"DRAG SLIDER - APPLIES LIVE", 1) / 2, 254, b"DRAG SLIDER - APPLIES LIVE", 1, subtext);
    stamp!(cx - text_w(b"TAP < LIST TO EXIT", 1) / 2, 268, b"TAP < LIST TO EXIT", 1, subtext);
}

