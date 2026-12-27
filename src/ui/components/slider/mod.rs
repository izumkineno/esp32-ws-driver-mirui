//! Unified slider: fixed track, accent fill up to the thumb, and a
//! pill thumb with a surface core.

use mirui::prelude::Color;

use crate::ui::theme::{Canvas, Palette};

/// Draw the slider track spanning x0..x1 at row `y` (6 px high)
/// with the thumb positioned at `idx` of `0..=max_idx`. Returns
/// the thumb center x.
pub(crate) fn draw(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    x0: i32,
    x1: i32,
    y: i32,
    idx: i32,
    max_idx: i32,
    accent: Color,
) -> i32 {
    let track_w = (x1 - x0).max(0);
    c.fill(x0, y, track_w, 6, p.track, 3);
    let center = if max_idx > 0 {
        x0 + track_w * idx.clamp(0, max_idx) / max_idx
    } else {
        x0
    };
    let filled = (center - x0).max(0);
    if filled > 0 {
        c.fill(x0, y, filled, 6, accent, 3);
    }
    c.fill(center - 7, y - 8, 14, 22, accent, 7);
    c.fill(center - 2, y - 3, 4, 12, p.surface, 2);
    center
}
