//! HomeMonitor component (split from home.rs).
use super::*;
/// Full-area band (top 0, 360x336): the resource monitor page,
/// visible only on PAGE_MONITOR. Carries every snapshot metric.
#[component]
#[derive(Default)]
pub(super) struct HomeMonitor {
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
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let track = ThemedColor::Token(ColorToken::SurfaceVariant).resolve_in(&theme, state);
    let fill = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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

    // Background for the whole content area.
    fill_rect!(0, 0, w, h, bg, 0);

    // Round-panel header: back hint small at top-right inside
    // its chord, title centered lower where the chord is wide
    // enough for scale-2 text, divider spanning its chord.
    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx + hw_back - 6 - text_w(b"< LIST", 1), 8, b"< LIST", 1, subtext);
    stamp!(cx - text_w(b"RESOURCE MONITOR", 2) / 2, 26, b"RESOURCE MONITOR", 2, text_c);
    let hw_div = chord_hw(cy, 51, 2);
    fill_rect!(cx - hw_div, 50, 2 * hw_div, 2, outline, 0);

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

    // Seven metric rows: label left, value right, bar under
    // the text line. SD shows free/total with a used-fraction bar
    // when the filesystem exposes free space (FAT32 FSInfo /
    // exFAT); capacity-only with an empty bar otherwise; no bar
    // when absent. A battery
    let labels: [&[u8]; 7] = [b"CPU0", b"CPU1", b"SRAM", b"PSRAM", b"FLASH", b"SD", b"BATTERY"];
    let mut y = MONITOR_ROW_Y0;
    for i in 0..7usize {
        let mut v = NumBuf::new();
        let mut bar_num = 0i32;
        let mut bar_den = 1i32;
        let mut dim = false;
        let mut draw_bar = true;
        let mut draw_fill = true;
        match i {
            0 => {
                v.push_u32(cpu0 as u32);
                v.push_byte(b'%');
                bar_num = cpu0;
                bar_den = 100;
            }
            1 => {
                v.push_u32(cpu1 as u32);
                v.push_byte(b'%');
                bar_num = cpu1;
                bar_den = 100;
            }
            2 => {
                v.push_u32((sram_used10 / 10) as u32);
                v.push_byte(b'.');
                v.push_u32((sram_used10 % 10) as u32);
                v.push_byte(b'/');
                v.push_u32((sram_total10 / 10) as u32);
                v.push_byte(b'.');
                v.push_u32((sram_total10 % 10) as u32);
                v.push_str(" KiB");
                bar_num = sram_used10;
                bar_den = sram_total10.max(1);
            }
            3 => {
                v.push_u32(psram_used as u32);
                v.push_byte(b'/');
                v.push_u32(psram_total as u32);
                v.push_str(" KiB");
                bar_num = psram_used;
                bar_den = psram_total.max(1);
            }
            4 => {
                v.push_u32(flash_used as u32);
                v.push_byte(b'/');
                v.push_u32(flash_total as u32);
                v.push_str(" KiB");
                bar_num = flash_used;
                bar_den = flash_total.max(1);
            }
            5 => {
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
                        bar_num = ((sd_total - free) * 100) / (sd_total | 1);
                        bar_den = 100;
                    } else if sd_total >= 1024 {
                        // GiB with one decimal: 30436 MiB -> "29.7 GB".
                        let tenths = ((sd_total as u32) * 10 + 512) / 1024;
                        v.push_u32(tenths / 10);
                        v.push_byte(b'.');
                        v.push_u32(tenths % 10);
                        v.push_str(" GB OK");
                        draw_fill = false;
                    } else {
                        v.push_u32(sd_total as u32);
                        v.push_str(" MiB OK");
                        draw_fill = false;
                    }
                } else {
                    v.push_str("NO CARD");
                    dim = true;
                    draw_bar = false;
                }
            }
            _ => {
                if battery_state == BATTERY_STATE_NONE && battery_mv < 2500 {
                    v.push_str("NO BATT");
                    dim = true;
                    draw_fill = false;
                } else {
                    v.push_u32(battery_pct as u32);
                    v.push_byte(b'%');
                    v.push_byte(b' ');
                    v.push_u32(battery_mv as u32);

                    match battery_state {
                        BATTERY_STATE_DISCHARGING => v.push_str(" DISCH"),
                        BATTERY_STATE_CHARGING => v.push_str(" CHARGE"),
                        BATTERY_STATE_FULL => v.push_str(" FULL"),
                        _ => {}
                    }
                    bar_num = battery_pct;
                    bar_den = 100;
                }
            }
        }
        let c = if dim { subtext } else { text_c };
        let hw_text = chord_hw(cy, y + 7, 7);
        let lx = cx - hw_text + 8;
        stamp!(lx, y, labels[i], 2, c);
        let vb = v.as_bytes();
        stamp!(cx + hw_text - 8 - text_w(vb, 2), y, vb, 2, c);
        if draw_bar {
            let hw_bar = chord_hw(cy, y + 21, 3);
            let bx = cx - hw_bar + 8;
            let bw = (2 * hw_bar - 16).max(0);
            fill_rect!(bx, y + 18, bw, 6, track, 0);
            if draw_fill {
                let bn = bar_num.clamp(0, bar_den.max(1));
                let fw = (bn * bw).checked_div(bar_den.max(1)).unwrap_or(0);
                fill_rect!(bx, y + 18, fw, 6, fill, 0);
            }
        }
        if i == 2 {
            // SRAM detail line, all directly collected: MAX =
            // managed peak since boot (sampled), FREE = heap
            // free now (allocator counters), STA = linked
            // non-heap footprint, S0/S1 = CPU0/CPU1 stack
            // watermark used/capacity.
            let mut cap = NumBuf::new();
            cap.push_str("MAX ");
            cap.push_u32((sram_max10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((sram_max10 % 10) as u32);
            cap.push_str(" FREE ");
            cap.push_u32((sram_free10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((sram_free10 % 10) as u32);
            cap.push_str(" STA ");
            cap.push_u32((sram_nonheap10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((sram_nonheap10 % 10) as u32);
            cap.push_str(" S0 ");
            cap.push_u32((stack0_used10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((stack0_used10 % 10) as u32);
            cap.push_byte(b'/');
            cap.push_u32((stack0_cap10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((stack0_cap10 % 10) as u32);
            cap.push_str(" S1 ");
            cap.push_u32((stack1_used10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((stack1_used10 % 10) as u32);
            cap.push_byte(b'/');
            cap.push_u32((stack1_cap10 / 10) as u32);
            cap.push_byte(b'.');
            cap.push_u32((stack1_cap10 % 10) as u32);
            stamp!(lx, y + 25, cap.as_bytes(), 1, subtext);
        }
        y += MONITOR_ROW_H;
    }

    let mut up = NumBuf::new();
    up.push_str("UP ");
    up.push_u32(uptime as u32);
    up.push_byte(b'S');
    let upb = up.as_bytes();
    stamp!((w - text_w(upb, 2)) / 2, 310, upb, 2, subtext);
}

