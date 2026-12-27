//! PERF TEST page (PAGE_PERF), replicated from wsesp32-rs
//! (`app/src/ui.rs` FPS test page) in this firmware's
//! paint-only band architecture:
//!
//! - `HomePerfStats` (here): background, header, FPS caption +
//!   big number + frame-delay line, and the bar/ring toggle
//!   button. Props change ~1/s (stats publish) or on toggle
//!   only.
//! - `HomePerfBar` (components::perf_bar): the looping
//!   progress bar band; shell-poked directly via
//!   `poke_perf_bar`, skipping the model binding effect chain.
//! - `HomePerfQuad` x4 (components::perf_quad): ring
//!   quadrants driven through the model `perf_anim` permille
//!   binding; `quadrant_overlap` maps permille to per-quadrant
//!   from/to fractions.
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

/// Full-area PERF TEST stats band (PAGE_PERF): header, FPS
/// caption + big number + delay line (upper area in bar form,
/// ring-centered in ring form), toggle button (label = target
/// form). Tap routing lives in `page_perf` on this band;
/// bar/quad bands overlay only the animation area (neither
/// covers the back zone y<48 nor the button zone y>=288).
#[component]
#[derive(Default)]
pub(crate) struct HomePerfStats {
    #[property]
    pub perf_fps: Fixed,
    #[property]
    pub perf_ms10: Fixed,
    #[property]
    pub perf_ring: Fixed,
}

#[view(component = HomePerfStats, name = "HomePerfStats", priority = 60)]
pub(crate) fn home_perf_stats_render(
    perf: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    header::draw_page_header(&mut c, &p, b"PERF TEST", b"< LIST", true);

    let fps = perf.perf_fps.to_int().max(0) as u32;
    let ms10 = perf.perf_ms10.to_int().max(0) as u32;
    let ring = perf.perf_ring.to_int() != 0;

    // Frame-delay line "{d}.{d} MS/FRAME", or "-- MS/FRAME"
    // before the first 1 s window lands (wsesp32-rs口径).
    let mut mb = NumBuf::new();
    if fps == 0 {
        mb.push_str("-- MS/FRAME");
    } else {
        mb.push_u32(ms10 / 10);
        mb.push_byte(b'.');
        mb.push_u32(ms10 % 10);
        mb.push_str(" MS/FRAME");
    }
    let ms_line = mb.as_bytes();

    let mut nb = NumBuf::new();
    nb.push_u32(fps);
    let fps_digits = nb.as_bytes();

    if ring {
        // Centered inside the ring (ring center 180,168).
        c.stamp_centered(c.cx(), 122, b"FPS", 2, p.muted);
        c.stamp_centered(c.cx(), 144, fps_digits, 6, p.text);
        c.stamp_centered(c.cx(), 196, ms_line, 1, p.muted);
    } else {
        c.stamp_centered(c.cx(), 58, b"FPS", 2, p.muted);
        c.stamp_centered(c.cx(), 84, fps_digits, 8, p.text);
        c.stamp_centered(c.cx(), 154, ms_line, 2, p.muted);
    }

    // Form toggle button (label = target form).
    let (bx, bw) = c.safe_x(296, 32, 6);
    let label: &[u8] = if ring { b"BAR TEST" } else { b"RING TEST" };
    button::draw(&mut c, &p, bx, 296, bw, 32, label, 2, button::ButtonKind::Primary);
}

#[compose]
pub(crate) fn page_perf(model: model!(MonitorModel)) -> Entity {
    ui! {
        Stack (width: 360, height: 336) {
                HomePerfStats (left: 0, top: 0, width: 360, height: 336,
                    perf_fps: ${ Fixed::from_int(model.perf_fps() as i32) },
                    perf_ms10: ${ Fixed::from_int(model.perf_ms10() as i32) },
                    perf_ring: ${ Fixed::from_int(if model.perf_ring() { 1 } else { 0 }) }
                ) on Tap {
                    if model.page() == PAGE_PERF {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if header_back_hit(y_local) {
                            model.goto_list();
                        } else if y_local >= 288 {
                            model.toggle_perf_mode();
                        }
                    }
                }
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

        }
    }
}
