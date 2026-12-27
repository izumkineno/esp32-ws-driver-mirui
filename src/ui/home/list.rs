//! HomeList band component + row textures (split from home.rs).
use super::*;
/// List row labels (left, right affordance, bright). Rows 0/2/3/5/6/7/8
/// are live; rows 1/4 remain dim placeholders. Shared by the live blit
/// paint and the one-time texture bake below.
const LIST_ITEMS: [(&[u8], &[u8], bool); 9] = [
    (b"RESOURCE MONITOR", b">", true),
    (b"BATTERY INFO", b"--", false),
    (b"SD VIEWER", b">", true),
    (b"SCREEN TEST", b">", true),
    (b"SYSTEM INFO", b"--", false),
    (b"AUDIO FX", b">", true),
    (b"WIFI DEBUG", b">", true),
    (b"SOUND", b">", true),
    (b"PERF TEST", b">", true),
];

/// Pre-rendered row textures: one 360x60 RGB565Swapped frame per
/// row, baked once (first list paint) from the resolved theme
/// palette into PSRAM. Live paint blits the visible slice of each
/// row instead of re-stamping ~200 glyph-run fills per frame (the
/// dominant scroll-render cost). Text x uses a uniform worst-case
/// chord inset for all rows: rows are fixed content, so baked-once
/// positions must stay inside the chord at every scroll offset.
const ROW_TEX_W: usize = 360;
const ROW_TEX_H: usize = LIST_ROW_H as usize;
const ROW_TEX_ROW_BYTES: usize = ROW_TEX_W * ROW_TEX_H * 2;
const ROW_TEX_BYTES: usize = ROW_TEX_ROW_BYTES * LIST_ITEM_COUNT as usize;

#[derive(Clone, Copy)]
struct RowPalette {
    bg: Color,
    text: Color,
    sub: Color,
    accent: Color,
    outline: Color,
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

fn list_text_w(bytes: &[u8], scale: i32) -> i32 {
    if bytes.is_empty() {
        0
    } else {
        bytes.len() as i32 * 6 * scale - scale
    }
}

/// Glyph stamp into a row texture (same run-length logic as the
/// live `stamp!` macros in the other bands).
fn stamp_tex(buf: &mut [u8], x: i32, y: i32, bytes: &[u8], scale: i32, color: Color) {
    let mut sx = x;
    for &raw in bytes.iter() {
        let rows = glyph(raw.to_ascii_uppercase());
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

/// One row's full content in row-local coords into its texture.
fn paint_row_tex(buf: &mut [u8], idx: usize, pal: &RowPalette, cx: i32, text_hw: i32, sep_hw: i32) {
    let (label, right, bright) = LIST_ITEMS[idx];
    tex_fill(buf, 0, 0, ROW_TEX_W as i32, ROW_TEX_H as i32, pal.bg);
    let c = if bright { pal.text } else { pal.sub };
    stamp_tex(buf, cx - text_hw + 8, 12, label, 2, c);
    let rc = if bright { pal.accent } else { c };
    stamp_tex(buf, cx + text_hw - 8 - list_text_w(right, 2), 12, right, 2, rc);
    if (idx as u32) + 1 < LIST_ITEM_COUNT {
        tex_fill(buf, cx - sep_hw + 8, 54, 2 * sep_hw - 16, 2, pal.outline);
    }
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

/// All row textures, baked on first use from the first frame's
/// resolved palette + geometry (both static for this firmware).
fn row_textures(pal: &RowPalette, cx: i32, cy: i32) -> &'static [u8] {
    // Hand-rolled once-init (std OnceLock is unavailable on this
    // no_std target). Single caller thread (CPU0 paint), so the
    // flag only needs to publish the pointer safely.
    static mut TEX: Option<&'static [u8]> = None;
    static TEX_READY: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    if !TEX_READY.load(core::sync::atomic::Ordering::Acquire) {
        let buf = alloc_row_textures();
        // Uniform worst-case chord insets over every band-local y a
        // row (or its separator) can occupy while visible.
        let text_hw = chord_hw(cy, LIST_ROW_H_PX / 2, LIST_ROW_H_PX / 2)
            .min(chord_hw(cy, LIST_VIEWPORT_H_PX - LIST_ROW_H_PX / 2, LIST_ROW_H_PX / 2));
        let sep_hw = chord_hw(cy, LIST_ROW_H_PX - 5, 2)
            .min(chord_hw(cy, LIST_VIEWPORT_H_PX - 5, 2));
        for i in 0..LIST_ITEM_COUNT as usize {
            let row = &mut buf[i * ROW_TEX_ROW_BYTES..(i + 1) * ROW_TEX_ROW_BYTES];
            paint_row_tex(row, i, pal, cx, text_hw, sep_hw);
        }
        // SAFETY: single paint thread; written once before the
        // Release store, read only after Acquire load of READY.
        unsafe { TEX = Some(&*buf) };
        TEX_READY.store(true, core::sync::atomic::Ordering::Release);
    }
    // SAFETY: READY Acquire-load above pairs with the Release store
    // after the single write.
    unsafe { (*core::ptr::addr_of!(TEX)).expect("HOME: row textures ready") }
}

/// Band 2 (top 54..294): the scrollable function list. Rows paint
/// into this band's local viewport [0, LIST_VIEWPORT_H_PX) only
/// (vertical clip in `fill_rect!`), offset by the list_scroll prop.
#[component]
#[derive(Default)]
pub(super) struct HomeList {
    #[property]
    pub list_scroll: Fixed,
}

#[view(component = HomeList, name = "HomeList", priority = 60)]
pub(crate) fn home_list_render(
    list: component!(),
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
    let track = ThemedColor::Token(ColorToken::SurfaceVariant).resolve_in(&theme, state);
    let fill = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
    let subtext = ThemedColor::Token(ColorToken::OnSurfaceVariant).resolve_in(&theme, state);
    let outline = ThemedColor::Token(ColorToken::Outline).resolve_in(&theme, state);
    let cx = 180 - x0;
    let cy = 180 - y0;
    // Vertical paint clip band (widget-local, [y0, y1)): default
    // full height; the list narrows it to the viewport band so
    // scrolled rows clip at the band edges. `fill_rect!` (and
    // therefore `stamp!`) intersects every rect with it.
    let mut clip_y0: i32 = 0;
    let mut clip_y1: i32 = h;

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
    let scroll = list.list_scroll.to_int();
    // Background only during rubber-band overscroll gaps; row
    // textures cover the whole band for scroll in [0, max].
    if scroll < 0 || scroll > LIST_MAX_SCROLL as i32 {
        fill_rect!(0, 0, w, h, bg, 0);
    }

    // Rows are pre-rendered textures (see row_textures): blit the
    // visible slice of each row instead of re-stamping glyphs.
    // Row 0 is live (bright, tap opens the monitor).
    let pal = RowPalette {
        bg,
        text: text_c,
        sub: subtext,
        accent: fill,
        outline,
    };
    let tex = row_textures(&pal, cx, cy);
    for i in 0..LIST_ITEM_COUNT as usize {
        let ry = i as i32 * LIST_ROW_H_PX - scroll;
        if ry + LIST_ROW_H_PX <= 0 || ry >= LIST_VIEWPORT_H_PX {
            continue;
        }
        let src_y = if ry < 0 { -ry } else { 0 };
        let dst_y = ry.max(0);
        let vis_h = (LIST_ROW_H_PX - src_y).min(LIST_VIEWPORT_H_PX - dst_y);
        if vis_h <= 0 {
            continue;
        }
        let start = i * ROW_TEX_ROW_BYTES + src_y as usize * ROW_TEX_W * 2;
        let bytes = &tex[start..start + vis_h as usize * ROW_TEX_W * 2];
        if let Ok(texture) =
            Texture::from_ref(bytes, ROW_TEX_W as u16, vis_h as u16, ColorFormat::RGB565Swapped)
        {
            paint.draw(&DrawCommand::Blit {
                pos: Point { x: Fixed::from_int(x0), y: Fixed::from_int(y0 + dst_y) },
                size: Point { x: Fixed::from_int(ROW_TEX_W as i32), y: Fixed::from_int(vis_h) },
                transform: paint.transform(),
                quad: None,
                texture: &texture,
                src_rect: None,
                opa: 255,
                radius: Fixed::ZERO,
                composite: CompositeMode::SourceOver,
            });
        }
    }
    clip_y0 = 0;
    clip_y1 = LIST_VIEWPORT_H_PX;
    // Scrollbar in the chord-safe band right of center: track
    // spans a y range the circle keeps wide; thumb height is
    // the visible fraction, position tracks scroll progress.
    let track_y0 = 46;
    let track_y1 = 190;
    let track_h = track_y1 - track_y0;
    let thumb_h = track_h * LIST_VIEWPORT_H_PX
        / (LIST_ITEM_COUNT as i32 * LIST_ROW_H_PX);
    let max_scroll = LIST_MAX_SCROLL as i32;
    let thumb_y = if max_scroll > 0 {
        track_y0 + scroll.clamp(0, max_scroll) * (track_h - thumb_h) / max_scroll
    } else {
        track_y0
    };
    fill_rect!(cx + 140, track_y0, 5, track_h, track, 0);
    fill_rect!(cx + 140, thumb_y, 5, thumb_h, fill, 0);
}

