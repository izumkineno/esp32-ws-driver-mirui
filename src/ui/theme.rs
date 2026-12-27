//! Centralized design system: the midnight palette/theme, the
//! resolved `Palette` snapshot handed to paint code, round-panel
//! chord geometry, and the `Canvas` paint wrapper every page
//! renders through (one fill/stamp/blit routine for all pages).

use mirui::prelude::backend::Texture;
use mirui::prelude::draw::{CompositeMode, DrawCommand, PaintCtx};
use mirui::prelude::*;
use mirui::ui::theme::WidgetState;

use super::components::text::{glyph, norm_byte, text_width};
use crate::logic::theme_cfg::ThemePalette;

/// Panel size and round-panel center in surface-absolute logical
/// coordinates (the paint `Rect` already folds in the safe-area top
/// inset, so `PANEL_CY` stays 180 while a full page starts at y=12).
/// Tap events are surface-absolute; paint coords are widget-local.
pub(crate) const TAP_TOP_INSET: i32 = 12;
pub(crate) const PANEL_CX: i32 = 180;
pub(crate) const PANEL_CY: i32 = 180;
/// List band top under the header band.
pub(crate) const LIST_BAND_TOP: i32 = 54;
/// Header typography/divider rows (widget-local y).
pub(crate) const HEADER_TITLE_Y: i32 = 26;
pub(crate) const HEADER_DIVIDER_Y: i32 = 46;
/// Header back hit zone: local y in `0..HEADER_HIT_MAX_Y`.
pub(crate) const HEADER_HIT_MAX_Y: i32 = 48;
/// Footer hint row (widget-local y in a full-page band).
pub(crate) const FOOTER_HINT_Y: i32 = 326;
/// Shared corner radii.
pub(crate) const RADIUS_CARD: i32 = 10;
pub(crate) const RADIUS_BUTTON: i32 = 10;
pub(crate) const RADIUS_PILL: i32 = 8;

fn rgb(hex: u32) -> Color {
    Color::rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

/// Build the app `Theme` from a resolved [`ThemePalette`]: every
/// built-in role plus the custom `ui.track` / `ui.card_hi` /
/// `ui.warning` tokens the shared component kit resolves through
/// `palette()`.
pub(crate) fn theme_from_palette(p: &ThemePalette) -> Theme {
    Theme::dark()
        .with_info(ThemeInfo::new("doro", "Doro", "Doro midnight palette"))
        .with(ColorToken::Primary, rgb(p.primary))
        .with(ColorToken::OnPrimary, rgb(p.on_primary))
        .with(ColorToken::Secondary, rgb(p.secondary))
        .with(ColorToken::Tertiary, rgb(p.tertiary))
        .with(ColorToken::OnSecondary, rgb(p.on_primary))
        .with(ColorToken::OnTertiary, rgb(p.on_primary))
        .with(ColorToken::Surface, rgb(p.surface))
        .with(ColorToken::OnSurface, rgb(p.on_surface))
        .with(ColorToken::SurfaceVariant, rgb(p.surface_variant))
        .with(ColorToken::OnSurfaceVariant, rgb(p.on_surface_variant))
        .with(ColorToken::Outline, rgb(p.outline))
        .with(ColorToken::Success, rgb(p.success))
        .with(ColorToken::Error, rgb(p.error))
        .with(ColorToken::Shadow, rgb(p.shadow))
        .with(ColorToken::custom("ui.track"), rgb(p.track))
        .with(ColorToken::custom("ui.card_hi"), rgb(p.card_hi))
        .with(ColorToken::custom("ui.warning"), rgb(p.warning))
}

/// The app theme: the Doro midnight palette (built-in defaults;
/// a `THEME.CFG` on the SD card replaces it at runtime via
/// [`theme_from_palette`]).
pub(crate) fn app_theme() -> Theme {
    theme_from_palette(&ThemePalette::default())
}

/// Resolved palette snapshot for one paint pass: built-in roles
/// plus the custom tokens, each resolved in the widget state.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub surface: Color,
    pub card: Color,
    pub card_hi: Color,
    pub track: Color,
    pub border: Color,
    pub text: Color,
    pub muted: Color,
    pub primary: Color,
    pub on_primary: Color,
    pub secondary: Color,
    pub tertiary: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
}

/// Resolve every palette role in `state` (state blending applies).
pub(crate) fn palette(theme: &Theme, state: WidgetState) -> Palette {
    let r = |token: ColorToken| theme.resolve_in(token, state);
    Palette {
        surface: r(ColorToken::Surface),
        card: r(ColorToken::SurfaceVariant),
        card_hi: r(ColorToken::custom("ui.card_hi")),
        track: r(ColorToken::custom("ui.track")),
        border: r(ColorToken::Outline),
        text: r(ColorToken::OnSurface),
        muted: r(ColorToken::OnSurfaceVariant),
        primary: r(ColorToken::Primary),
        on_primary: r(ColorToken::OnPrimary),
        secondary: r(ColorToken::Secondary),
        tertiary: r(ColorToken::Tertiary),
        success: r(ColorToken::Success),
        warning: r(ColorToken::custom("ui.warning")),
        error: r(ColorToken::Error),
    }
}

/// Integer square root (Newton), for the round-panel chord math.
fn isqrt_u32(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x.max(1)) / 2;
    }
    x
}

/// Half-width of the round panel's usable chord (safe radius 174
/// around the panel center (180, 168)) at global logical y center
/// `y_center_logical`, worst-case over +/- `half_h`.
pub(crate) fn chord_hw_global(y_center_logical: i32, half_h: i32) -> i32 {
    const R: i32 = 174;
    let worst = (y_center_logical - PANEL_CY).abs() + half_h;
    if worst >= R {
        0
    } else {
        isqrt_u32((R * R - worst * worst) as u32) as i32
    }
}

/// Paint wrapper over a `PaintCtx`: widget-local coordinates with
/// the widget's global origin folded in, a vertical clip band for
/// scrolled/grid content, chord-safe horizontal spans, and the one
/// glyph-stamp routine shared by every page. No heap allocation.
pub(crate) struct Canvas<'a, 'f> {
    paint: &'a mut PaintCtx<'f>,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    clip_y0: i32,
    clip_y1: i32,
}

impl<'a, 'f> Canvas<'a, 'f> {
    pub(crate) fn new(paint: &'a mut PaintCtx<'f>) -> Self {
        let rect = paint.rect();
        let w = rect.w.to_int().max(1);
        let h = rect.h.to_int().max(1);
        Self {
            paint,
            x0: rect.x.to_int(),
            y0: rect.y.to_int(),
            w,
            h,
            clip_y0: 0,
            clip_y1: h,
        }
    }

    pub(crate) fn state(&self) -> WidgetState {
        self.paint.state()
    }

    /// Panel center x in widget-local coordinates.
    pub(crate) fn cx(&self) -> i32 {
        PANEL_CX - self.x0
    }

    /// Widget top in global logical coordinates.
    pub(crate) fn y0(&self) -> i32 {
        self.y0
    }

    pub(crate) fn w(&self) -> i32 {
        self.w
    }

    pub(crate) fn h(&self) -> i32 {
        self.h
    }

    /// Restrict fills to the widget-local vertical band [y0, y1).
    pub(crate) fn clip_local(&mut self, y0_local: i32, y1_local: i32) {
        self.clip_y0 = y0_local;
        self.clip_y1 = y1_local;
    }

    pub(crate) fn clear_clip(&mut self) {
        self.clip_y0 = 0;
        self.clip_y1 = self.h;
    }

    /// Worst-case chord-safe (x, w) span in widget-local coords for
    /// a block starting at `y_local` with the given height.
    pub(crate) fn safe_x(&self, y_local: i32, height: i32, inset: i32) -> (i32, i32) {
        let hw = chord_hw_global(self.y0 + y_local + height / 2, height / 2);
        let x = self.cx() - hw + inset;
        let w = 2 * (hw - inset).max(0);
        (x, w)
    }

    /// Rounded fill at widget-local coords, clipped to the widget
    /// bounds and the current vertical clip band.
    pub(crate) fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color, radius: i32) {
        let left = x.max(0);
        let right = (x + w).min(self.w);
        let top = y.max(self.clip_y0);
        let bottom = (y + h).min(self.clip_y1);
        let fw = right - left;
        let fh = bottom - top;
        if fw <= 0 || fh <= 0 {
            return;
        }
        self.paint.draw(&DrawCommand::Fill {
            area: Rect {
                x: Fixed::from_int(self.x0 + left),
                y: Fixed::from_int(self.y0 + top),
                w: Fixed::from_int(fw),
                h: Fixed::from_int(fh),
            },
            transform: self.paint.transform(),
            quad: None,
            color,
            radius: Fixed::from_int(radius),
            opa: 255,
        });
    }

    /// Bordered rounded card: outer `border` fill plus a 1 px
    /// inset `fill_color` fill inside it.
    pub(crate) fn card(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        fill_color: Color,
        border: Color,
        radius: i32,
    ) {
        self.fill(x, y, w, h, border, radius);
        self.fill(x + 1, y + 1, w - 2, h - 2, fill_color, (radius - 1).max(0));
    }

    /// Stamp `bytes` with the 5x7 bitmap font at widget-local
    /// (x, y); every byte is normalized first.
    pub(crate) fn stamp(&mut self, x: i32, y: i32, bytes: &[u8], scale: i32, color: Color) {
        let mut sx = x;
        for &raw in bytes.iter() {
            let rows = glyph(norm_byte(raw));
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
                    self.fill(
                        sx + run_start * scale,
                        y + row as i32 * scale,
                        run * scale,
                        scale,
                        color,
                        0,
                    );
                }
            }
            sx += 6 * scale;
        }
    }

    pub(crate) fn stamp_centered(
        &mut self,
        center_x: i32,
        y: i32,
        bytes: &[u8],
        scale: i32,
        color: Color,
    ) {
        self.stamp(center_x - self.text_width(bytes, scale) / 2, y, bytes, scale, color);
    }

    pub(crate) fn text_width(&self, bytes: &[u8], scale: i32) -> i32 {
        text_width(bytes, scale)
    }

    /// Full-texture blit at widget-local (x, y_local), no radius.
    pub(crate) fn blit(&mut self, texture: &Texture<'_>, x: i32, y_local: i32) {
        self.paint.draw(&DrawCommand::Blit {
            pos: Point {
                x: Fixed::from_int(self.x0 + x),
                y: Fixed::from_int(self.y0 + y_local),
            },
            size: Point {
                x: Fixed::from_int(i32::from(texture.width())),
                y: Fixed::from_int(i32::from(texture.height())),
            },
            transform: self.paint.transform(),
            quad: None,
            texture,
            src_rect: None,
            opa: 255,
            radius: Fixed::ZERO,
            composite: CompositeMode::SourceOver,
        });
    }

    /// The wrapped paint context (perf-quadrant `FillPath` only).
    pub(crate) fn raw(&mut self) -> &mut PaintCtx<'f> {
        self.paint
    }
}
