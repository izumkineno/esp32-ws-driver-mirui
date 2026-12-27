//! `HomePerfBar`: the looping progress bar (256x14 band, rect IS
//! the bar) from the PERF TEST page. The shell pokes the `anim`
//! prop directly via [`poke_perf_bar`] (binding stays constant
//! ZERO, skipping the model binding effect chain per step); the
//! band paints the permille/10000 lit fraction over the track.

use mirui::prelude::*;

use crate::ui::theme::{palette, Canvas};

/// Looping progress bar band: rect IS the bar (256x14,
/// wsesp32-rs `BarProgress` geometry). `anim` 0..=9999
/// permille, shell-poked directly (binding stays ZERO).
#[component]
#[derive(Default)]
pub(crate) struct HomePerfBar {
    #[property]
    pub anim: Fixed,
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
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.track, 7);
    let permille = bar.anim.to_int().clamp(0, 9_999);
    let filled = c.w() * permille / 10_000;
    if filled > 0 {
        c.fill(0, 0, filled, c.h(), p.primary, 7);
    }
}
