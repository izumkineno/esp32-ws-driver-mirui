//! Unified buttons: one rounded-rect + centered-label routine with
//! three emphasis kinds.

use crate::ui::theme::{Canvas, Palette, RADIUS_BUTTON};

/// Button emphasis: filled primary, tonal card, or outline-only.
#[derive(Clone, Copy)]
pub(crate) enum ButtonKind {
    Primary,
    Tonal,
    Outline,
}

/// Draw a button at (x, y, w, h) with its label stamped centered
/// at `scale` (vertically centered in the button).
pub(crate) fn draw(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    label: &[u8],
    scale: i32,
    kind: ButtonKind,
) {
    let (fill, border, text) = match kind {
        ButtonKind::Primary => (p.primary, p.primary, p.on_primary),
        ButtonKind::Tonal => (p.card_hi, p.border, p.text),
        ButtonKind::Outline => (p.card, p.border, p.text),
    };
    c.card(x, y, w, h, fill, border, RADIUS_BUTTON);
    let ty = y + (h - 7 * scale) / 2;
    c.stamp_centered(x + w / 2, ty, label, scale, text);
}
