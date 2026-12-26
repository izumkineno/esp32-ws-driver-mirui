//! HomeWifi component: WiFi debug/provisioning page (PAGE_WIFI).
//! Shows the SoftAP name/address and the station connection state
//! (prop mirrored from `drivers::wifi` by the main loop; the SSID
//! text is read from the driver mirror like the SD page reads
//! `sd_browser`). Any tap closes the hotspot and returns to the
//! list (handled in `build_home`); a connected station stays up.
use super::*;

/// Full-area WiFi debug page: hotspot identity + link state.
#[component]
#[derive(Default)]
pub(super) struct HomeWifi {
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
    // SSID stamp: bytes keep their case class via norm_byte (the
    // bitmap font is uppercase-only, so this is display-only).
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

    stamp_centered!(26, b"WI-FI DEBUG", 2, text_c);
    let hw_div = chord_hw(cy, 52, 2);
    fill_rect!(cx - hw_div, 52, 2 * hw_div, 2, outline, 0);

    stamp_centered!(72, b"HOTSPOT MIRUI-WIFI", 2, text_c);
    // Own STA WiFi address (DHCP lease) as dotted text; the packed
    // IPv4 rides in Fixed bits (from_bits/to_bits): a plain
    // from_int<<8 would truncate octets (192.168.x.x -> 255.168.x.x).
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
    if ip_packed != 0 {
        let mut open_buf = [0u8; 20];
        open_buf[..5].copy_from_slice(b"OPEN ");
        open_buf[5..5 + ip_text_len].copy_from_slice(&ip_text[..ip_text_len]);
        stamp_centered!(98, &open_buf[..5 + ip_text_len], 2, subtext);
    } else {
        stamp_centered!(98, b"OPEN 192.168.4.1", 2, subtext);
    }

    let st = wifi.wifi_state.to_int();
    let (label, hint1, hint2): (&[u8], &[u8], &[u8]) = match st {
        x if x == crate::drivers::wifi::WIFI_ST_CONNECTED as i32 => {
            (b"CONNECTED", b"", b"")
        }
        x if x == crate::drivers::wifi::WIFI_ST_CONNECTING as i32 => {
            (b"CONNECTING", b"", b"")
        }
        x if x == crate::drivers::wifi::WIFI_ST_FAILED as i32 => {
            (b"FAILED", b"CHECK PASSWORD IN PAGE", b"")
        }
        x if x == crate::drivers::wifi::WIFI_ST_AP_ON as i32 => {
            (b"AP ON", b"JOIN HOTSPOT, OPEN", b"192.168.4.1 IN BROWSER")
        }
        _ => (b"AP OFF", b"", b""),
    };
    stamp_centered!(138, label, 3, text_c);

    let mut ssid_buf = [0u8; 32];
    let ssid_len = crate::drivers::wifi::copy_sta_ssid(&mut ssid_buf);
    if ssid_len > 0
        && (st == crate::drivers::wifi::WIFI_ST_CONNECTED as i32
            || st == crate::drivers::wifi::WIFI_ST_CONNECTING as i32
            || st == crate::drivers::wifi::WIFI_ST_FAILED as i32)
    {
        let ssid = &ssid_buf[..ssid_len];
        stamp_ssid!(cx - text_w(ssid, 2) / 2, 172, ssid, 2, subtext);
    }

    if !hint1.is_empty() {
        stamp_centered!(204, hint1, 2, subtext);
    }
    if !hint2.is_empty() {
        stamp_centered!(228, hint2, 2, subtext);
    }

    if ip_packed != 0 {
        let mut buf = [0u8; 24];
        buf[..5].copy_from_slice(b"ADDR ");
        buf[5..5 + ip_text_len].copy_from_slice(&ip_text[..ip_text_len]);
        buf[5 + ip_text_len..8 + ip_text_len].copy_from_slice(b":80");
        stamp_centered!(248, &buf[..8 + ip_text_len], 2, text_c);
    }
    let token = wifi.wifi_token.to_int();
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
        stamp_centered!(268, &buf[..n], 2, text_c);
    }

    let hw_div2 = chord_hw(cy, 286, 2);
    fill_rect!(cx - hw_div2, 286, 2 * hw_div2, 2, outline, 0);
    stamp_centered!(296, b"TAP TO CLOSE AP", 2, text_c);
}
