//! HomeText component (split from home.rs).
use super::*;
/// Full-area text reader page (PAGE_TEXT): filename + OFF/SIZE
/// header, 56-char rows from the `text_window()` mirror (13 px
/// pitch, chord-inset per row), tap/swipe paging footer hint.
#[component]
#[derive(Default)]
pub(super) struct HomeText {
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
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
    let subtext = ThemedColor::Token(ColorToken::OnSurfaceVariant).resolve_in(&theme, state);
    let outline = ThemedColor::Token(ColorToken::Outline).resolve_in(&theme, state);
    let cx = 180 - x0;
    let cy = 180 - y0;
    let mut clip_y0: i32 = 0;
    let mut clip_y1: i32 = h;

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

    stamp!(100, 8, b"< LIST", 1, subtext);
    let offset = txt.text_offset.to_int().max(0) as u32;
    let size = txt.text_size.to_int().max(0) as u32;
    let mut pos = NumBuf::new();
    pos.push_u32(offset);
    pos.push_byte(b'/');
    pos.push_u32(size);
    let posb = pos.as_bytes();
    let lx = 76;
    let rx = 284 - text_w(posb, 1);
    let name = text_name();
    let max_chars = (((rx - lx) / 6).max(0)) as usize;
    let show = name.len().min(max_chars);
    stamp!(lx, 24, &name[..show], 1, text_c);
    stamp!(rx, 24, posb, 1, subtext);
    fill_rect!(60, 44, 240, 2, outline, 0);

    let (win, _win_pos, _win_size) = text_window();
    clip_y0 = 56;
    clip_y1 = 316;
    for r in 0..20i32 {
        let y = 56 + r * 13;
        // Square text block: fixed margins for every row.
        let x0r = 60;
        let right = 300;
        for c in 0..40usize {
            let idx = r as usize * 40 + c;
            if idx >= win.len() {
                break;
            }
            let x = x0r + c as i32 * 6;
            if x + 5 > right {
                break;
            }
            let nb = norm_byte(win[idx]);
            stamp!(x, y, &[nb], 1, text_c);
        }
    }
    clip_y0 = 0;
    clip_y1 = h;
    fill_rect!(84, 320, 192, 2, outline, 0);
    stamp!(cx - text_w(b"TAP R NEXT L PREV", 1) / 2, 326, b"TAP R NEXT L PREV", 1, subtext);
}

