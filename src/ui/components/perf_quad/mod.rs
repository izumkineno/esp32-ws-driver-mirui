//! `HomePerfQuad`: one 90-degree quadrant of the PERF TEST ring
//! (wsesp32-rs `QuadrantRing`): track arc + lit sub-arc drawn
//! as zero-heap `DrawCommand::Arc` strokes (radius 100, width
//! 12; no `Path` allocation in steady-state paint), circle
//! center at the rect corner nearest the ring center. The
//! shell drives them through the model `perf_anim` permille
//! binding; [`quadrant_overlap`] maps permille to per-quadrant
//! from/to fractions. Only the head/tail quadrants change per
//! frame, so ring damage stays quadrant-sized.

use mirui::prelude::draw::*;
use mirui::prelude::*;

use crate::ui::theme::{palette, Canvas};

/// One 90-degree quadrant of the ring (115x115 band): track
/// arc plus lit sub-arc between `from` and `to` (fractions of
/// the quadrant range, clockwise from `start_deg`). Circle
/// center is the rect corner nearest the ring center; the
/// rect clips the arc.
#[component]
#[derive(Default)]
pub(crate) struct HomePerfQuad {
    #[property]
    pub start_deg: Fixed,
    #[property]
    pub from: Fixed,
    #[property]
    pub to: Fixed,
}

/// Lit span of quadrant `q_start` (i.e. [q_start, q_start+90))
/// for a ring filled to `pct` percent clockwise from top
/// (270 deg), as (from, to) fractions of the quadrant.
/// Verbatim port of wsesp32-rs `quadrant_overlap`.
pub(crate) fn quadrant_overlap(pct: u8, q_start: i32) -> (Fixed, Fixed) {
    let head = Fixed::from_int(i32::from(pct)) * Fixed::from_f32(3.6);
    let qs = Fixed::from_int(q_start);
    let qe = qs + Fixed::from_int(90);
    for cand in [head, head - Fixed::from_int(360)] {
        let s = if cand > qs { cand } else { qs };
        let seg_end = cand + Fixed::from_int(90);
        let e = if seg_end < qe { seg_end } else { qe };
        if e > s {
            let span = Fixed::from_int(90);
            return ((s - qs) / span, (e - qs) / span);
        }
    }
    (Fixed::ZERO, Fixed::ZERO)
}

#[view(component = HomePerfQuad, name = "HomePerfQuad", priority = 60)]
pub(crate) fn home_perf_quad_render(
    ring: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let paint = c.raw();
    let rect = paint.rect();
    let track = p.track;
    let fill = p.primary;
    let (cx, cy) = if ring.start_deg < Fixed::from_int(1) {
        (rect.x, rect.y + rect.h)
    } else if ring.start_deg < Fixed::from_int(91) {
        (rect.x, rect.y)
    } else if ring.start_deg < Fixed::from_int(181) {
        (rect.x + rect.w, rect.y)
    } else {
        (rect.x + rect.w, rect.y + rect.h)
    };
    // Analytic ring band: radius 100 with a 12 px stroke
    // spans the old 94..106 sector annulus with zero heap
    // allocation (no `Path`). Arc angles: 0 deg = +x/right,
    // 90 deg = +y/down, increasing clockwise on screen; the
    // ring `deg` parameter counts clockwise from top, hence
    // the -90 deg conversion.
    let radius = Fixed::from_int(100);
    let width = Fixed::from_int(12);
    let ninety = Fixed::from_int(90);
    paint.draw(&DrawCommand::Arc {
        center: Point { x: cx, y: cy },
        transform: paint.transform(),
        radius,
        start_angle: ring.start_deg - ninety,
        end_angle: ring.start_deg,
        color: track,
        width,
        opa: 255,
    });
    if ring.to > ring.from {
        let a0 = ring.start_deg + ring.from * ninety;
        let a1 = ring.start_deg + ring.to * ninety;
        paint.draw(&DrawCommand::Arc {
            center: Point { x: cx, y: cy },
            transform: paint.transform(),
            radius,
            start_angle: a0 - ninety,
            end_angle: a1 - ninety,
            color: fill,
            width,
            opa: 255,
        });
    }
}
