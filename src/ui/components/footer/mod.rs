//! Shared footer hint: one centered muted scale-1 line at the
//! bottom chord row. The list page's `HomeFooter` band component
//! renders it; other pages call `draw_hint_footer` directly.

use mirui::prelude::*;

use crate::ui::theme::{palette, Canvas, Palette, FOOTER_HINT_Y};

/// Footer band component (top 294..336): drag hint. No props.
#[component]
#[derive(Default)]
pub(crate) struct HomeFooter {}

/// Draw `text` centered at the footer hint row (global y =
/// `FOOTER_HINT_Y`, converted to this canvas' local coords).
pub(crate) fn draw_hint_footer(c: &mut Canvas<'_, '_>, p: &Palette, text: &[u8]) {
    c.stamp_centered(c.cx(), FOOTER_HINT_Y - c.y0(), text, 1, p.muted);
}

#[view(component = HomeFooter, name = "HomeFooter", priority = 60)]
pub(crate) fn home_footer_render(
    footer: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = footer;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    draw_hint_footer(&mut c, &p, b"SWIPE LEFT - DORO");
}
