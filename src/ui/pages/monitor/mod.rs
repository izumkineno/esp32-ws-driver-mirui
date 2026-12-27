//! HomeMonitor: full-area resource monitor page (360x336),
//! visible only on PAGE_MONITOR. Carries every snapshot metric
//! prop from the old monitor band; paint uses the shared theme
//! Canvas + card kit with chord-safe (`safe_x`) card spans.
use mirui::prelude::*;

use crate::logic::model::{
    MonitorModel, BATTERY_STATE_CHARGING, BATTERY_STATE_DISCHARGING, BATTERY_STATE_FULL,
    BATTERY_STATE_NONE,
};
use crate::ui::components::card;
use crate::ui::components::footer::draw_hint_footer;
use crate::ui::components::header::draw_page_header;
use crate::ui::components::text::NumBuf;
use crate::ui::theme::*;

/// Fixed-point tenths (KiB x10) formatted as `<int>.<digit>`.
fn push_tenths(v: &mut NumBuf, v10: i32) {
    v.push_u32((v10 / 10) as u32);
    v.push_byte(b'.');
    v.push_u32((v10 % 10) as u32);
}

/// Track + proportional fill bar; radius is half the bar height
/// (h5 -> r2, h6 -> r3), matching the page spec.
fn draw_bar(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    num: i32,
    den: i32,
    accent: Color,
) {
    let den = den.max(1);
    c.fill(x, y, w, h, p.track, h / 2);
    let fw = num.clamp(0, den) * w / den;
    if fw > 0 {
        c.fill(x, y, fw, h, accent, h / 2);
    }
}

/// One CPU card of the side-by-side pair (h38): muted label
/// top-left, scale-2 percent value right, thin bar below.
fn cpu_card(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    label: &[u8],
    pct: i32,
    accent: Color,
) {
    card::draw(c, p, x, y, w, 38);
    c.stamp(x + 10, y + 8, label, 1, p.muted);
    let mut v = NumBuf::new();
    v.push_u32(pct.max(0) as u32);
    v.push_byte(b'%');
    let vb = v.as_bytes();
    c.stamp(x + w - 10 - c.text_width(vb, 2), y + 5, vb, 2, p.text);
    draw_bar(c, p, x + 10, y + 26, w - 20, 5, pct, 100, accent);
}

/// One h32 metric card (PSRAM/FLASH/SD): chord-safe span, muted
/// label left, scale-2 value right, optional thin bar below.
fn metric_card(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    y: i32,
    label: &[u8],
    value: &[u8],
    value_color: Color,
    bar: Option<(i32, i32, Color)>,
) {
    let (x, w) = c.safe_x(y, 32, 8);
    card::draw(c, p, x, y, w, 32);
    c.stamp(x + 10, y + 7, label, 1, p.muted);
    c.stamp(x + w - 10 - c.text_width(value, 2), y + 4, value, 2, value_color);
    if let Some((num, den, accent)) = bar {
        draw_bar(c, p, x + 10, y + 23, w - 20, 5, num, den, accent);
    }
}

#[component]
#[derive(Default)]
pub(crate) struct HomeMonitor {
    #[property]
    pub cpu0: Fixed,
    #[property]
    pub cpu1: Fixed,
    #[property]
    pub sram_used10: Fixed,
    #[property]
    pub sram_max10: Fixed,
    #[property]
    pub sram_total10: Fixed,
    #[property]
    pub sram_nonheap10: Fixed,
    #[property]
    pub sram_free10: Fixed,
    #[property]
    pub stack0_used10: Fixed,
    #[property]
    pub stack0_cap10: Fixed,
    #[property]
    pub stack1_used10: Fixed,
    #[property]
    pub stack1_cap10: Fixed,
    #[property]
    pub psram_used: Fixed,
    #[property]
    pub psram_total: Fixed,
    #[property]
    pub flash_used: Fixed,
    #[property]
    pub flash_total: Fixed,
    #[property]
    pub sd_present: Fixed,
    #[property]
    pub sd_total: Fixed,
    #[property]
    pub sd_free: Fixed,
    #[property]
    pub sd_free_known: Fixed,
    #[property]
    pub battery_mv: Fixed,
    #[property]
    pub battery_pct: Fixed,
    #[property]
    pub battery_state: Fixed,
    #[property]
    pub uptime_s: Fixed,
}

#[view(component = HomeMonitor, name = "HomeMonitor", priority = 60)]
pub(crate) fn home_monitor_render(
    demo: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    draw_page_header(&mut c, &p, b"RESOURCE MONITOR", b"< LIST", true);

    let cpu0 = demo.cpu0.to_int().max(0);
    let cpu1 = demo.cpu1.to_int().max(0);
    let sram_used10 = demo.sram_used10.to_int().max(0);
    let sram_max10 = demo.sram_max10.to_int().max(0);
    let sram_total10 = demo.sram_total10.to_int().max(0);
    let sram_nonheap10 = demo.sram_nonheap10.to_int().max(0);
    let sram_free10 = demo.sram_free10.to_int().max(0);
    let stack0_used10 = demo.stack0_used10.to_int().max(0);
    let stack0_cap10 = demo.stack0_cap10.to_int().max(0);
    let stack1_used10 = demo.stack1_used10.to_int().max(0);
    let stack1_cap10 = demo.stack1_cap10.to_int().max(0);
    let psram_used = demo.psram_used.to_int().max(0);
    let psram_total = demo.psram_total.to_int().max(0);
    let flash_used = demo.flash_used.to_int().max(0);
    let flash_total = demo.flash_total.to_int().max(0);
    let sd_present = demo.sd_present.to_int() != 0;
    let sd_total = demo.sd_total.to_int().max(0);
    let sd_free = demo.sd_free.to_int().max(0);
    let sd_free_known = demo.sd_free_known.to_int() != 0;
    let battery_mv = demo.battery_mv.to_int().max(0);
    let battery_pct = demo.battery_pct.to_int().max(0);
    let battery_state = demo.battery_state.to_int().max(0) as u8;
    let uptime = demo.uptime_s.to_int().max(0);

    // CPU pair (y54 h38): one chord-safe span split in two with a
    // 6px gap; CPU0 primary bar, CPU1 tertiary bar.
    let (cpu_x, cpu_w) = c.safe_x(54, 38, 8);
    let left_w = (cpu_w - 6) / 2;
    cpu_card(&mut c, &p, cpu_x, 54, left_w, b"CPU0", cpu0, p.primary);
    cpu_card(&mut c, &p, cpu_x + left_w + 6, 54, cpu_w - left_w - 6, b"CPU1", cpu1, p.tertiary);

    // SRAM card (y96 h54): used/total value + bar, then two detail
    // lines with the directly collected peak/free/non-heap and
    // stack watermark metrics.
    {
        let (x, w) = c.safe_x(96, 54, 8);
        card::draw(&mut c, &p, x, 96, w, 54);
        c.stamp(x + 10, 104, b"SRAM", 1, p.muted);
        let mut v = NumBuf::new();
        push_tenths(&mut v, sram_used10);
        v.push_byte(b'/');
        push_tenths(&mut v, sram_total10);
        v.push_str(" KiB");
        let vb = v.as_bytes();
        c.stamp(x + w - 10 - c.text_width(vb, 2), 101, vb, 2, p.text);
        draw_bar(&mut c, &p, x + 10, 118, w - 20, 6, sram_used10, sram_total10.max(1), p.primary);

        let mut cap = NumBuf::new();
        cap.push_str("MAX ");
        push_tenths(&mut cap, sram_max10);
        cap.push_str("  FREE ");
        push_tenths(&mut cap, sram_free10);
        cap.push_str("  STA ");
        push_tenths(&mut cap, sram_nonheap10);
        c.stamp(x + 10, 129, cap.as_bytes(), 1, p.muted);

        let mut stk = NumBuf::new();
        stk.push_str("S0 ");
        push_tenths(&mut stk, stack0_used10);
        stk.push_byte(b'/');
        push_tenths(&mut stk, stack0_cap10);
        stk.push_str("  S1 ");
        push_tenths(&mut stk, stack1_used10);
        stk.push_byte(b'/');
        push_tenths(&mut stk, stack1_cap10);
        c.stamp(x + 10, 139, stk.as_bytes(), 1, p.muted);
    }

    // PSRAM card (y154 h32), secondary bar.
    {
        let mut v = NumBuf::new();
        v.push_u32(psram_used as u32);
        v.push_byte(b'/');
        v.push_u32(psram_total as u32);
        v.push_str(" KiB");
        metric_card(
            &mut c,
            &p,
            154,
            b"PSRAM",
            v.as_bytes(),
            p.text,
            Some((psram_used, psram_total.max(1), p.secondary)),
        );
    }

    // FLASH card (y190 h32), warning bar.
    {
        let mut v = NumBuf::new();
        v.push_u32(flash_used as u32);
        v.push_byte(b'/');
        v.push_u32(flash_total as u32);
        v.push_str(" KiB");
        metric_card(
            &mut c,
            &p,
            190,
            b"FLASH",
            v.as_bytes(),
            p.text,
            Some((flash_used, flash_total.max(1), p.warning)),
        );
    }

    // SD card (y226 h32): free/total with a used-fraction success
    // bar when the filesystem exposes free space (FAT32 FSInfo /
    // exFAT); capacity-only with an empty bar otherwise; `NO CARD`
    // dim with no bar when absent. Strings match the old monitor.
    {
        let mut v = NumBuf::new();
        let mut bar = None;
        let mut value_color = p.text;
        if sd_present {
            if sd_free_known && sd_total > 0 {
                let free = sd_free.min(sd_total);
                if sd_total >= 1024 {
                    // GiB with one decimal: "0.4/29.7GB".
                    let ft = ((free as u32) * 10 + 512) / 1024;
                    let tt = ((sd_total as u32) * 10 + 512) / 1024;
                    v.push_u32(ft / 10);
                    v.push_byte(b'.');
                    v.push_u32(ft % 10);
                    v.push_byte(b'/');
                    v.push_u32(tt / 10);
                    v.push_byte(b'.');
                    v.push_u32(tt % 10);
                    v.push_str("GB");
                } else {
                    v.push_u32(free as u32);
                    v.push_byte(b'/');
                    v.push_u32(sd_total as u32);
                    v.push_str("MiB");
                }
                bar = Some((((sd_total - free) * 100) / (sd_total | 1), 100, p.success));
            } else if sd_total >= 1024 {
                // GiB with one decimal: 30436 MiB -> "29.7 GB OK".
                let tenths = ((sd_total as u32) * 10 + 512) / 1024;
                v.push_u32(tenths / 10);
                v.push_byte(b'.');
                v.push_u32(tenths % 10);
                v.push_str(" GB OK");
                bar = Some((0, 1, p.success));
            } else {
                v.push_u32(sd_total as u32);
                v.push_str(" MiB OK");
                bar = Some((0, 1, p.success));
            }
        } else {
            v.push_str("NO CARD");
            value_color = p.muted;
        }
        metric_card(&mut c, &p, 226, b"SD", v.as_bytes(), value_color, bar);
    }

    // BATTERY card (y262 h30): label + colored state line on the
    // left, `<pct>% <mv>MV` value right (`NO BATT` when absent).
    {
        let no_batt = battery_state == BATTERY_STATE_NONE && battery_mv < 2500;
        let (x, w) = c.safe_x(262, 30, 8);
        card::draw(&mut c, &p, x, 262, w, 30);
        c.stamp(x + 10, 266, b"BATTERY", 1, p.muted);
        let (state_txt, state_color): (&[u8], Color) = if no_batt {
            (b"NO BATT", p.muted)
        } else {
            match battery_state {
                BATTERY_STATE_DISCHARGING => (b"DISCH", p.muted),
                BATTERY_STATE_CHARGING => (b"CHARGE", p.success),
                BATTERY_STATE_FULL => (b"FULL", p.success),
                _ => (b"", p.muted),
            }
        };
        c.stamp(x + 10, 277, state_txt, 1, state_color);
        if !no_batt {
            let mut v = NumBuf::new();
            v.push_u32(battery_pct as u32);
            v.push_byte(b'%');
            v.push_byte(b' ');
            v.push_u32(battery_mv as u32);
            v.push_str("MV");
            let vb = v.as_bytes();
            c.stamp(x + w - 10 - c.text_width(vb, 2), 269, vb, 2, p.text);
        }
    }

    // Uptime footer line.
    let mut up = NumBuf::new();
    up.push_str("UP ");
    up.push_u32(uptime as u32);
    up.push_byte(b'S');
    draw_hint_footer(&mut c, &p, up.as_bytes());
}

#[compose]
pub(crate) fn page_monitor(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeMonitor (left: 0, top: 0, width: 360, height: 336,
                    cpu0: ${ Fixed::from_int(i32::from(model.cpu0_pct())) },
                    cpu1: ${ Fixed::from_int(i32::from(model.cpu1_pct())) },
                    sram_used10: ${ Fixed::from_int(model.sram_used_kib10() as i32) },
                    sram_max10: ${ Fixed::from_int(model.sram_max_kib10() as i32) },
                    sram_total10: ${ Fixed::from_int(model.sram_total_kib10() as i32) },
                    sram_nonheap10: ${ Fixed::from_int(model.sram_nonheap_kib10() as i32) },
                    sram_free10: ${ Fixed::from_int(model.sram_free_kib10() as i32) },
                    stack0_used10: ${ Fixed::from_int(model.stack0_used_kib10() as i32) },
                    stack0_cap10: ${ Fixed::from_int(model.stack0_cap_kib10() as i32) },
                    stack1_used10: ${ Fixed::from_int(model.stack1_used_kib10() as i32) },
                    stack1_cap10: ${ Fixed::from_int(model.stack1_cap_kib10() as i32) },
                    psram_used: ${ Fixed::from_int(model.psram_used_kib() as i32) },
                    psram_total: ${ Fixed::from_int(model.psram_total_kib() as i32) },
                    flash_used: ${ Fixed::from_int(model.flash_used_kib() as i32) },
                    flash_total: ${ Fixed::from_int(model.flash_total_kib() as i32) },
                    sd_present: ${ Fixed::from_int(if model.sd_present() { 1 } else { 0 }) },
                    sd_total: ${ Fixed::from_int(model.sd_total_mib() as i32) },
                    sd_free: ${ Fixed::from_int(model.sd_free_mib() as i32) },
                    sd_free_known: ${ Fixed::from_int(if model.sd_free_known() { 1 } else { 0 }) },
                    battery_mv: ${ Fixed::from_int(i32::from(model.battery_mv())) },
                    battery_pct: ${ Fixed::from_int(i32::from(model.battery_pct())) },
                    battery_state: ${ Fixed::from_int(i32::from(model.battery_state())) },
                    uptime_s: ${ Fixed::from_int(model.uptime_s() as i32) }
                ) on Tap { model.goto_list(); }

        }
    }
}
