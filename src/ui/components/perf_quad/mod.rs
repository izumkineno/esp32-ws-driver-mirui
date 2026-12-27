//! `HomePerfQuad`: one 90-degree quadrant of the PERF TEST ring
//! (wsesp32-rs `QuadrantRing`): track sector + lit sub-sector
//! `FillPath`, circle center at the rect corner nearest the ring
//! center. The shell drives them through the model `perf_anim`
//! permille binding; [`quadrant_overlap`] maps permille to
//! per-quadrant from/to fractions. Only the head/tail quadrants
//! change per frame, so ring damage stays quadrant-sized.

use mirui::prelude::draw::*;
use mirui::prelude::*;
use mirui::render::Paint;

use crate::ui::theme::{palette, Canvas};

/// One 90-degree quadrant of the ring (115x115 band): track
/// sector plus lit sub-sector between `from` and `to`
/// (fractions of the quadrant range, clockwise from
/// `start_deg`). Circle center is the rect corner nearest
/// the ring center; the rect clips the sector.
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
    let outer = Fixed::from_int(106);
    let inner = Fixed::from_int(94);
    let pt = |r: Fixed, deg: Fixed| Point {
        x: cx + r * Fixed::cos_deg(deg - Fixed::from_int(90)),
        y: cy + r * Fixed::sin_deg(deg - Fixed::from_int(90)),
    };
    let sector = |a0: Fixed, a1: Fixed| -> Path {
        let span = a1 - a0;
        let steps = (span / Fixed::from_f32(7.5)).to_int().max(1);
        let mut path = Path::new();
        for i in 0..=steps {
            let a = a0 + span * Fixed::from_int(i) / Fixed::from_int(steps);
            if i == 0 {
                path.move_to(pt(outer, a));
            } else {
                path.line_to(pt(outer, a));
            }
        }
        for i in (0..=steps).rev() {
            let a = a0 + span * Fixed::from_int(i) / Fixed::from_int(steps);
            path.line_to(pt(inner, a));
        }
        path.close();
        path
    };
    let track_path = sector(ring.start_deg, ring.start_deg + Fixed::from_int(90));
    paint.draw(&DrawCommand::FillPath {
        path: &track_path,
        transform: paint.transform(),
        paint: &Paint::Color(track.into()),
        opa: 255,
        fill_rule: FillRule::EvenOdd,
    });
    if ring.to > ring.from {
        let a0 = ring.start_deg + ring.from * Fixed::from_int(90);
        let a1 = ring.start_deg + ring.to * Fixed::from_int(90);
        let seg_path = sector(a0, a1);
        paint.draw(&DrawCommand::FillPath {
            path: &seg_path,
            transform: paint.transform(),
            paint: &Paint::Color(fill.into()),
            opa: 255,
            fill_rule: FillRule::EvenOdd,
        });
    }
}
