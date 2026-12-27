//! HomeList band component + row textures.
//!
//! Pre-rendered row textures: one 360x60 RGB565Swapped frame per
//! row, baked once (first list paint) from the resolved palette
//! into PSRAM. Live paint blits the visible slice of each row
//! instead of re-stamping glyph runs per frame (the dominant
//! scroll-render cost). Each row texture carries a rounded card
//! (x 60..300, y 4..56, radius 12) baked with integer corner
//! spans; the texture background is the surface color, so
//! overscroll gaps show surface paint.
use mirui::prelude::backend::{ColorFormat, Texture};
use mirui::prelude::*;

use crate::logic::model::{LIST_ITEM_COUNT, LIST_MAX_SCROLL, LIST_ROW_H, LIST_VIEWPORT_H};
use crate::ui::components::text::{glyph, norm_byte, text_width};
use crate::ui::theme::*;

/// List row labels (left, right affordance, bright). Every row is
/// live; the texture bake keeps the affordance flag for dim rows.
const LIST_ITEMS: [(&[u8], &[u8], bool); 11] = [
    (b"RESOURCE MONITOR", b">", true),
    (b"BATTERY INFO", b">", true),
    (b"SD VIEWER", b">", true),
    (b"SCREEN TEST", b">", true),
    (b"SYSTEM INFO", b">", true),
    (b"AUDIO FX", b">", true),
    (b"WIFI DEBUG", b">", true),
    (b"SOUND", b">", true),
    (b"PERF TEST", b">", true),
    (b"BLUETOOTH", b">", true),
    (b"MIC TEST", b">", true),
];

const ROW_TEX_W: usize = 360;
const ROW_TEX_H: usize = LIST_ROW_H as usize;
const ROW_TEX_ROW_BYTES: usize = ROW_TEX_W * ROW_TEX_H * 2;
const ROW_TEX_BYTES: usize = ROW_TEX_ROW_BYTES * LIST_ITEM_COUNT as usize;

/// Card geometry inside one row texture (row-local coords).
const ROW_CARD_X: i32 = 60;
const ROW_CARD_Y: i32 = 4;
const ROW_CARD_W: i32 = 240;
const ROW_CARD_H: i32 = 52;
const ROW_CARD_R: i32 = 12;
/// Accent pill (live rows only), vertically centered on the card.
const ROW_PILL_X: i32 = 70;
const ROW_PILL_Y: i32 = 21;
const ROW_PILL_W: i32 = 4;
const ROW_PILL_H: i32 = 18;
/// Label stamp origin (scale 2); y 23 centers the 14px glyphs on
/// the card (center 30).
const ROW_LABEL_X: i32 = 82;
const ROW_TEXT_Y: i32 = 23;
/// Right-edge anchor for the affordance token (scale 2): the token
/// ends at this x, so `>` starts at 282 and `--` ends flush too.
const ROW_RIGHT_X: i32 = 292;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowPalette {
    surface: Color,
    card: Color,
    border: Color,
    text: Color,
    muted: Color,
    primary: Color,
}

fn rgb565sw(c: Color) -> [u8; 2] {
    let v = (((c.r >> 3) as u16) << 11) | (((c.g >> 2) as u16) << 5) | ((c.b >> 3) as u16);
    v.to_be_bytes()
}

/// Fill one rect in a row texture buffer (clipped to the row).
fn tex_fill(buf: &mut [u8], x: i32, y: i32, w: i32, h: i32, color: Color) {
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(ROW_TEX_W as i32);
    let y1 = (y + h).min(ROW_TEX_H as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let px = rgb565sw(color);
    for row in y0..y1 {
        let mut i = (row as usize * ROW_TEX_W + x0 as usize) * 2;
        for _ in x0..x1 {
            buf[i] = px[0];
            buf[i + 1] = px[1];
            i += 2;
        }
    }
}

/// Integer square root (Newton), for the rounded-corner spans.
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

/// Horizontal inset of one row of a rounded corner: `d` is the
/// row's distance from the rect edge (0 = outermost row), `r` the
/// corner radius. Follows the inscribed circle (center at
/// (r, r) from the corner), so the outermost row is inset the
/// most and the row at `d == r - 1` is inset 0.
fn corner_inset(d: i32, r: i32) -> i32 {
    let dy = r - 1 - d;
    let v = (r * r - dy * dy).max(0) as u32;
    r - isqrt_u32(v) as i32
}

/// Fill a rounded rect in a row texture: per-row spans inset by
/// [`corner_inset`] near the top/bottom edges, full width in the
/// middle band.
fn tex_rounded_fill(buf: &mut [u8], x: i32, y: i32, w: i32, h: i32, r: i32, color: Color) {
    if r <= 0 {
        tex_fill(buf, x, y, w, h, color);
        return;
    }
    for row in 0..h {
        let d = row.min(h - 1 - row);
        let inset = if d < r { corner_inset(d, r) } else { 0 };
        tex_fill(buf, x + inset, y + row, (w - 2 * inset).max(0), 1, color);
    }
}

/// Glyph stamp into a row texture (same run-length logic as the
/// live `Canvas::stamp` used by the other bands; bytes normalized
/// through the shared font table).
fn stamp_tex(buf: &mut [u8], x: i32, y: i32, bytes: &[u8], scale: i32, color: Color) {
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
                tex_fill(buf, sx + run_start * scale, y + row as i32 * scale, run * scale, scale, color);
            }
        }
        sx += 6 * scale;
    }
}

/// One row's full content in row-local coords into its texture:
/// surface background, rounded card (border ring + fill), accent
/// pill on live rows, label left, affordance token right-aligned.
fn paint_row_tex(buf: &mut [u8], idx: usize, pal: &RowPalette) {
    let (label, right, bright) = LIST_ITEMS[idx];
    tex_fill(buf, 0, 0, ROW_TEX_W as i32, ROW_TEX_H as i32, pal.surface);
    let (fill_c, label_c, right_c) = if bright {
        (pal.card, pal.text, pal.primary)
    } else {
        (pal.surface, pal.muted, pal.muted)
    };
    // Border ring: outer rounded fill in the border color, inner
    // 1px-inset rounded fill (radius 11) in the row fill color.
    tex_rounded_fill(buf, ROW_CARD_X, ROW_CARD_Y, ROW_CARD_W, ROW_CARD_H, ROW_CARD_R, pal.border);
    tex_rounded_fill(
        buf,
        ROW_CARD_X + 1,
        ROW_CARD_Y + 1,
        ROW_CARD_W - 2,
        ROW_CARD_H - 2,
        ROW_CARD_R - 1,
        fill_c,
    );
    if bright {
        tex_rounded_fill(buf, ROW_PILL_X, ROW_PILL_Y, ROW_PILL_W, ROW_PILL_H, 2, pal.primary);
    }
    stamp_tex(buf, ROW_LABEL_X, ROW_TEXT_Y, label, 2, label_c);
    stamp_tex(buf, ROW_RIGHT_X - text_width(right, 2), ROW_TEXT_Y, right, 2, right_c);
}

fn alloc_row_textures() -> &'static mut [u8] {
    let layout = alloc::alloc::Layout::from_size_align(ROW_TEX_BYTES, 32)
        .expect("HOME: row texture layout");
    // SAFETY: PSRAM (External) allocation, never freed; sole
    // accessor is the once-init cache in row_textures.
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    };
    assert!(!ptr.is_null(), "HOME: row texture alloc null (PSRAM heap?)");
    unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, ROW_TEX_BYTES) }
}

/// All row textures, baked on first use from the resolved
/// palette and rebaked in place when the resolved palette
/// changes (e.g. THEME.CFG reload). Card geometry is fixed in
/// texture coords, so no paint geometry is needed here.
fn row_textures(pal: &RowPalette) -> &'static [u8] {
    // Hand-rolled once-init (std OnceLock is unavailable on this
    // no_std target). Single caller thread (CPU0 paint), so the
    // flag only needs to publish the pointer safely.
    static mut TEX: Option<&'static mut [u8]> = None;
    static mut TEX_PAL: Option<RowPalette> = None;
    static TEX_READY: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    if !TEX_READY.load(core::sync::atomic::Ordering::Acquire) {
        let buf = alloc_row_textures();
        for i in 0..LIST_ITEM_COUNT as usize {
            let row = &mut buf[i * ROW_TEX_ROW_BYTES..(i + 1) * ROW_TEX_ROW_BYTES];
            paint_row_tex(row, i, pal);
        }
        // SAFETY: single paint thread; written once before the
        // Release store, read only after Acquire load of READY.
        unsafe {
            *core::ptr::addr_of_mut!(TEX) = Some(buf);
            *core::ptr::addr_of_mut!(TEX_PAL) = Some(*pal);
        }
        TEX_READY.store(true, core::sync::atomic::Ordering::Release);
    } else {
        let stale = unsafe {
            (*core::ptr::addr_of!(TEX_PAL)).map(|prev| prev != *pal).unwrap_or(true)
        };
        if stale {
            let buf = unsafe {
                (*core::ptr::addr_of_mut!(TEX)).as_deref_mut().expect("HOME: row textures ready")
            };
            for i in 0..LIST_ITEM_COUNT as usize {
                let row = &mut buf[i * ROW_TEX_ROW_BYTES..(i + 1) * ROW_TEX_ROW_BYTES];
                paint_row_tex(row, i, pal);
            }
            unsafe { *core::ptr::addr_of_mut!(TEX_PAL) = Some(*pal) };
        }
    }
    // SAFETY: READY Acquire-load above pairs with the Release store
    // after the single write; rebakes are single paint thread.
    unsafe {
        (*core::ptr::addr_of!(TEX)).as_deref().expect("HOME: row textures ready")
    }
}

/// Band 2 (top 54..294): the scrollable function list. Rows paint
/// into this band's local viewport [0, LIST_VIEWPORT_H) only,
/// offset by the list_scroll prop.
#[component]
#[derive(Default)]
pub(crate) struct HomeList {
    #[property]
    pub list_scroll: Fixed,
}

#[view(component = HomeList, name = "HomeList", priority = 60)]
pub(crate) fn home_list_render(
    list: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let mut c = Canvas::new(paint);
    let p = palette(&theme, c.state());
    let scroll = list.list_scroll.to_int();
    // Background only during rubber-band overscroll gaps; row
    // textures cover the whole band for scroll in [0, max].
    if scroll < 0 || scroll > LIST_MAX_SCROLL as i32 {
        c.fill(0, 0, c.w(), c.h(), p.surface, 0);
    }

    // Rows are pre-rendered textures (see row_textures): blit the
    // visible slice of each row instead of re-stamping glyphs.
    let pal = RowPalette {
        surface: p.surface,
        card: p.card,
        border: p.border,
        text: p.text,
        muted: p.muted,
        primary: p.primary,
    };
    let tex = row_textures(&pal);
    let row_h = LIST_ROW_H as i32;
    let viewport_h = LIST_VIEWPORT_H as i32;
    for i in 0..LIST_ITEM_COUNT as usize {
        let ry = i as i32 * row_h - scroll;
        if ry + row_h <= 0 || ry >= viewport_h {
            continue;
        }
        let src_y = if ry < 0 { -ry } else { 0 };
        let dst_y = ry.max(0);
        let vis_h = (row_h - src_y).min(viewport_h - dst_y);
        if vis_h <= 0 {
            continue;
        }
        let start = i * ROW_TEX_ROW_BYTES + src_y as usize * ROW_TEX_W * 2;
        let bytes = &tex[start..start + vis_h as usize * ROW_TEX_W * 2];
        if let Ok(texture) =
            Texture::from_ref(bytes, ROW_TEX_W as u16, vis_h as u16, ColorFormat::RGB565Swapped)
        {
            c.blit(&texture, 0, dst_y);
        }
    }

    // Slim scrollbar at the chord-safe right edge: track spans
    // local y 40..200; thumb height is the visible fraction,
    // position tracks scroll progress.
    c.clip_local(0, viewport_h);
    let track_y0 = 40;
    let track_y1 = 200;
    let track_h = track_y1 - track_y0;
    let thumb_h = track_h * viewport_h / (LIST_ITEM_COUNT as i32 * row_h);
    let max_scroll = LIST_MAX_SCROLL as i32;
    let thumb_y = if max_scroll > 0 {
        track_y0 + scroll.clamp(0, max_scroll) * (track_h - thumb_h) / max_scroll
    } else {
        track_y0
    };
    let sb_x = c.cx() + 142;
    c.fill(sb_x, track_y0, 4, track_h, p.track, 2);
    c.fill(sb_x, thumb_y, 4, thumb_h, p.primary, 2);
    c.clear_clip();
}
