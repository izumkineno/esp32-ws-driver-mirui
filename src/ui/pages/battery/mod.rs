//! HomeBattery component: full-area BATTERY INFO page
//! (PAGE_BATTERY). Live 1 Hz battery gauge with charge level,
//! voltage, and inferred charge state. Any tap returns to the list.
use crate::logic::model::{
    MonitorModel, BATTERY_STATE_CHARGING, BATTERY_STATE_DISCHARGING, BATTERY_STATE_FULL,
};
use crate::logic::monitor::BATTERY_ABSENT_MV;
use crate::ui::components::text::NumBuf;
use crate::ui::components::{card, footer, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area battery gauge page (PAGE_BATTERY).
#[component]
#[derive(Default)]
pub(crate) struct HomeBattery {
    #[property]
    pub battery_mv: Fixed,
    #[property]
    pub battery_pct: Fixed,
    #[property]
    pub battery_state: Fixed,
}

/// Append terminal voltage as `<int>.<2 digits> V` (rounded to 10 mV).
fn push_volts(out: &mut NumBuf, mv: u16) {
    let centi = (u32::from(mv) + 5) / 10;
    out.push_u32(centi / 100);
    out.push_byte(b'.');
    let frac = centi % 100;
    if frac < 10 {
        out.push_byte(b'0');
    }
    out.push_u32(frac);
    out.push_str(" V");
}

#[view(component = HomeBattery, name = "HomeBattery", priority = 60)]
pub(crate) fn home_battery_render(
    battery: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"BATTERY", b"< LIST", true);

    let mv = battery.battery_mv.to_int().clamp(0, i32::from(u16::MAX)) as u16;
    let pct = battery.battery_pct.to_int().clamp(0, 100);
    let state = battery.battery_state.to_int().clamp(0, 255) as u8;
    let no_batt = mv < BATTERY_ABSENT_MV;
    let low = !no_batt && pct <= 15;

    let accent = if no_batt {
        p.muted
    } else if state == BATTERY_STATE_CHARGING || state == BATTERY_STATE_FULL {
        p.success
    } else if low {
        p.error
    } else {
        p.primary
    };

    let (hero_state, state_word, state_note): (&[u8], &[u8], &[u8]) = if no_batt {
        (b"ADC BELOW 2.5 V", b"ABSENT", b"NO CELL DETECTED")
    } else {
        match state {
            BATTERY_STATE_CHARGING => (b"CHARGING", b"CHARGING", b"RISING TREND"),
            BATTERY_STATE_FULL => (b"FULL CHARGE", b"FULL", b"4.08 V OR MORE"),
            BATTERY_STATE_DISCHARGING => (b"DISCHARGING", b"DISCHARGE", b"ON BATTERY"),
            _ => (b"UNKNOWN", b"UNKNOWN", b"NO TREND DATA"),
        }
    };

    // Hero card (y56 h116): charge readout, battery gauge, state line.
    let (hx, hw) = c.safe_x(56, 116, 8);
    card::draw(&mut c, &p, hx, 56, hw, 116);
    c.stamp(hx + 14, 66, b"CHARGE LEVEL", 1, p.muted);
    let top_right = b"1S LI-ION";
    c.stamp(
        hx + hw - 14 - c.text_width(top_right, 1),
        66,
        top_right,
        1,
        p.muted,
    );

    if no_batt {
        c.stamp_centered(c.cx(), 87, b"NO BATT", 3, p.muted);
    } else {
        let mut big = NumBuf::new();
        big.push_u32(pct as u32);
        big.push_byte(b'%');
        c.stamp_centered(c.cx(), 83, big.as_bytes(), 4, accent);
    }

    // Battery-shaped gauge: body outline, terminal nub, charge fill.
    let (bx, by, bw, bh) = (110, 126, 132, 24);
    let inner_w = bw - 6;
    c.fill(bx, by, bw, bh, p.border, 6);
    c.fill(bx + 3, by + 3, inner_w, bh - 6, p.track, 4);
    if !no_batt && pct > 0 {
        let fw = (inner_w * pct / 100).clamp(6, inner_w);
        c.fill(bx + 3, by + 3, fw, bh - 6, accent, 4);
    }
    c.fill(bx + bw + 4, by + 7, 5, bh - 14, p.border, 2);

    c.stamp_centered(c.cx(), 154, hero_state, 1, accent);

    // Voltage + state cards (y180 h58, side by side).
    let (mx, mw) = c.safe_x(180, 58, 8);
    let gap = 8;
    let col_w = (mw - gap) / 2;
    let rx = mx + col_w + gap;
    let rw = mw - col_w - gap;

    card::draw(&mut c, &p, mx, 180, col_w, 58);
    c.stamp(mx + 12, 190, b"VOLTAGE", 1, p.muted);
    let mut volts = NumBuf::new();
    push_volts(&mut volts, mv);
    let volt_color = if no_batt { p.muted } else { p.text };
    c.stamp(mx + 12, 206, volts.as_bytes(), 2, volt_color);
    let volt_note: &[u8] = if no_batt {
        b"ADC < 2.5 V"
    } else {
        b"1S CELL TERM"
    };
    c.stamp(mx + 12, 226, volt_note, 1, p.muted);

    card::draw(&mut c, &p, rx, 180, rw, 58);
    c.stamp(rx + 12, 190, b"STATE", 1, p.muted);
    c.stamp(rx + 12, 206, state_word, 2, accent);
    c.stamp(rx + 12, 226, state_note, 1, p.muted);

    // Hardware / estimation notes (y246 h54).
    let (ix, iw) = c.safe_x(246, 54, 8);
    card::draw(&mut c, &p, ix, 246, iw, 54);
    let notes: [&[u8]; 3] = [
        b"1S LI-ION - ETA6098",
        b"GPIO8 ADC - 1 HZ SAMPLE",
        b"NO FUEL GAUGE - V EST",
    ];
    for (i, line) in notes.iter().enumerate() {
        c.stamp_centered(c.cx(), 258 + i as i32 * 13, line, 1, p.muted);
    }

    footer::draw_hint_footer(&mut c, &p, b"TAP TO RETURN");
}

#[compose]
pub(crate) fn page_battery(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
            HomeBattery (left: 0, top: 0, width: 360, height: 336,
                battery_mv: ${ Fixed::from_int(i32::from(model.battery_mv())) },
                battery_pct: ${ Fixed::from_int(i32::from(model.battery_pct())) },
                battery_state: ${ Fixed::from_int(i32::from(model.battery_state())) }
            ) on Tap { model.goto_list(); }
        }
    }
}
