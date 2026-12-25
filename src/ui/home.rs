//! Two-page home UI split into four paint-only band components
//! stacked in one area: `HomeHeader` (FUNCTIONS title), `HomeList`
//! (scrollable function list), `HomeFooter` (drag hint) and
//! `HomeMonitor` (resource monitor page). List bands are visible
//! on page 0, the monitor on page 1. Splitting by band bounds the
//! repaint damage to the band whose props changed (e.g. only the
//! 240 px list band while scrolling) instead of the whole 336 px
//! widget. All text is stamped from a 5x7 bitmap font (the
//! `app-mirui-core` CoreDemo technique); no Text widgets exist.
//! Metric props are gated to `Fixed::ZERO` while the list page is
//! showing, mirroring the CoreDemo compose bindings.

use mirui::prelude::draw::*;
use mirui::prelude::backend::{ColorFormat, Texture};
use mirui::prelude::*;
use mirui::ui::theme::{ColorToken, ThemedColor};
use crate::logic::model::{
    MonitorModel, BATTERY_STATE_CHARGING, BATTERY_STATE_DISCHARGING,
    BATTERY_STATE_FULL, BATTERY_STATE_NONE, LIST_ITEM_COUNT, LIST_MAX_SCROLL,
    LIST_ROW_H, LIST_VIEWPORT_H, PAGE_LIST, PAGE_MONITOR, PAGE_MP3, PAGE_SD,
    PAGE_TEXT, SD_ACT_ACTIVATE, SD_ACT_AUDIO, SD_ACT_BACK, SD_ACT_LEAVE, SD_ACT_MOUNT, SD_ACT_MP3_STOP,
    SD_ACT_MP3_TOGGLE, SD_ACT_TEXT_NEXT, SD_ACT_TEXT_PREV, SD_ROW_H, SD_VIEW_H,
};
use crate::logic::model::{
    gain_q15_of, AUDIO_TRACK_X0, AUDIO_TRACK_X1, FX_TRACK_X0, FX_TRACK_X1, GAIN_DB_X10_MAX,
    GAIN_DB_X10_MIN, PAGE_AUDIO, PAGE_FX,
};
use crate::logic::sd_browser::{
    dir_depth, entry_count, entry_kind, entry_name, text_name, text_window, ENTRY_KIND_DIR,
    ENTRY_KIND_MP3, ENTRY_KIND_TXT,
};
use super::text::{glyph, norm_byte, NumBuf};

/// Re-exported so callers can name the install return type here or
/// via `crate::logic::model` interchangeably (same item).
pub use crate::logic::model::MonitorHandle;

/// List row pitch (px) and viewport height re-typed for paint math.
const LIST_ROW_H_PX: i32 = LIST_ROW_H as i32;
const LIST_VIEWPORT_H_PX: i32 = LIST_VIEWPORT_H as i32;

/// Top of the list band inside the 360x336 stack area (below the
/// 54 px header band). Tap events arrive surface-absolute; the
/// stack top sits at the surface safe-area top inset, so a tap on
/// HomeList converts as `event.y - TAP_TOP_INSET - LIST_BAND_TOP`.
const LIST_BAND_TOP: i32 = 54;

/// Tap events carry surface-absolute coordinates (the recognizer's
/// raw pointer position), while paint coordinates are widget-local.
/// The widget sits at the top of the root content area, whose top
/// is the surface's safe-area top inset below the panel edge, so
/// local y = event y - this inset. Keep in sync with the surface's
/// `safe_area_insets().top`.
const TAP_TOP_INSET: i32 = 12;

/// Monitor metric rows: first row top and row pitch (label+value
/// line plus bar inside the pitch).
const MONITOR_ROW_Y0: i32 = 58;
const MONITOR_ROW_H: i32 = 36;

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

/// Half-width of the round panel's usable chord (radius 180 minus
/// a 6 px safety margin) at a widget-local y center, worst-case
/// over +/- half_h. `cy` is the panel center in widget-local
/// coordinates. Content is laid out inside [cx-hw, cx+hw] per row
/// so nothing draws into the clipped corners.
fn chord_hw(cy: i32, y_center: i32, half_h: i32) -> i32 {
    const R: i32 = 174;
    let worst = (y_center - cy).abs() + half_h;
    if worst >= R {
        0
    } else {
        isqrt_u32((R * R - worst * worst) as u32) as i32
    }
}

/// List row labels (left, right affordance, bright): row 0 is live,
/// the rest dim placeholders. Shared by the live blit paint and the
/// one-time texture bake below.
const LIST_ITEMS: [(&[u8], &[u8], bool); 8] = [
    (b"RESOURCE MONITOR", b">", true),
    (b"BATTERY INFO", b"--", false),
    (b"SD VIEWER", b">", true),
    (b"POWER", b"--", false),
    (b"SYSTEM INFO", b"--", false),
    (b"AUDIO FX", b">", true),
    (b"TOUCH", b"--", false),
    (b"SOUND", b">", true),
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

/// Band 1 (top 0..54): FUNCTIONS title + divider. No props.
#[component]
#[derive(Default)]
struct HomeHeader {
}

#[view(component = HomeHeader, name = "HomeHeader", priority = 60)]
pub(crate) fn home_header_render(
    header: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = header;
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let text_c = ThemedColor::Token(ColorToken::OnSurface).resolve_in(&theme, state);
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
                let c = raw.to_ascii_uppercase();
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
        if bytes.is_empty() {
            0
        } else {
            bytes.len() as i32 * 6 * scale - scale
        }
    };

    // Background for the whole band.
    fill_rect!(0, 0, w, h, bg, 0);

    stamp!(cx - text_w(b"FUNCTIONS", 3) / 2, 18, b"FUNCTIONS", 3, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);
}

/// Band 2 (top 54..294): the scrollable function list. Rows paint
/// into this band's local viewport [0, LIST_VIEWPORT_H_PX) only
/// (vertical clip in `fill_rect!`), offset by the list_scroll prop.
#[component]
#[derive(Default)]
struct HomeList {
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

/// Band 3 (top 294..336): drag hint. No props.
#[component]
#[derive(Default)]
struct HomeFooter {
}

#[view(component = HomeFooter, name = "HomeFooter", priority = 60)]
pub(crate) fn home_footer_render(
    footer: component!(),
    theme: res!(mirui::ui::Theme),
    paint: paint!(),
) {
    let _ = footer;
    let rect = paint.rect();
    let state = paint.state();
    let x0 = rect.x.to_int();
    let y0 = rect.y.to_int();
    let w = rect.w.to_int().max(1);
    let h = rect.h.to_int().max(1);
    let bg = ThemedColor::Token(ColorToken::Surface).resolve_in(&theme, state);
    let subtext = ThemedColor::Token(ColorToken::OnSurfaceVariant).resolve_in(&theme, state);
    let cx = 180 - x0;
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
                let c = raw.to_ascii_uppercase();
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
        if bytes.is_empty() {
            0
        } else {
            bytes.len() as i32 * 6 * scale - scale
        }
    };

    // Background for the whole band.
    fill_rect!(0, 0, w, h, bg, 0);

    stamp!(cx - text_w(b"DRAG TO SCROLL", 1) / 2, 18, b"DRAG TO SCROLL", 1, subtext);
}

/// Full-area band (top 0, 360x336): the resource monitor page,
/// visible only on PAGE_MONITOR. Carries every snapshot metric.
#[component]
#[derive(Default)]
struct HomeMonitor {
    #[property]
    pub cpu0: Fixed,
    #[property]
    pub cpu1: Fixed,
    #[property]
    pub heap_used: Fixed,
    #[property]
    pub heap_total: Fixed,
    #[property]
    pub psram_used: Fixed,
    #[property]
    pub psram_total: Fixed,
    #[property]
    pub flash_used: Fixed,
    #[property]
    pub flash_total: Fixed,
    #[property]
    pub sd_present: Fixed,
    #[property]
    pub sd_total: Fixed,
    #[property]
    pub sd_free: Fixed,
    #[property]
    pub sd_free_known: Fixed,
    #[property]
    pub battery_mv: Fixed,
    #[property]
    pub battery_pct: Fixed,
    #[property]
    pub battery_state: Fixed,
    #[property]
    pub uptime_s: Fixed,
}

#[view(component = HomeMonitor, name = "HomeMonitor", priority = 60)]
pub(crate) fn home_monitor_render(
    demo: component!(),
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
                let c = raw.to_ascii_uppercase();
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
        if bytes.is_empty() {
            0
        } else {
            bytes.len() as i32 * 6 * scale - scale
        }
    };

    // Background for the whole content area.
    fill_rect!(0, 0, w, h, bg, 0);

    // Round-panel header: back hint small at top-right inside
    // its chord, title centered lower where the chord is wide
    // enough for scale-2 text, divider spanning its chord.
    let hw_back = chord_hw(cy, 11, 4);
    stamp!(cx + hw_back - 6 - text_w(b"< LIST", 1), 8, b"< LIST", 1, subtext);
    stamp!(cx - text_w(b"RESOURCE MONITOR", 2) / 2, 26, b"RESOURCE MONITOR", 2, text_c);
    let hw_div = chord_hw(cy, 51, 2);
    fill_rect!(cx - hw_div, 50, 2 * hw_div, 2, outline, 0);

    let cpu0 = demo.cpu0.to_int().max(0);
    let cpu1 = demo.cpu1.to_int().max(0);
    let heap_used = demo.heap_used.to_int().max(0);
    let heap_total = demo.heap_total.to_int().max(0);
    let psram_used = demo.psram_used.to_int().max(0);
    let psram_total = demo.psram_total.to_int().max(0);
    let flash_used = demo.flash_used.to_int().max(0);
    let flash_total = demo.flash_total.to_int().max(0);
    let sd_present = demo.sd_present.to_int() != 0;
    let sd_total = demo.sd_total.to_int().max(0);
    let sd_free = demo.sd_free.to_int().max(0);
    let sd_free_known = demo.sd_free_known.to_int() != 0;
    let battery_mv = demo.battery_mv.to_int().max(0);
    let battery_pct = demo.battery_pct.to_int().max(0);
    let battery_state = demo.battery_state.to_int().max(0) as u8;
    let uptime = demo.uptime_s.to_int().max(0);

    // Seven metric rows: label left, value right, bar under
    // the text line. SD shows free/total with a used-fraction bar
    // when the filesystem exposes free space (FAT32 FSInfo /
    // exFAT); capacity-only with an empty bar otherwise; no bar
    // when absent. A battery
    let labels: [&[u8]; 7] = [b"CPU0", b"CPU1", b"HEAP", b"PSRAM", b"FLASH", b"SD", b"BATTERY"];
    let mut y = MONITOR_ROW_Y0;
    for i in 0..7usize {
        let mut v = NumBuf::new();
        let mut bar_num = 0i32;
        let mut bar_den = 1i32;
        let mut dim = false;
        let mut draw_bar = true;
        let mut draw_fill = true;
        match i {
            0 => {
                v.push_u32(cpu0 as u32);
                v.push_byte(b'%');
                bar_num = cpu0;
                bar_den = 100;
            }
            1 => {
                v.push_u32(cpu1 as u32);
                v.push_byte(b'%');
                bar_num = cpu1;
                bar_den = 100;
            }
            2 => {
                v.push_u32(heap_used as u32);
                v.push_byte(b'/');
                v.push_u32(heap_total as u32);
                v.push_str(" KiB");
                bar_num = heap_used;
                bar_den = heap_total.max(1);
            }
            3 => {
                v.push_u32(psram_used as u32);
                v.push_byte(b'/');
                v.push_u32(psram_total as u32);
                v.push_str(" KiB");
                bar_num = psram_used;
                bar_den = psram_total.max(1);
            }
            4 => {
                v.push_u32(flash_used as u32);
                v.push_byte(b'/');
                v.push_u32(flash_total as u32);
                v.push_str(" KiB");
                bar_num = flash_used;
                bar_den = flash_total.max(1);
            }
            5 => {
                if sd_present {
                    if sd_free_known && sd_total > 0 {
                        let free = sd_free.min(sd_total);
                        if sd_total >= 1024 {
                            // GiB with one decimal: "0.4/29.7GB".
                            let ft = ((free as u32) * 10 + 512) / 1024;
                            let tt = ((sd_total as u32) * 10 + 512) / 1024;
                            v.push_u32(ft / 10);
                            v.push_byte(b'.');
                            v.push_u32(ft % 10);
                            v.push_byte(b'/');
                            v.push_u32(tt / 10);
                            v.push_byte(b'.');
                            v.push_u32(tt % 10);
                            v.push_str("GB");
                        } else {
                            v.push_u32(free as u32);
                            v.push_byte(b'/');
                            v.push_u32(sd_total as u32);
                            v.push_str("MiB");
                        }
                        bar_num = ((sd_total - free) * 100) / (sd_total | 1);
                        bar_den = 100;
                    } else if sd_total >= 1024 {
                        // GiB with one decimal: 30436 MiB -> "29.7 GB".
                        let tenths = ((sd_total as u32) * 10 + 512) / 1024;
                        v.push_u32(tenths / 10);
                        v.push_byte(b'.');
                        v.push_u32(tenths % 10);
                        v.push_str(" GB OK");
                        draw_fill = false;
                    } else {
                        v.push_u32(sd_total as u32);
                        v.push_str(" MiB OK");
                        draw_fill = false;
                    }
                } else {
                    v.push_str("NO CARD");
                    dim = true;
                    draw_bar = false;
                }
            }
            _ => {
                if battery_state == BATTERY_STATE_NONE && battery_mv < 2500 {
                    v.push_str("NO BATT");
                    dim = true;
                    draw_fill = false;
                } else {
                    v.push_u32(battery_pct as u32);
                    v.push_byte(b'%');
                    v.push_byte(b' ');
                    v.push_u32(battery_mv as u32);

                    match battery_state {
                        BATTERY_STATE_DISCHARGING => v.push_str(" DISCH"),
                        BATTERY_STATE_CHARGING => v.push_str(" CHARGE"),
                        BATTERY_STATE_FULL => v.push_str(" FULL"),
                        _ => {}
                    }
                    bar_num = battery_pct;
                    bar_den = 100;
                }
            }
        }
        let c = if dim { subtext } else { text_c };
        let hw_text = chord_hw(cy, y + 7, 7);
        let lx = cx - hw_text + 8;
        stamp!(lx, y, labels[i], 2, c);
        let vb = v.as_bytes();
        stamp!(cx + hw_text - 8 - text_w(vb, 2), y, vb, 2, c);
        if draw_bar {
            let hw_bar = chord_hw(cy, y + 21, 3);
            let bx = cx - hw_bar + 8;
            let bw = (2 * hw_bar - 16).max(0);
            fill_rect!(bx, y + 18, bw, 6, track, 0);
            if draw_fill {
                let bn = bar_num.clamp(0, bar_den.max(1));
                let fw = (bn * bw).checked_div(bar_den.max(1)).unwrap_or(0);
                fill_rect!(bx, y + 18, fw, 6, fill, 0);
            }
        }
        y += MONITOR_ROW_H;
    }

    let mut up = NumBuf::new();
    up.push_str("UP ");
    up.push_u32(uptime as u32);
    up.push_byte(b'S');
    let upb = up.as_bytes();
    stamp!((w - text_w(upb, 2)) / 2, 310, upb, 2, subtext);
}

/// Full-area SD file browser page (PAGE_SD): title + back hint,
/// scrollable entry rows (drag/tap handled in `build_home`),
/// drag hint footer. Names/kinds come from the `sd_browser`
/// static mirror; stamps go through `norm_byte`.
#[component]
#[derive(Default)]
struct HomeSd {
    #[property]
    pub sd_scroll: Fixed,
    #[property]
    pub sd_count: Fixed,
    #[property]
    pub sd_pressed: Fixed,
}

#[view(component = HomeSd, name = "HomeSd", priority = 60)]
pub(crate) fn home_sd_render(
    sd: component!(),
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
    let fill = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
    let cx = 180 - x0;
    let cy = 180 - y0;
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
    stamp!(cx - text_w(b"SD FILES", 2) / 2, 26, b"SD FILES", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let scroll = sd.sd_scroll.to_int();
    let count = sd.sd_count.to_int().max(0) as u32;
    let pressed = sd.sd_pressed.to_int();
    clip_y0 = 56;
    clip_y1 = 56 + SD_VIEW_H;
    if count == 0 {
        let label: &[u8] = if entry_count() == 0 { b"NO SD" } else { b"EMPTY" };
        stamp!(cx - text_w(label, 1) / 2, 56 + 120, label, 1, subtext);
    } else {
        for i in 0..count {
            let ry = 56 + i as i32 * SD_ROW_H - scroll;
            if ry + SD_ROW_H <= 56 || ry >= 56 + SD_VIEW_H {
                continue;
            }
            // Square layout: fixed right edge, no chord adaptation.
            let max_chars = 42usize;
            if max_chars == 0 {
                continue;
            }
            let mut buf = [0u8; 28];
            let mut n = 0usize;
            for &b in entry_name(i) {
                if n < buf.len() {
                    buf[n] = b;
                    n += 1;
                }
            }
            match entry_kind(i) {
                ENTRY_KIND_DIR => {
                    if n < buf.len() {
                        buf[n] = b'/';
                        n += 1;
                    }
                }
                ENTRY_KIND_MP3 => {
                    if n < buf.len() {
                        buf[n] = b' ';
                        n += 1;
                    }
                    if n < buf.len() {
                        buf[n] = b'>';
                        n += 1;
                    }
                }
                _ => {}
            }
            let show = n.min(max_chars);
            let is_pressed = pressed == i as i32;
            if is_pressed {
                fill_rect!(48, ry, 264, SD_ROW_H, fill, 0);
            }
            stamp!(54, ry + 18, &buf[..show], 1, if is_pressed { bg } else { text_c });
            fill_rect!(48, ry + SD_ROW_H - 1, 264, 1, outline, 0);
        }
    }
    clip_y0 = 0;
    clip_y1 = h;
    let hw320 = chord_hw(cy, 320, 2);
    fill_rect!(cx - hw320, 320, 2 * hw320, 2, outline, 0);
    stamp!(cx - text_w(b"DRAG TAP OPEN", 1) / 2, 326, b"DRAG TAP OPEN", 1, subtext);
}

/// Full-area text reader page (PAGE_TEXT): filename + OFF/SIZE
/// header, 56-char rows from the `text_window()` mirror (13 px
/// pitch, chord-inset per row), tap/swipe paging footer hint.
#[component]
#[derive(Default)]
struct HomeText {
    #[property]
    pub text_offset: Fixed,
    #[property]
    pub text_size: Fixed,
}

#[view(component = HomeText, name = "HomeText", priority = 60)]
pub(crate) fn home_text_render(
    txt: component!(),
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

    stamp!(100, 8, b"< LIST", 1, subtext);
    let offset = txt.text_offset.to_int().max(0) as u32;
    let size = txt.text_size.to_int().max(0) as u32;
    let mut pos = NumBuf::new();
    pos.push_u32(offset);
    pos.push_byte(b'/');
    pos.push_u32(size);
    let posb = pos.as_bytes();
    let lx = 76;
    let rx = 284 - text_w(posb, 1);
    let name = text_name();
    let max_chars = (((rx - lx) / 6).max(0)) as usize;
    let show = name.len().min(max_chars);
    stamp!(lx, 24, &name[..show], 1, text_c);
    stamp!(rx, 24, posb, 1, subtext);
    fill_rect!(60, 44, 240, 2, outline, 0);

    let (win, _win_pos, _win_size) = text_window();
    clip_y0 = 56;
    clip_y1 = 316;
    for r in 0..20i32 {
        let y = 56 + r * 13;
        // Square text block: fixed margins for every row.
        let x0r = 60;
        let right = 300;
        for c in 0..40usize {
            let idx = r as usize * 40 + c;
            if idx >= win.len() {
                break;
            }
            let x = x0r + c as i32 * 6;
            if x + 5 > right {
                break;
            }
            let nb = norm_byte(win[idx]);
            stamp!(x, y, &[nb], 1, text_c);
        }
    }
    clip_y0 = 0;
    clip_y1 = h;
    fill_rect!(84, 320, 192, 2, outline, 0);
    stamp!(cx - text_w(b"TAP R NEXT L PREV", 1) / 2, 326, b"TAP R NEXT L PREV", 1, subtext);
}

/// Full-area MP3 player page (PAGE_MP3): title + back hint,
/// state/time/rate/frames lines, PLAY/PAUSE button box
/// 264..316 (tap handled in `build_home`).
#[component]
#[derive(Default)]
struct HomeMp3 {
    #[property]
    pub mp3_state: Fixed,
    #[property]
    pub mp3_pos_s: Fixed,
    #[property]
    pub mp3_rate: Fixed,
    #[property]
    pub mp3_frames: Fixed,
    #[property]
    pub mp3_total_s: Fixed,
    #[property]
    pub gain_db_x10: Fixed,
}

#[view(component = HomeMp3, name = "HomeMp3", priority = 60)]
pub(crate) fn home_mp3_render(
    mp3: component!(),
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
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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
    stamp!(cx - text_w(b"MP3 PLAYER", 2) / 2, 26, b"MP3 PLAYER", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let mp3_state = mp3.mp3_state.to_int().max(0);
    let pos_s = mp3.mp3_pos_s.to_int().max(0) as u32;
    let rate = mp3.mp3_rate.to_int().max(0) as u32;
    let frames = mp3.mp3_frames.to_int().max(0) as u32;
    let total_s = mp3.mp3_total_s.to_int().max(0) as u32;
    let gain_db = mp3.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);

    let state_label: &[u8] = match mp3_state {
        1 => b"PLAYING",
        2 => b"PAUSED",
        3 => b"DONE",
        4 => b"ERROR",
        _ => b"STOPPED",
    };
    let state_c = if mp3_state == 1 { accent } else { text_c };
    stamp!(cx - text_w(state_label, 2) / 2, 64, state_label, 2, state_c);

    let mut t = NumBuf::new();
    t.push_u32(pos_s / 60);
    t.push_byte(b':');
    let sec = pos_s % 60;
    t.push_byte(b'0' + (sec / 10) as u8);
    t.push_byte(b'0' + (sec % 10) as u8);
    if total_s > 0 {
        t.push_byte(b'/');
        t.push_u32(total_s / 60);
        t.push_byte(b':');
        let tsec = total_s % 60;
        t.push_byte(b'0' + (tsec / 10) as u8);
        t.push_byte(b'0' + (tsec % 10) as u8);
    }
    let tb = t.as_bytes();
    stamp!(cx - text_w(tb, 2) / 2, 106, tb, 2, text_c);

    if rate == 0 {
        stamp!(cx - text_w(b"RATE --", 2) / 2, 148, b"RATE --", 2, subtext);
    } else {
        let tenths = rate / 100;
        let mut r = NumBuf::new();
        r.push_str("RATE ");
        r.push_u32(tenths / 10);
        r.push_byte(b'.');
        r.push_u32(tenths % 10);
        r.push_str("KHZ");
        let rb = r.as_bytes();
        stamp!(cx - text_w(rb, 2) / 2, 148, rb, 2, text_c);
    }

    let mut f = NumBuf::new();
    f.push_str("FRAMES ");
    f.push_u32(frames);
    let fb = f.as_bytes();
    stamp!(cx - text_w(fb, 2) / 2, 190, fb, 2, text_c);
    // VOL button box (tap opens the sound page; handled in build_home).
    let hw_vol = chord_hw(cy, 232, 16);
    let vx = cx - hw_vol + 8;
    let vw = (2 * hw_vol - 16).max(0);
    if vw > 0 {
        fill_rect!(vx, 216, vw, 2, outline, 0);
        fill_rect!(vx, 246, vw, 2, outline, 0);
        fill_rect!(vx, 216, 2, 32, outline, 0);
        fill_rect!(vx + vw - 2, 216, 2, 32, outline, 0);
    }
    let mut vt = NumBuf::new();
    vt.push_str("VOL ");
    if gain_db < 0 {
        vt.push_byte(b'-');
    }
    let ga = gain_db.abs();
    vt.push_u32((ga / 10) as u32);
    vt.push_byte(b'.');
    vt.push_u32((ga % 10) as u32);
    vt.push_str(" DB");
    let vb2 = vt.as_bytes();
    stamp!(cx - text_w(vb2, 2) / 2, 225, vb2, 2, text_c);

    let hw_btn = chord_hw(cy, 290, 26);
    let bx = cx - hw_btn + 8;
    let bw = (2 * hw_btn - 16).max(0);
    if bw > 0 {
        fill_rect!(bx, 264, bw, 2, outline, 0);
        fill_rect!(bx, 314, bw, 2, outline, 0);
        fill_rect!(bx, 264, 2, 52, outline, 0);
        fill_rect!(bx + bw - 2, 264, 2, 52, outline, 0);
    }
    let btn_label: &[u8] = if mp3_state == 1 { b"PAUSE" } else { b"PLAY" };
    stamp!(cx - text_w(btn_label, 2) / 2, 283, btn_label, 2, if mp3_state == 1 { accent } else { text_c });
}

/// Full-area sound settings page (PAGE_AUDIO): live digital-gain
/// slider with numeric readout. Tap/drag handled in `build_home`;
/// gain applies to producer samples from the next frame on.
#[component]
#[derive(Default)]
struct HomeAudio {
    #[property]
    pub gain_db_x10: Fixed,
}

#[view(component = HomeAudio, name = "HomeAudio", priority = 60)]
pub(crate) fn home_audio_render(
    audio: component!(),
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
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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
    stamp!(cx - text_w(b"SOUND", 2) / 2, 26, b"SOUND", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let gain = audio.gain_db_x10.to_int().clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);
    let idx = (gain - GAIN_DB_X10_MIN) / 5;
    stamp!(cx - text_w(b"OUTPUT GAIN", 1) / 2, 62, b"OUTPUT GAIN", 1, subtext);
    let mut t = NumBuf::new();
    if gain < 0 {
        t.push_byte(b'-');
    }
    let a = gain.abs();
    t.push_u32((a / 10) as u32);
    t.push_byte(b'.');
    t.push_u32((a % 10) as u32);
    t.push_str(" DB");
    let tb = t.as_bytes();
    stamp!(cx - text_w(tb, 2) / 2, 84, tb, 2, accent);
    let thumb_x = AUDIO_TRACK_X0 + idx * (AUDIO_TRACK_X1 - AUDIO_TRACK_X0) / 60;
    fill_rect!(AUDIO_TRACK_X0, 146, AUDIO_TRACK_X1 - AUDIO_TRACK_X0, 8, outline, 0);
    if thumb_x > AUDIO_TRACK_X0 {
        fill_rect!(AUDIO_TRACK_X0, 146, thumb_x - AUDIO_TRACK_X0, 8, accent, 0);
    }
    fill_rect!(thumb_x - 6, 136, 12, 28, accent, 0);
    fill_rect!(thumb_x - 2, 136, 4, 28, bg, 0);
    stamp!(AUDIO_TRACK_X0, 170, b"-30", 1, subtext);
    stamp!(cx - text_w(b"-15", 1) / 2, 170, b"-15", 1, subtext);
    stamp!(AUDIO_TRACK_X1 - text_w(b"0 DB", 1), 170, b"0 DB", 1, subtext);
    let pct = gain_q15_of(gain) * 100 / 32768;
    let mut v = NumBuf::new();
    v.push_str("VOL ");
    v.push_u32(pct as u32);
    v.push_byte(b'%');
    let vb = v.as_bytes();
    stamp!(cx - text_w(vb, 2) / 2, 198, vb, 2, text_c);
    // Stepper buttons: [-] ... [+]
    fill_rect!(40, 212, 72, 2, outline, 0);
    fill_rect!(40, 242, 72, 2, outline, 0);
    fill_rect!(40, 212, 2, 32, outline, 0);
    fill_rect!(110, 212, 2, 32, outline, 0);
    stamp!(76 - text_w(b"-", 2) / 2, 221, b"-", 2, accent);
    fill_rect!(248, 212, 72, 2, outline, 0);
    fill_rect!(248, 242, 72, 2, outline, 0);
    fill_rect!(248, 212, 2, 32, outline, 0);
    fill_rect!(318, 212, 2, 32, outline, 0);
    stamp!(284 - text_w(b"+", 2) / 2, 221, b"+", 2, accent);
    stamp!(cx - text_w(b"DRAG SLIDER - APPLIES LIVE", 1) / 2, 254, b"DRAG SLIDER - APPLIES LIVE", 1, subtext);
    stamp!(cx - text_w(b"TAP < LIST TO EXIT", 1) / 2, 268, b"TAP < LIST TO EXIT", 1, subtext);
}

/// Full-area AUDIO FX page (PAGE_FX): bass/treble shelves,
/// limiter ceiling, channel select and mute. Tap/drag handled
/// in `build_home`; DSP runs in the mp3 producer.
#[component]
#[derive(Default)]
struct HomeFx {
    #[property]
    pub bass_db_x10: Fixed,
    #[property]
    pub treble_db_x10: Fixed,
    #[property]
    pub limit_db_x10: Fixed,
    #[property]
    pub chan_mode: Fixed,
    #[property]
    pub muted: Fixed,
}

#[view(component = HomeFx, name = "HomeFx", priority = 60)]
pub(crate) fn home_fx_render(
    fx: component!(),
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
    let accent = ThemedColor::Token(ColorToken::Primary).resolve_in(&theme, state);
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
    stamp!(cx - hw_back + 8, 8, b"< SOUND", 1, subtext);
    stamp!(cx - text_w(b"AUDIO FX", 2) / 2, 26, b"AUDIO FX", 2, text_c);
    let hw_div = chord_hw(cy, 45, 2);
    fill_rect!(cx - hw_div, 44, 2 * hw_div, 2, outline, 0);

    let bass = fx.bass_db_x10.to_int().clamp(-120, 120);
    let treb = fx.treble_db_x10.to_int().clamp(-120, 120);
    let limit = fx.limit_db_x10.to_int().clamp(-240, 0);
    let chan = fx.chan_mode.to_int().clamp(0, 2);
    let muted = fx.muted.to_int() != 0;

    macro_rules! fx_row {
        ($label:expr, $val:expr, $ty:expr, $idx:expr) => {{
            stamp!(FX_TRACK_X0, $ty - 16, $label, 1, text_c);
            stamp!(FX_TRACK_X1 - text_w($val, 1), $ty - 16, $val, 1, accent);
            let tx = FX_TRACK_X0 + $idx * (FX_TRACK_X1 - FX_TRACK_X0) / 48;
            fill_rect!(FX_TRACK_X0, $ty, FX_TRACK_X1 - FX_TRACK_X0, 6, outline, 0);
            if tx > FX_TRACK_X0 {
                fill_rect!(FX_TRACK_X0, $ty, tx - FX_TRACK_X0, 6, accent, 0);
            }
            fill_rect!(tx - 5, $ty - 6, 10, 18, accent, 0);
            fill_rect!(tx - 2, $ty - 6, 4, 18, bg, 0);
        }};
    }

    let mut b1 = NumBuf::new();
    if bass < 0 {
        b1.push_byte(b'-');
    } else if bass > 0 {
        b1.push_byte(b'+');
    }
    let ba = bass.abs();
    b1.push_u32((ba / 10) as u32);
    b1.push_byte(b'.');
    b1.push_u32((ba % 10) as u32);
    b1.push_str(" DB");
    let bb = b1.as_bytes();
    fx_row!(b"BASS", bb, 74, (bass + 120) / 5);

    let mut b2 = NumBuf::new();
    if treb < 0 {
        b2.push_byte(b'-');
    } else if treb > 0 {
        b2.push_byte(b'+');
    }
    let ta = treb.abs();
    b2.push_u32((ta / 10) as u32);
    b2.push_byte(b'.');
    b2.push_u32((ta % 10) as u32);
    b2.push_str(" DB");
    let tb2 = b2.as_bytes();
    fx_row!(b"TREBLE", tb2, 122, (treb + 120) / 5);

    let mut b3 = NumBuf::new();
    if limit < 0 {
        b3.push_byte(b'-');
    }
    let la = limit.abs();
    b3.push_u32((la / 10) as u32);
    b3.push_byte(b'.');
    b3.push_u32((la % 10) as u32);
    b3.push_str(" DB");
    let lb = b3.as_bytes();
    fx_row!(b"LIMITER", lb, 170, (limit + 240) / 5);

    // Channel segmented buttons: L / MIX / R.
    let segs: [(i32, &[u8]); 3] = [(82, b"L"), (180, b"MIX"), (278, b"R")];
    for (i, (scx, label)) in segs.iter().enumerate() {
        let bx = scx - 42;
        if chan == i as i32 {
            fill_rect!(bx, 196, 84, 32, accent, 0);
            stamp!(scx - text_w(label, 2) / 2, 205, label, 2, bg);
        } else {
            fill_rect!(bx, 196, 84, 2, outline, 0);
            fill_rect!(bx, 226, 84, 2, outline, 0);
            fill_rect!(bx, 196, 2, 32, outline, 0);
            fill_rect!(bx + 82, 196, 2, 32, outline, 0);
            stamp!(scx - text_w(label, 2) / 2, 205, label, 2, text_c);
        }
    }

    // Mute toggle button.
    let hw_mute = chord_hw(cy, 256, 16);
    let mx = cx - hw_mute + 8;
    let mw = (2 * hw_mute - 16).max(0);
    if mw > 0 {
        if muted {
            fill_rect!(mx, 240, mw, 32, accent, 0);
            stamp!(cx - text_w(b"MUTED", 2) / 2, 249, b"MUTED", 2, bg);
        } else {
            fill_rect!(mx, 240, mw, 2, outline, 0);
            fill_rect!(mx, 270, mw, 2, outline, 0);
            fill_rect!(mx, 240, 2, 32, outline, 0);
            fill_rect!(mx + mw - 2, 240, 2, 32, outline, 0);
            stamp!(cx - text_w(b"MUTE", 2) / 2, 249, b"MUTE", 2, text_c);
        }
    }
}

/// Four paint-only bands inside one 360x336 stack. Metric props
/// are gated to ZERO while the list page shows (CoreDemo idiom)
/// so a snapshot publish does not churn bindings for a page that
/// never paints them.
///
/// Tap routing: `event` is the injected `Tap` payload (x/y are
/// surface-absolute Fixed coords). Events hang on the leaf bands
/// (no container-handler precedent in mirui): on the list band,
/// row hit-testing goes through the scroll offset (only item 0
/// opens the monitor); anywhere on the monitor returns to the
/// list. DragStart/DragMove/DragEnd drive phone-style list
/// scrolling: 1:1 finger-following in bounds, rubber-band
/// resistance past the edges, and a fling on release (physics in
/// `logic::model::tick_scroll`, driven from the main loop).
#[compose]
pub(crate) fn build_home(model: model!(MonitorModel)) {
    ui! {
        Column (grow: 1.0) {
            Stack (width: 360, height: 336) {
                HomeHeader (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 0, width: 360, height: 54)
                HomeList (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 54, width: 360, height: 240,
                    list_scroll: ${ Fixed::from_int(model.list_scroll()) }
                ) on Tap {
                    if model.page() == PAGE_LIST {
                        let tap_y = event.y.to_int() - TAP_TOP_INSET - LIST_BAND_TOP;
                        if tap_y >= 0 && tap_y < LIST_VIEWPORT_H_PX {
                            let content_y = tap_y + model.list_scroll();
                            if content_y >= 0 {
                                let row = content_y / LIST_ROW_H_PX;
                                if row == 0 {
                                    model.goto_monitor();
                                } else if row == 2 {
                                    model.goto_sd();
                                    model.queue_sd_action(SD_ACT_MOUNT, 0);
                                } else if row == 5 {
                                    model.goto_fx();
                                } else if row == 7 {
                                    model.queue_sd_action(SD_ACT_AUDIO, 0);
                                }
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_LIST {
                        model.begin_drag(event.y.to_int());
                    }
                } on DragMove {
                    if model.page() == PAGE_LIST {
                        model.drag_move(event.y.to_int());
                    }
                } on DragEnd {
                    if model.page() == PAGE_LIST {
                        model.end_drag(event.vy.to_int());
                    }
                } on DragCancel {
                    if model.page() == PAGE_LIST {
                        model.cancel_drag();
                    }
                }
                HomeFooter (visible: ${ model.page() == PAGE_LIST }, left: 0, top: 294, width: 360, height: 42)
                HomeMonitor (visible: ${ model.page() == PAGE_MONITOR }, left: 0, top: 0, width: 360, height: 336,
                    cpu0: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.cpu0_pct())) } },
                    cpu1: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.cpu1_pct())) } },
                    heap_used: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.heap_used_kib() as i32) } },
                    heap_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.heap_total_kib() as i32) } },
                    psram_used: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.psram_used_kib() as i32) } },
                    psram_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.psram_total_kib() as i32) } },
                    flash_used: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.flash_used_kib() as i32) } },
                    flash_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.flash_total_kib() as i32) } },
                    sd_present: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(if model.sd_present() { 1 } else { 0 }) } },
                    sd_total: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sd_total_mib() as i32) } },
                    sd_free: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.sd_free_mib() as i32) } },
                    sd_free_known: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(if model.sd_free_known() { 1 } else { 0 }) } },
                    battery_mv: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_mv())) } },
                    battery_pct: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_pct())) } },
                    battery_state: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(i32::from(model.battery_state())) } },
                    uptime_s: ${ if model.page() == PAGE_LIST { Fixed::ZERO } else { Fixed::from_int(model.uptime_s() as i32) } }
                ) on Tap { model.goto_list(); }
                HomeSd (visible: ${ model.page() == PAGE_SD }, left: 0, top: 0, width: 360, height: 336,
                    sd_scroll: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_scroll()) } else { Fixed::ZERO } },
                    sd_count: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_count() as i32) } else { Fixed::ZERO } },
                    sd_pressed: ${ if model.page() == PAGE_SD { Fixed::from_int(model.sd_pressed()) } else { Fixed::from_int(-1) } }
                ) on Tap {
                    if model.page() == PAGE_SD {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            if dir_depth() > 0 {
                                model.queue_sd_action(SD_ACT_BACK, 0);
                            } else {
                                model.goto_list();
                            }
                        } else if y_local >= 56 && y_local < 56 + SD_VIEW_H {
                            let content_y = y_local - 56 + model.sd_scroll();
                            if content_y >= 0 {
                                let idx = (content_y / SD_ROW_H) as u32;
                                if idx < model.sd_count() && idx < entry_count() {
                                    match entry_kind(idx) {
                                        ENTRY_KIND_DIR => {
                                            model.press_sd_row(idx as i32, PAGE_SD);
                                        }
                                        ENTRY_KIND_TXT => {
                                            model.press_sd_row(idx as i32, PAGE_TEXT);
                                        }
                                        ENTRY_KIND_MP3 => {
                                            model.press_sd_row(idx as i32, PAGE_MP3);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_SD {
                        model.cancel_sd_press();
                        model.begin_sd_drag(event.y.to_int());
                    }
                } on DragMove {
                    if model.page() == PAGE_SD {
                        model.sd_drag_to(event.y.to_int());
                    }
                }
                on DragEnd {
                    if model.page() == PAGE_SD {
                        model.end_sd_drag(event.vy.to_int());
                    }
                } on DragCancel {
                    if model.page() == PAGE_SD {
                        model.cancel_sd_drag();
                    }
                }
                HomeText (visible: ${ model.page() == PAGE_TEXT }, left: 0, top: 0, width: 360, height: 336,
                    text_offset: ${ if model.page() == PAGE_TEXT { Fixed::from_int(model.text_offset() as i32) } else { Fixed::ZERO } },
                    text_size: ${ if model.page() == PAGE_TEXT { Fixed::from_int(model.text_size() as i32) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_TEXT {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.goto_sd();
                            model.queue_sd_action(SD_ACT_LEAVE, 0);
                        } else if x >= 180 {
                            model.queue_sd_action(SD_ACT_TEXT_NEXT, 0);
                        } else {
                            model.queue_sd_action(SD_ACT_TEXT_PREV, 0);
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_TEXT {
                        model.begin_sd_drag(event.y.to_int());
                    }
                } on DragEnd {
                    if model.page() == PAGE_TEXT {
                        let dy = event.y.to_int() - model.sd_drag_last_y();
                        if dy <= -48 {
                            model.queue_sd_action(SD_ACT_TEXT_NEXT, 0);
                        } else if dy >= 48 {
                            model.queue_sd_action(SD_ACT_TEXT_PREV, 0);
                        }
                    }
                }
                HomeMp3 (visible: ${ model.page() == PAGE_MP3 }, left: 0, top: 0, width: 360, height: 336,
                    mp3_state: ${ if model.page() == PAGE_MP3 { Fixed::from_int(i32::from(model.mp3_state())) } else { Fixed::ZERO } },
                    mp3_pos_s: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_pos_s() as i32) } else { Fixed::ZERO } },
                    mp3_rate: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_rate() as i32) } else { Fixed::ZERO } },
                    mp3_frames: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_frames() as i32) } else { Fixed::ZERO } },
                    mp3_total_s: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.mp3_total_s() as i32) } else { Fixed::ZERO } },
                    gain_db_x10: ${ if model.page() == PAGE_MP3 { Fixed::from_int(model.gain_db_x10()) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_MP3 {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.queue_sd_action(SD_ACT_MP3_STOP, 0);
                            model.goto_sd();
                        } else if y_local >= 216 && y_local < 248 {
                            model.queue_sd_action(SD_ACT_AUDIO, 0);
                        } else if y_local >= 264 {
                            model.queue_sd_action(SD_ACT_MP3_TOGGLE, 0);
                        }
                    }
                }
                HomeFx (visible: ${ model.page() == PAGE_FX }, left: 0, top: 0, width: 360, height: 336,
                    bass_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.bass_db_x10()) } else { Fixed::ZERO } },
                    treble_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.treble_db_x10()) } else { Fixed::ZERO } },
                    limit_db_x10: ${ if model.page() == PAGE_FX { Fixed::from_int(model.limit_db_x10()) } else { Fixed::ZERO } },
                    chan_mode: ${ if model.page() == PAGE_FX { Fixed::from_int(i32::from(model.chan_mode())) } else { Fixed::ZERO } },
                    muted: ${ if model.page() == PAGE_FX { Fixed::from_int(if model.muted() { 1 } else { 0 }) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        let x = event.x.to_int();
                        if y_local < 48 && x < 150 {
                            model.goto_audio();
                        } else if (196..=228).contains(&y_local) {
                            if x < 132 {
                                model.set_chan_mode(0);
                            } else if x < 228 {
                                model.set_chan_mode(1);
                            } else {
                                model.set_chan_mode(2);
                            }
                        } else if (240..=272).contains(&y_local) {
                            model.toggle_mute();
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        match y_local {
                            62..=92 => model.set_bass_from_x(event.x.to_int()),
                            110..=140 => model.set_treble_from_x(event.x.to_int()),
                            158..=188 => model.set_limit_from_x(event.x.to_int()),
                            _ => {}
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_FX {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        match y_local {
                            62..=92 => model.set_bass_from_x(event.x.to_int()),
                            110..=140 => model.set_treble_from_x(event.x.to_int()),
                            158..=188 => model.set_limit_from_x(event.x.to_int()),
                            _ => {}
                        }
                    }
                }
                HomeAudio (visible: ${ model.page() == PAGE_AUDIO }, left: 0, top: 0, width: 360, height: 336,
                    gain_db_x10: ${ if model.page() == PAGE_AUDIO { Fixed::from_int(model.gain_db_x10()) } else { Fixed::ZERO } }
                ) on Tap {
                    if model.page() == PAGE_AUDIO {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if y_local < 48 && event.x.to_int() < 150 {
                            model.goto_list();
                        } else if y_local >= 208 && y_local < 248 && event.x.to_int() < 130 {
                            model.adjust_gain(-10);
                        } else if y_local >= 208 && y_local < 248 && event.x.to_int() > 230 {
                            model.adjust_gain(10);
                        } else if (136..=164).contains(&y_local) {
                            model.set_gain_from_x(event.x.to_int());
                        }
                    }
                } on DragStart {
                    if model.page() == PAGE_AUDIO {
                        let y_local = event.y.to_int() - TAP_TOP_INSET;
                        if (128..=172).contains(&y_local) {
                            model.set_gain_from_x(event.x.to_int());
                        }
                    }
                } on DragMove {
                    if model.page() == PAGE_AUDIO {
                        model.set_gain_from_x(event.x.to_int());
                    }
                }
            }
        }
    };
}
