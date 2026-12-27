//! Rounded card style helpers: the standard card/border fill used
//! by every page.

use mirui::prelude::Color;

use crate::ui::theme::{Canvas, Palette, RADIUS_CARD};

/// Standard card: `p.card` fill, `p.border` ring, `RADIUS_CARD`.
pub(crate) fn draw(c: &mut Canvas<'_, '_>, p: &Palette, x: i32, y: i32, w: i32, h: i32) {
    draw_with(c, p, x, y, w, h, p.card, p.border, RADIUS_CARD);
}

/// Card with explicit fill/border/radius.
pub(crate) fn draw_with(
    c: &mut Canvas<'_, '_>,
    _p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    fill: Color,
    border: Color,
    radius: i32,
) {
    c.card(x, y, w, h, fill, border, radius);
}
