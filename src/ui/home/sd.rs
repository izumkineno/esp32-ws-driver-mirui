//! HomeSd component (split from home.rs).
use super::*;
/// Full-area SD file browser page (PAGE_SD): title + back hint,
/// scrollable entry rows (drag/tap handled in `build_home`),
/// drag hint footer. Names/kinds come from the `sd_browser`
/// static mirror; stamps go through `norm_byte`.
#[component]
#[derive(Default)]
pub(super) struct HomeSd {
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
    let fill = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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

    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx - hw_back + 8, 8, b"< LIST", 1, subtext);
    stamp!(cx - text_w(b"SD FILES", 2) / 2, 26, b"SD FILES", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let scroll = sd.sd_scroll.to_int();
    let count = sd.sd_count.to_int().max(0) as u32;
    let pressed = sd.sd_pressed.to_int();
    clip_y0 = 56;
    clip_y1 = 56 + SD_VIEW_H;
    if count == 0 {
        let label: &[u8] = if entry_count() == 0 { b"NO SD" } else { b"EMPTY" };
        stamp!(cx - text_w(label, 1) / 2, 56 + 120, label, 1, subtext);
    } else {
        for i in 0..count {
            let ry = 56 + i as i32 * SD_ROW_H - scroll;
            if ry + SD_ROW_H <= 56 || ry >= 56 + SD_VIEW_H {
                continue;
            }
            // Square layout: fixed right edge, no chord adaptation.
            let max_chars = 42usize;
            if max_chars == 0 {
                continue;
            }
            let mut buf = [0u8; 28];
            let mut n = 0usize;
            for &b in entry_name(i) {
                if n < buf.len() {
                    buf[n] = b;
                    n += 1;
                }
            }
            match entry_kind(i) {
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
            let show = n.min(max_chars);
            let is_pressed = pressed == i as i32;
            if is_pressed {
                fill_rect!(48, ry, 264, SD_ROW_H, fill, 0);
            }
            stamp!(54, ry + 18, &buf[..show], 1, if is_pressed { bg } else { text_c });
            fill_rect!(48, ry + SD_ROW_H - 1, 264, 1, outline, 0);
        }
    }
    clip_y0 = 0;
    clip_y1 = h;
    let hw320 = chord_hw(cy, 320, 2);
    fill_rect!(cx - hw320, 320, 2 * hw320, 2, outline, 0);
    stamp!(cx - text_w(b"DRAG TAP OPEN", 1) / 2, 326, b"DRAG TAP OPEN", 1, subtext);
}

