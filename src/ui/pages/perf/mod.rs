//! PERF TEST page (PAGE_PERF), replicated from wsesp32-rs
//! (`app/src/ui.rs` FPS test page) in this firmware's
//! paint-only band architecture:
//!
//! - `PerfBackground` (here): static surface fill.
//! - `PerfHeader` (here): static page header (back pill,
//!   title, divider).
//! - `PerfStatsBar` / `PerfStatsRing` (here): FPS caption +
//!   big number + frame-delay line, upper area in bar form,
//!   ring-centered in ring form. Props change ~1/s (stats
//!   publish) or on toggle only.
//! - `PerfButton` (here): bar/ring form toggle button
//!   (label = target form).
//! - `HomePerfBar` (components::perf_bar): the looping
//!   progress bar band; shell-poked directly via
//!   `poke_perf_bar`, skipping the model binding effect chain.
//! - `HomePerfQuad` x4 (components::perf_quad): ring
//!   quadrants driven through the model `perf_anim` permille
//!   binding; `quadrant_overlap` maps permille to per-quadrant
//!   from/to fractions.
//!
//! Tap routing (header back / bottom button toggle) lives on
//! the page `Stack`; the bar/quad bands overlay only the
//! animation area (neither covers the back zone y<48 nor the
//! button zone y>=288).
//!
//! The main loop pokes the wall-clock looping anim every
//! iteration while this page shows (present-per-iteration
//! forced refresh) and publishes window-normalized FPS/delay
//! stats once per second through the model.
use crate::logic::model::{MonitorModel, PAGE_PERF};
use crate::ui::components::header::header_back_hit;
use crate::ui::components::perf_bar::HomePerfBar;
use crate::ui::components::perf_quad::{quadrant_overlap, HomePerfQuad};
use crate::ui::components::text::NumBuf;
use crate::ui::components::{button, header};
use crate::ui::theme::*;
use mirui::prelude::*;

/// Static PERF TEST background band (full page): surface
/// fill under every other band.
#[component]
#[derive(Default)]
pub(crate) struct PerfBackground {}

#[view(component = PerfBackground, name = "PerfBackground", priority = 60)]
pub(crate) fn perf_background_render(
    bg: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = bg;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
}

/// Static PERF TEST header band (top strip): back pill,
/// title, divider. No fill — `PerfBackground` paints under
/// it.
#[component]
#[derive(Default)]
pub(crate) struct PerfHeader {}

#[view(component = PerfHeader, name = "PerfHeader", priority = 60)]
pub(crate) fn perf_header_render(
    band: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = band;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    header::draw_page_header(&mut c, &p, b"PERF TEST", b"< LIST", true);
}

/// Shared stats text for the bar/ring bands: FPS digits plus
/// the frame-delay line "{d}.{d} MS/FRAME", or "-- MS/FRAME"
/// before the first 1 s window lands (wsesp32-rs口径).
fn stats_text(fps: u32, ms10: u32, digits: &mut NumBuf, line: &mut NumBuf) {
    digits.push_u32(fps);
    if fps == 0 {
        line.push_str("-- MS/FRAME");
    } else {
        line.push_u32(ms10 / 10);
        line.push_byte(b'.');
        line.push_u32(ms10 % 10);
        line.push_str(" MS/FRAME");
    }
}

/// PERF TEST stats band, bar form (upper area): FPS caption
/// + big number + frame-delay line. Visible only in bar
/// form. Tap routing lives on the page `Stack` (this band
/// covers neither the header back zone nor the button zone).
#[component]
#[derive(Default)]
pub(crate) struct PerfStatsBar {
    #[property]
    pub perf_fps: Fixed,
    #[property]
    pub perf_ms10: Fixed,
}

#[view(component = PerfStatsBar, name = "PerfStatsBar", priority = 60)]
pub(crate) fn perf_stats_bar_render(
    stats: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let fps = stats.perf_fps.to_int().max(0) as u32;
    let ms10 = stats.perf_ms10.to_int().max(0) as u32;
    let mut nb = NumBuf::new();
    let mut mb = NumBuf::new();
    stats_text(fps, ms10, &mut nb, &mut mb);
    c.stamp_centered(c.cx(), 8, b"FPS", 2, p.muted);
    c.stamp_centered(c.cx(), 34, nb.as_bytes(), 8, p.text);
    c.stamp_centered(c.cx(), 104, mb.as_bytes(), 2, p.muted);
}

/// PERF TEST stats band, ring form (centered inside the
/// ring): FPS caption + number + frame-delay line. Visible
/// only in ring form.
#[component]
#[derive(Default)]
pub(crate) struct PerfStatsRing {
    #[property]
    pub perf_fps: Fixed,
    #[property]
    pub perf_ms10: Fixed,
}

#[view(component = PerfStatsRing, name = "PerfStatsRing", priority = 60)]
pub(crate) fn perf_stats_ring_render(
    stats: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let fps = stats.perf_fps.to_int().max(0) as u32;
    let ms10 = stats.perf_ms10.to_int().max(0) as u32;
    let mut nb = NumBuf::new();
    let mut mb = NumBuf::new();
    stats_text(fps, ms10, &mut nb, &mut mb);
    c.stamp_centered(c.cx(), 6, b"FPS", 2, p.muted);
    c.stamp_centered(c.cx(), 28, nb.as_bytes(), 6, p.text);
    c.stamp_centered(c.cx(), 80, mb.as_bytes(), 1, p.muted);
}

/// PERF TEST form toggle button band (bottom strip): label
/// is the target form (`BAR TEST` in ring form, else
/// `RING TEST`). Tap routing lives on the page `Stack`.
#[component]
#[derive(Default)]
pub(crate) struct PerfButton {
    #[property]
    pub perf_ring: Fixed,
}

#[view(component = PerfButton, name = "PerfButton", priority = 60)]
pub(crate) fn perf_button_render(
    btn: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let ring = btn.perf_ring.to_int() != 0;
    let (bx, bw) = c.safe_x(8, 32, 6);
    let label: &[u8] = if ring { b"BAR TEST" } else { b"RING TEST" };
    button::draw(&mut c, &p, bx, 8, bw, 32, label, 2, button::ButtonKind::Primary);
}

#[compose]
pub(crate) fn page_perf(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                PerfBackground (left: 0, top: 0, width: 360, height: 336)
                PerfHeader (left: 0, top: 0, width: 360, height: 48)
                PerfStatsBar (visible: ${ !model.perf_ring() }, left: 70, top: 50, width: 220, height: 124,
                    perf_fps: ${ Fixed::from_int(model.perf_fps() as i32) },
                    perf_ms10: ${ Fixed::from_int(model.perf_ms10() as i32) }
                )
                PerfStatsRing (visible: ${ model.perf_ring() }, left: 90, top: 116, width: 180, height: 92,
                    perf_fps: ${ Fixed::from_int(model.perf_fps() as i32) },
                    perf_ms10: ${ Fixed::from_int(model.perf_ms10() as i32) }
                )
                PerfButton (left: 0, top: 288, width: 360, height: 48,
                    perf_ring: ${ Fixed::from_int(if model.perf_ring() { 1 } else { 0 }) }
                )
                HomePerfBar (visible: ${ !model.perf_ring() }, left: 52, top: 196, width: 256, height: 14,
                    anim: ${ Fixed::ZERO }
                )
                HomePerfQuad (visible: ${ model.perf_ring() }, left: 65, top: 53, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(270) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 270).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 270).1 }
                )
                HomePerfQuad (visible: ${ model.perf_ring() }, left: 180, top: 53, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(0) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 0).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 0).1 }
                )
                HomePerfQuad (visible: ${ model.perf_ring() }, left: 65, top: 168, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(180) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 180).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 180).1 }
                )
                HomePerfQuad (visible: ${ model.perf_ring() }, left: 180, top: 168, width: 115, height: 115,
                    start_deg: ${ Fixed::from_int(90) },
                    from: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 90).0 },
                    to: ${ quadrant_overlap((model.perf_anim() / 10) as u8, 90).1 }
                )

        } on Tap {
            if model.page() == PAGE_PERF {
                let y_local = event.y.to_int() - TAP_TOP_INSET;
                if header_back_hit(y_local) {
                    model.goto_list();
                } else if y_local >= 288 {
                    model.toggle_perf_mode();
                }
            }
        }
    }
}
