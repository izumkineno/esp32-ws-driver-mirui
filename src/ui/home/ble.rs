//! HomeBle component: Bluetooth scan/connect page (PAGE_BLE).
//! Shows the BLE state (prop mirrored from `drivers::ble` by the
//! main loop), the saved device (read from the driver mirror like
//! the SD page reads `sd_browser`), and up to five discovered
//! peers with RSSI. Peer taps and the FORGET zone are handled in
//! `build_home`; the back tap stops scanning and returns to the
//! list.
use super::*;

/// Peer row geometry (widget-local px): first row top and row
/// pitch; five rows end at `BLE_ROWS_Y0 + 5 * BLE_ROW_H` = 284,
/// above the 296 footer. Shared with the tap handler in `build_home`.
pub(super) const BLE_ROWS_Y0: i32 = 84;
pub(super) const BLE_ROW_H: i32 = 40;
/// FORGET tap zone: bottom-right corner (footer text aligns to it).
pub(super) const BLE_FORGET_X0: i32 = 264;
pub(super) const BLE_FORGET_Y0: i32 = 296;

/// `"AA:BB:CC:DD:EE:FF"` uppercase hex text for a MAC.
fn mac_text(mac: &[u8; 6]) -> [u8; 17] {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = [0u8; 17];
    for i in 0..6 {
        out[i * 3] = HEX[(mac[i] >> 4) as usize];
        out[i * 3 + 1] = HEX[(mac[i] & 0x0f) as usize];
        if i < 5 {
            out[i * 3 + 2] = b':';
        }
    }
    out
}

/// Full-area BLE page: state + saved device + peer rows.
#[component]
#[derive(Default)]
pub(super) struct HomeBle {
    #[property]
    pub ble_state: Fixed,
    #[property]
    pub ble_count: Fixed,
    #[property]
    pub ble_sel: Fixed,
}

#[view(component = HomeBle, name = "HomeBle", priority = 60)]
pub(crate) fn home_ble_render(
    ble: component!(),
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
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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
    // Device-name/MAC stamp: bytes keep their case class via
    // norm_byte (the bitmap font is uppercase-only).
    macro_rules! stamp_ssid {
        ($x:expr, $y:expr, $bytes:expr, $scale:expr, $color:expr $(,)?) => {{
            let mut sx = $x;
            for &raw in $bytes.iter() {
                let c = norm_byte(raw).to_ascii_uppercase();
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
    macro_rules! stamp_centered {
        ($y:expr, $bytes:expr, $scale:expr, $color:expr $(,)?) => {{
            stamp!(cx - text_w($bytes, $scale) / 2, $y, $bytes, $scale, $color);
        }};
    }

    fill_rect!(0, 0, w, h, bg, 0);

    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx - hw_back + 8, 8, b"< LIST", 1, subtext);
    stamp_centered!(18, b"BLUETOOTH", 2, text_c);

    let st = ble.ble_state.to_int();
    let label: &[u8] = match st {
        x if x == crate::drivers::ble::BLE_ST_OFF as i32 => b"OFF",
        x if x == crate::drivers::ble::BLE_ST_INIT as i32 => b"INIT..",
        x if x == crate::drivers::ble::BLE_ST_SCAN as i32 => b"SCANNING",
        x if x == crate::drivers::ble::BLE_ST_CONNECTING as i32 => b"CONNECTING",
        x if x == crate::drivers::ble::BLE_ST_CONNECTED as i32 => b"CONNECTED",
        x if x == crate::drivers::ble::BLE_ST_FAILED as i32 => b"FAILED",
        _ => b"OFF",
    };
    stamp_centered!(40, label, 2, text_c);

    let count = ble.ble_count.to_int().max(0).min(5);
    let sel = ble.ble_sel.to_int();
    let saved_active = sel == 0xFE;

    // Saved-device line: name from the driver mirror, MAC hex as
    // fallback when the saved peer advertised no name.
    let saved_y = 62;
    if crate::drivers::ble::saved_present() {
        let mut name_buf = [0u8; 32];
        let nlen = crate::drivers::ble::copy_saved_name(&mut name_buf);
        let mut buf = [0u8; 40];
        let mut len = 0usize;
        buf[..6].copy_from_slice(b"SAVED ");
        len += 6;
        if nlen > 0 {
            let take = nlen.min(32);
            buf[len..len + take].copy_from_slice(&name_buf[..take]);
            len += take;
        } else {
            let mut mac = [0u8; 6];
            if crate::drivers::ble::copy_saved_mac(&mut mac) {
                buf[len..len + 17].copy_from_slice(&mac_text(&mac));
                len += 17;
            }
        }
        let hw_saved = chord_hw(cy, saved_y + 4, 4);
        let max_chars = ((2 * hw_saved - 16) / 6).max(0) as usize;
        if len > max_chars {
            len = max_chars;
        }
        let c = if saved_active { accent } else { text_c };
        stamp_ssid!(cx - text_w(&buf[..len], 1) / 2, saved_y, &buf[..len], 1, c);
    } else {
        stamp_centered!(saved_y, b"NO SAVED DEVICE", 1, subtext);
    }

    let hw_div = chord_hw(cy, 76, 2);
    fill_rect!(cx - hw_div, 76, 2 * hw_div, 2, outline, 0);

    if count == 0 {
        if st == crate::drivers::ble::BLE_ST_SCAN as i32 {
            stamp_centered!(170, b"SCANNING...", 2, subtext);
        } else if st == crate::drivers::ble::BLE_ST_OFF as i32
            || st == crate::drivers::ble::BLE_ST_INIT as i32
        {
            stamp_centered!(170, b"BLE OFF", 2, subtext);
        }
    } else {
        for i in 0..count {
            let ry = BLE_ROWS_Y0 + i * BLE_ROW_H;
            let hw = chord_hw(cy, ry + BLE_ROW_H / 2, BLE_ROW_H / 2);
            let left = cx - hw + 8;
            let right = cx + hw - 8;
            let mut name_buf = [0u8; 32];
            let mut mac = [0u8; 6];
            let mut rssi: i16 = 0;
            let mut conn = false;
            if !crate::drivers::ble::copy_peer(i as u8, &mut name_buf, &mut mac, &mut rssi, &mut conn) {
                continue;
            }
            let _ = conn;
            // Name length: driver buffer is zero/space padded.
            let mut nlen = 32usize;
            while nlen > 0 && (name_buf[nlen - 1] == 0 || name_buf[nlen - 1] == b' ') {
                nlen -= 1;
            }
            let mut disp = [0u8; 32];
            let mut dlen = 0usize;
            if nlen > 0 {
                disp[..nlen].copy_from_slice(&name_buf[..nlen]);
                dlen = nlen;
            } else {
                disp[..17].copy_from_slice(&mac_text(&mac));
                dlen = 17;
            }
            let mut rv = NumBuf::new();
            if rssi < 0 {
                rv.push_byte(b'-');
                rv.push_u32(rssi.unsigned_abs() as u32);
            } else {
                rv.push_u32(rssi as u32);
            }
            let rbytes = rv.as_bytes();
            let r_w = text_w(rbytes, 1);
            let r_x = right - r_w;
            // Truncate the name to the chord span left of the RSSI.
            let avail = (r_x - 6 - left).max(0);
            let max_chars = (avail / 6).max(0) as usize;
            if dlen > max_chars {
                dlen = max_chars;
            }
            let is_sel = sel == i;
            if is_sel {
                fill_rect!(cx - hw, ry + 2, 2 * hw, BLE_ROW_H - 4, accent, 0);
            }
            let row_color = if is_sel { bg } else { text_c };
            let ty = ry + (BLE_ROW_H - 7) / 2;
            stamp_ssid!(left, ty, &disp[..dlen], 1, row_color);
            stamp_ssid!(r_x, ty, rbytes, 1, row_color);
            if i + 1 < count {
                fill_rect!(cx - hw + 8, ry + BLE_ROW_H - 1, 2 * hw - 16, 1, outline, 0);
            }
        }
    }

    let hw_div2 = chord_hw(cy, 288, 2);
    fill_rect!(cx - hw_div2, 288, 2 * hw_div2, 2, outline, 0);
    let hw_foot = chord_hw(cy, BLE_FORGET_Y0 + 4, 4);
    stamp!(cx - hw_foot + 8, BLE_FORGET_Y0, b"TAP DEV CONNECT", 1, subtext);
    let forget_w = text_w(b"FORGET", 1);
    let fx = (cx + hw_foot - 8 - forget_w).max(BLE_FORGET_X0);
    stamp!(fx, BLE_FORGET_Y0, b"FORGET", 1, subtext);
}
