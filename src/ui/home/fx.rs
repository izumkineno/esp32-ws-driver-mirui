//! HomeFx component (split from home.rs).
use super::*;
/// Full-area AUDIO FX page (PAGE_FX): bass/treble shelves,
/// limiter ceiling, channel select and mute. Tap/drag handled
/// in `build_home`; DSP runs in the mp3 producer.
#[component]
#[derive(Default)]
pub(super) struct HomeFx {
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

#[view(component = HomeFx, name = "HomeFx", priority = 60)]
pub(crate) fn home_fx_render(
    fx: component!(),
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
    stamp!(cx - hw_back + 8, 8, b"< SOUND", 1, subtext);
    stamp!(cx - text_w(b"AUDIO FX", 2) / 2, 26, b"AUDIO FX", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let bass = fx.bass_db_x10.to_int().clamp(-120, 120);
    let treb = fx.treble_db_x10.to_int().clamp(-120, 120);
    let limit = fx.limit_db_x10.to_int().clamp(-240, 0);
    let chan = fx.chan_mode.to_int().clamp(0, 2);
    let muted = fx.muted.to_int() != 0;

    macro_rules! fx_row {
        ($label:expr, $val:expr, $ty:expr, $idx:expr) => {{
            stamp!(FX_TRACK_X0, $ty - 16, $label, 1, text_c);
            stamp!(FX_TRACK_X1 - text_w($val, 1), $ty - 16, $val, 1, accent);
            let tx = FX_TRACK_X0 + $idx * (FX_TRACK_X1 - FX_TRACK_X0) / 48;
            fill_rect!(FX_TRACK_X0, $ty, FX_TRACK_X1 - FX_TRACK_X0, 6, outline, 0);
            if tx > FX_TRACK_X0 {
                fill_rect!(FX_TRACK_X0, $ty, tx - FX_TRACK_X0, 6, accent, 0);
            }
            fill_rect!(tx - 5, $ty - 6, 10, 18, accent, 0);
            fill_rect!(tx - 2, $ty - 6, 4, 18, bg, 0);
        }};
    }

    let mut b1 = NumBuf::new();
    if bass < 0 {
        b1.push_byte(b'-');
    } else if bass > 0 {
        b1.push_byte(b'+');
    }
    let ba = bass.abs();
    b1.push_u32((ba / 10) as u32);
    b1.push_byte(b'.');
    b1.push_u32((ba % 10) as u32);
    b1.push_str(" DB");
    let bb = b1.as_bytes();
    fx_row!(b"BASS", bb, 74, (bass + 120) / 5);

    let mut b2 = NumBuf::new();
    if treb < 0 {
        b2.push_byte(b'-');
    } else if treb > 0 {
        b2.push_byte(b'+');
    }
    let ta = treb.abs();
    b2.push_u32((ta / 10) as u32);
    b2.push_byte(b'.');
    b2.push_u32((ta % 10) as u32);
    b2.push_str(" DB");
    let tb2 = b2.as_bytes();
    fx_row!(b"TREBLE", tb2, 122, (treb + 120) / 5);

    let mut b3 = NumBuf::new();
    if limit < 0 {
        b3.push_byte(b'-');
    }
    let la = limit.abs();
    b3.push_u32((la / 10) as u32);
    b3.push_byte(b'.');
    b3.push_u32((la % 10) as u32);
    b3.push_str(" DB");
    let lb = b3.as_bytes();
    fx_row!(b"LIMITER", lb, 170, (limit + 240) / 5);

    // Channel segmented buttons: L / MIX / R.
    let segs: [(i32, &[u8]); 3] = [(82, b"L"), (180, b"MIX"), (278, b"R")];
    for (i, (scx, label)) in segs.iter().enumerate() {
        let bx = scx - 42;
        if chan == i as i32 {
            fill_rect!(bx, 196, 84, 32, accent, 0);
            stamp!(scx - text_w(label, 2) / 2, 205, label, 2, bg);
        } else {
            fill_rect!(bx, 196, 84, 2, outline, 0);
            fill_rect!(bx, 226, 84, 2, outline, 0);
            fill_rect!(bx, 196, 2, 32, outline, 0);
            fill_rect!(bx + 82, 196, 2, 32, outline, 0);
            stamp!(scx - text_w(label, 2) / 2, 205, label, 2, text_c);
        }
    }

    // Mute toggle button.
    let hw_mute = chord_hw(cy, 256, 16);
    let mx = cx - hw_mute + 8;
    let mw = (2 * hw_mute - 16).max(0);
    if mw > 0 {
        if muted {
            fill_rect!(mx, 240, mw, 32, accent, 0);
            stamp!(cx - text_w(b"MUTED", 2) / 2, 249, b"MUTED", 2, bg);
        } else {
            fill_rect!(mx, 240, mw, 2, outline, 0);
            fill_rect!(mx, 270, mw, 2, outline, 0);
            fill_rect!(mx, 240, 2, 32, outline, 0);
            fill_rect!(mx + mw - 2, 240, 2, 32, outline, 0);
            stamp!(cx - text_w(b"MUTE", 2) / 2, 249, b"MUTE", 2, text_c);
        }
    }
}

