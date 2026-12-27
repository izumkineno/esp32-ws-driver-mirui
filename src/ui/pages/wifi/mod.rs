//! HomeWifi component: WiFi debug/provisioning page (PAGE_WIFI).
//! Shows the SoftAP name/address and the station connection
//! state (prop mirrored from `drivers::wifi` by the main loop;
//! the SSID text is read from the driver mirror like the SD
//! page reads `sd_browser`). Any tap closes the hotspot and
//! returns to the list (handled in `page_wifi` below); a
//! connected station stays up.
use crate::drivers::wifi::{
    copy_sta_ssid, WIFI_ST_AP_ON, WIFI_ST_CONNECTED, WIFI_ST_CONNECTING, WIFI_ST_FAILED,
};
use crate::logic::model::{MonitorModel, PAGE_WIFI, WIFI_ACT_STOP};
use crate::ui::components::{card, footer, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Full-area WiFi debug page: hotspot identity + link state.
#[component]
#[derive(Default)]
pub(crate) struct HomeWifi {
    #[property]
    pub wifi_state: Fixed,
    #[property]
    pub wifi_ip: Fixed,
    #[property]
    pub wifi_token: Fixed,
}

#[view(component = HomeWifi, name = "HomeWifi", priority = 60)]
pub(crate) fn home_wifi_render(
    wifi: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"WI-FI DEBUG", b"< LIST", true);

    // Own STA WiFi address (DHCP lease) as dotted text; the
    // packed IPv4 rides in Fixed bits (from_bits/to_bits): a
    // plain from_int<<8 would truncate octets (192.168.x.x ->
    // 255.168.x.x).
    let ip_packed = wifi.wifi_ip.to_bits() as u32;
    let mut ip_text = [0u8; 15];
    let mut ip_text_len = 0usize;
    if ip_packed != 0 {
        let octets = [
            (ip_packed >> 24) as u8,
            (ip_packed >> 16) as u8,
            (ip_packed >> 8) as u8,
            ip_packed as u8,
        ];
        for (i, &o) in octets.iter().enumerate() {
            if i > 0 {
                ip_text[ip_text_len] = b'.';
                ip_text_len += 1;
            }
            if o >= 100 {
                ip_text[ip_text_len] = b'0' + o / 100;
                ip_text_len += 1;
            }
            if o >= 10 {
                ip_text[ip_text_len] = b'0' + (o / 10) % 10;
                ip_text_len += 1;
            }
            ip_text[ip_text_len] = b'0' + o % 10;
            ip_text_len += 1;
        }
    }

    // Hotspot identity card.
    let (hx, hw) = c.safe_x(54, 50, 6);
    card::draw(&mut c, &p, hx, 54, hw, 50);
    c.stamp_centered(c.cx(), 54 + 7, b"HOTSPOT", 1, p.muted);
    c.stamp_centered(c.cx(), 54 + 24, b"MIRUI-WIFI", 2, p.text);

    // Link state card.
    let st = wifi.wifi_state.to_int();
    let (label, status_color, hint1, hint2): (&[u8], Color, &[u8], &[u8]) = match st {
        x if x == WIFI_ST_CONNECTED as i32 => (b"CONNECTED", p.success, b"STA LINK UP", b""),
        x if x == WIFI_ST_CONNECTING as i32 => (b"CONNECTING", p.warning, b"STA LINK UP", b""),
        x if x == WIFI_ST_FAILED as i32 => {
            (b"FAILED", p.error, b"CHECK PASSWORD IN PAGE", b"")
        }
        x if x == WIFI_ST_AP_ON as i32 => {
            (b"AP ON", p.primary, b"JOIN HOTSPOT - OPEN", b"192.168.4.1 IN BROWSER")
        }
        _ => (b"AP OFF", p.muted, b"", b""),
    };
    let (sx, sw) = c.safe_x(110, 88, 6);
    card::draw(&mut c, &p, sx, 110, sw, 88);
    c.stamp_centered(c.cx(), 110 + 10, label, 2, status_color);

    // Station SSID (STA states only), truncated to fit the card.
    let mut ssid_buf = [0u8; 32];
    let ssid_len = copy_sta_ssid(&mut ssid_buf);
    if ssid_len > 0
        && (st == WIFI_ST_CONNECTED as i32
            || st == WIFI_ST_CONNECTING as i32
            || st == WIFI_ST_FAILED as i32)
    {
        let max_chars = ((sw - 16) / 12).max(0) as usize;
        let n = ssid_len.min(max_chars);
        if n > 0 {
            c.stamp_centered(c.cx(), 110 + 42, &ssid_buf[..n], 2, p.muted);
        }
    }

    if !hint1.is_empty() {
        c.stamp_centered(c.cx(), 110 + 64, hint1, 1, p.muted);
    }
    if !hint2.is_empty() {
        c.stamp_centered(c.cx(), 110 + 74, hint2, 1, p.muted);
    }

    // Address (+ token) card. AP address is the fallback when
    // no STA lease has landed yet.
    let token = wifi.wifi_token.to_int();
    let (ax, aw) = c.safe_x(202, 70, 6);
    card::draw(&mut c, &p, ax, 202, aw, 70);
    let mut addr = [0u8; 24];
    addr[..5].copy_from_slice(b"ADDR ");
    let addr_len = if ip_packed != 0 {
        addr[5..5 + ip_text_len].copy_from_slice(&ip_text[..ip_text_len]);
        addr[5 + ip_text_len..8 + ip_text_len].copy_from_slice(b":80");
        8 + ip_text_len
    } else {
        addr[5..16].copy_from_slice(b"192.168.4.1");
        addr[16..19].copy_from_slice(b":80");
        19
    };
    let addr_y = if token > 0 { 202 + 12 } else { 202 + 28 };
    c.stamp_centered(c.cx(), addr_y, &addr[..addr_len], 2, p.text);
    if token > 0 {
        let mut buf = [0u8; 16];
        let mut n = 0usize;
        for &b in b"TOKEN " {
            buf[n] = b;
            n += 1;
        }
        let mut div = 100_000i32;
        while div > 0 {
            buf[n] = b'0' + ((token / div) % 10) as u8;
            n += 1;
            div /= 10;
        }
        c.stamp_centered(c.cx(), 202 + 40, &buf[..n], 2, p.text);
    }

    footer::draw_hint_footer(&mut c, &p, b"TAP TO CLOSE AP");
}

#[compose]
pub(crate) fn page_wifi(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomeWifi (left: 0, top: 0, width: 360, height: 336,
                    wifi_state: ${ Fixed::from_int(i32::from(model.wifi_state())) },
                    wifi_ip: ${ Fixed::from_bits(model.wifi_ip() as i32) },
                    wifi_token: ${ Fixed::from_int(model.wifi_token() as i32) }
                ) on Tap {
                    if model.page() == PAGE_WIFI {
                        model.queue_wifi_action(WIFI_ACT_STOP);
                        model.goto_list();
                    }
                }

        }
    }
}
