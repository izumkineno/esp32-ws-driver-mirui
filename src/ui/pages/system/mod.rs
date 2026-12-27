//! HomeSystem component: full-area SYSTEM INFO page
//! (PAGE_SYSTEM). Board, firmware and hardware specs plus live
//! uptime, CPU and heap readouts. Any tap returns to the list.
use crate::logic::model::MonitorModel;
use crate::ui::components::text::NumBuf;
use crate::ui::components::{card, footer, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area system information page (PAGE_SYSTEM).
#[component]
#[derive(Default)]
pub(crate) struct HomeSystem {
    #[property]
    pub uptime_s: Fixed,
    #[property]
    pub cpu0_pct: Fixed,
    #[property]
    pub cpu1_pct: Fixed,
    #[property]
    pub heap_used_kib: Fixed,
    #[property]
    pub heap_total_kib: Fixed,
}

/// Append two zero-padded decimal digits (minutes / seconds).
fn push_two(out: &mut NumBuf, v: u32) {
    if v < 10 {
        out.push_byte(b'0');
    }
    out.push_u32(v);
}

/// One spec card: muted label, scale-2 value, muted detail line.
fn spec_card(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &[u8],
    value: &[u8],
    sub: &[u8],
) {
    card::draw(c, p, x, y, w, h);
    c.stamp(x + 12, y + 8, label, 1, p.muted);
    c.stamp(x + 12, y + 21, value, 2, p.text);
    c.stamp(x + 12, y + 38, sub, 1, p.muted);
}

#[view(component = HomeSystem, name = "HomeSystem", priority = 60)]
pub(crate) fn home_system_render(
    system: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"SYSTEM INFO", b"< LIST", true);

    let uptime = system.uptime_s.to_int().max(0) as u32;
    let cpu0 = system.cpu0_pct.to_int().clamp(0, 100) as u32;
    let cpu1 = system.cpu1_pct.to_int().clamp(0, 100) as u32;
    let heap_used = system.heap_used_kib.to_int().max(0) as u32;
    let heap_total = system.heap_total_kib.to_int().max(0) as u32;

    // Board + firmware hero card (y56 h68).
    let (hx, hw) = c.safe_x(56, 68, 8);
    card::draw(&mut c, &p, hx, 56, hw, 68);
    c.stamp(hx + 14, 65, b"DEVICE", 1, p.muted);
    let mut fw = NumBuf::new();
    fw.push_str("FW ");
    fw.push_str(env!("CARGO_PKG_VERSION"));
    c.stamp(
        hx + hw - 14 - c.text_width(fw.as_bytes(), 1),
        65,
        fw.as_bytes(),
        1,
        p.muted,
    );
    c.stamp_centered(c.cx(), 80, b"ESP32-S3", 3, p.primary);
    c.stamp_centered(c.cx(), 108, b"WAVESHARE TOUCH-LCD 1.85C", 1, p.muted);

    // Hardware spec grid: FLASH / PSRAM (row1), SRAM / DISPLAY (row2).
    let gap = 8;
    let (r1x, r1w) = c.safe_x(132, 52, 8);
    let c1w = (r1w - gap) / 2;
    let r1b_x = r1x + c1w + gap;
    let r1b_w = r1w - c1w - gap;
    spec_card(
        &mut c, &p, r1x, 132, c1w, 52, b"FLASH", b"16 MB", b"NOR FLASH",
    );
    spec_card(
        &mut c, &p, r1b_x, 132, r1b_w, 52, b"PSRAM", b"8 MB", b"OCTAL PSRAM",
    );

    let (r2x, r2w) = c.safe_x(192, 52, 8);
    let c2w = (r2w - gap) / 2;
    let r2b_x = r2x + c2w + gap;
    let r2b_w = r2w - c2w - gap;
    spec_card(
        &mut c, &p, r2x, 192, c2w, 52, b"SRAM", b"512 KB", b"INTERNAL",
    );
    spec_card(
        &mut c, &p, r2b_x, 192, r2b_w, 52, b"DISPLAY", b"360X360", b"ST77916 QSPI",
    );

    // Live runtime card (y250 h48): uptime, heap, CPU pair.
    let (rtx, rtw) = c.safe_x(250, 48, 8);
    card::draw(&mut c, &p, rtx, 250, rtw, 48);

    let mut up_buf = NumBuf::new();
    up_buf.push_str("UP ");
    up_buf.push_u32(uptime / 3600);
    up_buf.push_byte(b':');
    push_two(&mut up_buf, (uptime / 60) % 60);
    up_buf.push_byte(b':');
    push_two(&mut up_buf, uptime % 60);
    c.stamp_centered(c.cx(), 254, up_buf.as_bytes(), 2, p.primary);

    let mut heap_buf = NumBuf::new();
    heap_buf.push_str("HEAP ");
    heap_buf.push_u32(heap_used);
    heap_buf.push_byte(b'/');
    heap_buf.push_u32(heap_total);
    heap_buf.push_str(" KiB");
    c.stamp_centered(c.cx(), 273, heap_buf.as_bytes(), 1, p.muted);

    let mut cpu_buf = NumBuf::new();
    cpu_buf.push_str("CPU0 ");
    cpu_buf.push_u32(cpu0);
    cpu_buf.push_str("% - CPU1 ");
    cpu_buf.push_u32(cpu1);
    cpu_buf.push_byte(b'%');
    c.stamp_centered(c.cx(), 284, cpu_buf.as_bytes(), 1, p.muted);

    footer::draw_hint_footer(&mut c, &p, b"TAP TO RETURN");
}

#[compose]
pub(crate) fn page_system(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
            HomeSystem (left: 0, top: 0, width: 360, height: 336,
                uptime_s: ${ Fixed::from_int(model.uptime_s() as i32) },
                cpu0_pct: ${ Fixed::from_int(i32::from(model.cpu0_pct())) },
                cpu1_pct: ${ Fixed::from_int(i32::from(model.cpu1_pct())) },
                heap_used_kib: ${ Fixed::from_int(model.heap_used_kib() as i32) },
                heap_total_kib: ${ Fixed::from_int(model.heap_total_kib() as i32) }
            ) on Tap { model.goto_list(); }
        }
    }
}
