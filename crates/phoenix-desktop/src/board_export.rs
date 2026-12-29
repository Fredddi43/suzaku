//! Offscreen RGBA moodboard raster compositor and PNG / single-page PDF exporter.
//!
//! Renders visible, unlocked moodboard cards (including standalone sticky notes, image captions,
//! `background_hex`, `flip_h`, `grayscale`, `rotation_deg`, and per-card `opacity`) off the UI
//! thread using the canvas image decoder (`assets::open_board_export_image`), Rune's real font
//! shaping & rasterization (`rune::text::TextSystem` with system/CJK/emoji fallback), and the
//! existing `image` and `flate2` crates. Enforces forbidden-destination checks and cooperative
//! cancellation before touching the filesystem, and caps output dimensions to stay memory-safe on
//! arbitrarily large canvases.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::{FilterType, flip_horizontal_in_place, resize};
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use phoenix_core::FolderId;
use phoenix_core::board::BoardItem;
use rune::TextStyle;
use rune::text::{FontSmoothing, GlyphQuad, RichLayoutOptions, TextSystem, layout_height};

use crate::board::board_item_world_bounds;
use crate::library::LiveLibrary;

/// Maximum pixel width or height of an exported board raster buffer.
pub const MAX_EXPORT_EDGE_PX: u32 = 4096;
/// Maximum total pixel count of an exported board raster buffer (`4096 × 4096` = 64 MiB RGBA).
pub const MAX_EXPORT_PIXELS: u64 = 16_777_216;
/// Target pixels per canvas world unit when the board fits comfortably within the pixel caps,
/// keeping photos and typography crisp instead of blurry 1x thumbnails.
pub const TARGET_EXPORT_SCALE: f32 = 3.0;
/// Outer padding around the board bounding box in world units.
const EXPORT_MARGIN_WORLD: f32 = 32.0;
/// Maximum UTF-8 byte length of the sanitized export filename stem (leaves room for extension,
/// uniqueness suffix ` (9999)`, and `.part` temp suffix within 255-byte filesystem limits).
const MAX_EXPORT_STEM_BYTES: usize = 180;
/// Sticky-note logical font size matching `TYPE_BODY_MEDIUM` on the desktop canvas (13 pt).
const STICKY_NOTE_BASE_PT: f32 = 13.0;
/// Fallback logical font size steps tried when a long sticky note overflows its card height.
const STICKY_NOTE_SHRINK_STEPS_PT: &[f32] = &[13.0, 11.5, 10.0, 9.0, 8.0];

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

/// Error returned by offscreen moodboard export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardExportError {
    /// Export was cancelled due to app lock, folder relock, or library switch.
    Cancelled,
    /// Export failed with a user-facing diagnostic message.
    Failed(String),
}

impl std::fmt::Display for BoardExportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Export cancelled"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// One unlocked (or pending-recheck) board placement handed to the background exporter.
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

/// Computed canvas geometry and scale factor for offscreen rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportCanvasSpec {
    pub origin_x: f32,
    pub origin_y: f32,
    pub scale: f32,
    pub width: u32,
    pub height: u32,
}

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Builds a safe cross-platform default filename (`<board-name>.<ext>`) capped by UTF-8 byte
/// length at a valid character boundary so multi-byte emoji or CJK board names never trigger
/// `ENAMETOOLONG`.
pub fn suggested_board_export_filename(board_name: &str, format: BoardExportFormat) -> String {
    let mut stem = String::with_capacity(board_name.len().min(MAX_EXPORT_STEM_BYTES));
    let mut prev_space = false;
    for ch in board_name.trim().chars() {
        let invalid =
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        if invalid {
            if !prev_space && !stem.is_empty() {
                if stem.len() + 1 > MAX_EXPORT_STEM_BYTES {
                    break;
                }
                stem.push('-');
                prev_space = true;
            }
        } else if ch.is_whitespace() {
            if !prev_space && !stem.is_empty() {
                if stem.len() + 1 > MAX_EXPORT_STEM_BYTES {
                    break;
                }
                stem.push(' ');
                prev_space = true;
            }
        } else {
            if stem.len() + ch.len_utf8() > MAX_EXPORT_STEM_BYTES {
                break;
            }
            stem.push(ch);
            prev_space = false;
        }
    }
    let clean = stem.trim_matches(|c: char| c.is_whitespace() || c == '.' || c == '-');
    let base = if clean.is_empty() { "moodboard" } else { clean };
    format!("{base}.{}", format.extension())
}

/// Computes the offscreen canvas origin, uniform scale factor (targeting [`TARGET_EXPORT_SCALE`]
/// when safe, gracefully scaling down for large boards), and clamped pixel dimensions covering
/// every item in `items` (accounting for item rotation).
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
        .min(TARGET_EXPORT_SCALE);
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

/// Filters out any item belonging to a locked folder (defense in depth on the worker thread,
/// failing closed on SQLite) and resolves missing `media_path` entries for unlocked items when
/// `live_library` is attached.
fn resolve_unlocked_export_items(
    snapshot: &BoardExportSnapshot,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<BoardExportItem>, BoardExportError> {
    if is_cancelled(cancel) {
        return Err(BoardExportError::Cancelled);
    }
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
        if is_cancelled(cancel) {
            return Err(BoardExportError::Cancelled);
        }
        let missing_refs: Vec<String> = items
            .iter()
            .filter(|it| !it.item.is_sticky_note() && it.media_path.is_none())
            .map(|it| it.item.item_id.clone())
            .collect();
        if !missing_refs.is_empty() {
            let lookups = lib.lookup_board_items_batch_with_cache(
                &missing_refs,
                |_| None,
                || is_cancelled(cancel),
            );
            if is_cancelled(cancel) {
                return Err(BoardExportError::Cancelled);
            }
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
    Ok(items)
}

/// Renders all visible, unlocked items in `snapshot` onto an offscreen RGBA canvas buffer,
/// checking `cancel` cooperatively between cards.
pub fn composite_board_rgba(
    snapshot: &BoardExportSnapshot,
    cancel: Option<&AtomicBool>,
) -> Result<(RgbaImage, ExportCanvasSpec, usize), BoardExportError> {
    let mut items = resolve_unlocked_export_items(snapshot, cancel)?;
    if items.is_empty() {
        return Err(BoardExportError::Failed(
            "No visible items to export on this moodboard.".to_string(),
        ));
    }
    let raw_items: Vec<BoardItem> = items.iter().map(|e| e.item.clone()).collect();
    let spec = compute_export_canvas(&raw_items).ok_or_else(|| {
        BoardExportError::Failed("Moodboard bounds are invalid for export.".to_string())
    })?;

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

    // Lazily create a Rune TextSystem only when at least one card needs text rasterization.
    let mut text_sys: Option<TextSystem> = None;

    for idx in order {
        if is_cancelled(cancel) {
            return Err(BoardExportError::Cancelled);
        }
        let entry = &mut items[idx];
        let card_w = (entry.item.width * spec.scale)
            .round()
            .clamp(1.0, MAX_EXPORT_EDGE_PX as f32) as u32;
        let card_h = (entry.item.height * spec.scale)
            .round()
            .clamp(1.0, MAX_EXPORT_EDGE_PX as f32) as u32;

        let card_img = rasterize_card(entry, card_w, card_h, spec.scale, &mut text_sys);
        if is_cancelled(cancel) {
            return Err(BoardExportError::Cancelled);
        }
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

    Ok((canvas, spec, items.len()))
}

fn ensure_text_system(slot: &mut Option<TextSystem>) -> &mut TextSystem {
    slot.get_or_insert_with(|| {
        let mut ts = TextSystem::default();
        // Grayscale coverage masks keep rotated/scaled text clean without LCD subpixel fringing.
        ts.set_font_smoothing(FontSmoothing::Off);
        ts.begin_frame();
        ts
    })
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

fn rasterize_card(
    entry: &BoardExportItem,
    w: u32,
    h: u32,
    scale: f32,
    text_sys: &mut Option<TextSystem>,
) -> RgbaImage {
    let item = &entry.item;
    if item.is_sticky_note() {
        return rasterize_sticky_note_card(item, w, h, scale, text_sys);
    }

    let decoded = entry
        .media_path
        .as_deref()
        .and_then(|path| decode_and_resize_image(path, w, h));

    let mut img = if let Some(mut img) = decoded {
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
        img
    } else {
        // Fallback placeholder labels stay readable and are never mirrored horizontally (matching
        // the desktop canvas).
        rasterize_fallback_card(entry, w, h, scale, text_sys)
    };

    if let Some(note) = item.note.as_deref().filter(|n| !n.trim().is_empty()) {
        draw_caption_bar(&mut img, note, scale, item.grayscale, text_sys);
    }

    img
}

/// Decodes a board card image using the exact same canvas decoder (`assets::open_board_export_image`)
/// so EXIF orientation, HEIC/AVIF/RAW/PSD/SVG, corrupt Eagle thumbnail fallback, allocation caps,
/// and panic guards all match desktop rendering.
fn decode_and_resize_image(path: &Path, w: u32, h: u32) -> Option<RgbaImage> {
    let dyn_img = crate::assets::open_board_export_image(path)?;
    let rgba = dyn_img.to_rgba8();
    if rgba.width() == w && rgba.height() == h {
        Some(rgba)
    } else {
        Some(resize(&rgba, w, h, FilterType::Triangle))
    }
}

fn rasterize_fallback_card(
    entry: &BoardExportItem,
    w: u32,
    h: u32,
    scale: f32,
    text_sys: &mut Option<TextSystem>,
) -> RgbaImage {
    let (r, g, b) = maybe_gray(entry.swatch, entry.item.grayscale);
    let mut img = RgbaImage::from_pixel(w, h, Rgba([r, g, b, 255]));
    draw_border(&mut img, 1, Rgba([255, 255, 255, 48]));
    let pad = (10.0 * scale).round().max(4.0);
    let label = if entry.label.is_empty() {
        entry.item.item_id.as_str()
    } else {
        entry.label.as_str()
    };
    let ts = ensure_text_system(text_sys);
    draw_fitted_text(
        ts,
        &mut img,
        label,
        &[13.0, 11.0, 9.5, 8.0],
        500.0,
        scale,
        pad,
        pad,
        (w as f32 - 2.0 * pad).max(4.0),
        (h as f32 - 2.0 * pad).max(4.0),
        Rgba([255, 255, 255, 235]),
        entry.item.grayscale,
    );
    img
}

fn rasterize_sticky_note_card(
    item: &BoardItem,
    w: u32,
    h: u32,
    scale: f32,
    text_sys: &mut Option<TextSystem>,
) -> RgbaImage {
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
        let pad_x = (8.0 * scale).round().max(3.0);
        let badge_pt = 10.5_f32;
        let badge_y = ((header_h as f32 - badge_pt * scale * 1.2) * 0.5).max(1.0);
        let ts = ensure_text_system(text_sys);
        draw_fitted_text(
            ts,
            &mut img,
            "NOTE",
            &[badge_pt, 8.5],
            600.0,
            scale,
            pad_x,
            badge_y,
            (w as f32 - 2.0 * pad_x).max(4.0),
            (header_h as f32 - badge_y).max(4.0),
            Rgba([header_ink_rgb.0, header_ink_rgb.1, header_ink_rgb.2, 220]),
            item.grayscale,
        );
    }

    let border_px = (1.5 * scale).round().clamp(1.0, 3.0) as u32;
    draw_border(
        &mut img,
        border_px,
        Rgba([border_rgb.0, border_rgb.1, border_rgb.2, 255]),
    );

    if let Some(note) = item.note.as_deref().filter(|n| !n.trim().is_empty()) {
        let pad = (10.0 * scale).round().max(4.0);
        let top = header_h as f32 + pad;
        let avail_w = (w as f32 - 2.0 * pad).max(4.0);
        let avail_h = (h as f32 - top - pad).max(4.0);
        let ts = ensure_text_system(text_sys);
        draw_fitted_text(
            ts,
            &mut img,
            note,
            STICKY_NOTE_SHRINK_STEPS_PT,
            500.0,
            scale,
            pad,
            top,
            avail_w,
            avail_h,
            Rgba([ink_rgb.0, ink_rgb.1, ink_rgb.2, 245]),
            item.grayscale,
        );
    }

    // Sticky-note text stays upright and unmirrored even if `flip_h` is set (matches desktop UI).
    img
}

fn draw_caption_bar(
    img: &mut RgbaImage,
    note: &str,
    scale: f32,
    grayscale: bool,
    text_sys: &mut Option<TextSystem>,
) {
    let w = img.width();
    let h = img.height();
    if w < 16 || h < 16 {
        return;
    }
    let margin = (6.0 * scale).round().clamp(2.0, 18.0) as u32;
    let pad_x = (6.0 * scale).round().clamp(3.0, 18.0) as u32;
    let pad_y = (3.0 * scale).round().clamp(2.0, 10.0) as u32;
    let font_pt = 11.0_f32;
    let line_px = (font_pt * 1.35 * scale).ceil() as u32;
    let bar_h = (line_px + 2 * pad_y).min(h.saturating_sub(margin * 2));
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
    let avail_w = bar_w.saturating_sub(2 * pad_x) as f32;
    let avail_h = bar_h.saturating_sub(2 * pad_y).max(4) as f32;
    if avail_w < 4.0 {
        return;
    }
    let ts = ensure_text_system(text_sys);
    draw_fitted_text(
        ts,
        img,
        &single_line,
        &[font_pt, 9.5, 8.0],
        400.0,
        scale,
        (bar_x + pad_x) as f32,
        (bar_y + pad_y) as f32,
        avail_w,
        avail_h,
        Rgba([255, 255, 255, 235]),
        grayscale,
    );
}

/// Fitted text result returned by [`fit_text_with_ellipsis`]: the selected font size (pt) and
/// the text to render (either the original text or an ellipsized prefix ending in `…`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FittedText {
    pub font_pt: f32,
    pub text: String,
    pub ellipsized: bool,
}

/// Selects the largest font size in `size_steps_pt` whose wrapped layout fits inside
/// `(max_w_px, max_h_px)`. If even the smallest size overflows `max_h_px`, binary-searches the
/// longest UTF-8 character prefix that fits with a trailing `…` ellipsis.
pub(crate) fn fit_text_with_ellipsis(
    ts: &mut TextSystem,
    text: &str,
    size_steps_pt: &[f32],
    weight: f32,
    scale: f32,
    max_w_px: f32,
    max_h_px: f32,
) -> FittedText {
    let steps = if size_steps_pt.is_empty() {
        &[STICKY_NOTE_BASE_PT][..]
    } else {
        size_steps_pt
    };
    let opts = RichLayoutOptions::new().wrap_anywhere();
    let max_w = max_w_px.max(4.0);
    let max_h = max_h_px.max(4.0);

    for &pt in steps {
        let style = TextStyle::new(pt, weight);
        let layout = ts.layout_rich_with(text, &[], style, scale, Some(max_w), opts);
        let h = layout_height(&layout, style, scale);
        if h <= max_h + 0.5 {
            return FittedText {
                font_pt: pt,
                text: text.to_string(),
                ellipsized: false,
            };
        }
    }

    let min_pt = *steps.last().unwrap_or(&8.0);
    let style = TextStyle::new(min_pt, weight);
    let char_boundaries: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();

    let mut lo = 0usize;
    let mut hi = char_boundaries.len().saturating_sub(1);
    let mut best = 0usize;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let cut = char_boundaries[mid];
        let trimmed = text[..cut].trim_end();
        let candidate = if trimmed.is_empty() {
            "…".to_string()
        } else {
            format!("{trimmed}…")
        };
        let layout = ts.layout_rich_with(&candidate, &[], style, scale, Some(max_w), opts);
        let h = layout_height(&layout, style, scale);
        if h <= max_h + 0.5 {
            best = mid;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }

    let cut = char_boundaries[best];
    let trimmed = text[..cut].trim_end();
    let final_text = if trimmed.is_empty() {
        "…".to_string()
    } else {
        format!("{trimmed}…")
    };
    FittedText {
        font_pt: min_pt,
        text: final_text,
        ellipsized: true,
    }
}

/// Shapes, wraps, shrinks/ellipsizes, and rasterizes real Unicode/CJK/emoji text onto `img`
/// using Rune's [`TextSystem`] (Parley + Fontique + Skrifa/Zeno/platform glyph masks).
#[allow(clippy::too_many_arguments)]
fn draw_fitted_text(
    ts: &mut TextSystem,
    img: &mut RgbaImage,
    text: &str,
    size_steps_pt: &[f32],
    weight: f32,
    scale: f32,
    start_x: f32,
    start_y: f32,
    max_w_px: f32,
    max_h_px: f32,
    color: Rgba<u8>,
    grayscale: bool,
) {
    if text.trim().is_empty() || max_w_px < 2.0 || max_h_px < 2.0 {
        return;
    }
    let fitted = fit_text_with_ellipsis(ts, text, size_steps_pt, weight, scale, max_w_px, max_h_px);
    let style = TextStyle::new(fitted.font_pt, weight);
    let opts = RichLayoutOptions::new().wrap_anywhere();
    let layout = ts.layout_rich_with(&fitted.text, &[], style, scale, Some(max_w_px), opts);
    let mut quads: Vec<GlyphQuad> = Vec::new();
    ts.glyphs_for_layout(&layout, scale, [start_x, start_y], false, &mut quads);

    let clip_x0 = start_x.floor().max(0.0) as i32;
    let clip_y0 = start_y.floor().max(0.0) as i32;
    let clip_x1 = (start_x + max_w_px).ceil().min(img.width() as f32) as i32;
    let clip_y1 = (start_y + max_h_px).ceil().min(img.height() as f32) as i32;
    if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
        return;
    }

    let mut mask_buf: Vec<u8> = Vec::new();
    for quad in &quads {
        let qx = quad.rect[0].round() as i32;
        let qy = quad.rect[1].round() as i32;
        let qw = quad.rect[2].round().max(0.0) as u32;
        let qh = quad.rect[3].round().max(0.0) as u32;
        if qw == 0 || qh == 0 {
            continue;
        }

        if quad.color != 0 {
            if let Some(pixels) = ts.color_glyph_opt(quad.color) {
                let (pw, ph) = pixels.size();
                if pw > 0 && ph > 0 {
                    let raw = pixels.rgba();
                    blit_color_glyph(
                        img,
                        &raw,
                        pw,
                        ph,
                        qx,
                        qy,
                        qw,
                        qh,
                        [clip_x0, clip_y0, clip_x1, clip_y1],
                        color[3],
                        grayscale,
                    );
                }
            }
            continue;
        }

        if let Some((mw, mh)) = ts.atlas.copy_glyph_mask(quad, &mut mask_buf) {
            for my in 0..mh {
                let py = qy + my as i32;
                if py < clip_y0 || py >= clip_y1 {
                    continue;
                }
                let row_off = (my as usize) * (mw as usize);
                for mx in 0..mw {
                    let px = qx + mx as i32;
                    if px < clip_x0 || px >= clip_x1 {
                        continue;
                    }
                    let cov = mask_buf[row_off + mx as usize];
                    if cov == 0 {
                        continue;
                    }
                    let a = ((u32::from(color[3]) * u32::from(cov) + 127) / 255) as u8;
                    if a == 0 {
                        continue;
                    }
                    let dst = img.get_pixel_mut(px as u32, py as u32);
                    *dst = blend_src_over(*dst, Rgba([color[0], color[1], color[2], a]));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_color_glyph(
    img: &mut RgbaImage,
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    clip: [i32; 4],
    alpha_mul: u8,
    grayscale: bool,
) {
    let [cx0, cy0, cx1, cy1] = clip;
    for dy in 0..dst_h {
        let py = dst_y + dy as i32;
        if py < cy0 || py >= cy1 {
            continue;
        }
        let sy = ((u64::from(dy) * u64::from(src_h)) / u64::from(dst_h)).min(u64::from(src_h - 1))
            as usize;
        for dx in 0..dst_w {
            let px = dst_x + dx as i32;
            if px < cx0 || px >= cx1 {
                continue;
            }
            let sx = ((u64::from(dx) * u64::from(src_w)) / u64::from(dst_w))
                .min(u64::from(src_w - 1)) as usize;
            let idx = (sy * (src_w as usize) + sx) * 4;
            if idx + 3 >= src_rgba.len() {
                continue;
            }
            let a = ((u32::from(src_rgba[idx + 3]) * u32::from(alpha_mul) + 127) / 255) as u8;
            if a == 0 {
                continue;
            }
            let (r, g, b) = maybe_gray(
                (src_rgba[idx], src_rgba[idx + 1], src_rgba[idx + 2]),
                grayscale,
            );
            let dst = img.get_pixel_mut(px as u32, py as u32);
            *dst = blend_src_over(*dst, Rgba([r, g, b, a]));
        }
    }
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
/// Flate-compressed (`/Filter /FlateDecode`) RGB24 XObject using `flate2`. Physical page size in
/// PDF points scales by `scale` so high-DPI upscaled exports embed crisply without bloating page
/// dimensions.
pub fn encode_single_page_pdf(img: &RgbaImage, scale: f32) -> Result<Vec<u8>, String> {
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

    // Map logical canvas world units (96 DPI) to 72 DPI PDF points (0.75 pt / world unit),
    // clamped safely within PDF 1.4's 14400 pt user-space limit.
    let eff_scale = f64::from(scale.max(1e-4));
    let raw_page_w = (f64::from(w) / eff_scale * 0.75).max(1.0);
    let raw_page_h = (f64::from(h) / eff_scale * 0.75).max(1.0);
    let page_clamp = (14_000.0 / raw_page_w).min(14_000.0 / raw_page_h).min(1.0);
    let page_w = (raw_page_w * page_clamp).max(1.0);
    let page_h = (raw_page_h * page_clamp).max(1.0);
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
/// directories. Checks `cancel` cooperatively per card, before encoding, and immediately before
/// the final rename (removing any `.part` temp file if cancelled).
pub fn export_board_to_path_cancellable(
    snapshot: &BoardExportSnapshot,
    format: BoardExportFormat,
    dest: &Path,
    dest_confirmed: bool,
    cancel: Option<&AtomicBool>,
) -> Result<BoardExportReport, BoardExportError> {
    if is_cancelled(cancel) {
        return Err(BoardExportError::Cancelled);
    }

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
        return Err(BoardExportError::Failed(reason));
    }

    let (canvas, spec, item_count) = composite_board_rgba(snapshot, cancel)?;
    if is_cancelled(cancel) {
        return Err(BoardExportError::Cancelled);
    }
    let size = (canvas.width(), canvas.height());
    let bytes = match format {
        BoardExportFormat::Png => encode_png(&canvas).map_err(BoardExportError::Failed)?,
        BoardExportFormat::Pdf => {
            encode_single_page_pdf(&canvas, spec.scale).map_err(BoardExportError::Failed)?
        }
    };
    if is_cancelled(cancel) {
        return Err(BoardExportError::Cancelled);
    }

    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !dest_confirmed {
        fs::create_dir_all(dir)
            .map_err(|e| BoardExportError::Failed(format!("create {}: {e}", dir.display())))?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| BoardExportError::Failed("the export file name is not valid".to_string()))?
        .to_string();

    let final_path = if exact {
        let tmp = write_unique(dir, &format!(".{file_name}.part"), &bytes)
            .map_err(|e| BoardExportError::Failed(format!("write {}: {e}", target.display())))?;
        if is_cancelled(cancel) {
            let _ = fs::remove_file(&tmp);
            return Err(BoardExportError::Cancelled);
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(BoardExportError::Failed(format!(
                "save {}: {e}",
                target.display()
            )));
        }
        target
    } else {
        if is_cancelled(cancel) {
            return Err(BoardExportError::Cancelled);
        }
        let tmp = write_unique(dir, &format!(".{file_name}.part"), &bytes)
            .map_err(|e| BoardExportError::Failed(format!("write {}: {e}", target.display())))?;
        if is_cancelled(cancel) {
            let _ = fs::remove_file(&tmp);
            return Err(BoardExportError::Cancelled);
        }
        move_unique(dir, &file_name, &tmp).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            BoardExportError::Failed(format!("save {}: {e}", target.display()))
        })?
    };

    Ok(BoardExportReport {
        format,
        path: final_path,
        size,
        item_count,
    })
}

/// Convenience wrapper without an external cancellation flag.
#[cfg_attr(not(test), allow(dead_code))]
pub fn export_board_to_path(
    snapshot: &BoardExportSnapshot,
    format: BoardExportFormat,
    dest: &Path,
    dest_confirmed: bool,
) -> Result<BoardExportReport, BoardExportError> {
    export_board_to_path_cancellable(snapshot, format, dest, dest_confirmed, None)
}

/// Writes `bytes` to `dir/file_name`, or `dir/stem (2).ext`, `dir/stem (3).ext`, … via
/// `create_new(true)` so a temp file or unconfirmed fallback export never overwrites an existing
/// file.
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

/// Atomically publishes an already-synced `.part` file to a unique non-existing path in `dir`.
fn move_unique(dir: &Path, file_name: &str, tmp: &Path) -> io::Result<PathBuf> {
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
        match fs::hard_link(tmp, &path) {
            Ok(()) => {
                let _ = fs::remove_file(tmp);
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // Filesystems without hard-link support (e.g. FAT/exFAT): check existence and
                // rename if free.
                if path.exists() {
                    continue;
                }
                fs::rename(tmp, &path)?;
                return Ok(path);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files with the same name",
    ))
}
