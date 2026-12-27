//! Shared page header: centered top label (plain or pill), scale-2
//! title, and a chord-safe divider with a primary accent segment.
//! The list page's `HomeHeader` band component renders it with the
//! `< DORO` pill (tap returns to the desk clock); every other
//! page calls `draw_page_header` with `top_pill = true` for its
//! back affordance.

use mirui::prelude::*;

use crate::ui::theme::{
    palette, Canvas, Palette, HEADER_DIVIDER_Y, HEADER_HIT_MAX_Y, HEADER_TITLE_Y, RADIUS_PILL,
};

/// Header band component (top 0..54): FUNCTIONS title + divider.
/// No props.
#[component]
#[derive(Default)]
pub(crate) struct HomeHeader {}

/// Unified header back hit zone: any x, local y above the divider.
pub(crate) fn header_back_hit(y_local: i32) -> bool {
    (0..HEADER_HIT_MAX_Y).contains(&y_local)
}

/// Draw the shared header into `c` (full-page coordinates): top
/// label at y=8 (pill when `top_pill`, else plain), title scale 2
/// at y=26, divider at y=46 with a centered primary accent.
pub(crate) fn draw_page_header(
    c: &mut Canvas<'_, '_>,
    p: &Palette,
    title: &[u8],
    top_label: &[u8],
    top_pill: bool,
) {
    if top_pill {
        let pill_w = c.text_width(top_label, 1) + 12;
        let pill_x = c.cx() - pill_w / 2;
        c.card(pill_x, 4, pill_w, 16, p.card_hi, p.border, RADIUS_PILL);
        c.stamp_centered(c.cx(), 8, top_label, 1, p.muted);
    } else {
        c.stamp_centered(c.cx(), 8, top_label, 1, p.muted);
    }
    c.stamp_centered(c.cx(), HEADER_TITLE_Y, title, 2, p.text);
    let (dx, dw) = c.safe_x(HEADER_DIVIDER_Y, 2, 8);
    c.fill(dx, HEADER_DIVIDER_Y, dw, 2, p.border, 1);
    c.fill(c.cx() - 14, HEADER_DIVIDER_Y, 28, 2, p.primary, 1);
}

#[view(component = HomeHeader, name = "HomeHeader", priority = 60)]
pub(crate) fn home_header_render(
    header: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = header;
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    draw_page_header(&mut c, &p, b"FUNCTIONS", b"< DORO", true);
}
