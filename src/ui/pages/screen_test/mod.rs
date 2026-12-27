//! HomeScreenTest component: full-area SCREEN TEST page
//! (PAGE_SCREEN_TEST): a small menu plus three utilities —
//! solid-colour dead-pixel cycling, a grid touch test with
//! draw trail / coordinate readout, and a live PWM backlight
//! slider with quick presets. Tap/drag routing lives in
//! `page_screen_test` below.
use crate::logic::model::{
    screen_ui_backlight, screen_ui_dead_pixel, screen_ui_mode, screen_ui_touch_rev,
    MonitorModel, BACKLIGHT_MAX_PCT, BACKLIGHT_MIN_PCT, BACKLIGHT_STEP_PCT,
    BACKLIGHT_TRACK_X0, BACKLIGHT_TRACK_X1, DEAD_PIXEL_COLOR_COUNT, PAGE_SCREEN_TEST,
    SCREEN_MODE_BACKLIGHT, SCREEN_MODE_DEAD_PIXEL, SCREEN_MODE_MENU, SCREEN_MODE_TOUCH,
};
use crate::ui::components::header::header_back_hit;
use crate::ui::components::text::NumBuf;
use crate::ui::components::{button, card, footer, header, slider};
use crate::ui::theme::*;
use mirui::prelude::*;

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
const MENU_X0: i32 = 50;
const MENU_X1: i32 = 310;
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
pub(crate) fn back_hit(_x: i32, y_local: i32) -> bool {
    header_back_hit(y_local)
}

/// Menu card hit test: returns 0 dead-pixel, 1 touch, 2 backlight.
pub(crate) fn menu_hit(x: i32, y_local: i32) -> Option<u8> {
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
pub(crate) fn slider_hit(y_local: i32) -> bool {
    (136..=168).contains(&y_local)
}

/// Backlight quick-preset hit test; returns the preset duty.
pub(crate) fn light_preset_hit(x: i32, y_local: i32) -> Option<u8> {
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
pub(crate) fn touch_local(x: i32, y: i32) -> (i32, i32) {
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

pub(crate) fn reset_touch_trail() {
    unsafe {
        *core::ptr::addr_of_mut!(TOUCH_TRAIL_HEAD) = 0;
        *core::ptr::addr_of_mut!(TOUCH_TRAIL_LEN) = 0;
        *core::ptr::addr_of_mut!(TOUCH_LAST) = (0, 0, false);
    }
}

/// Record a touch sample; returns true only when the visible state
/// (position/down/trail) changed so the caller can skip redundant
/// model ticks/repaints. Near-duplicate trail points are not appended.
pub(crate) fn record_touch(x: i32, y: i32, down: bool) -> bool {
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
pub(crate) fn cancel_touch() -> bool {
    unsafe {
        let last = *core::ptr::addr_of!(TOUCH_LAST);
        if !last.2 {
            return false;
        }
        *core::ptr::addr_of_mut!(TOUCH_LAST) = (last.0, last.1, false);
        true
    }
}

pub(crate) fn touch_is_down() -> bool {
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
pub(crate) struct HomeScreenTest {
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
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());

    let state_bits = screen.state.to_bits() as u32;
    let mode = screen_ui_mode(state_bits);

    if mode == SCREEN_MODE_DEAD_PIXEL {
        let idx = (screen_ui_dead_pixel(state_bits) as usize) % DEAD_COLOR_COUNT;
        let color = DEAD_COLORS[idx];
        let fg = dead_pixel_text_color(idx);
        c.fill(0, 0, c.w(), c.h(), color, 0);
        c.stamp_centered(c.cx(), 8, b"< BACK", 1, fg);
        let mut nb = NumBuf::new();
        for &b in DEAD_NAMES[idx] {
            nb.push_byte(b);
        }
        nb.push_byte(b' ');
        nb.push_u32(idx as u32 + 1);
        nb.push_byte(b'/');
        nb.push_u32(DEAD_PIXEL_COLOR_COUNT as u32);
        let name = nb.as_bytes();
        c.stamp_centered(c.cx(), 282, name, 2, fg);
        c.stamp_centered(c.cx(), 306, b"TAP: NEXT COLOR", 1, fg);
    } else if mode == SCREEN_MODE_TOUCH {
        c.fill(0, 0, c.w(), c.h(), p.surface, 0);
        // Reference grid across the touchable content area.
        c.clip_local(52, 294);
        for gx in [60, 120, 180, 240, 300] {
            c.fill(gx, 52, 1, 242, p.border, 0);
        }
        for gy in [52, 100, 148, 196, 244, 292] {
            c.fill(40, gy, 280, 1, p.border, 0);
        }
        c.clear_clip();
        // Previously sampled draw trail.
        c.clip_local(52, 316);
        for i in 0..TRAIL_MAX {
            let Some((px, py)) = trail_point(i) else {
                break;
            };
            c.fill(px - 2, py - 2, 4, 4, p.primary, 0);
        }
        c.clear_clip();
        header::draw_page_header(&mut c, &p, b"TOUCH TEST", b"< BACK", true);
        // Current pointer marker / readout.
        if screen_ui_touch_rev(state_bits) != 0 {
            let (tx, ty, down) = touch_last();
            c.fill(tx - 16, ty - 1, 32, 2, p.primary, 0);
            c.fill(tx - 1, ty - 16, 2, 32, p.primary, 0);
            if down {
                c.fill(tx - 4, ty - 4, 8, 8, p.primary, 0);
            } else {
                c.fill(tx - 5, ty - 5, 10, 2, p.primary, 0);
                c.fill(tx - 5, ty + 3, 10, 2, p.primary, 0);
                c.fill(tx - 5, ty - 5, 2, 10, p.primary, 0);
                c.fill(tx + 3, ty - 5, 2, 10, p.primary, 0);
            }
            let mut nb = NumBuf::new();
            nb.push_str("X ");
            nb.push_u32(tx as u32);
            nb.push_str(" Y ");
            nb.push_u32((ty + TAP_TOP_INSET) as u32);
            nb.push_str(if down { " DOWN" } else { " UP" });
            let line = nb.as_bytes();
            c.stamp_centered(c.cx(), 310, line, 1, p.text);
        } else {
            c.stamp_centered(c.cx(), 310, b"TOUCH OR DRAW THE GRID", 1, p.muted);
        }
    } else if mode == SCREEN_MODE_BACKLIGHT {
        c.fill(0, 0, c.w(), c.h(), p.surface, 0);
        header::draw_page_header(&mut c, &p, b"BACKLIGHT", b"< BACK", true);
        let pct = i32::from(screen_ui_backlight(state_bits))
            .clamp(i32::from(BACKLIGHT_MIN_PCT), i32::from(BACKLIGHT_MAX_PCT))
            as u32;
        c.stamp_centered(c.cx(), 62, b"PWM DUTY", 1, p.muted);
        let mut pb = NumBuf::new();
        pb.push_u32(pct);
        pb.push_byte(b'%');
        let pb = pb.as_bytes();
        c.stamp_centered(c.cx(), 80, pb, 3, p.primary);

        let steps = i32::from((BACKLIGHT_MAX_PCT - BACKLIGHT_MIN_PCT) / BACKLIGHT_STEP_PCT);
        let idx = i32::from(pct as u8 - BACKLIGHT_MIN_PCT) / i32::from(BACKLIGHT_STEP_PCT);
        slider::draw(
            &mut c,
            &p,
            BACKLIGHT_TRACK_X0,
            BACKLIGHT_TRACK_X1,
            148,
            idx,
            steps,
            p.primary,
        );
        c.stamp(BACKLIGHT_TRACK_X0, 174, b"5%", 1, p.muted);
        c.stamp(
            BACKLIGHT_TRACK_X1 - c.text_width(b"100%", 1),
            174,
            b"100%",
            1,
            p.muted,
        );

        for (i, center) in [92, 180, 268].iter().enumerate() {
            let preset = LIGHT_PRESETS[i];
            let mut lb = NumBuf::new();
            lb.push_u32(preset as u32);
            lb.push_byte(b'%');
            let lb = lb.as_bytes();
            let kind = if pct == u32::from(preset) {
                button::ButtonKind::Primary
            } else {
                button::ButtonKind::Outline
            };
            button::draw(
                &mut c,
                &p,
                center - LIGHT_BTN_HALF_W,
                LIGHT_BTN_Y0,
                80,
                36,
                lb,
                2,
                kind,
            );
        }
        footer::draw_hint_footer(&mut c, &p, b"DRAG - LIVE PWM");
    } else {
        // Menu (mode 0).
        c.fill(0, 0, c.w(), c.h(), p.surface, 0);
        header::draw_page_header(&mut c, &p, b"SCREEN TEST", b"< LIST", true);
        for i in 0..3usize {
            let top = MENU_TOP + i as i32 * MENU_ROW_H;
            card::draw_with(
                &mut c,
                &p,
                MENU_X0,
                top,
                MENU_X1 - MENU_X0,
                MENU_BOX_H,
                p.card,
                p.border,
                12,
            );
            c.stamp(MENU_X0 + 14, top + 11, MENU_LABELS[i], 2, p.text);
            c.stamp(MENU_X0 + 14, top + 35, MENU_SUBS[i], 1, p.muted);
            c.stamp(MENU_X1 - 28, top + 18, b">", 2, p.primary);
        }
        footer::draw_hint_footer(&mut c, &p, b"TAP A CARD TO OPEN");
    }
}

#[compose]
pub(crate) fn page_screen_test(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeScreenTest (left: 0, top: 0, width: 360, height: 336,
                    state: ${ Fixed::from_bits(model.screen_ui() as i32) }
                ) on Tap {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_MENU {
                            if back_hit(x, y_local) {
                                model.goto_list();
                            } else if let Some(item) = menu_hit(x, y_local) {
                                if item == 0 {
                                    model.enter_screen_mode(SCREEN_MODE_DEAD_PIXEL);
                                } else if item == 1 {
                                    reset_touch_trail();
                                    model.enter_screen_mode(SCREEN_MODE_TOUCH);
                                } else {
                                    model.enter_screen_mode(SCREEN_MODE_BACKLIGHT);
                                }
                            }
                        } else if back_hit(x, y_local) {
                            model.goto_screen_menu();
                        } else if mode == SCREEN_MODE_DEAD_PIXEL {
                            model.next_dead_pixel_color();
                        } else if mode == SCREEN_MODE_TOUCH {
                            let (tx, ty) = touch_local(x, y);
                            if record_touch(tx, ty, false) {
                                model.screen_touch_tick();
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            if slider_hit(y_local) {
                                model.set_backlight_from_x(x);
                            } else if let Some(pct) = light_preset_hit(x, y_local) {
                                model.set_backlight_pct(pct);
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH && !back_hit(x, y_local) {
                            let (tx, ty) = touch_local(x, y);
                            if record_touch(tx, ty, true) {
                                model.screen_touch_tick();
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT && slider_hit(y_local) {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH {
                            if touch_is_down() && !back_hit(x, y_local) {
                                let (tx, ty) = touch_local(x, y);
                                if record_touch(tx, ty, true) {
                                    model.screen_touch_tick();
                                }
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragEnd {
                    if model.page() == PAGE_SCREEN_TEST {
                        let x = event.x.to_int();
                        let y = event.y.to_int();
                        let y_local = y - TAP_TOP_INSET;
                        let mode = screen_ui_mode(model.screen_ui());
                        if mode == SCREEN_MODE_TOUCH {
                            if touch_is_down() {
                                if !back_hit(x, y_local) {
                                    let (tx, ty) = touch_local(x, y);
                                    if record_touch(tx, ty, false) {
                                        model.screen_touch_tick();
                                    }
                                } else if cancel_touch() {
                                    model.screen_touch_tick();
                                }
                            }
                        } else if mode == SCREEN_MODE_BACKLIGHT {
                            model.set_backlight_from_x(x);
                        }
                    }
                } on DragCancel {
                    if model.page() == PAGE_SCREEN_TEST
                        && screen_ui_mode(model.screen_ui()) == SCREEN_MODE_TOUCH
                        && cancel_touch()
                    {
                        model.screen_touch_tick();
                    }
                }
        }
    }
}
