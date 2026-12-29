//! Offscreen RGBA moodboard raster compositor and PNG / single-page PDF exporter.
//!
//! Renders visible, unlocked moodboard cards (including standalone sticky notes, image captions,
//! `background_hex`, `flip_h`, `grayscale`, `rotation_deg`, and per-card `opacity`) off the UI
//! thread using the existing `image` and `flate2` crates. Enforces forbidden-destination checks
//! before touching the filesystem and caps output dimensions to stay memory-safe on arbitrarily
//! large canvases.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::{FilterType, flip_horizontal_in_place, resize};
use image::{ExtendedColorType, ImageEncoder, ImageReader, Rgba, RgbaImage};
use phoenix_core::FolderId;
use phoenix_core::board::BoardItem;

use crate::board::board_item_world_bounds;
use crate::library::LiveLibrary;

/// Maximum pixel width or height of an exported board raster buffer.
pub const MAX_EXPORT_EDGE_PX: u32 = 4096;
/// Maximum total pixel count of an exported board raster buffer (`4096 × 4096` = 64 MiB RGBA).
pub const MAX_EXPORT_PIXELS: u64 = 16_777_216;
/// Outer padding around the board bounding box in world units.
const EXPORT_MARGIN_WORLD: f32 = 32.0;

/// Supported offscreen board export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardExportFormat {
    Png,
    Pdf,
}

impl BoardExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Pdf => "pdf",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Pdf => "PDF",
        }
    }

    pub fn dialog_title(self) -> &'static str {
        match self {
            Self::Png => "Export Moodboard as PNG",
            Self::Pdf => "Export Moodboard as PDF",
        }
    }
}

/// One unlocked board placement handed to the background exporter.
#[derive(Debug, Clone)]
pub struct BoardExportItem {
    pub item: BoardItem,
    pub media_path: Option<PathBuf>,
    pub label: String,
    pub swatch: (u8, u8, u8),
}

/// Immutable snapshot of a moodboard prepared for off-thread raster export.
#[derive(Clone)]
pub struct BoardExportSnapshot {
    pub background_hex: Option<String>,
    pub dark_theme: bool,
    pub items: Vec<BoardExportItem>,
    pub live_library: Option<Arc<LiveLibrary>>,
    pub locked_folders: Vec<FolderId>,
    pub forbidden_roots: Vec<PathBuf>,
}

/// Completed export metadata returned to the UI thread for the status toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardExportReport {
    pub format: BoardExportFormat,
    pub path: PathBuf,
    pub size: (u32, u32),
    pub item_count: usize,
}

/// Computed canvas geometry and downscale factor for offscreen rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportCanvasSpec {
    pub origin_x: f32,
    pub origin_y: f32,
    pub scale: f32,
    pub width: u32,
    pub height: u32,
}

/// Builds a safe cross-platform default filename (`<board-name>.<ext>`) for a board export.
pub fn suggested_board_export_filename(board_name: &str, format: BoardExportFormat) -> String {
    let mut stem = String::with_capacity(board_name.len().min(80));
    let mut prev_space = false;
    for ch in board_name.trim().chars() {
        if stem.chars().count() >= 80 {
            break;
        }
        let invalid =
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        if invalid {
            if !prev_space && !stem.is_empty() {
                stem.push('-');
                prev_space = true;
            }
        } else if ch.is_whitespace() {
            if !prev_space && !stem.is_empty() {
                stem.push(' ');
                prev_space = true;
            }
        } else {
            stem.push(ch);
            prev_space = false;
        }
    }
    let clean = stem.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');
    let base = if clean.is_empty() { "moodboard" } else { clean };
    format!("{base}.{}", format.extension())
}

/// Computes the offscreen canvas origin, uniform scale factor, and clamped pixel dimensions
/// covering every item in `items` (accounting for item rotation).
pub fn compute_export_canvas(items: &[BoardItem]) -> Option<ExportCanvasSpec> {
    if items.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for item in items {
        let b = board_item_world_bounds(item);
        min_x = min_x.min(b.min_x);
        min_y = min_y.min(b.min_y);
        max_x = max_x.max(b.max_x);
        max_y = max_y.max(b.max_y);
    }
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return None;
    }
    let origin_x = min_x - EXPORT_MARGIN_WORLD;
    let origin_y = min_y - EXPORT_MARGIN_WORLD;
    let world_w = (max_x - min_x + 2.0 * EXPORT_MARGIN_WORLD).max(1.0);
    let world_h = (max_y - min_y + 2.0 * EXPORT_MARGIN_WORLD).max(1.0);

    let edge_scale = (MAX_EXPORT_EDGE_PX as f32 / world_w)
        .min(MAX_EXPORT_EDGE_PX as f32 / world_h)
        .min(1.0);
    let area_at_edge = f64::from(world_w * edge_scale) * f64::from(world_h * edge_scale);
    let area_scale = if area_at_edge > MAX_EXPORT_PIXELS as f64 {
        (MAX_EXPORT_PIXELS as f64 / area_at_edge).sqrt() as f32
    } else {
        1.0
    };
    let scale = (edge_scale * area_scale).max(1e-4);
    let width = ((world_w * scale).ceil() as u32).clamp(1, MAX_EXPORT_EDGE_PX);
    let height = ((world_h * scale).ceil() as u32).clamp(1, MAX_EXPORT_EDGE_PX);

    Some(ExportCanvasSpec {
        origin_x,
        origin_y,
        scale,
        width,
        height,
    })
}

/// Parses `#RRGGBB` or `#RRGGBBAA` into opaque RGBA composited over `base`.
fn resolve_canvas_bg(background_hex: Option<&str>, dark_theme: bool) -> Rgba<u8> {
    let base: [u8; 3] = if dark_theme {
        [22, 23, 27]
    } else {
        [235, 238, 244]
    };
    let Some(hex) = background_hex.and_then(|s| s.strip_prefix('#')) else {
        return Rgba([base[0], base[1], base[2], 255]);
    };
    if hex.len() != 6 && hex.len() != 8 {
        return Rgba([base[0], base[1], base[2], 255]);
    }
    let Ok(r) = u8::from_str_radix(&hex[0..2], 16) else {
        return Rgba([base[0], base[1], base[2], 255]);
    };
    let Ok(g) = u8::from_str_radix(&hex[2..4], 16) else {
        return Rgba([base[0], base[1], base[2], 255]);
    };
    let Ok(b) = u8::from_str_radix(&hex[4..6], 16) else {
        return Rgba([base[0], base[1], base[2], 255]);
    };
    let a = if hex.len() == 8 {
        u8::from_str_radix(&hex[6..8], 16).unwrap_or(255)
    } else {
        255
    };
    if a == 255 {
        return Rgba([r, g, b, 255]);
    }
    let af = u32::from(a);
    let inv = 255 - af;
    let out_r = ((u32::from(r) * af + u32::from(base[0]) * inv + 127) / 255) as u8;
    let out_g = ((u32::from(g) * af + u32::from(base[1]) * inv + 127) / 255) as u8;
    let out_b = ((u32::from(b) * af + u32::from(base[2]) * inv + 127) / 255) as u8;
    Rgba([out_r, out_g, out_b, 255])
}

/// Filters out any item belonging to a locked folder (defense in depth on the worker thread) and
/// resolves missing `media_path` entries for unlocked items when `live_library` is attached.
fn resolve_unlocked_export_items(snapshot: &BoardExportSnapshot) -> Vec<BoardExportItem> {
    let mut items = snapshot.items.clone();
    if let Some(lib) = &snapshot.live_library {
        if !snapshot.locked_folders.is_empty() {
            let refs: Vec<String> = items
                .iter()
                .filter(|it| !it.item.is_sticky_note())
                .map(|it| it.item.item_id.clone())
                .collect();
            let visible = lib.visible_board_item_refs(&refs, &snapshot.locked_folders);
            items.retain(|it| it.item.is_sticky_note() || visible.contains(&it.item.item_id));
        }
        let missing_refs: Vec<String> = items
            .iter()
            .filter(|it| !it.item.is_sticky_note() && it.media_path.is_none())
            .map(|it| it.item.item_id.clone())
            .collect();
        if !missing_refs.is_empty() {
            let lookups = lib.lookup_board_items_batch(&missing_refs);
            let locked_set: HashSet<FolderId> = snapshot.locked_folders.iter().copied().collect();
            items.retain_mut(|entry| {
                if entry.item.is_sticky_note() {
                    return true;
                }
                if let Some(found) = lookups.get(&entry.item.item_id) {
                    if !locked_set.is_empty()
                        && found.folders.iter().any(|f| locked_set.contains(f))
                    {
                        return false;
                    }
                    if entry.media_path.is_none() {
                        entry.media_path = found.path.clone();
                    }
                    if entry.label.is_empty() || entry.label == entry.item.item_id {
                        entry.label = found.name.clone();
                    }
                }
                true
            });
        }
    }
    items
}

/// Renders all visible, unlocked items in `snapshot` onto an offscreen RGBA canvas buffer.
pub fn composite_board_rgba(snapshot: &BoardExportSnapshot) -> Result<(RgbaImage, usize), String> {
    let mut items = resolve_unlocked_export_items(snapshot);
    if items.is_empty() {
        return Err("No visible items to export on this moodboard.".to_string());
    }
    let raw_items: Vec<BoardItem> = items.iter().map(|e| e.item.clone()).collect();
    let spec = compute_export_canvas(&raw_items)
        .ok_or_else(|| "Moodboard bounds are invalid for export.".to_string())?;

    // Stable sort by z_index ascending so higher z_index cards paint on top.
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[a]
            .item
            .z_index
            .cmp(&items[b].item.z_index)
            .then_with(|| a.cmp(&b))
    });

    let bg = resolve_canvas_bg(snapshot.background_hex.as_deref(), snapshot.dark_theme);
    let mut canvas = RgbaImage::from_pixel(spec.width, spec.height, bg);

    for idx in order {
        let entry = &mut items[idx];
        let card_w = (entry.item.width * spec.scale)
            .round()
            .clamp(1.0, MAX_EXPORT_EDGE_PX as f32) as u32;
        let card_h = (entry.item.height * spec.scale)
            .round()
            .clamp(1.0, MAX_EXPORT_EDGE_PX as f32) as u32;

        let card_img = rasterize_card(entry, card_w, card_h, spec.scale);
        let cx = (entry.item.x + entry.item.width * 0.5 - spec.origin_x) * spec.scale;
        let cy = (entry.item.y + entry.item.height * 0.5 - spec.origin_y) * spec.scale;
        composite_card(
            &mut canvas,
            &card_img,
            cx,
            cy,
            entry.item.rotation_deg,
            entry.item.opacity.clamp(0.0, 1.0),
        );
    }

    Ok((canvas, items.len()))
}

#[inline]
fn to_luma(r: u8, g: u8, b: u8) -> u8 {
    ((u32::from(r) * 54 + u32::from(g) * 183 + u32::from(b) * 19 + 128) >> 8) as u8
}

fn maybe_gray(rgb: (u8, u8, u8), grayscale: bool) -> (u8, u8, u8) {
    if grayscale {
        let l = to_luma(rgb.0, rgb.1, rgb.2);
        (l, l, l)
    } else {
        rgb
    }
}

fn rasterize_card(entry: &BoardExportItem, w: u32, h: u32, scale: f32) -> RgbaImage {
    let item = &entry.item;
    if item.is_sticky_note() {
        return rasterize_sticky_note_card(item, w, h, scale);
    }

    let mut img = entry
        .media_path
        .as_deref()
        .and_then(|path| decode_and_resize_image(path, w, h))
        .unwrap_or_else(|| rasterize_fallback_card(entry, w, h, scale));

    if item.flip_h {
        flip_horizontal_in_place(&mut img);
    }
    if item.grayscale {
        for px in img.pixels_mut() {
            let l = to_luma(px[0], px[1], px[2]);
            px[0] = l;
            px[1] = l;
            px[2] = l;
        }
    }

    if let Some(note) = item.note.as_deref().filter(|n| !n.trim().is_empty()) {
        draw_caption_bar(&mut img, note, scale);
    }

    img
}

fn decode_and_resize_image(path: &Path, w: u32, h: u32) -> Option<RgbaImage> {
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let dyn_img = reader.decode().ok()?;
    let rgba = dyn_img.to_rgba8();
    if rgba.width() == w && rgba.height() == h {
        Some(rgba)
    } else {
        Some(resize(&rgba, w, h, FilterType::Triangle))
    }
}

fn rasterize_fallback_card(entry: &BoardExportItem, w: u32, h: u32, scale: f32) -> RgbaImage {
    let (r, g, b) = entry.swatch;
    let mut img = RgbaImage::from_pixel(w, h, Rgba([r, g, b, 255]));
    draw_border(&mut img, 1, Rgba([255, 255, 255, 48]));
    let text_scale = (scale * 2.0).round().clamp(1.0, 3.0) as u32;
    let pad = (10.0 * scale).round().max(4.0) as i32;
    let label = if entry.label.is_empty() {
        entry.item.item_id.as_str()
    } else {
        entry.label.as_str()
    };
    draw_wrapped_text(
        &mut img,
        label,
        pad,
        pad,
        (w as i32 - 2 * pad).max(1),
        (h as i32 - 2 * pad).max(1),
        text_scale,
        Rgba([255, 255, 255, 235]),
    );
    img
}

fn rasterize_sticky_note_card(item: &BoardItem, w: u32, h: u32, scale: f32) -> RgbaImage {
    let bg_rgb = maybe_gray((254, 243, 199), item.grayscale);
    let header_rgb = maybe_gray((245, 222, 138), item.grayscale);
    let border_rgb = maybe_gray((217, 175, 65), item.grayscale);
    let ink_rgb = maybe_gray((38, 29, 12), item.grayscale);
    let header_ink_rgb = maybe_gray((120, 86, 18), item.grayscale);

    let mut img = RgbaImage::from_pixel(w, h, Rgba([bg_rgb.0, bg_rgb.1, bg_rgb.2, 255]));

    let header_h = (22.0 * scale).round().clamp(0.0, (h / 3) as f32) as u32;
    if header_h >= 6 {
        fill_rect(
            &mut img,
            0,
            0,
            w,
            header_h,
            Rgba([header_rgb.0, header_rgb.1, header_rgb.2, 255]),
        );
        let badge_scale = (scale * 1.2).round().clamp(1.0, 2.0) as u32;
        let pad_x = (8.0 * scale).round().max(3.0) as i32;
        let badge_y = ((header_h as i32 - (7 * badge_scale) as i32) / 2).max(1);
        draw_wrapped_text(
            &mut img,
            "NOTE",
            pad_x,
            badge_y,
            (w as i32 - 2 * pad_x).max(1),
            header_h as i32,
            badge_scale,
            Rgba([header_ink_rgb.0, header_ink_rgb.1, header_ink_rgb.2, 220]),
        );
    }

    let border_px = (1.5 * scale).round().clamp(1.0, 3.0) as u32;
    draw_border(
        &mut img,
        border_px,
        Rgba([border_rgb.0, border_rgb.1, border_rgb.2, 255]),
    );

    if let Some(note) = item.note.as_deref() {
        let pad = (10.0 * scale).round().max(4.0) as i32;
        let top = (header_h as i32) + pad.min(8);
        let text_scale = (scale * 2.0).round().clamp(1.0, 4.0) as u32;
        draw_wrapped_text(
            &mut img,
            note,
            pad,
            top,
            (w as i32 - 2 * pad).max(1),
            (h as i32 - top - pad).max(1),
            text_scale,
            Rgba([ink_rgb.0, ink_rgb.1, ink_rgb.2, 245]),
        );
    }

    if item.flip_h {
        flip_horizontal_in_place(&mut img);
    }
    img
}

fn draw_caption_bar(img: &mut RgbaImage, note: &str, scale: f32) {
    let w = img.width();
    let h = img.height();
    if w < 16 || h < 16 {
        return;
    }
    let text_scale = (scale * 1.5).round().clamp(1.0, 3.0) as u32;
    let margin = (6.0 * scale).round().clamp(2.0, 10.0) as u32;
    let pad_x = (6.0 * scale).round().clamp(3.0, 10.0) as u32;
    let pad_y = (4.0 * scale).round().clamp(2.0, 8.0) as u32;
    let bar_h = (7 * text_scale + 2 * pad_y).min(h.saturating_sub(margin * 2));
    if bar_h < 8 || w <= margin * 2 + 4 {
        return;
    }
    let bar_x = margin;
    let bar_y = h.saturating_sub(margin + bar_h);
    let bar_w = w - 2 * margin;
    fill_rect_blended(img, bar_x, bar_y, bar_w, bar_h, Rgba([12, 13, 16, 188]));
    let single_line: String = note
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    draw_wrapped_text(
        img,
        &single_line,
        (bar_x + pad_x) as i32,
        (bar_y + pad_y) as i32,
        (bar_w.saturating_sub(2 * pad_x)) as i32,
        (7 * text_scale + 1) as i32,
        text_scale,
        Rgba([255, 255, 255, 235]),
    );
}

fn fill_rect(img: &mut RgbaImage, x: u32, y: u32, w: u32, h: u32, color: Rgba<u8>) {
    let x1 = (x + w).min(img.width());
    let y1 = (y + h).min(img.height());
    for py in y..y1 {
        for px in x..x1 {
            img.put_pixel(px, py, color);
        }
    }
}

fn fill_rect_blended(img: &mut RgbaImage, x: u32, y: u32, w: u32, h: u32, color: Rgba<u8>) {
    let x1 = (x + w).min(img.width());
    let y1 = (y + h).min(img.height());
    for py in y..y1 {
        for px in x..x1 {
            let dst = img.get_pixel_mut(px, py);
            *dst = blend_src_over(*dst, color);
        }
    }
}

fn draw_border(img: &mut RgbaImage, thickness: u32, color: Rgba<u8>) {
    let w = img.width();
    let h = img.height();
    let t = thickness.min(w / 2).min(h / 2).max(1);
    fill_rect_blended(img, 0, 0, w, t, color);
    fill_rect_blended(img, 0, h.saturating_sub(t), w, t, color);
    if h > 2 * t {
        fill_rect_blended(img, 0, t, t, h - 2 * t, color);
        fill_rect_blended(img, w.saturating_sub(t), t, t, h - 2 * t, color);
    }
}

#[inline]
fn blend_src_over(dst: Rgba<u8>, src: Rgba<u8>) -> Rgba<u8> {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return dst;
    }
    if sa == 255 {
        return src;
    }
    let da = u32::from(dst[3]);
    let inv_sa = 255 - sa;
    let out_a = sa + ((da * inv_sa + 127) / 255);
    if out_a == 0 {
        return Rgba([0, 0, 0, 0]);
    }
    let blend_c = |sc: u8, dc: u8| -> u8 {
        let num = u32::from(sc) * sa * 255 + u32::from(dc) * da * inv_sa;
        ((num + out_a * 127) / (out_a * 255)).min(255) as u8
    };
    Rgba([
        blend_c(src[0], dst[0]),
        blend_c(src[1], dst[1]),
        blend_c(src[2], dst[2]),
        out_a.min(255) as u8,
    ])
}

/// Composites `card` centered at `(cx, cy)` on `canvas` with clockwise rotation `rotation_deg`
/// and uniform `opacity` in `0.0..=1.0`.
fn composite_card(
    canvas: &mut RgbaImage,
    card: &RgbaImage,
    cx: f32,
    cy: f32,
    rotation_deg: f32,
    opacity: f32,
) {
    if opacity <= 0.0 || card.width() == 0 || card.height() == 0 {
        return;
    }
    let cw = card.width();
    let ch = card.height();
    let canvas_w = canvas.width() as i32;
    let canvas_h = canvas.height() as i32;

    if rotation_deg.rem_euclid(360.0).abs() < 1e-3
        || (360.0 - rotation_deg.rem_euclid(360.0)).abs() < 1e-3
    {
        let x0 = (cx - cw as f32 * 0.5).round() as i32;
        let y0 = (cy - ch as f32 * 0.5).round() as i32;
        let start_x = x0.max(0);
        let start_y = y0.max(0);
        let end_x = (x0 + cw as i32).min(canvas_w);
        let end_y = (y0 + ch as i32).min(canvas_h);
        if start_x >= end_x || start_y >= end_y {
            return;
        }
        let op_u32 = (opacity * 255.0).round() as u32;
        for dy in start_y..end_y {
            let sy = (dy - y0) as u32;
            for dx in start_x..end_x {
                let sx = (dx - x0) as u32;
                let mut src = *card.get_pixel(sx, sy);
                if op_u32 < 255 {
                    src[3] = ((u32::from(src[3]) * op_u32 + 127) / 255) as u8;
                }
                let dst = canvas.get_pixel_mut(dx as u32, dy as u32);
                *dst = blend_src_over(*dst, src);
            }
        }
        return;
    }

    let hw = cw as f32 * 0.5;
    let hh = ch as f32 * 0.5;
    let rad = rotation_deg.to_radians();
    let (sin_f, cos_f) = rad.sin_cos();
    let ex = hw * cos_f.abs() + hh * sin_f.abs();
    let ey = hw * sin_f.abs() + hh * cos_f.abs();

    let min_x = ((cx - ex).floor() as i32).max(0);
    let max_x = ((cx + ex).ceil() as i32).min(canvas_w - 1);
    let min_y = ((cy - ey).floor() as i32).max(0);
    let max_y = ((cy + ey).ceil() as i32).min(canvas_h - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }

    // Inverse rotation (by -rad):
    // local_x =  dx * cos + dy * sin + hw
    // local_y = -dx * sin + dy * cos + hh
    let max_sx = (cw - 1) as f32;
    let max_sy = (ch - 1) as f32;
    for py in min_y..=max_y {
        let dy = py as f32 + 0.5 - cy;
        for px in min_x..=max_x {
            let dx = px as f32 + 0.5 - cx;
            let lx = dx * cos_f + dy * sin_f + hw - 0.5;
            let ly = -dx * sin_f + dy * cos_f + hh - 0.5;
            if lx < -0.5 || ly < -0.5 || lx > max_sx + 0.5 || ly > max_sy + 0.5 {
                continue;
            }
            // Soft edge coverage within 0.5px of card borders for crisp anti-aliased rotation.
            let cov_x = (lx + 0.5).min(max_sx + 0.5 - lx).clamp(0.0, 1.0);
            let cov_y = (ly + 0.5).min(max_sy + 0.5 - ly).clamp(0.0, 1.0);
            let cov = cov_x * cov_y;
            if cov <= 0.0 {
                continue;
            }
            let sample = sample_bilinear(card, lx.clamp(0.0, max_sx), ly.clamp(0.0, max_sy));
            let a = (f32::from(sample[3]) * opacity * cov)
                .round()
                .clamp(0.0, 255.0) as u8;
            if a == 0 {
                continue;
            }
            let src = Rgba([sample[0], sample[1], sample[2], a]);
            let dst = canvas.get_pixel_mut(px as u32, py as u32);
            *dst = blend_src_over(*dst, src);
        }
    }
}

#[inline]
fn sample_bilinear(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(img.width() - 1);
    let y1 = (y0 + 1).min(img.height() - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    let p00 = img.get_pixel(x0, y0);
    let p10 = img.get_pixel(x1, y0);
    let p01 = img.get_pixel(x0, y1);
    let p11 = img.get_pixel(x1, y1);
    let ch = |i: usize| -> u8 {
        (f32::from(p00[i]) * w00
            + f32::from(p10[i]) * w10
            + f32::from(p01[i]) * w01
            + f32::from(p11[i]) * w11)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba([ch(0), ch(1), ch(2), ch(3)])
}

/// Encodes `img` to PNG bytes using the existing `image` crate.
pub fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("encode PNG: {e}"))?;
    Ok(out)
}

/// Encodes `img` as a valid single-page PDF 1.4 document embedding the raster image as a
/// Flate-compressed (`/Filter /FlateDecode`) RGB24 XObject using `flate2`.
pub fn encode_single_page_pdf(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let w = img.width();
    let h = img.height();
    let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in img.pixels() {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(&rgb)
        .map_err(|e| format!("compress PDF image stream: {e}"))?;
    let compressed = z
        .finish()
        .map_err(|e| format!("finalize PDF image stream: {e}"))?;

    // Map 96 DPI pixels to 72 DPI PDF points (0.75 pt/px), keeping exact aspect ratio.
    let page_w = (f64::from(w) * 0.75).max(1.0);
    let page_h = (f64::from(h) * 0.75).max(1.0);
    let content = format!("q\n{page_w:.2} 0 0 {page_h:.2} 0 0 cm\n/Im0 Do\nQ\n");

    let mut pdf = Vec::with_capacity(compressed.len() + 1024);
    // Header with binary marker comment per PDF 1.4 §3.4.1.
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets: Vec<usize> = Vec::with_capacity(5);

    // 1: Catalog
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // 2: Pages
    offsets.push(pdf.len());
    pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    // 3: Page
    offsets.push(pdf.len());
    write!(
        pdf,
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {page_w:.2} {page_h:.2}] /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>\nendobj\n"
    )
    .map_err(|e| format!("write PDF page object: {e}"))?;

    // 4: Image XObject
    offsets.push(pdf.len());
    write!(
        pdf,
        "4 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
        compressed.len()
    )
    .map_err(|e| format!("write PDF image header: {e}"))?;
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");

    // 5: Page content stream
    offsets.push(pdf.len());
    write!(
        pdf,
        "5 0 obj\n<< /Length {} >>\nstream\n{content}endstream\nendobj\n",
        content.len()
    )
    .map_err(|e| format!("write PDF content stream: {e}"))?;

    // Cross-reference table (strictly 20 bytes per entry).
    let xref_offset = pdf.len();
    writeln!(pdf, "xref\n0 {}", offsets.len() + 1)
        .map_err(|e| format!("write PDF xref header: {e}"))?;
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for off in offsets {
        writeln!(pdf, "{off:010} 00000 n ").map_err(|e| format!("write PDF xref entry: {e}"))?;
    }
    write!(
        pdf,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    )
    .map_err(|e| format!("write PDF trailer: {e}"))?;

    Ok(pdf)
}

/// Validates destination safety, renders the moodboard offscreen, encodes PNG or PDF, and writes
/// the output atomically without clobbering unconfirmed paths or writing inside forbidden library
/// directories.
pub fn export_board_to_path(
    snapshot: &BoardExportSnapshot,
    format: BoardExportFormat,
    dest: &Path,
    dest_confirmed: bool,
) -> Result<BoardExportReport, String> {
    let mut target = dest.to_path_buf();
    let mut exact = dest_confirmed;
    let has_expected_ext = target
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(format.extension()));
    if !has_expected_ext {
        let mut name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("moodboard")
            .to_string();
        name.push('.');
        name.push_str(format.extension());
        target.set_file_name(name);
        exact = false;
    }

    if let Some(reason) =
        crate::edit_render::forbidden_destination(&target, &snapshot.forbidden_roots)
    {
        return Err(reason);
    }

    let (canvas, item_count) = composite_board_rgba(snapshot)?;
    let size = (canvas.width(), canvas.height());
    let bytes = match format {
        BoardExportFormat::Png => encode_png(&canvas)?,
        BoardExportFormat::Pdf => encode_single_page_pdf(&canvas)?,
    };

    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !dest_confirmed {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "the export file name is not valid".to_string())?
        .to_string();

    let final_path = if exact {
        let tmp = write_unique(dir, &format!(".{file_name}.part"), &bytes)
            .map_err(|e| format!("write {}: {e}", target.display()))?;
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("save {}: {e}", target.display()));
        }
        target
    } else {
        write_unique(dir, &file_name, &bytes)
            .map_err(|e| format!("save {}: {e}", target.display()))?
    };

    Ok(BoardExportReport {
        format,
        path: final_path,
        size,
        item_count,
    })
}

/// Writes `bytes` to `dir/file_name`, or `dir/stem (2).ext`, `dir/stem (3).ext`, … via
/// `create_new(true)` so an unconfirmed fallback export can never overwrite an existing file.
fn write_unique(dir: &Path, file_name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (file_name, None),
    };
    for attempt in 0u32..10_000 {
        let candidate_name = if attempt == 0 {
            file_name.to_string()
        } else if let Some(e) = ext {
            format!("{stem} ({}).{e}", attempt + 1)
        } else {
            format!("{stem} ({})", attempt + 1)
        };
        let path = dir.join(&candidate_name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&path);
                    return Err(err);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files with the same name",
    ))
}

// ── Self-Contained 5×7 Bitmap Font Rasterizer ──────────────────────────────────────────────

/// Word-wraps `text` into `(max_w, max_h)` and rasterizes crisp scaled 5×7 glyphs onto `img`.
#[allow(clippy::too_many_arguments)]
fn draw_wrapped_text(
    img: &mut RgbaImage,
    text: &str,
    start_x: i32,
    start_y: i32,
    max_w: i32,
    max_h: i32,
    scale: u32,
    color: Rgba<u8>,
) {
    let scale = scale.max(1) as i32;
    let adv_x = 6 * scale;
    let line_h = 9 * scale;
    let max_cols = (max_w / adv_x).max(1) as usize;
    let max_lines = (max_h / line_h).max(1) as usize;

    let mut lines: Vec<String> = Vec::new();
    for raw_line in text.split('\n') {
        let expanded = raw_line.replace('\t', "    ");
        if expanded.trim().is_empty() {
            lines.push(String::new());
            if lines.len() >= max_lines {
                break;
            }
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0usize;
        for word in expanded.split_whitespace() {
            let word_chars: Vec<char> = word.chars().collect();
            if current_len > 0 && current_len + 1 + word_chars.len() <= max_cols {
                current.push(' ');
                current.push_str(word);
                current_len += 1 + word_chars.len();
            } else if current_len == 0 && word_chars.len() <= max_cols {
                current.push_str(word);
                current_len = word_chars.len();
            } else {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    current_len = 0;
                    if lines.len() >= max_lines {
                        break;
                    }
                }
                let mut offset = 0;
                while offset < word_chars.len() {
                    let take = (word_chars.len() - offset).min(max_cols);
                    let chunk: String = word_chars[offset..offset + take].iter().collect();
                    offset += take;
                    if offset < word_chars.len() {
                        lines.push(chunk);
                        if lines.len() >= max_lines {
                            break;
                        }
                    } else {
                        current = chunk;
                        current_len = take;
                    }
                }
                if lines.len() >= max_lines {
                    break;
                }
            }
        }
        if lines.len() < max_lines && !current.is_empty() {
            lines.push(current);
        }
        if lines.len() >= max_lines {
            break;
        }
    }

    for (line_idx, line) in lines.into_iter().take(max_lines).enumerate() {
        let py = start_y + (line_idx as i32) * line_h;
        for (col_idx, ch) in line.chars().take(max_cols).enumerate() {
            let px = start_x + (col_idx as i32) * adv_x;
            draw_glyph(img, ch, px, py, scale, color);
        }
    }
}

fn draw_glyph(img: &mut RgbaImage, ch: char, x: i32, y: i32, scale: i32, color: Rgba<u8>) {
    if ch == ' ' {
        return;
    }
    let rows = glyph_5x7(fold_char(ch));
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    for (r, &bits) in rows.iter().enumerate() {
        for c in 0..5 {
            if (bits & (1 << (4 - c))) == 0 {
                continue;
            }
            for sy in 0..scale {
                let py = y + (r as i32) * scale + sy;
                if py < 0 || py >= ih {
                    continue;
                }
                for sx in 0..scale {
                    let px = x + c * scale + sx;
                    if px < 0 || px >= iw {
                        continue;
                    }
                    let dst = img.get_pixel_mut(px as u32, py as u32);
                    *dst = blend_src_over(*dst, color);
                }
            }
        }
    }
}

/// Folds common Unicode punctuation and Latin-1 diacritics onto printable ASCII; other non-ASCII
/// characters render with a clean fallback glyph (`\u{FFFD}` box).
fn fold_char(ch: char) -> u8 {
    if ch.is_ascii() && (0x20..=0x7E).contains(&(ch as u32)) {
        return ch as u8;
    }
    match ch {
        '\u{2018}' | '\u{2019}' => b'\'',
        '\u{201C}' | '\u{201D}' => b'"',
        '\u{2013}' | '\u{2014}' => b'-',
        '\u{2022}' | '\u{00B7}' => b'*',
        '\u{00C0}'..='\u{00C5}' => b'A',
        '\u{00C7}' => b'C',
        '\u{00C8}'..='\u{00CB}' => b'E',
        '\u{00CC}'..='\u{00CF}' => b'I',
        '\u{00D1}' => b'N',
        '\u{00D2}'..='\u{00D6}' | '\u{00D8}' => b'O',
        '\u{00D9}'..='\u{00DC}' => b'U',
        '\u{00DD}' => b'Y',
        '\u{00E0}'..='\u{00E5}' => b'a',
        '\u{00E7}' => b'c',
        '\u{00E8}'..='\u{00EB}' => b'e',
        '\u{00EC}'..='\u{00EF}' => b'i',
        '\u{00F1}' => b'n',
        '\u{00F2}'..='\u{00F6}' | '\u{00F8}' => b'o',
        '\u{00F9}'..='\u{00FC}' => b'u',
        '\u{00FD}' | '\u{00FF}' => b'y',
        _ => 0x7F, // fallback box glyph
    }
}

/// Standard 5×7 monochrome bitmap font (bit 4 = leftmost pixel, bit 0 = rightmost pixel).
fn glyph_5x7(code: u8) -> [u8; 7] {
    match code {
        b' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        b'"' => [0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        b'$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        b'%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        b'&' => [0x08, 0x14, 0x14, 0x08, 0x15, 0x12, 0x0D],
        b'\'' => [0x04, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        b')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        b'*' => [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
        b'+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
        b'/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        b'0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        b'1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        b'3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        b'4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        b'5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        b'6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        b'7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        b'8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        b'9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        b':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        b';' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x08],
        b'<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        b'=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        b'>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        b'?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        b'@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        b'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        b'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        b'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        b'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        b'[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        b'\\' => [0x10, 0x08, 0x08, 0x04, 0x02, 0x02, 0x01],
        b']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        b'^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        b'`' => [0x08, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00],
        b'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        b'b' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x1E],
        b'c' => [0x00, 0x00, 0x0F, 0x10, 0x10, 0x10, 0x0F],
        b'd' => [0x01, 0x01, 0x0F, 0x11, 0x11, 0x11, 0x0F],
        b'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        b'f' => [0x06, 0x08, 0x1C, 0x08, 0x08, 0x08, 0x08],
        b'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'h' => [0x10, 0x10, 0x1E, 0x11, 0x11, 0x11, 0x11],
        b'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        b'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        b'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        b'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        b'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x15, 0x15],
        b'n' => [0x00, 0x00, 0x1E, 0x11, 0x11, 0x11, 0x11],
        b'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        b'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        b'q' => [0x00, 0x00, 0x0F, 0x11, 0x0F, 0x01, 0x01],
        b'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        b's' => [0x00, 0x00, 0x0F, 0x10, 0x0E, 0x01, 0x1E],
        b't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        b'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        b'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        b'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        b'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        b'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        b'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        b'{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        b'|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        b'~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}
