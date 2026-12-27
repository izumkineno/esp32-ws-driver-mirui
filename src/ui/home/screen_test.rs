//! HomeScreenTest component (split from home.rs).
//! Full-area SCREEN TEST page (PAGE_SCREEN_TEST): a small menu plus
//! three utilities — solid-colour dead-pixel cycling, a grid touch
//! test with draw trail / coordinate readout, and a live PWM backlight
//! slider with quick presets. Tap/drag routing lives in `build_home`.
use super::*;
use crate::logic::model::{
    screen_ui_backlight, screen_ui_dead_pixel, screen_ui_mode, screen_ui_touch_rev,
    BACKLIGHT_MAX_PCT, BACKLIGHT_MIN_PCT, BACKLIGHT_STEP_PCT, BACKLIGHT_TRACK_X0,
    BACKLIGHT_TRACK_X1, DEAD_PIXEL_COLOR_COUNT, SCREEN_MODE_BACKLIGHT, SCREEN_MODE_DEAD_PIXEL,
    SCREEN_MODE_TOUCH,
};

/// Solid-colour palette for the dead-pixel test (white, black, RGB,
/// yellow, cyan, magenta). Indexed by `MonitorModel::dead_pixel_idx`.
const DEAD_COLORS: [Color; 8] = [
    Color::rgb(255, 255, 255),
    Color::rgb(0, 0, 0),
    Color::rgb(255, 0, 0),
    Color::rgb(0, 255, 0),
    Color::rgb(0, 0, 255),
    Color::rgb(255, 255, 0),
    Color::rgb(0, 255, 255),
    Color::rgb(255, 0, 255),
];
const DEAD_NAMES: [&[u8]; 8] = [
    b"WHITE", b"BLACK", b"RED", b"GREEN", b"BLUE", b"YELLOW", b"CYAN", b"MAGENTA",
];

/// Solid colour for palette index `idx` (wraps; also used by main.rs
/// to paint the root backdrop under the safe-area top/bottom bands).
pub(crate) fn dead_pixel_color(idx: u8) -> Color {
    DEAD_COLORS[(idx as usize) % DEAD_COLORS.len()]
}

/// Contrasting text colour for the dead-pixel caption/back hint.
fn dead_pixel_text_color(idx: usize) -> Color {
    match idx % DEAD_COLOR_COUNT {
        0 | 3 | 5 | 6 => Color::rgb(0, 0, 0),
        _ => Color::rgb(255, 255, 255),
    }
}

const DEAD_COLOR_COUNT: usize = 8;

// Menu card geometry (page-local y; surface y = local + TAP_TOP_INSET).
const MENU_X0: i32 = 44;
const MENU_X1: i32 = 316;
const MENU_TOP: i32 = 64;
const MENU_ROW_H: i32 = 66;
const MENU_BOX_H: i32 = 56;
const MENU_LABELS: [&[u8]; 3] = [b"DEAD PIXEL", b"TOUCH TEST", b"BACKLIGHT"];
const MENU_SUBS: [&[u8]; 3] = [b"SOLID COLOR CYCLES", b"GRID + DRAW TRAIL", b"PWM BRIGHTNESS"];

// Backlight preset buttons (centres 92 / 180 / 268, half-width 40).
const LIGHT_PRESETS: [u8; 3] = [20, 50, 100];
const LIGHT_BTN_Y0: i32 = 204;
const LIGHT_BTN_Y1: i32 = 240;
const LIGHT_BTN_HALF_W: i32 = 40;

/// Header/back hit zone shared by every screen-test sub-page.
pub(super) fn back_hit(x: i32, y_local: i32) -> bool {
    y_local < 48 && x < 150
}

/// Menu card hit test: returns 0 dead-pixel, 1 touch, 2 backlight.
pub(super) fn menu_hit(x: i32, y_local: i32) -> Option<u8> {
    if x < MENU_X0 || x > MENU_X1 {
        return None;
    }
    for i in 0..3i32 {
        let top = MENU_TOP + i * MENU_ROW_H;
        if y_local >= top && y_local < top + MENU_BOX_H {
            return Some(i as u8);
        }
    }
    None
}

/// Backlight slider grab band (page-local y; matches audio slider feel).
pub(super) fn slider_hit(y_local: i32) -> bool {
    (136..=168).contains(&y_local)
}

/// Backlight quick-preset hit test; returns the preset duty.
pub(super) fn light_preset_hit(x: i32, y_local: i32) -> Option<u8> {
    if !(LIGHT_BTN_Y0..=LIGHT_BTN_Y1).contains(&y_local) {
        return None;
    }
    for (i, center) in [92, 180, 268].iter().enumerate() {
        if (x - center).abs() <= LIGHT_BTN_HALF_W {
            return Some(LIGHT_PRESETS[i]);
        }
    }
    None
}

/// Surface-absolute touch sample -> page-local content coordinates
/// (`x` unchanged, `y` minus the safe-area top inset, both clamped).
pub(super) fn touch_local(x: i32, y: i32) -> (i32, i32) {
    (x.clamp(0, 359), (y - TAP_TOP_INSET).clamp(0, 335))
}

// Fixed-size touch-trail ring (CPU0-only: event handlers write, paint
// reads; no allocation, no locks). 48 sampled points, near-duplicates
// skipped so slow drags do not flood the ring.
const TRAIL_MAX: usize = 48;
static mut TOUCH_TRAIL: [(i16, i16); TRAIL_MAX] = [(0, 0); TRAIL_MAX];
static mut TOUCH_TRAIL_HEAD: usize = 0;
static mut TOUCH_TRAIL_LEN: usize = 0;
/// Latest touch sample in page-local content coords + down state.
static mut TOUCH_LAST: (i16, i16, bool) = (0, 0, false);

pub(super) fn reset_touch_trail() {
    unsafe {
        *core::ptr::addr_of_mut!(TOUCH_TRAIL_HEAD) = 0;
        *core::ptr::addr_of_mut!(TOUCH_TRAIL_LEN) = 0;
        *core::ptr::addr_of_mut!(TOUCH_LAST) = (0, 0, false);
    }
}

/// Record a touch sample; returns true only when the visible state
/// (position/down/trail) changed so the caller can skip redundant
/// model ticks/repaints. Near-duplicate trail points are not appended.
pub(super) fn record_touch(x: i32, y: i32, down: bool) -> bool {
    let point = (x.clamp(0, 359) as i16, y.clamp(0, 335) as i16);
    unsafe {
        let last = *core::ptr::addr_of!(TOUCH_LAST);
        if last == (point.0, point.1, down) {
            return false;
        }
        *core::ptr::addr_of_mut!(TOUCH_LAST) = (point.0, point.1, down);
    }
    push_touch_point(x, y);
    true
}

/// Clear the down flag on DragCancel (no extra trail endpoint).
pub(super) fn cancel_touch() -> bool {
    unsafe {
        let last = *core::ptr::addr_of!(TOUCH_LAST);
        if !last.2 {
            return false;
        }
        *core::ptr::addr_of_mut!(TOUCH_LAST) = (last.0, last.1, false);
        true
    }
}

pub(super) fn touch_is_down() -> bool {
    unsafe { (*core::ptr::addr_of!(TOUCH_LAST)).2 }
}

fn touch_last() -> (i32, i32, bool) {
    unsafe {
        let last = *core::ptr::addr_of!(TOUCH_LAST);
        (i32::from(last.0), i32::from(last.1), last.2)
    }
}

fn push_touch_point(x: i32, y: i32) {
    let point = (x.clamp(0, 359) as i16, y.clamp(0, 335) as i16);
    unsafe {
        let head = *core::ptr::addr_of!(TOUCH_TRAIL_HEAD);
        let len = *core::ptr::addr_of!(TOUCH_TRAIL_LEN);
        let base = core::ptr::addr_of_mut!(TOUCH_TRAIL).cast::<(i16, i16)>();
        if len > 0 {
            let last = *base.add((head + len - 1) % TRAIL_MAX);
            if (i32::from(last.0) - i32::from(point.0)).abs() <= 2
                && (i32::from(last.1) - i32::from(point.1)).abs() <= 2
            {
                return;
            }
        }
        if len < TRAIL_MAX {
            *base.add((head + len) % TRAIL_MAX) = point;
            *core::ptr::addr_of_mut!(TOUCH_TRAIL_LEN) = len + 1;
        } else {
            *base.add(head) = point;
            *core::ptr::addr_of_mut!(TOUCH_TRAIL_HEAD) = (head + 1) % TRAIL_MAX;
        }
    }
}

fn trail_point(i: usize) -> Option<(i32, i32)> {
    unsafe {
        let len = *core::ptr::addr_of!(TOUCH_TRAIL_LEN);
        if i >= len {
            return None;
        }
        let head = *core::ptr::addr_of!(TOUCH_TRAIL_HEAD);
        let base = core::ptr::addr_of!(TOUCH_TRAIL).cast::<(i16, i16)>();
        let (x, y) = *base.add((head + i) % TRAIL_MAX);
        Some((i32::from(x), i32::from(y)))
    }
}

#[component]
#[derive(Default)]
pub(super) struct HomeScreenTest {
    /// Packed `MonitorModel::screen_ui` (mode, dead colour, backlight,
    /// touch revision). Touch position/down/trail live in CPU0 statics
    /// above and repaint through the revision field.
    #[property]
    pub state: Fixed,
}

#[view(component = HomeScreenTest, name = "HomeScreenTest", priority = 60)]
pub(crate) fn home_screen_test_render(
    screen: component!(),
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
    let track = ThemedColor::Token(ColorToken::SurfaceVariant).resolve_in(&theme, state);
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
    let subtext = ThemedColor::Token(ColorToken::OnSurfaceVariant).resolve_in(&theme, state);
    let outline = ThemedColor::Token(ColorToken::Outline).resolve_in(&theme, state);
    let cx = 180 - x0;
    let cy = 180 - y0;
    let hw_back = chord_hw(cy, 11, 4);
    let hw_div = chord_hw(cy, 45, 2);

    macro_rules! fill_rect {
        ($x:expr, $y:expr, $w:expr, $h:expr, $color:expr, $radius:expr) => {{
            let (cx0, cy0, fw) = ($x, $y, $w);
            let top = cy0.max(0);
            let bottom = (cy0 + $h).min(h);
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
        if bytes.is_empty() {
            0
        } else {
            bytes.len() as i32 * 6 * scale - scale
        }
    };
    macro_rules! header {
        ($title:expr, $back:expr, $color:expr $(,)?) => {{
            stamp!(cx - hw_back + 8, 8, $back, 1, $color);
            stamp!(cx - text_w($title, 2) / 2, 26, $title, 2, $color);
            fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);
        }};
    }

    let state_bits = screen.state.to_bits() as u32;
    let mode = screen_ui_mode(state_bits);

    if mode == SCREEN_MODE_DEAD_PIXEL {
        let idx = (screen_ui_dead_pixel(state_bits) as usize) % DEAD_COLOR_COUNT;
        let color = DEAD_COLORS[idx];
        let fg = dead_pixel_text_color(idx);
        fill_rect!(0, 0, w, h, color, 0);
        stamp!(cx - hw_back + 8, 8, b"< BACK", 1, fg);
        let mut nb = NumBuf::new();
        for &b in DEAD_NAMES[idx] {
            nb.push_byte(b);
        }
        nb.push_byte(b' ');
        nb.push_u32(idx as u32 + 1);
        nb.push_byte(b'/');
        nb.push_u32(DEAD_PIXEL_COLOR_COUNT as u32);
        let name = nb.as_bytes();
        stamp!(cx - text_w(name, 2) / 2, 282, name, 2, fg);
        stamp!(cx - text_w(b"TAP: NEXT COLOR", 1) / 2, 306, b"TAP: NEXT COLOR", 1, fg);
    } else if mode == SCREEN_MODE_TOUCH {
        fill_rect!(0, 0, w, h, bg, 0);
        // Reference grid across the touchable content area.
        for gx in [60, 120, 180, 240, 300] {
            fill_rect!(gx, 52, 1, 242, outline, 0);
        }
        for gy in [52, 100, 148, 196, 244, 292] {
            fill_rect!(40, gy, 280, 1, outline, 0);
        }
        // Previously sampled draw trail.
        for i in 0..TRAIL_MAX {
            let Some((px, py)) = trail_point(i) else {
                break;
            };
            fill_rect!(px - 2, py - 2, 4, 4, accent, 0);
        }
        header!(b"TOUCH TEST", b"< BACK", text_c);
        // Current pointer marker / readout.
        if screen_ui_touch_rev(state_bits) != 0 {
            let (tx, ty, down) = touch_last();
            fill_rect!(tx - 16, ty - 1, 32, 2, accent, 0);
            fill_rect!(tx - 1, ty - 16, 2, 32, accent, 0);
            if down {
                fill_rect!(tx - 4, ty - 4, 8, 8, accent, 0);
            } else {
                fill_rect!(tx - 5, ty - 5, 10, 2, accent, 0);
                fill_rect!(tx - 5, ty + 3, 10, 2, accent, 0);
                fill_rect!(tx - 5, ty - 5, 2, 10, accent, 0);
                fill_rect!(tx + 3, ty - 5, 2, 10, accent, 0);
            }
            let mut nb = NumBuf::new();
            nb.push_str("X ");
            nb.push_u32(tx as u32);
            nb.push_str(" Y ");
            nb.push_u32((ty + TAP_TOP_INSET) as u32);
            nb.push_str(if down { " DOWN" } else { " UP" });
            let line = nb.as_bytes();
            stamp!(cx - text_w(line, 1) / 2, 310, line, 1, text_c);
        } else {
            let hint = b"TOUCH OR DRAW THE GRID";
            stamp!(cx - text_w(hint, 1) / 2, 310, hint, 1, subtext);
        }
    } else if mode == SCREEN_MODE_BACKLIGHT {
        fill_rect!(0, 0, w, h, bg, 0);
        header!(b"BACKLIGHT", b"< BACK", text_c);
        let pct = i32::from(screen_ui_backlight(state_bits))
            .clamp(i32::from(BACKLIGHT_MIN_PCT), i32::from(BACKLIGHT_MAX_PCT))
            as u32;
        stamp!(cx - text_w(b"PWM DUTY", 1) / 2, 62, b"PWM DUTY", 1, subtext);
        let mut pb = NumBuf::new();
        pb.push_u32(pct);
        pb.push_byte(b'%');
        let pb = pb.as_bytes();
        stamp!(cx - text_w(pb, 3) / 2, 80, pb, 3, accent);

        let steps = i32::from((BACKLIGHT_MAX_PCT - BACKLIGHT_MIN_PCT) / BACKLIGHT_STEP_PCT);
        let idx = i32::from(pct as u8 - BACKLIGHT_MIN_PCT) / i32::from(BACKLIGHT_STEP_PCT);
        let span = BACKLIGHT_TRACK_X1 - BACKLIGHT_TRACK_X0;
        let thumb_x = BACKLIGHT_TRACK_X0 + idx * span / steps;
        fill_rect!(BACKLIGHT_TRACK_X0, 148, span, 8, outline, 0);
        if thumb_x > BACKLIGHT_TRACK_X0 {
            fill_rect!(BACKLIGHT_TRACK_X0, 148, thumb_x - BACKLIGHT_TRACK_X0, 8, accent, 0);
        }
        fill_rect!(thumb_x - 6, 138, 12, 28, accent, 0);
        fill_rect!(thumb_x - 2, 138, 4, 28, bg, 0);
        stamp!(BACKLIGHT_TRACK_X0, 174, b"5%", 1, subtext);
        stamp!(BACKLIGHT_TRACK_X1 - text_w(b"100%", 1), 174, b"100%", 1, subtext);

        for (i, center) in [92, 180, 268].iter().enumerate() {
            let preset = LIGHT_PRESETS[i];
            let bx = center - LIGHT_BTN_HALF_W;
            let mut lb = NumBuf::new();
            lb.push_u32(preset as u32);
            lb.push_byte(b'%');
            let lb = lb.as_bytes();
            if pct == u32::from(preset) {
                fill_rect!(bx, LIGHT_BTN_Y0, 80, 36, accent, 0);
                stamp!(center - text_w(lb, 2) / 2, LIGHT_BTN_Y0 + 10, lb, 2, bg);
            } else {
                fill_rect!(bx, LIGHT_BTN_Y0, 80, 2, outline, 0);
                fill_rect!(bx, LIGHT_BTN_Y1 - 2, 80, 2, outline, 0);
                fill_rect!(bx, LIGHT_BTN_Y0, 2, 36, outline, 0);
                fill_rect!(bx + 78, LIGHT_BTN_Y0, 2, 36, outline, 0);
                stamp!(center - text_w(lb, 2) / 2, LIGHT_BTN_Y0 + 10, lb, 2, text_c);
            }
        }
        let hint = b"DRAG SLIDER - LIVE PWM";
        stamp!(cx - text_w(hint, 1) / 2, 264, hint, 1, subtext);
    } else {
        // Menu (mode 0).
        fill_rect!(0, 0, w, h, bg, 0);
        header!(b"SCREEN TEST", b"< LIST", text_c);
        for i in 0..3usize {
            let top = MENU_TOP + i as i32 * MENU_ROW_H;
            fill_rect!(MENU_X0, top, MENU_X1 - MENU_X0, MENU_BOX_H, track, 0);
            stamp!(MENU_X0 + 16, top + 12, MENU_LABELS[i], 2, text_c);
            stamp!(MENU_X0 + 16, top + 36, MENU_SUBS[i], 1, subtext);
            stamp!(MENU_X1 - 28, top + 18, b">", 2, accent);
        }
        let hint = b"TAP TO OPEN  /  BACK TO LIST";
        stamp!(cx - text_w(hint, 1) / 2, 276, hint, 1, subtext);
    }
}
