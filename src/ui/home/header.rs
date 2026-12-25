//! HomeHeader band component (split from home.rs).
use super::*;
/// Band 1 (top 0..54): FUNCTIONS title + divider. No props.
#[component]
#[derive(Default)]
pub(super) struct HomeHeader {
}

#[view(component = HomeHeader, name = "HomeHeader", priority = 60)]
pub(crate) fn home_header_render(
    header: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = header;
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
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
                let c = raw.to_ascii_uppercase();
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
        if bytes.is_empty() {
            0
        } else {
            bytes.len() as i32 * 6 * scale - scale
        }
    };

    // Background for the whole band.
    fill_rect!(0, 0, w, h, bg, 0);

    stamp!(cx - text_w(b"FUNCTIONS", 3) / 2, 18, b"FUNCTIONS", 3, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);
}

