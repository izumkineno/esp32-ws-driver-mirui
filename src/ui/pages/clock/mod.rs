//! Doro desk-clock page (PAGE_CLOCK, the boot page), split into
//! paint-only bands so default frames and the 1 Hz clock tick
//! dirty only the band they paint:
//!
//! - `ClockBackground` / `ClockHaloSmall` / `ClockHaloFocus`:
//!   static surface, star dots, and halo rings (no props).
//! - `ClockDoroSmall` / `ClockDoroFocus`: Doro sprite (clip 0
//!   small/idle, clips 1/2 in focus) driven by masked
//!   `doro_frame` props.
//! - `ClockHeader` / `ClockBig` / `ClockFocusTime`: status row,
//!   date line, and big/mini clocks, bound through masked
//!   packed-clock props (the seconds bit reaches only the
//!   focus mini clock).
//! - `ClockBubble` / `ClockHints`: focus speech bubble and the
//!   bottom hint lines.
//!
//! Tap routing (tap Doro to queue `DORO_ACT_TAP`, swipe right
//! to the function list; the focus/poke state machine lives in
//! the Doro runtime) lives on the page `Stack` in `page_clock`.
//! All colors come from the resolved palette.
use mirui::prelude::backend::{ColorFormat, Texture};
use mirui::prelude::*;

use crate::logic::doro::{frame, FrameView};
use crate::logic::model::*;
use crate::ui::components::text::NumBuf;
use crate::ui::theme::*;

/// Focus bubble phrases, indexed by `doro_ui_bubble` (0..4).
const BUBBLE_PHRASES: [&[u8]; 5] = [b"DORO~", b"DORO?", b"EHEHE~", b"ORANGE?", b"PAT PAT!"];
/// Weekday labels (0 = SUN), indexed by `clock_ui_weekday`.
const WEEKDAYS: [&[u8]; 7] = [b"SUN", b"MON", b"TUE", b"WED", b"THU", b"FRI", b"SAT"];
/// Month labels, indexed by `clock_ui_month - 1` (1 = JAN).
const MONTHS: [&[u8]; 12] = [
    b"JAN", b"FEB", b"MAR", b"APR", b"MAY", b"JUN", b"JUL", b"AUG", b"SEP", b"OCT", b"NOV", b"DEC",
];

/// Append two zero-padded decimal digits (hour/minute/second).
fn push_two(out: &mut NumBuf, v: u32) {
    if v < 10 {
        out.push_byte(b'0');
    }
    out.push_u32(v);
}

/// Procedural cute placeholder (palette only) drawn at the Doro
/// rect when no frame pack is loaded: ears, rounded body, belly,
/// eyes, mouth, blush and feet, sized from the target rect.
fn draw_placeholder(c: &mut Canvas<'_, '_>, p: &Palette, x: i32, y: i32, w: i32, h: i32) {
    let cx = x + w / 2;
    // Ears.
    let ear_w = (w * 16 / 100).max(2);
    let ear_h = (h * 20 / 100).max(2);
    c.fill(
        x + w * 14 / 100,
        y + h * 6 / 100,
        ear_w,
        ear_h,
        p.secondary,
        w / 16,
    );
    c.fill(
        x + w * 70 / 100,
        y + h * 6 / 100,
        ear_w,
        ear_h,
        p.secondary,
        w / 16,
    );
    // Body + belly.
    let bx = x + w * 12 / 100;
    let by = y + h * 22 / 100;
    let bw = w * 76 / 100;
    let bh = h * 68 / 100;
    c.fill(bx, by, bw, bh, p.primary, bw / 4);
    c.fill(
        bx + bw * 18 / 100,
        by + bh * 35 / 100,
        bw * 64 / 100,
        bh * 50 / 100,
        p.card_hi,
        bw / 6,
    );
    // Blush.
    let blush_w = (w * 12 / 100).max(2);
    let blush_h = (h * 8 / 100).max(2);
    c.fill(
        bx + bw * 6 / 100,
        by + bh * 45 / 100,
        blush_w,
        blush_h,
        p.tertiary,
        2,
    );
    c.fill(
        bx + bw - bw * 6 / 100 - blush_w,
        by + bh * 45 / 100,
        blush_w,
        blush_h,
        p.tertiary,
        2,
    );
    // Eyes + mouth.
    let eye_w = (w * 7 / 100).max(3);
    let eye_h = (h * 14 / 100).max(4);
    let eye_y = by + bh * 22 / 100;
    c.fill(cx - w * 20 / 100, eye_y, eye_w, eye_h, p.on_primary, 2);
    c.fill(
        cx + w * 20 / 100 - eye_w,
        eye_y,
        eye_w,
        eye_h,
        p.on_primary,
        2,
    );
    c.fill(
        cx - w * 5 / 100,
        by + bh * 52 / 100,
        (w * 10 / 100).max(2),
        (h * 4 / 100).max(2),
        p.on_primary,
        2,
    );
    // Feet.
    let foot_w = bw * 22 / 100;
    let foot_h = (h * 8 / 100).max(2);
    let foot_y = by + bh + h * 2 / 100;
    c.fill(bx + bw * 10 / 100, foot_y, foot_w, foot_h, p.secondary, 2);
    c.fill(
        bx + bw - bw * 10 / 100 - foot_w,
        foot_y,
        foot_w,
        foot_h,
        p.secondary,
        2,
    );
}

/// Blit one Doro frame at (x, y); procedural placeholder when the
/// pack frame is missing or the texture cannot be created.
fn draw_doro(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    view: Option<FrameView>,
) {
    if let Some(v) = view {
        if let Ok(tex) = Texture::from_ref(v.bytes, v.width, v.height, ColorFormat::RGBA8888) {
            c.blit(&tex, x, y);
            return;
        }
    }
    draw_placeholder(c, p, x, y, w, h);
}

/// Packed-state masks for the clock page bands (`clock_ui` /
/// `doro_ui` bit layout in `logic::model`): each band is bound
/// only the bits it paints, so e.g. the per-second tick dirties
/// only `ClockFocusTime` (the seconds bit), and nothing at all
/// in default form, where seconds are not displayed.
const CLOCK_DATE_MASK: u32 = (0x03 << 29) | (0x07 << 26) | (0x1f << 21) | (0x0f << 17);
const CLOCK_HM_MASK: u32 = (0x03 << 29) | (0x3f << 5) | 0x1f;
const CLOCK_TIME_MASK: u32 = (0x03 << 29) | (0x3f << 11) | (0x3f << 5) | 0x1f;
const DORO_SMALL_MASK: u32 = (0x3f << 9) | (0x0f << 5);
const DORO_FOCUS_MASK: u32 = (0x3f << 9) | (0x0f << 5) | (1 << 1);
const DORO_BUBBLE_MASK: u32 = 0x07 << 2;

/// Static clock background band (full page): surface fill plus
/// the 4 star dots in the corners outside the halo.
#[component]
#[derive(Default)]
pub(crate) struct ClockBackground {}

#[view(component = ClockBackground, name = "ClockBackground", priority = 60)]
pub(crate) fn clock_background_render(
    bg: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = bg;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    // Static star dots in the corners outside the halo.
    c.fill(54, 118, 3, 3, p.secondary, 1);
    c.fill(303, 138, 3, 3, p.tertiary, 1);
    c.fill(58, 262, 3, 3, p.tertiary, 1);
    c.fill(300, 250, 3, 3, p.secondary, 1);
}

/// Clock header band (top strip, local center x=70): NTP pill +
/// battery shell status row, plus the date line below it
/// (valid time only; scale 2 at y=28 in default form, scale
/// 1 at y=26 in focus).
/// `ClockBackground` paints under it (no fill here).
#[component]
#[derive(Default)]
pub(crate) struct ClockHeader {
    #[property]
    pub clock_date: Fixed,
    #[property]
    pub battery: Fixed,
    #[property]
    pub focus: Fixed,
}

#[view(component = ClockHeader, name = "ClockHeader", priority = 60)]
pub(crate) fn clock_header_render(
    hdr: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let clock_v = hdr.clock_date.to_bits() as u32;
    let battery_pct = hdr.battery.to_int().clamp(0, 100);
    let focus = hdr.focus.to_int() != 0;

    let month = clock_ui_month(clock_v);
    let day = u32::from(clock_ui_day(clock_v));
    let weekday = clock_ui_weekday(clock_v);
    let ntp = clock_ui_ntp(clock_v);
    let valid = ntp == NTP_SYNCED || ntp == NTP_RTC;

    // Status row (local y=4, h=16): NTP pill + 8px gap + battery.
    let (ntp_label, ntp_color): (&[u8], Color) = match ntp {
        NTP_SYNCED => (b"NTP OK", p.success),
        NTP_RTC => (b"RTC", p.primary),
        NTP_SYNCING => (b"SYNCING", p.warning),
        _ => (b"OFFLINE", p.muted),
    };
    let pill_w = 15 + c.text_width(ntp_label, 1) + 6;
    let mut pct_buf = NumBuf::new();
    pct_buf.push_u32(battery_pct as u32);
    pct_buf.push_byte(b'%');
    let battery_w = 23 + c.text_width(pct_buf.as_bytes(), 1);
    let group_w = pill_w + 8 + battery_w;
    let group_x = c.cx() - group_w / 2;
    c.card(group_x, 4, pill_w, 16, p.card_hi, p.border, RADIUS_PILL);
    c.fill(group_x + 6, 9, 5, 5, ntp_color, 2);
    c.stamp(group_x + 15, 8, ntp_label, 1, ntp_color);

    let shell_x = group_x + pill_w + 8;
    c.card(shell_x, 7, 17, 9, p.track, p.border, 2);
    c.fill(shell_x + 17, 9, 2, 5, p.border, 1);
    let fill_color = if battery_pct >= 50 {
        p.success
    } else if battery_pct >= 20 {
        p.warning
    } else if battery_pct > 0 {
        p.error
    } else {
        p.muted
    };
    let fill_w = 15 * battery_pct / 100;
    if fill_w > 0 {
        c.fill(shell_x + 1, 8, fill_w, 7, fill_color, 1);
    }
    c.stamp(shell_x + 23, 8, pct_buf.as_bytes(), 1, p.text);

    // Date line (valid time only): weekday + day + month.
    if valid {
        let mut date = NumBuf::new();
        for &b in WEEKDAYS[(weekday as usize) % WEEKDAYS.len()].iter() {
            date.push_byte(b);
        }
        date.push_byte(b' ');
        date.push_u32(day);
        date.push_byte(b' ');
        let mon = MONTHS[(month.clamp(1, 12) - 1) as usize];
        for &b in mon.iter() {
            date.push_byte(b);
        }
        if focus {
            c.stamp_centered(c.cx(), 26, date.as_bytes(), 1, p.muted);
        } else {
            c.stamp_centered(c.cx(), 28, date.as_bytes(), 2, p.muted);
        }
    }
}

/// Small halo ring + disc behind Doro (default form). Static;
/// visible only when Doro is not in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockHaloSmall {}

#[view(component = ClockHaloSmall, name = "ClockHaloSmall", priority = 60)]
pub(crate) fn clock_halo_small_render(
    halo: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = halo;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.card(0, 0, 134, 134, p.surface, p.border, 67);
    c.fill(9, 9, 116, 116, p.card_hi, 58);
}

/// Small Doro sprite band (default form): clip 0 at local
/// (0, 16 + y_off). Visible only when Doro is not in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockDoroSmall {
    #[property]
    pub doro_frame: Fixed,
}

#[view(component = ClockDoroSmall, name = "ClockDoroSmall", priority = 60)]
pub(crate) fn clock_doro_small_render(
    doro: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let doro_v = doro.doro_frame.to_bits() as u32;
    let frame_idx = doro_ui_frame(doro_v);
    let y_off = doro_ui_yoff(doro_v);
    draw_doro(&mut c, &p, 0, 16 + y_off, 96, 96, frame(0, frame_idx));
}

/// Large halo ring + disc behind Doro (focus form). Static;
/// visible only in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockHaloFocus {}

#[view(component = ClockHaloFocus, name = "ClockHaloFocus", priority = 60)]
pub(crate) fn clock_halo_focus_render(
    halo: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = halo;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.card(0, 0, 232, 232, p.surface, p.border, 116);
    c.fill(8, 8, 216, 216, p.card_hi, 108);
}

/// Focus Doro sprite band: clip 1 (idle) / 2 (poke) at local
/// (0, 16 + y_off). Visible only in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockDoroFocus {
    #[property]
    pub doro_frame: Fixed,
}

#[view(component = ClockDoroFocus, name = "ClockDoroFocus", priority = 60)]
pub(crate) fn clock_doro_focus_render(
    doro: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let doro_v = doro.doro_frame.to_bits() as u32;
    let poke = doro_ui_poke(doro_v);
    let frame_idx = doro_ui_frame(doro_v);
    let y_off = doro_ui_yoff(doro_v);
    let clip_id = if poke { 2u8 } else { 1u8 };
    draw_doro(&mut c, &p, 0, 16 + y_off, 192, 180, frame(clip_id, frame_idx));
}

/// Big HH:MM clock band (default form): scale 10 at local
/// y=6, centered on `c.cx()` (local 150); `--:--` muted when
/// unsynced. Visible only when Doro is not in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockBig {
    #[property]
    pub clock_hm: Fixed,
}

#[view(component = ClockBig, name = "ClockBig", priority = 60)]
pub(crate) fn clock_big_render(
    big: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let clock_v = big.clock_hm.to_bits() as u32;
    let hour = u32::from(clock_ui_hour(clock_v));
    let minute = u32::from(clock_ui_minute(clock_v));
    let ntp = clock_ui_ntp(clock_v);
    let valid = ntp == NTP_SYNCED || ntp == NTP_RTC;
    if valid {
        let mut hm = NumBuf::new();
        push_two(&mut hm, hour);
        hm.push_byte(b':');
        push_two(&mut hm, minute);
        c.stamp_centered(c.cx(), 6, hm.as_bytes(), 10, p.text);
    } else {
        c.stamp_centered(c.cx(), 6, b"--:--", 10, p.muted);
    }
}

/// Focus mini-clock band: HH:MM scale 3 + `:SS` scale 1 with a
/// 4px gap, together centered on `c.cx()`; `--:--` / `:--` when
/// unsynced. Visible only in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockFocusTime {
    #[property]
    pub clock_time: Fixed,
}

#[view(component = ClockFocusTime, name = "ClockFocusTime", priority = 60)]
pub(crate) fn clock_focus_time_render(
    ftime: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let clock_v = ftime.clock_time.to_bits() as u32;
    let hour = u32::from(clock_ui_hour(clock_v));
    let minute = u32::from(clock_ui_minute(clock_v));
    let second = u32::from(clock_ui_second(clock_v));
    let ntp = clock_ui_ntp(clock_v);
    let valid = ntp == NTP_SYNCED || ntp == NTP_RTC;
    // Mini clock: HH:MM scale 3 + :SS scale 1, 4px gap.
    let mut hm = NumBuf::new();
    let mut sec = NumBuf::new();
    if valid {
        push_two(&mut hm, hour);
        hm.push_byte(b':');
        push_two(&mut hm, minute);
        sec.push_byte(b':');
        push_two(&mut sec, second);
    } else {
        hm.push_str("--:--");
        sec.push_str(":--");
    }
    let main_w = c.text_width(hm.as_bytes(), 3);
    let sec_w = c.text_width(sec.as_bytes(), 1);
    let xs = c.cx() - (main_w + 4 + sec_w) / 2;
    c.stamp(xs, 6, hm.as_bytes(), 3, p.text);
    c.stamp(xs + main_w + 4, 12, sec.as_bytes(), 1, p.primary);
}

/// Focus speech-bubble band: card + tail + the current focus
/// phrase, top-right of the focus halo. Visible only in focus.
#[component]
#[derive(Default)]
pub(crate) struct ClockBubble {
    #[property]
    pub doro_bubble: Fixed,
}

#[view(component = ClockBubble, name = "ClockBubble", priority = 60)]
pub(crate) fn clock_bubble_render(
    bub: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let doro_v = bub.doro_bubble.to_bits() as u32;
    // Speech bubble with the current focus phrase.
    let phrase = BUBBLE_PHRASES[(doro_ui_bubble(doro_v) as usize) % BUBBLE_PHRASES.len()];
    let card_w = c.text_width(phrase, 1) + 14;
    c.card(12, 8, card_w, 24, p.text, p.primary, 10);
    c.fill(20, 32, 10, 3, p.text, 1);
    c.fill(22, 35, 6, 3, p.text, 1);
    c.stamp_centered(12 + card_w / 2, 16, phrase, 1, p.on_primary);
}

/// Clock hints band (bottom strip): focus hint at local y=4
/// (`TAP AGAIN - AUTO RETURN` in focus, else `TAP DORO`) plus
/// the swipe hint at local y=26, both centered on `c.cx()`.
#[component]
#[derive(Default)]
pub(crate) struct ClockHints {
    #[property]
    pub focus: Fixed,
}

#[view(component = ClockHints, name = "ClockHints", priority = 60)]
pub(crate) fn clock_hints_render(
    hints: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let focus = hints.focus.to_int() != 0;
    // Hints.
    if focus {
        c.stamp_centered(c.cx(), 4, b"TAP AGAIN - AUTO RETURN", 1, p.primary);
    } else {
        c.stamp_centered(c.cx(), 4, b"TAP DORO", 1, p.primary);
    }
    c.stamp_centered(c.cx(), 26, b"SWIPE RIGHT TO MENU >", 1, p.muted);
}

/// Swipe-right baseline (surface x/y of DragStart); CPU0-only
/// event state, consumed on DragEnd/DragCancel.
static mut CLOCK_DRAG_START: Option<(i32, i32)> = None;

fn set_clock_drag_start(x: i32, y: i32) {
    unsafe { *core::ptr::addr_of_mut!(CLOCK_DRAG_START) = Some((x, y)) };
}

fn take_clock_drag_start() -> Option<(i32, i32)> {
    let v = unsafe { *core::ptr::addr_of!(CLOCK_DRAG_START) };
    unsafe { *core::ptr::addr_of_mut!(CLOCK_DRAG_START) = None };
    v
}

#[compose]
pub(crate) fn page_clock(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                ClockBackground (left: 0, top: 0, width: 360, height: 336)
                ClockHaloSmall (visible: ${ !doro_ui_focus(model.doro_ui()) }, left: 113, top: 160, width: 134, height: 134)
                ClockDoroSmall (visible: ${ !doro_ui_focus(model.doro_ui()) }, left: 132, top: 165, width: 96, height: 128,
                    doro_frame: ${ Fixed::from_bits((model.doro_ui() & DORO_SMALL_MASK) as i32) }
                )
                ClockHaloFocus (visible: ${ doro_ui_focus(model.doro_ui()) }, left: 64, top: 55, width: 232, height: 232)
                ClockDoroFocus (visible: ${ doro_ui_focus(model.doro_ui()) }, left: 84, top: 67, width: 192, height: 212,
                    doro_frame: ${ Fixed::from_bits((model.doro_ui() & DORO_FOCUS_MASK) as i32) }
                )
                ClockHeader (left: 110, top: 0, width: 140, height: 46,
                    clock_date: ${ Fixed::from_bits((model.clock_ui() & CLOCK_DATE_MASK) as i32) },
                    battery: ${ Fixed::from_int(i32::from(model.battery_pct())) },
                    focus: ${ Fixed::from_int(if doro_ui_focus(model.doro_ui()) { 1 } else { 0 }) }
                )
                ClockBig (visible: ${ !doro_ui_focus(model.doro_ui()) }, left: 30, top: 76, width: 300, height: 80,
                    clock_hm: ${ Fixed::from_bits((model.clock_ui() & CLOCK_HM_MASK) as i32) }
                )
                ClockFocusTime (visible: ${ doro_ui_focus(model.doro_ui()) }, left: 108, top: 40, width: 144, height: 32,
                    clock_time: ${ Fixed::from_bits((model.clock_ui() & CLOCK_TIME_MASK) as i32) }
                )
                ClockBubble (visible: ${ doro_ui_focus(model.doro_ui()) }, left: 226, top: 68, width: 84, height: 44,
                    doro_bubble: ${ Fixed::from_bits((model.doro_ui() & DORO_BUBBLE_MASK) as i32) }
                )
                ClockHints (left: 0, top: 284, width: 360, height: 44,
                    focus: ${ Fixed::from_int(if doro_ui_focus(model.doro_ui()) { 1 } else { 0 }) }
                )

        } on Tap {
            if model.page() == PAGE_CLOCK {
                let x = event.x.to_int();
                let y_local = event.y.to_int() - TAP_TOP_INSET;
                let focus = doro_ui_focus(model.doro_ui());
                let hit = if focus {
                    (78..=282).contains(&x) && (76..=274).contains(&y_local)
                } else {
                    (120..=240).contains(&x) && (174..=282).contains(&y_local)
                };
                if hit {
                    model.queue_doro_action(DORO_ACT_TAP);
                }
            }
        } on DragStart {
            if model.page() == PAGE_CLOCK {
                set_clock_drag_start(event.x.to_int(), event.y.to_int());
            }
        } on DragEnd {
            if model.page() == PAGE_CLOCK {
                let start = take_clock_drag_start();
                let dx = match start {
                    Some((sx, _)) => event.x.to_int() - sx,
                    None => 0,
                };
                let dy = match start {
                    Some((_, sy)) => event.y.to_int() - sy,
                    None => 0,
                };
                if start.is_some() && dx >= 55 && dx > dy.abs() {
                    model.goto_list();
                }
            }
        } on DragCancel {
            if model.page() == PAGE_CLOCK {
                let _ = take_clock_drag_start();
            }
        }
    }
}
