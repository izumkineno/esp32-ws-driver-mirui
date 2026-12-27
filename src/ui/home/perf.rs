//! PERF TEST page components (split from home.rs), replicated
//! from wsesp32-rs (`app/src/ui.rs` FPS test page) in this
//! firmware's paint-only band architecture:
//!
//! - `HomePerfStats`: background, header, FPS caption + big
//!   number + frame-delay line, and the bar/ring toggle button.
//!   Props change ~1/s (stats publish) or on toggle only.
//! - `HomePerfBar`: the looping progress bar, as ONE
//!   paint-only band whose rect is the bar strip alone, so an
//!   anim poke damages only the strip (wsesp32-rs `BarProgress`
//!   transplant: binding stays constant ZERO, the shell pokes
//!   the entity prop directly via [`poke_perf_bar`], skipping
//!   the model binding effect chain per step).
//! - `HomePerfQuad` x4: ring quadrants (wsesp32-rs
//!   `QuadrantRing` verbatim): one 115x115 quadrant band each,
//!   track sector + lit sub-sector `FillPath`, circle center at
//!   the rect corner nearest the ring center. The shell drives
//!   them through the model `perf_anim` permille binding;
//!   [`quadrant_overlap`] maps permille to per-quadrant
//!   from/to fractions. Only the head/tail quadrants change
//!   per frame, so ring damage stays quadrant-sized.
//!
//! The main loop pokes the wall-clock looping anim every
//! iteration while this page shows (present-per-iteration
//! forced refresh; 1 ms yield instead of the 30 Hz budget
//! sleep) and publishes window-normalized FPS/delay stats
//! once per second through the model.
use super::*;
use mirui::render::Paint;

/// Full-area PERF TEST stats band (PAGE_PERF): header, FPS
/// caption + big number + delay line (upper area in bar form,
/// ring-centered in ring form), toggle button (label = target
/// form). Tap routing lives in `build_home` on this band;
/// bar/quad bands overlay only the animation area (neither
/// covers the back zone y<48 nor the button zone y>=288).
#[component]
#[derive(Default)]
pub(super) struct HomePerfStats {
    #[property]
    pub perf_fps: Fixed,
    #[property]
    pub perf_ms10: Fixed,
    #[property]
    pub perf_ring: Fixed,
}

/// Looping progress bar band: rect IS the bar (256x14,
/// wsesp32-rs `BarProgress` geometry). `anim` 0..=9999
/// permille, shell-poked directly (binding stays ZERO).
#[component]
#[derive(Default)]
pub(super) struct HomePerfBar {
    #[property]
    pub anim: Fixed,
}

/// One 90-degree quadrant of the ring (115x115 band): track
/// sector plus lit sub-sector between `from` and `to`
/// (fractions of the quadrant range, clockwise from
/// `start_deg`). Circle center is the rect corner nearest
/// the ring center; the rect clips the sector.
#[component]
#[derive(Default)]
pub(super) struct HomePerfQuad {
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
pub(super) fn quadrant_overlap(pct: u8, q_start: i32) -> (Fixed, Fixed) {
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

/// Direct anim poke for the shell loop (wsesp32-rs
/// `set_bar_anim`): writes the prop and issues the same
/// visual invalidation the binding commit would, without the
/// per-step reactive effect chain. Returns true when changed.
pub(crate) fn poke_perf_bar(
    world: &mut mirui::ecs::World,
    entity: mirui::ecs::Entity,
    permille: i32,
) -> bool {
    let anim = Fixed::from_int(permille);
    match world.get_mut::<HomePerfBar>(entity) {
        Some(bar) if bar.anim != anim => {
            bar.anim = anim;
            world.invalidate_visual(entity);
            true
        }
        _ => false,
    }
}

/// The `HomePerfBar` entity on the currently mounted PERF page:
/// a live lookup (the PageView PERF page is created on entry and
/// destroyed on exit), so this is `None` while no PERF page is
/// mounted or its construction is still pending.
pub(crate) fn perf_bar_entity(world: &mirui::ecs::World) -> Option<mirui::ecs::Entity> {
    world.query::<HomePerfBar>().iter().next().map(|(entity, _)| entity)
}


#[view(component = HomePerfStats, name = "HomePerfStats", priority = 60)]
pub(crate) fn home_perf_stats_render(
    perf: component!(),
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
                let c = norm_byte(raw);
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
        if bytes.is_empty() { 0 } else { bytes.len() as i32 * 6 * scale - scale }
    };

    fill_rect!(0, 0, w, h, bg, 0);

    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx - hw_back + 8, 8, b"< LIST", 1, subtext);
    stamp!(cx - text_w(b"PERF TEST", 2) / 2, 26, b"PERF TEST", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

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
        stamp!(cx - text_w(b"FPS", 2) / 2, 122, b"FPS", 2, subtext);
        stamp!(cx - text_w(fps_digits, 6) / 2, 144, fps_digits, 6, text_c);
        stamp!(cx - text_w(ms_line, 1) / 2, 196, ms_line, 1, subtext);
    } else {
        stamp!(cx - text_w(b"FPS", 2) / 2, 58, b"FPS", 2, subtext);
        stamp!(cx - text_w(fps_digits, 8) / 2, 84, fps_digits, 8, text_c);
        stamp!(cx - text_w(ms_line, 2) / 2, 154, ms_line, 2, subtext);
    }

    // Form toggle button (label = target form).
    let hw_btn = chord_hw(cy, 312, 16);
    let bx = cx - hw_btn + 8;
    let bw = (2 * hw_btn - 16).max(0);
    if bw > 0 {
        let label: &[u8] = if ring { b"BAR TEST" } else { b"RING TEST" };
        fill_rect!(bx, 296, bw, 2, outline, 0);
        fill_rect!(bx, 326, bw, 2, outline, 0);
        fill_rect!(bx, 296, 2, 32, outline, 0);
        fill_rect!(bx + bw - 2, 296, 2, 32, outline, 0);
        stamp!(cx - text_w(label, 2) / 2, 305, label, 2, text_c);
    }
}

#[view(component = HomePerfBar, name = "HomePerfBar", priority = 60)]
pub(crate) fn home_perf_bar_render(
    bar: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    // Verbatim port of wsesp32-rs `bar_progress_render`: the
    // band rect IS the bar (256x14); track fills the rect and
    // the lit fill is permille/10000 of its width. `anim` is
    // 0..=9999, shell-poked (binding stays constant ZERO).
    let rect = paint.rect();
    let state = paint.state();
    let track = ThemedColor::Token(ColorToken::SurfaceVariant).resolve_in(&theme, state);
    let fill_color = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
    paint.draw(&DrawCommand::Fill {
        area: rect,
        transform: paint.transform(),
        quad: None,
        color: track,
        radius: Fixed::ZERO,
        opa: 255,
    });
    let permille = bar.anim.to_int().clamp(0, 9_999);
    let filled = Rect {
        x: rect.x,
        y: rect.y,
        w: rect.w * Fixed::from_int(permille) / Fixed::from_int(10_000),
        h: rect.h,
    };
    if filled.w > Fixed::ZERO {
        paint.draw(&DrawCommand::Fill {
            area: filled,
            transform: paint.transform(),
            quad: None,
            color: fill_color,
            radius: Fixed::ZERO,
            opa: 255,
        });
    }
}

#[view(component = HomePerfQuad, name = "HomePerfQuad", priority = 60)]
pub(crate) fn home_perf_quad_render(
    ring: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let rect = paint.rect();
    let state = paint.state();
    let track = ThemedColor::Token(ColorToken::SurfaceVariant).resolve_in(&theme, state);
    let fill = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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
