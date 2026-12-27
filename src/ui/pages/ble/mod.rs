//! HomeBle component: Bluetooth scan/connect page (PAGE_BLE).
//! Shows the BLE state (prop mirrored from `drivers::ble` by the
//! main loop), the saved device (read from the driver mirror like
//! the SD page reads `sd_browser`), and up to five discovered
//! peers with RSSI. Peer taps, the FORGET zone and the header
//! back tap are handled in `page_ble` below.
use crate::drivers::ble::{
    copy_peer, copy_saved_mac, copy_saved_name, BLE_ACTIVE_SAVED, BLE_PEERS_MAX,
    BLE_ST_CONNECTED, BLE_ST_CONNECTING, BLE_ST_FAILED, BLE_ST_INIT, BLE_ST_OFF, BLE_ST_SCAN,
};
use crate::logic::model::{
    MonitorModel, BLE_ACT_CONNECT, BLE_ACT_FORGET, BLE_ACT_STOP, PAGE_BLE,
};
use crate::ui::components::header;
use crate::ui::components::text::NumBuf;
use crate::ui::theme::*;
use mirui::prelude::*;

/// Peer row geometry (widget-local px): first row top and row
/// pitch. Five rows end at `BLE_ROWS_Y0 + 5 * BLE_ROW_H` = 280,
/// above the 286 divider and footer. Shared with the tap handler
/// in `page_ble`.
const BLE_ROWS_Y0: i32 = 100;
const BLE_ROW_H: i32 = 36;
/// Card height inside the 36 px row pitch (leaves a 2 px gap).
const BLE_ROW_CARD_H: i32 = 34;
/// FORGET tap zone: bottom-right area below the footer divider.
const BLE_FORGET_X0: i32 = 216;
const BLE_FORGET_Y0: i32 = 286;
/// Footer hint row (widget-local y; global y = 310).
const BLE_FOOTER_Y: i32 = 298;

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
pub(crate) struct HomeBle {
    #[property]
    pub ble_state: Fixed,
    #[property]
    pub ble_count: Fixed,
    #[property]
    pub ble_sel: Fixed,
    #[property]
    pub ble_saved: Fixed,
}

#[view(component = HomeBle, name = "HomeBle", priority = 60)]
pub(crate) fn home_ble_render(
    ble: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"BLUETOOTH", b"< LIST", true);

    let st = ble.ble_state.to_int();
    let (label, label_color): (&[u8], Color) = match st {
        x if x == BLE_ST_OFF as i32 => (b"OFF", p.muted),
        x if x == BLE_ST_INIT as i32 => (b"INIT...", p.warning),
        x if x == BLE_ST_SCAN as i32 => (b"SCANNING", p.primary),
        x if x == BLE_ST_CONNECTING as i32 => (b"CONNECTING", p.warning),
        x if x == BLE_ST_CONNECTED as i32 => (b"CONNECTED", p.success),
        x if x == BLE_ST_FAILED as i32 => (b"FAILED", p.error),
        _ => (b"OFF", p.muted),
    };
    c.stamp_centered(c.cx(), 56, label, 2, label_color);

    let count = ble.ble_count.to_int().clamp(0, BLE_PEERS_MAX as i32);
    let sel = ble.ble_sel.to_int();

    // Saved-device line: name from the driver mirror, MAC hex as
    // fallback when the saved peer advertised no name.
    // `ble_saved` is reactive so publish/forget invalidates paint.
    let has_saved = ble.ble_saved.to_int() != 0;
    let saved_y = 78;
    if has_saved {
        let mut name_buf = [0u8; 32];
        let nlen = copy_saved_name(&mut name_buf);
        let mut buf = [0u8; 40];
        buf[..6].copy_from_slice(b"SAVED ");
        let mut len = 6usize;
        if nlen > 0 {
            let take = nlen.min(32);
            buf[len..len + take].copy_from_slice(&name_buf[..take]);
            len += take;
        } else {
            let mut mac = [0u8; 6];
            if copy_saved_mac(&mut mac) {
                buf[len..len + 17].copy_from_slice(&mac_text(&mac));
                len += 17;
            }
        }
        // Truncate to the chord-safe span at this row.
        let (_, sw) = c.safe_x(saved_y, 7, 8);
        let max_chars = ((sw + 1) / 6).max(0) as usize;
        if len > max_chars {
            len = max_chars;
        }
        let saved_color = if sel == BLE_ACTIVE_SAVED as i32 {
            p.primary
        } else {
            p.text
        };
        if len > 0 {
            c.stamp_centered(c.cx(), saved_y, &buf[..len], 1, saved_color);
        }
    } else {
        c.stamp_centered(c.cx(), saved_y, b"NO SAVED DEVICE", 1, p.muted);
    }

    let (dx, dw) = c.safe_x(94, 2, 8);
    c.fill(dx, 94, dw, 2, p.border, 1);

    if count == 0 {
        let (line1, line2): (&[u8], &[u8]) = match st {
            x if x == BLE_ST_SCAN as i32 => (b"SCANNING...", b"WAITING FOR DEVICES"),
            x if x == BLE_ST_INIT as i32 => (b"STARTING...", b""),
            x if x == BLE_ST_CONNECTING as i32 => (b"CONNECTING...", b""),
            x if x == BLE_ST_CONNECTED as i32 => (b"CONNECTED", b""),
            x if x == BLE_ST_FAILED as i32 => (b"SCAN FAILED", b"GO BACK AND RETRY"),
            _ => (b"BLE OFF", b"GO BACK TO START"),
        };
        c.stamp_centered(c.cx(), 160, line1, 2, p.muted);
        if !line2.is_empty() {
            c.stamp_centered(c.cx(), 184, line2, 1, p.muted);
        }
    } else {
        for i in 0..count {
            let ry = BLE_ROWS_Y0 + i * BLE_ROW_H;
            let (rx, rw) = c.safe_x(ry, BLE_ROW_CARD_H, 6);
            if rw <= 0 {
                continue;
            }
            let mut name_buf = [0u8; 32];
            let mut mac = [0u8; 6];
            let mut rssi: i16 = 0;
            let mut conn = false;
            if !copy_peer(i as u8, &mut name_buf, &mut mac, &mut rssi, &mut conn) {
                continue;
            }
            let _ = conn;
            // Name length: driver buffer is zero/space padded.
            let mut nlen = 32usize;
            while nlen > 0 && (name_buf[nlen - 1] == 0 || name_buf[nlen - 1] == b' ') {
                nlen -= 1;
            }
            let mut disp = [0u8; 32];
            let dlen;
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
            let is_sel = sel == i;
            if is_sel {
                c.card(rx, ry, rw, BLE_ROW_CARD_H, p.primary, p.primary, RADIUS_CARD);
            } else {
                c.card(rx, ry, rw, BLE_ROW_CARD_H, p.card, p.border, RADIUS_CARD);
            }
            let left = rx + 8;
            let right = rx + rw - 8;
            let r_x = right - c.text_width(rbytes, 1);
            // Truncate the name to the card span left of the RSSI.
            let avail = (r_x - 6 - left).max(0);
            let max_chars = (avail / 6).max(0) as usize;
            let mut show = dlen;
            if show > max_chars {
                show = max_chars;
            }
            let ty = ry + (BLE_ROW_CARD_H - 7) / 2;
            let name_color = if is_sel { p.on_primary } else { p.text };
            let rssi_color = if is_sel { p.on_primary } else { p.muted };
            if show > 0 {
                c.stamp(left, ty, &disp[..show], 1, name_color);
            }
            c.stamp(r_x, ty, rbytes, 1, rssi_color);
        }
    }

    let (dx2, dw2) = c.safe_x(BLE_FORGET_Y0, 2, 8);
    c.fill(dx2, BLE_FORGET_Y0, dw2, 2, p.border, 1);
    let (fx, fw) = c.safe_x(BLE_FOOTER_Y, 7, 8);
    c.stamp(fx, BLE_FOOTER_Y, b"TAP DEV CONNECT", 1, p.muted);
    let forget_w = c.text_width(b"FORGET", 1);
    c.stamp(fx + fw - forget_w, BLE_FOOTER_Y, b"FORGET", 1, p.muted);
}

#[compose]
pub(crate) fn page_ble(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeBle (left: 0, top: 0, width: 360, height: 336,
                    ble_state: ${ Fixed::from_int(i32::from(model.ble_state())) },
                    ble_count: ${ Fixed::from_int(model.ble_count() as i32) },
                    ble_sel: ${ Fixed::from_int(model.ble_sel() as i32) },
                    ble_saved: ${ Fixed::from_int(i32::from(model.ble_saved())) }
                ) on Tap {
                    if model.page() == PAGE_BLE {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x_local = event.x.to_int();
                        if header::header_back_hit(y_local) {
                            model.queue_ble_action(BLE_ACT_STOP, 0);
                            model.goto_list();
                        } else if x_local >= BLE_FORGET_X0 && y_local >= BLE_FORGET_Y0 {
                            model.queue_ble_action(BLE_ACT_FORGET, 0);
                        } else if y_local >= BLE_ROWS_Y0
                            && y_local < BLE_ROWS_Y0 + BLE_PEERS_MAX as i32 * BLE_ROW_H
                            && model.ble_state() == BLE_ST_SCAN
                        {
                            let idx = ((y_local - BLE_ROWS_Y0) / BLE_ROW_H) as u32;
                            if idx < model.ble_count() {
                                model.queue_ble_action(BLE_ACT_CONNECT, idx);
                            }
                        }
                    }
                }

        }
    }
}
