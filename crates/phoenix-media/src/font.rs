//! Bounded, pure-Rust font specimen preview renderer for `.ttf`, `.otf`, `.woff`, `.woff2`, and
//! `.ttc` font assets (`ttf-parser` + `ab_glyph_rasterizer` + `wuff`).
//!
//! Security & resource limits:
//! - Caps raw input file size at [`MAX_FONT_FILE_BYTES`] (32 MiB) and reconstructed SFNT payload
//!   at [`MAX_FONT_DECOMPRESSED_BYTES`] (64 MiB).
//! - WOFF 1.0 (zlib) and WOFF 2.0 (Brotli) decompression both use strictly bounded custom readers
//!   so zip/brotli bombs fail immediately without unbounded allocations.
//! - Caps outline commands per glyph and total rendered characters per specimen, wrapped in
//!   `catch_unwind` so malformed/adversarial fonts degrade cleanly to `None` with zero panics.
//! - Parses and renders on a short-lived thread with a [`FONT_TIME_LIMIT`]: nested composite glyphs
//!   or CFF subroutines can ask for exponential work that `ttf-parser` itself does not limit.

use std::borrow::Cow;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ab_glyph_rasterizer::{Point, Rasterizer};
use image::{DynamicImage, Rgb, RgbImage};
use phoenix_core::ingest::{FONT_EXTENSIONS, is_font_ext as core_is_font_ext};
use ttf_parser::{Face, GlyphId, OutlineBuilder, PlatformId, name_id};

/// Maximum font file size read from disk or memory (32 MiB).
pub const MAX_FONT_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum decompressed SFNT (TTF/OTF/TTC) size accepted after WOFF/WOFF2 unpacking (64 MiB).
pub const MAX_FONT_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Maximum SFNT/WOFF table count accepted.
const MAX_FONT_TABLES: usize = 256;
/// Default specimen longest edge for high-resolution viewer previews.
pub const DEFAULT_FONT_MAX_EDGE: u32 = 1024;
/// Default specimen longest edge for grid / daemon thumbnails.
pub const FONT_THUMB_MAX_EDGE: u32 = 512;
/// Maximum Unicode scalar values accepted from a user-supplied custom sample string.
const MAX_SAMPLE_CHARS: usize = 160;
/// Maximum outline builder segments processed for a single glyph (guards against curve bombs).
const MAX_OUTLINE_VERBS_PER_GLYPH: usize = 32_768;

/// Longest a caller waits for one font to be parsed and rendered. Real fonts take milliseconds.
const FONT_TIME_LIMIT: Duration = Duration::from_secs(10);
/// Font threads that may run at once, stuck ones included, so crafted files cannot occupy more
/// than this many cores.
const MAX_FONT_THREADS: usize = 8;
static FONT_THREADS: AtomicUsize = AtomicUsize::new(0);
/// Digests of fonts that ran into the time limit. They are refused from then on, so opening one
/// bad file again and again cannot use up [`MAX_FONT_THREADS`].
static TIMED_OUT_FONTS: Mutex<Vec<[u8; 32]>> = Mutex::new(Vec::new());
const MAX_TIMED_OUT_FONTS: usize = 1024;
/// Unicode ranges sampled for a representative glyph: the BMP, emoji and the first private plane
/// (icon fonts). Fonts with glyphs elsewhere are sampled by glyph id.
const SAMPLE_RANGES: [std::ops::RangeInclusive<u32>; 3] =
    [0x21..=0xFFFF, 0x1F000..=0x1FAFF, 0xF0000..=0xF2FFF];

thread_local! {
    /// When the current font thread must give up; unset outside [`run_with_time_limit`].
    static FONT_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Unwinds out of the font parser once the current font thread is past its deadline. The unwind is
/// caught in [`run_with_time_limit`] and, unlike a panic, never reaches the panic hook.
fn check_font_deadline() {
    if FONT_DEADLINE
        .get()
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        std::panic::resume_unwind(Box::new("font time limit"));
    }
}

/// One of the [`MAX_FONT_THREADS`] slots, held by a font thread until it really ends.
struct FontThreadSlot;

impl FontThreadSlot {
    /// Waits for a free slot, at most as long as one font may take.
    fn acquire(limit: Duration) -> Option<Self> {
        let deadline = Instant::now() + limit;
        loop {
            if FONT_THREADS.fetch_add(1, Ordering::AcqRel) < MAX_FONT_THREADS {
                return Some(Self);
            }
            FONT_THREADS.fetch_sub(1, Ordering::AcqRel);
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for FontThreadSlot {
    fn drop(&mut self) {
        FONT_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs `work` on `bytes` on its own thread and waits at most `limit` for it. Work that reaches
/// [`check_font_deadline`] stops itself; work stuck inside the parser is left behind and keeps its
/// slot until it ends.
fn run_with_time_limit<T: Send + 'static>(
    bytes: Vec<u8>,
    limit: Duration,
    work: impl FnOnce(&[u8]) -> Option<T> + Send + 'static,
) -> Option<T> {
    let digest = *blake3::hash(&bytes).as_bytes();
    let timed_out = || TIMED_OUT_FONTS.lock().unwrap_or_else(|e| e.into_inner());
    if timed_out().contains(&digest) {
        return None;
    }
    let slot = FontThreadSlot::acquire(limit)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let started = Instant::now();
    std::thread::Builder::new()
        .name("font-preview".into())
        .spawn(move || {
            let _slot = slot;
            FONT_DEADLINE.set(Some(started + limit));
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || work(&bytes)));
            let _ = tx.send(out.ok().flatten());
        })
        .ok()?;
    // A little slack lets work that checks its deadline stop by itself first.
    let out = rx
        .recv_timeout(limit + Duration::from_millis(250))
        .ok()
        .flatten();
    if out.is_none() && started.elapsed() >= limit {
        let mut fonts = timed_out();
        if fonts.len() >= MAX_TIMED_OUT_FONTS {
            fonts.remove(0);
        }
        fonts.push(digest);
    }
    out
}

/// Normalized font extensions supported by the specimen renderer.
pub const SUPPORTED_FONT_EXTENSIONS: &[&str] = FONT_EXTENSIONS;

/// Extracted font face metadata for viewer subtitles and specimen headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontMetadata {
    pub family: Option<String>,
    pub subfamily: Option<String>,
    pub full_name: Option<String>,
    pub glyph_count: u16,
    pub face_count: u32,
    pub format: &'static str,
    pub is_variable: bool,
    pub is_monospaced: bool,
}

impl FontMetadata {
    /// Human-readable display title (family name, else full name, else `"Font"`).
    pub fn display_title(&self) -> &str {
        self.family
            .as_deref()
            .or(self.full_name.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Font")
    }
}

/// Returns `true` when `ext` (with or without leading dot, ASCII case-insensitive) is a font
/// extension (`.ttf`, `.otf`, `.woff`, `.woff2`, `.ttc`).
pub fn is_font_ext(ext: &str) -> bool {
    core_is_font_ext(ext)
}

/// Returns `true` when `path` has a supported font extension.
pub fn is_font_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_font_ext)
}

/// Sniffs whether `bytes` begins with a TTF, OTF, TTC, WOFF 1.0, or WOFF 2.0 header signature.
pub fn looks_like_font_bytes(bytes: &[u8]) -> bool {
    font_format_magic(bytes).is_some()
}

fn font_format_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    match &bytes[0..4] {
        [0x00, 0x01, 0x00, 0x00] | b"true" => Some("TTF"),
        b"OTTO" => Some("OTF"),
        b"ttcf" => Some("TTC"),
        b"wOFF" => Some("WOFF"),
        b"wOF2" => Some("WOFF2"),
        _ => None,
    }
}

/// Reads a bounded font file from disk.
fn read_font_file(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() < 12 || meta.len() > MAX_FONT_FILE_BYTES {
        return None;
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(2 * 1024 * 1024));
    file.take(MAX_FONT_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if (data.len() as u64) > MAX_FONT_FILE_BYTES {
        return None;
    }
    Some(data)
}

/// Decompresses WOFF 1.0 / WOFF 2.0 into raw SFNT bytes with strict size bounds, or borrows raw
/// TTF/OTF/TTC bytes directly.
pub fn unpack_font_bytes(bytes: &[u8]) -> Option<(Cow<'_, [u8]>, &'static str)> {
    if bytes.len() < 12 || (bytes.len() as u64) > MAX_FONT_FILE_BYTES {
        return None;
    }
    let format = font_format_magic(bytes)?;
    match format {
        "TTF" | "OTF" | "TTC" => Some((Cow::Borrowed(bytes), format)),
        "WOFF" => decompress_woff1_bounded(bytes).map(|sfnt| (Cow::Owned(sfnt), format)),
        "WOFF2" => decompress_woff2_bounded(bytes).map(|sfnt| (Cow::Owned(sfnt), format)),
        _ => None,
    }
}

fn decompress_woff1_bounded(bytes: &[u8]) -> Option<Vec<u8>> {
    // WOFF 1.0 header is 44 bytes; each table directory entry is 20 bytes.
    if bytes.len() < 44 || &bytes[0..4] != b"wOFF" {
        return None;
    }
    let declared_len = u32::from_be_bytes(bytes[8..12].try_into().ok()?) as usize;
    let num_tables = u16::from_be_bytes(bytes[12..14].try_into().ok()?) as usize;
    let total_sfnt_size = u32::from_be_bytes(bytes[16..20].try_into().ok()?) as usize;
    if declared_len > bytes.len()
        || num_tables == 0
        || num_tables > MAX_FONT_TABLES
        || !(12..=MAX_FONT_DECOMPRESSED_BYTES).contains(&total_sfnt_size)
    {
        return None;
    }
    let dir_end = 44usize.checked_add(num_tables.checked_mul(20)?)?;
    if dir_end > bytes.len() {
        return None;
    }
    let mut sum_orig = 0usize;
    for i in 0..num_tables {
        let base = 44 + i * 20;
        let offset = u32::from_be_bytes(bytes[base + 4..base + 8].try_into().ok()?) as usize;
        let comp_len = u32::from_be_bytes(bytes[base + 8..base + 12].try_into().ok()?) as usize;
        let orig_len = u32::from_be_bytes(bytes[base + 12..base + 16].try_into().ok()?) as usize;
        if comp_len > orig_len || offset.checked_add(comp_len)? > bytes.len() {
            return None;
        }
        sum_orig = sum_orig.checked_add(orig_len)?;
        if sum_orig > MAX_FONT_DECOMPRESSED_BYTES {
            return None;
        }
    }

    let mut remaining_budget = MAX_FONT_DECOMPRESSED_BYTES;
    let mut decompress_z =
        |compressed: &[u8], size_hint: usize| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            if size_hint > remaining_budget {
                return Err("woff1 table exceeds decompression budget".into());
            }
            let mut out = Vec::with_capacity(size_hint.min(256 * 1024));
            flate2::read::ZlibDecoder::new(compressed)
                .take(size_hint as u64 + 1)
                .read_to_end(&mut out)?;
            if out.len() != size_hint {
                return Err("woff1 table size mismatch".into());
            }
            remaining_budget = remaining_budget.saturating_sub(out.len());
            Ok(out)
        };

    let sfnt = wuff::decompress_woff1_with_custom_z(bytes, &mut decompress_z).ok()?;
    if sfnt.len() < 12 || sfnt.len() > MAX_FONT_DECOMPRESSED_BYTES {
        return None;
    }
    Some(sfnt)
}

fn decompress_woff2_bounded(bytes: &[u8]) -> Option<Vec<u8>> {
    // WOFF 2.0 header is 48 bytes.
    if bytes.len() < 48 || &bytes[0..4] != b"wOF2" {
        return None;
    }
    let declared_len = u32::from_be_bytes(bytes[8..12].try_into().ok()?) as usize;
    let num_tables = u16::from_be_bytes(bytes[12..14].try_into().ok()?) as usize;
    let total_sfnt_size = u32::from_be_bytes(bytes[16..20].try_into().ok()?) as usize;
    let total_compressed_size = u32::from_be_bytes(bytes[20..24].try_into().ok()?) as usize;
    if declared_len > bytes.len()
        || num_tables == 0
        || num_tables > MAX_FONT_TABLES
        || !(12..=MAX_FONT_DECOMPRESSED_BYTES).contains(&total_sfnt_size)
        || total_compressed_size > bytes.len()
    {
        return None;
    }

    let mut decompress_brotli =
        |compressed: &[u8], size_hint: usize| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            if size_hint > MAX_FONT_DECOMPRESSED_BYTES {
                return Err("woff2 payload exceeds decompression budget".into());
            }
            let mut out = Vec::with_capacity(size_hint.min(256 * 1024));
            brotli_decompressor::Decompressor::new(compressed, 4096)
                .take(size_hint as u64 + 1)
                .read_to_end(&mut out)?;
            if out.len() != size_hint {
                return Err("woff2 decompressed size mismatch".into());
            }
            Ok(out)
        };

    let sfnt = wuff::decompress_woff2_with_custom_brotli(bytes, &mut decompress_brotli).ok()?;
    if sfnt.len() < 12 || sfnt.len() > MAX_FONT_DECOMPRESSED_BYTES {
        return None;
    }
    Some(sfnt)
}

/// Inspects font metadata from raw bytes without rendering pixels.
pub fn inspect_font_bytes(bytes: &[u8]) -> Option<FontMetadata> {
    if !looks_like_font_bytes(bytes) || bytes.len() as u64 > MAX_FONT_FILE_BYTES {
        return None;
    }
    inspect_font_vec(bytes.to_vec())
}

fn inspect_font_vec(bytes: Vec<u8>) -> Option<FontMetadata> {
    run_with_time_limit(bytes, FONT_TIME_LIMIT, |bytes| {
        let (sfnt, format) = unpack_font_bytes(bytes)?;
        let face_count = ttf_parser::fonts_in_collection(&sfnt).unwrap_or(1);
        let face = Face::parse(&sfnt, 0).ok()?;
        Some(extract_metadata(&face, format, face_count))
    })
}

/// Inspects font metadata from a file on disk without rendering pixels.
pub fn inspect_font_file(path: &Path) -> Option<FontMetadata> {
    inspect_font_vec(read_font_file(path)?)
}

fn extract_metadata(face: &Face<'_>, format: &'static str, face_count: u32) -> FontMetadata {
    let pick_name = |ids: &[u16]| -> Option<String> {
        for &target_id in ids {
            let mut best: Option<(u8, String)> = None;
            for record in face.names() {
                if record.name_id != target_id {
                    continue;
                }
                let Some(text) = record.to_string() else {
                    continue;
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let score = match (record.platform_id, record.language_id) {
                    (PlatformId::Windows, 0x0409) => 3,
                    (PlatformId::Unicode, _) => 2,
                    (PlatformId::Macintosh, 0) => 1,
                    _ => 0,
                };
                if best
                    .as_ref()
                    .is_none_or(|(best_score, _)| score > *best_score)
                {
                    best = Some((score, trimmed.chars().take(80).collect()));
                }
            }
            if let Some((_, value)) = best {
                return Some(value);
            }
        }
        None
    };

    FontMetadata {
        family: pick_name(&[name_id::TYPOGRAPHIC_FAMILY, name_id::FAMILY]),
        subfamily: pick_name(&[name_id::TYPOGRAPHIC_SUBFAMILY, name_id::SUBFAMILY]),
        full_name: pick_name(&[name_id::FULL_NAME, name_id::POST_SCRIPT_NAME]),
        glyph_count: face.number_of_glyphs(),
        face_count: face_count.max(1),
        format,
        is_variable: face.is_variable(),
        is_monospaced: face.is_monospaced(),
    }
}

/// Renders a high-contrast typographic specimen card from raw font bytes (`.ttf`, `.otf`,
/// `.woff`, `.woff2`, `.ttc`). `max_edge` controls the longest edge (clamped to `64..=2048`).
/// When `sample_text` is non-empty, renders the caller's custom phrase prominently at multiple
/// sizes; otherwise renders a standard specimen sheet.
pub fn render_font_specimen_bytes(
    bytes: &[u8],
    max_edge: u32,
    sample_text: Option<&str>,
) -> Option<DynamicImage> {
    if !looks_like_font_bytes(bytes) || bytes.len() as u64 > MAX_FONT_FILE_BYTES {
        return None;
    }
    render_font_specimen_vec(bytes.to_vec(), max_edge, sample_text, FONT_TIME_LIMIT)
}

fn render_font_specimen_vec(
    bytes: Vec<u8>,
    max_edge: u32,
    sample_text: Option<&str>,
    limit: Duration,
) -> Option<DynamicImage> {
    let sample_text = sample_text.map(str::to_owned);
    run_with_time_limit(bytes, limit, move |bytes| {
        let (sfnt, format) = unpack_font_bytes(bytes)?;
        let face_count = ttf_parser::fonts_in_collection(&sfnt).unwrap_or(1);
        let face = Face::parse(&sfnt, 0).ok()?;
        let meta = extract_metadata(&face, format, face_count);
        render_specimen_face(&face, &meta, max_edge, sample_text.as_deref())
    })
}

/// Opens a font file on disk and renders its typographic specimen card under bounded memory.
pub fn render_font_specimen_file(
    path: &Path,
    max_edge: u32,
    sample_text: Option<&str>,
) -> Option<DynamicImage> {
    render_font_specimen_vec(
        read_font_file(path)?,
        max_edge,
        sample_text,
        FONT_TIME_LIMIT,
    )
}

fn render_specimen_face(
    face: &Face<'_>,
    meta: &FontMetadata,
    max_edge: u32,
    sample_text: Option<&str>,
) -> Option<DynamicImage> {
    let raw_upem = face.units_per_em();
    if !(16..=16_384).contains(&raw_upem) {
        return None;
    }

    let width = max_edge.clamp(64, 2048);
    let height = ((u64::from(width) * 3) / 4).max(48) as u32;

    // Warm paper background with subtle header tint and crisp dark ink.
    let bg = [250u8, 249, 247];
    let header_bg = [242u8, 241, 237];
    let border = [223u8, 221, 215];
    let ink_primary = [20u8, 20, 24];
    let ink_secondary = [42u8, 42, 50];
    let ink_muted = [92u8, 92, 104];

    let mut canvas = RgbImage::from_pixel(width, height, Rgb(bg));
    let header_h = ((height as f32 * 0.145).round() as u32).clamp(16, height / 3);

    // Fill header bar and 1px hairline border + divider.
    for y in 0..header_h.min(height) {
        for x in 0..width {
            canvas.put_pixel(x, y, Rgb(header_bg));
        }
    }
    if header_h < height {
        for x in 0..width {
            canvas.put_pixel(x, header_h, Rgb(border));
        }
    }
    for x in 0..width {
        canvas.put_pixel(x, 0, Rgb(border));
        canvas.put_pixel(x, height - 1, Rgb(border));
    }
    for y in 0..height {
        canvas.put_pixel(0, y, Rgb(border));
        canvas.put_pixel(width - 1, y, Rgb(border));
    }

    let pad_x = (width as f32 * 0.06).max(6.0);
    let max_x = (width as f32 - pad_x).max(pad_x + 1.0);

    // Header label rendered with the built-in crisp bitmap font so metadata is always legible
    // even for symbol / icon / display fonts.
    let mut header_parts = Vec::new();
    header_parts.push(meta.display_title().to_string());
    if let Some(sub) = meta.subfamily.as_deref().filter(|s| !s.is_empty()) {
        header_parts.push(sub.to_string());
    }
    header_parts.push(meta.format.to_string());
    let header_label = header_parts.join(" · ");
    let bitmap_scale = ((height as f32 / 340.0).round() as u32).clamp(1, 3);
    let header_text_y = header_h.saturating_sub(7 * bitmap_scale) / 2;
    draw_bitmap_ascii(
        &mut canvas,
        &header_label,
        pad_x.round() as u32,
        header_text_y,
        bitmap_scale,
        (max_x - pad_x) as u32,
        ink_muted,
    );

    let custom = sample_text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_SAMPLE_CHARS).collect::<String>());

    let body_top = header_h as f32 + (height as f32 * 0.04);
    let body_h = (height as f32 - body_top - (height as f32 * 0.04)).max(24.0);

    let mut total_drawn = 0usize;

    if let Some(phrase) = custom {
        let lines = [
            (phrase.as_str(), body_h * 0.27, 0.26, ink_primary),
            (phrase.as_str(), body_h * 0.165, 0.53, ink_secondary),
            (phrase.as_str(), body_h * 0.11, 0.72, ink_secondary),
            (
                "Aa Bb Cc Dd Ee Ff 0123456789",
                body_h * 0.095,
                0.91,
                ink_muted,
            ),
        ];
        for (line, size, rel_y, color) in lines {
            total_drawn += draw_face_line(
                &mut canvas,
                face,
                line,
                pad_x,
                body_top + body_h * rel_y,
                size,
                max_x,
                color,
            );
        }
    } else if has_latin_outlines(face) {
        let lines = [
            ("Aa Bb Cc", body_h * 0.34, 0.30, ink_primary),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
                body_h * 0.125,
                0.52,
                ink_secondary,
            ),
            (
                "abcdefghijklmnopqrstuvwxyz",
                body_h * 0.125,
                0.68,
                ink_secondary,
            ),
            ("0123456789  !?&@#$%()[]", body_h * 0.105, 0.82, ink_muted),
            (
                "The quick brown fox jumps over the lazy dog.",
                body_h * 0.088,
                0.95,
                ink_muted,
            ),
        ];
        for (line, size, rel_y, color) in lines {
            total_drawn += draw_face_line(
                &mut canvas,
                face,
                line,
                pad_x,
                body_top + body_h * rel_y,
                size,
                max_x,
                color,
            );
        }
    } else {
        // Non-Latin / symbol / icon fonts: sample actual outlined glyphs from the font's cmap
        // (or raw glyph IDs if the font has no Unicode cmap) so the specimen is never blank.
        let sample = collect_representative_glyphs(face, 48);
        if sample.is_empty() {
            return None;
        }
        let hero: Vec<GlyphId> = sample.iter().copied().take(6).collect();
        let row1: Vec<GlyphId> = sample.iter().copied().take(16).collect();
        let row2: Vec<GlyphId> = sample.iter().copied().skip(16).take(16).collect();
        let row3: Vec<GlyphId> = sample.iter().copied().skip(32).take(16).collect();
        total_drawn += draw_glyph_ids_line(
            &mut canvas,
            face,
            &hero,
            pad_x,
            body_top + body_h * 0.33,
            body_h * 0.34,
            max_x,
            ink_primary,
        );
        if !row1.is_empty() {
            total_drawn += draw_glyph_ids_line(
                &mut canvas,
                face,
                &row1,
                pad_x,
                body_top + body_h * 0.58,
                body_h * 0.14,
                max_x,
                ink_secondary,
            );
        }
        if !row2.is_empty() {
            total_drawn += draw_glyph_ids_line(
                &mut canvas,
                face,
                &row2,
                pad_x,
                body_top + body_h * 0.76,
                body_h * 0.14,
                max_x,
                ink_secondary,
            );
        }
        if !row3.is_empty() {
            total_drawn += draw_glyph_ids_line(
                &mut canvas,
                face,
                &row3,
                pad_x,
                body_top + body_h * 0.93,
                body_h * 0.12,
                max_x,
                ink_muted,
            );
        }
    }

    // If a custom phrase contained only glyphs absent from the font, fall back to drawing
    // representative glyphs from the font so the preview still shows the typeface.
    if total_drawn == 0 {
        let sample = collect_representative_glyphs(face, 16);
        if sample.is_empty() {
            return None;
        }
        total_drawn += draw_glyph_ids_line(
            &mut canvas,
            face,
            &sample,
            pad_x,
            body_top + body_h * 0.45,
            body_h * 0.28,
            max_x,
            ink_primary,
        );
    }

    if total_drawn == 0 {
        return None;
    }
    Some(DynamicImage::ImageRgb8(canvas))
}

/// Forwards outline segments while watching the font thread's deadline.
struct DeadlineBuilder<'a> {
    inner: &'a mut dyn OutlineBuilder,
    calls: u32,
}

impl DeadlineBuilder<'_> {
    fn tick(&mut self) {
        self.calls = self.calls.wrapping_add(1);
        if self.calls.is_multiple_of(1024) {
            check_font_deadline();
        }
    }
}

impl OutlineBuilder for DeadlineBuilder<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.tick();
        self.inner.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.tick();
        self.inner.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.tick();
        self.inner.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.tick();
        self.inner.curve_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.tick();
        self.inner.close();
    }
}

/// The only way this module outlines a glyph: every walk is watched by the deadline.
fn outline_glyph(
    face: &Face<'_>,
    gid: GlyphId,
    builder: &mut dyn OutlineBuilder,
) -> Option<ttf_parser::Rect> {
    check_font_deadline();
    face.outline_glyph(
        gid,
        &mut DeadlineBuilder {
            inner: builder,
            calls: 0,
        },
    )
}

fn glyph_has_outline(face: &Face<'_>, gid: GlyphId) -> bool {
    struct Probe {
        has_segment: bool,
    }
    impl OutlineBuilder for Probe {
        fn move_to(&mut self, _: f32, _: f32) {}
        fn line_to(&mut self, _: f32, _: f32) {
            self.has_segment = true;
        }
        fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {
            self.has_segment = true;
        }
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {
            self.has_segment = true;
        }
        fn close(&mut self) {}
    }
    let mut probe = Probe { has_segment: false };
    outline_glyph(face, gid, &mut probe).is_some() && probe.has_segment
}

fn has_latin_outlines(face: &Face<'_>) -> bool {
    let mut hits = 0usize;
    for ch in ['A', 'a', 'B', 'e', 'o'] {
        if let Some(gid) = face.glyph_index(ch)
            && glyph_has_outline(face, gid)
        {
            hits += 1;
        }
    }
    hits >= 2
}

fn collect_representative_glyphs(face: &Face<'_>, limit: usize) -> Vec<GlyphId> {
    let mut out = Vec::new();
    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if !subtable.is_unicode() {
                continue;
            }
            // Looked up code point by code point: `Subtable::codepoints` walks whatever ranges
            // the file declares, billions of them in a crafted format 12 table.
            let mut previous = None;
            for cp in SAMPLE_RANGES.into_iter().flatten() {
                if cp.is_multiple_of(32) {
                    check_font_deadline();
                }
                let Some(gid) = subtable.glyph_index(cp) else {
                    continue;
                };
                if gid.0 == 0 || previous.replace(gid) == Some(gid) || out.contains(&gid) {
                    continue;
                }
                if glyph_has_outline(face, gid) {
                    out.push(gid);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    let total = face.number_of_glyphs().min(512);
    for id in 1..total {
        if out.len() >= limit {
            break;
        }
        let gid = GlyphId(id);
        if !out.contains(&gid) && glyph_has_outline(face, gid) {
            out.push(gid);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn draw_face_line(
    canvas: &mut RgbImage,
    face: &Face<'_>,
    text: &str,
    start_x: f32,
    baseline_y: f32,
    px_size: f32,
    max_x: f32,
    ink: [u8; 3],
) -> usize {
    let scale = px_size / f32::from(face.units_per_em());
    if !scale.is_finite() || scale <= 0.0 {
        return 0;
    }
    let mut pen_x = start_x;
    let mut prev_gid: Option<GlyphId> = None;
    let mut drawn = 0usize;

    for ch in text.chars() {
        if pen_x >= max_x {
            break;
        }
        let Some(gid) = face.glyph_index(ch) else {
            pen_x += px_size * 0.35;
            prev_gid = None;
            continue;
        };
        if let Some(prev) = prev_gid
            && let Some(kern) = kerning_advance(face, prev, gid)
        {
            pen_x += f32::from(kern) * scale;
        }
        let adv = face
            .glyph_hor_advance(gid)
            .map(|a| f32::from(a) * scale)
            .unwrap_or(px_size * 0.55);
        if ch != ' ' && pen_x + adv * 0.25 > max_x {
            break;
        }
        if rasterize_glyph(canvas, face, gid, pen_x, baseline_y, scale, max_x, ink) {
            drawn += 1;
        }
        pen_x += adv.max(px_size * 0.12);
        prev_gid = Some(gid);
    }
    drawn
}

#[allow(clippy::too_many_arguments)]
fn draw_glyph_ids_line(
    canvas: &mut RgbImage,
    face: &Face<'_>,
    glyphs: &[GlyphId],
    start_x: f32,
    baseline_y: f32,
    px_size: f32,
    max_x: f32,
    ink: [u8; 3],
) -> usize {
    let scale = px_size / f32::from(face.units_per_em());
    if !scale.is_finite() || scale <= 0.0 {
        return 0;
    }
    let mut pen_x = start_x;
    let mut drawn = 0usize;
    let gap = px_size * 0.18;
    for &gid in glyphs {
        if pen_x >= max_x {
            break;
        }
        let adv = face
            .glyph_hor_advance(gid)
            .map(|a| f32::from(a) * scale)
            .unwrap_or(px_size * 0.75);
        if pen_x + adv * 0.25 > max_x {
            break;
        }
        if rasterize_glyph(canvas, face, gid, pen_x, baseline_y, scale, max_x, ink) {
            drawn += 1;
        }
        pen_x += adv.max(px_size * 0.45) + gap;
    }
    drawn
}

fn kerning_advance(face: &Face<'_>, left: GlyphId, right: GlyphId) -> Option<i16> {
    let kern = face.tables().kern?;
    for subtable in kern.subtables {
        if subtable.horizontal
            && !subtable.variable
            && !subtable.has_cross_stream
            && let Some(v) = subtable.glyphs_kerning(left, right)
        {
            return Some(v);
        }
    }
    None
}

/// Tight coordinate margin (in rasterizer pixels) beyond `(bw, bh)` accepted for glyph outline
/// points. Guards `ab_glyph_rasterizer` against adversarial fonts with a tiny lied glyph bbox
/// and extreme outline coordinates that would otherwise cause CPU-DoS scanline loops.
const MAX_GLYPH_COORD_MARGIN: f32 = 64.0;

struct GlyphRasterBuilder {
    rast: Rasterizer,
    bw: f32,
    bh: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    start: Point,
    last: Point,
    has_open: bool,
    verbs: usize,
    overflowed: bool,
}

impl GlyphRasterBuilder {
    fn map_point(&mut self, x: f32, y: f32) -> Option<Point> {
        let mx = x * self.scale - self.offset_x;
        let my = -y * self.scale - self.offset_y;
        if !mx.is_finite()
            || !my.is_finite()
            || mx < -MAX_GLYPH_COORD_MARGIN
            || mx > self.bw + MAX_GLYPH_COORD_MARGIN
            || my < -MAX_GLYPH_COORD_MARGIN
            || my > self.bh + MAX_GLYPH_COORD_MARGIN
        {
            self.overflowed = true;
            return None;
        }
        Some(Point { x: mx, y: my })
    }
}

impl OutlineBuilder for GlyphRasterBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.overflowed {
            return;
        }
        let Some(p) = self.map_point(x, y) else {
            return;
        };
        self.start = p;
        self.last = p;
        self.has_open = true;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        if self.overflowed || !self.has_open || self.verbs >= MAX_OUTLINE_VERBS_PER_GLYPH {
            self.overflowed = true;
            return;
        }
        let Some(p) = self.map_point(x, y) else {
            return;
        };
        self.rast.draw_line(self.last, p);
        self.last = p;
        self.verbs += 1;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        if self.overflowed || !self.has_open || self.verbs >= MAX_OUTLINE_VERBS_PER_GLYPH {
            self.overflowed = true;
            return;
        }
        let Some(c) = self.map_point(x1, y1) else {
            return;
        };
        let Some(p) = self.map_point(x, y) else {
            return;
        };
        self.rast.draw_quad(self.last, c, p);
        self.last = p;
        self.verbs += 1;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        if self.overflowed || !self.has_open || self.verbs >= MAX_OUTLINE_VERBS_PER_GLYPH {
            self.overflowed = true;
            return;
        }
        let Some(c1) = self.map_point(x1, y1) else {
            return;
        };
        let Some(c2) = self.map_point(x2, y2) else {
            return;
        };
        let Some(p) = self.map_point(x, y) else {
            return;
        };
        self.rast.draw_cubic(self.last, c1, c2, p);
        self.last = p;
        self.verbs += 1;
    }

    fn close(&mut self) {
        if self.overflowed || !self.has_open {
            return;
        }
        if (self.last.x - self.start.x).abs() > 1e-4 || (self.last.y - self.start.y).abs() > 1e-4 {
            self.rast.draw_line(self.last, self.start);
        }
        self.last = self.start;
        self.has_open = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn rasterize_glyph(
    canvas: &mut RgbImage,
    face: &Face<'_>,
    gid: GlyphId,
    pen_x: f32,
    baseline_y: f32,
    scale: f32,
    max_x: f32,
    ink: [u8; 3],
) -> bool {
    struct Bounds;
    impl OutlineBuilder for Bounds {
        fn move_to(&mut self, _: f32, _: f32) {}
        fn line_to(&mut self, _: f32, _: f32) {}
        fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
        fn close(&mut self) {}
    }
    let Some(bbox) = outline_glyph(face, gid, &mut Bounds) else {
        return false;
    };
    let min_x = (pen_x + f32::from(bbox.x_min) * scale).floor() as i32 - 1;
    let max_gx = (pen_x + f32::from(bbox.x_max) * scale).ceil() as i32 + 1;
    let min_y = (baseline_y - f32::from(bbox.y_max) * scale).floor() as i32 - 1;
    let max_gy = (baseline_y - f32::from(bbox.y_min) * scale).ceil() as i32 + 1;

    let bw = (max_gx - min_x).max(0) as usize;
    let bh = (max_gy - min_y).max(0) as usize;
    let max_glyph_dim = (canvas.width().max(canvas.height()) as usize).clamp(128, 2048);
    if bw == 0
        || bh == 0
        || bw > max_glyph_dim
        || bh > max_glyph_dim
        || bw.saturating_mul(bh) > 2 * 1024 * 1024
    {
        return false;
    }

    let mut builder = GlyphRasterBuilder {
        rast: Rasterizer::new(bw, bh),
        bw: bw as f32,
        bh: bh as f32,
        scale,
        offset_x: min_x as f32 - pen_x,
        offset_y: min_y as f32 - baseline_y,
        start: Point { x: 0.0, y: 0.0 },
        last: Point { x: 0.0, y: 0.0 },
        has_open: false,
        verbs: 0,
        overflowed: false,
    };
    if outline_glyph(face, gid, &mut builder).is_none() || builder.overflowed || builder.verbs == 0
    {
        return false;
    }

    let cw = canvas.width() as i32;
    let ch = canvas.height() as i32;
    let clip_x = (max_x.ceil() as i32).min(cw);
    let mut painted = false;
    builder.rast.for_each_pixel_2d(|gx, gy, coverage| {
        let alpha = coverage.clamp(0.0, 1.0);
        if alpha <= 0.01 {
            return;
        }
        let px = min_x + gx as i32;
        let py = min_y + gy as i32;
        if px < 0 || py < 0 || px >= clip_x || py >= ch {
            return;
        }
        let dst = canvas.get_pixel_mut(px as u32, py as u32);
        let inv = 1.0 - alpha;
        dst[0] = (f32::from(ink[0]) * alpha + f32::from(dst[0]) * inv).round() as u8;
        dst[1] = (f32::from(ink[1]) * alpha + f32::from(dst[1]) * inv).round() as u8;
        dst[2] = (f32::from(ink[2]) * alpha + f32::from(dst[2]) * inv).round() as u8;
        painted = true;
    });
    painted
}

/// Crisp 5×7 ASCII bitmap font used strictly for the specimen header metadata label.
fn draw_bitmap_ascii(
    canvas: &mut RgbImage,
    text: &str,
    start_x: u32,
    start_y: u32,
    scale: u32,
    max_width: u32,
    color: [u8; 3],
) {
    let step = 6 * scale;
    let mut x = start_x;
    let limit_x = start_x.saturating_add(max_width).min(canvas.width());
    for ch in text.chars() {
        if x.saturating_add(5 * scale) > limit_x {
            break;
        }
        let glyph = bitmap_5x7(ch);
        for (row_idx, &bits) in glyph.iter().enumerate() {
            for col_idx in 0..5u32 {
                if (bits >> (4 - col_idx)) & 1 == 1 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let px = x + col_idx * scale + dx;
                            let py = start_y + row_idx as u32 * scale + dy;
                            if px < canvas.width() && py < canvas.height() {
                                canvas.put_pixel(px, py, Rgb(color));
                            }
                        }
                    }
                }
            }
        }
        x = x.saturating_add(step);
    }
}

fn bitmap_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '·' => [0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        ' ' => [0x00; 7],
        _ => [0x00, 0x0E, 0x01, 0x06, 0x04, 0x00, 0x04],
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a minimal, spec-compliant TrueType (`.ttf`) font in memory with real geometric
    /// glyph outlines for `A`, `a`, `B`, `b`, `0`, `1` and a `name` table ("Suzaku Sans", "Bold").
    pub(crate) fn synthetic_ttf(family: &str, subfamily: &str) -> Vec<u8> {
        fn push_u16(out: &mut Vec<u8>, v: u16) {
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn push_i16(out: &mut Vec<u8>, v: i16) {
            out.extend_from_slice(&v.to_be_bytes());
        }
        fn push_u32(out: &mut Vec<u8>, v: u32) {
            out.extend_from_slice(&v.to_be_bytes());
        }

        // Build simple rectangular contour glyph in TrueType `glyf` format (1 contour, 4 points).
        fn simple_rect_glyph(x_min: i16, y_min: i16, x_max: i16, y_max: i16) -> Vec<u8> {
            let mut g = Vec::new();
            push_i16(&mut g, 1); // numberOfContours = 1
            push_i16(&mut g, x_min);
            push_i16(&mut g, y_min);
            push_i16(&mut g, x_max);
            push_i16(&mut g, y_max);
            push_u16(&mut g, 3); // endPtsOfContours[0] = 3 (4 points)
            push_u16(&mut g, 0); // instructionLength = 0
            // Flags: all 4 points on-curve (0x01), 16-bit deltas.
            g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
            // X deltas: (x_min, y_min) -> (x_min, y_max) -> (x_max, y_max) -> (x_max, y_min)
            push_i16(&mut g, x_min);
            push_i16(&mut g, 0);
            push_i16(&mut g, x_max - x_min);
            push_i16(&mut g, 0);
            // Y deltas
            push_i16(&mut g, y_min);
            push_i16(&mut g, y_max - y_min);
            push_i16(&mut g, 0);
            push_i16(&mut g, -(y_max - y_min));
            while g.len() % 4 != 0 {
                g.push(0);
            }
            g
        }

        // Glyphs: 0 = .notdef, 1 = 'A', 2 = 'a', 3 = 'B', 4 = 'b', 5 = '0', 6 = '1'
        let glyphs: Vec<Vec<u8>> = vec![
            simple_rect_glyph(50, 0, 450, 700),
            simple_rect_glyph(60, 0, 540, 720),
            simple_rect_glyph(60, 0, 460, 520),
            simple_rect_glyph(80, 0, 520, 720),
            simple_rect_glyph(70, 0, 480, 720),
            simple_rect_glyph(60, 0, 500, 700),
            simple_rect_glyph(180, 0, 340, 700),
        ];
        let num_glyphs = glyphs.len() as u16;

        // `glyf` + long `loca` (indexToLocFormat = 1)
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for g in &glyphs {
            push_u32(&mut loca, glyf.len() as u32);
            glyf.extend_from_slice(g);
        }
        push_u32(&mut loca, glyf.len() as u32);

        // `head` (54 bytes)
        let mut head = Vec::new();
        push_u32(&mut head, 0x0001_0000); // version
        push_u32(&mut head, 0x0001_0000); // fontRevision
        push_u32(&mut head, 0); // checkSumAdjustment
        push_u32(&mut head, 0x5F0F_3CF5); // magicNumber
        push_u16(&mut head, 0x000B); // flags
        push_u16(&mut head, 1000); // unitsPerEm
        head.extend_from_slice(&[0u8; 16]); // created + modified
        push_i16(&mut head, 0); // xMin
        push_i16(&mut head, -200); // yMin
        push_i16(&mut head, 600); // xMax
        push_i16(&mut head, 800); // yMax
        push_u16(&mut head, 0); // macStyle
        push_u16(&mut head, 8); // lowestRecPPEM
        push_i16(&mut head, 2); // fontDirectionHint
        push_i16(&mut head, 1); // indexToLocFormat = long (u32)
        push_i16(&mut head, 0); // glyphDataFormat

        // `hhea` (36 bytes)
        let mut hhea = Vec::new();
        push_u32(&mut hhea, 0x0001_0000);
        push_i16(&mut hhea, 800); // ascender
        push_i16(&mut hhea, -200); // descender
        push_i16(&mut hhea, 0); // lineGap
        push_u16(&mut hhea, 620); // advanceWidthMax
        push_i16(&mut hhea, 0); // minLeftSideBearing
        push_i16(&mut hhea, 0); // minRightSideBearing
        push_i16(&mut hhea, 540); // xMaxExtent
        push_i16(&mut hhea, 1); // caretSlopeRise
        push_i16(&mut hhea, 0); // caretSlopeRun
        push_i16(&mut hhea, 0); // caretOffset
        hhea.extend_from_slice(&[0u8; 8]); // reserved
        push_i16(&mut hhea, 0); // metricDataFormat
        push_u16(&mut hhea, num_glyphs); // numberOfHMetrics

        // `maxp` (version 0.5 / 1.0 = 32 bytes for TrueType)
        let mut maxp = Vec::new();
        push_u32(&mut maxp, 0x0001_0000);
        push_u16(&mut maxp, num_glyphs);
        maxp.extend_from_slice(&[0u8; 26]);

        // `hmtx`
        let mut hmtx = Vec::new();
        for _ in 0..num_glyphs {
            push_u16(&mut hmtx, 620); // advanceWidth
            push_i16(&mut hmtx, 50); // lsb
        }

        // `cmap` format 4 mapping '0'->5, '1'->6, 'A'->1, 'B'->3, 'a'->2, 'b'->4
        let pairs: &[(u16, u16)] = &[
            (b'0' as u16, 5),
            (b'1' as u16, 6),
            (b'A' as u16, 1),
            (b'B' as u16, 3),
            (b'a' as u16, 2),
            (b'b' as u16, 4),
        ];
        let seg_count = (pairs.len() + 1) as u16;
        let seg_count_x2 = seg_count * 2;
        let mut fmt4 = Vec::new();
        push_u16(&mut fmt4, 4); // format
        let fmt4_len = 16 + seg_count * 8;
        push_u16(&mut fmt4, fmt4_len);
        push_u16(&mut fmt4, 0); // language
        push_u16(&mut fmt4, seg_count_x2);
        push_u16(&mut fmt4, 8); // searchRange
        push_u16(&mut fmt4, 2); // entrySelector
        push_u16(&mut fmt4, seg_count_x2 - 8); // rangeShift
        for &(ch, _) in pairs {
            push_u16(&mut fmt4, ch);
        }
        push_u16(&mut fmt4, 0xFFFF);
        push_u16(&mut fmt4, 0); // reservedPad
        for &(ch, _) in pairs {
            push_u16(&mut fmt4, ch);
        }
        push_u16(&mut fmt4, 0xFFFF);
        for &(ch, gid) in pairs {
            push_i16(&mut fmt4, gid.wrapping_sub(ch) as i16);
        }
        push_i16(&mut fmt4, 1);
        for _ in 0..seg_count {
            push_u16(&mut fmt4, 0); // idRangeOffset
        }

        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0); // version
        push_u16(&mut cmap, 1); // numTables
        push_u16(&mut cmap, 3); // platformID = Windows
        push_u16(&mut cmap, 1); // encodingID = Unicode BMP
        push_u32(&mut cmap, 12); // offset
        cmap.extend_from_slice(&fmt4);

        // `name` table (Windows Unicode BMP English)
        let mut strings = Vec::new();
        let records_src = [(1u16, family), (2u16, subfamily)];
        let mut name_records = Vec::new();
        for (nid, s) in records_src {
            let offset = strings.len() as u16;
            let mut utf16 = Vec::new();
            for code in s.encode_utf16() {
                utf16.extend_from_slice(&code.to_be_bytes());
            }
            let len = utf16.len() as u16;
            strings.extend_from_slice(&utf16);
            name_records.push((nid, len, offset));
        }
        let mut name_tbl = Vec::new();
        push_u16(&mut name_tbl, 0); // format
        push_u16(&mut name_tbl, name_records.len() as u16);
        let storage_offset = 6 + (name_records.len() as u16) * 12;
        push_u16(&mut name_tbl, storage_offset);
        for (nid, len, offset) in name_records {
            push_u16(&mut name_tbl, 3); // Windows
            push_u16(&mut name_tbl, 1); // Unicode BMP
            push_u16(&mut name_tbl, 0x0409); // en-US
            push_u16(&mut name_tbl, nid);
            push_u16(&mut name_tbl, len);
            push_u16(&mut name_tbl, offset);
        }
        name_tbl.extend_from_slice(&strings);

        // Assemble SFNT tables sorted by tag.
        let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name_tbl),
        ];
        tables.sort_by_key(|(tag, _)| *tag);

        let num_tables = tables.len() as u16;
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000); // sfntVersion
        push_u16(&mut out, num_tables);
        push_u16(&mut out, 128); // searchRange
        push_u16(&mut out, 3); // entrySelector
        push_u16(&mut out, num_tables * 16 - 128); // rangeShift

        let mut offset = 12 + tables.len() * 16;
        let mut padded_tables = Vec::new();
        for (tag, data) in tables {
            let length = data.len() as u32;
            let mut padded = data;
            while padded.len() % 4 != 0 {
                padded.push(0);
            }
            let checksum = padded
                .as_chunks::<4>()
                .0
                .iter()
                .fold(0u32, |acc, c| acc.wrapping_add(u32::from_be_bytes(*c)));
            out.extend_from_slice(&tag);
            push_u32(&mut out, checksum);
            push_u32(&mut out, offset as u32);
            push_u32(&mut out, length);
            offset += padded.len();
            padded_tables.push(padded);
        }
        for padded in padded_tables {
            out.extend_from_slice(&padded);
        }
        out
    }

    /// Wraps a valid SFNT `.ttf` into a valid WOFF 1.0 container (zlib-compressed tables).
    fn wrap_woff1(sfnt: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let num_tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let mut entries = Vec::with_capacity(num_tables);
        let mut body = Vec::new();
        let data_start = 44 + num_tables * 20;
        for i in 0..num_tables {
            let base = 12 + i * 16;
            let tag = &sfnt[base..base + 4];
            let checksum = u32::from_be_bytes(sfnt[base + 4..base + 8].try_into().unwrap());
            let offset = u32::from_be_bytes(sfnt[base + 8..base + 12].try_into().unwrap()) as usize;
            let orig_len =
                u32::from_be_bytes(sfnt[base + 12..base + 16].try_into().unwrap()) as usize;
            let raw = &sfnt[offset..offset + orig_len];
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(raw).unwrap();
            let comp = enc.finish().unwrap();
            let stored = if comp.len() < raw.len() {
                comp
            } else {
                raw.to_vec()
            };
            let woff_off = (data_start + body.len()) as u32;
            let comp_len = stored.len() as u32;
            body.extend_from_slice(&stored);
            while body.len() % 4 != 0 {
                body.push(0);
            }
            entries.push((tag, woff_off, comp_len, orig_len as u32, checksum));
        }

        let total_len = (data_start + body.len()) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"wOFF");
        out.extend_from_slice(&sfnt[0..4]); // flavor
        out.extend_from_slice(&total_len.to_be_bytes());
        out.extend_from_slice(&(num_tables as u16).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // reserved
        out.extend_from_slice(&(sfnt.len() as u32).to_be_bytes()); // totalSfntSize
        out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        out.extend_from_slice(&[0u8; 20]); // meta + priv
        for (tag, woff_off, comp_len, orig_len, checksum) in entries {
            out.extend_from_slice(tag);
            out.extend_from_slice(&woff_off.to_be_bytes());
            out.extend_from_slice(&comp_len.to_be_bytes());
            out.extend_from_slice(&orig_len.to_be_bytes());
            out.extend_from_slice(&checksum.to_be_bytes());
        }
        out.extend_from_slice(&body);
        out
    }

    /// Wraps a valid SFNT `.ttf` into a valid WOFF 2.0 container (Brotli-compressed raw tables
    /// using the null transform flag for `glyf`/`loca`).
    fn wrap_woff2(sfnt: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        fn known_tag_index(tag: &[u8]) -> Option<u8> {
            const KNOWN: &[&[u8; 4]] = &[
                b"cmap", b"head", b"hhea", b"hmtx", b"maxp", b"name", b"OS/2", b"post", b"cvt ",
                b"fpgm", b"glyf", b"loca", b"prep", b"CFF ", b"VORG", b"EBDT", b"EBLC", b"gasp",
                b"hdmx", b"kern", b"LTSH", b"PCLT", b"VDMX", b"vhea", b"vmtx", b"BASE", b"GDEF",
                b"GPOS", b"GSUB", b"EBSC", b"JSTF", b"MATH", b"CBDT", b"CBLC", b"COLR", b"CPAL",
                b"SVG ", b"sbix", b"acnt", b"avar", b"bdat", b"bloc", b"bsln", b"cvar", b"fdsc",
                b"feat", b"fmtx", b"fvar", b"gvar", b"hsty", b"just", b"lcar", b"mort", b"morx",
                b"opbd", b"prop", b"trak", b"Zapf", b"Silf", b"Glat", b"Gloc", b"Feat", b"Sill",
            ];
            KNOWN.iter().position(|t| *t == tag).map(|i| i as u8)
        }
        fn push_u128_base128(out: &mut Vec<u8>, mut val: u32) {
            let mut buf = [0u8; 5];
            let mut n = 0;
            loop {
                buf[n] = (val & 0x7F) as u8;
                val >>= 7;
                n += 1;
                if val == 0 {
                    break;
                }
            }
            for i in (0..n).rev() {
                let mut byte = buf[i];
                if i > 0 {
                    byte |= 0x80;
                }
                out.push(byte);
            }
        }

        let num_tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let mut table_dir = Vec::new();
        let mut raw_stream = Vec::new();
        for i in 0..num_tables {
            let base = 12 + i * 16;
            let tag = &sfnt[base..base + 4];
            let offset = u32::from_be_bytes(sfnt[base + 8..base + 12].try_into().unwrap()) as usize;
            let orig_len =
                u32::from_be_bytes(sfnt[base + 12..base + 16].try_into().unwrap()) as usize;
            let known = known_tag_index(tag).expect("known sfnt tag");
            // Transform version 3 (bits 6..8 = 0b11 = 0xC0) is null transform for glyf/loca;
            // transform version 0 is null transform for all other tables.
            let flags = if tag == b"glyf" || tag == b"loca" {
                known | 0xC0
            } else {
                known
            };
            table_dir.push(flags);
            push_u128_base128(&mut table_dir, orig_len as u32);
            raw_stream.extend_from_slice(&sfnt[offset..offset + orig_len]);
        }

        let mut compressed = Vec::new();
        {
            let mut writer = brotli::CompressorWriter::new(&mut compressed, 4096, 4, 20);
            writer.write_all(&raw_stream).unwrap();
        }
        let total_compressed_size = compressed.len() as u32;
        let mut padded_comp = compressed;
        while (48 + table_dir.len() + padded_comp.len()) % 4 != 0 {
            padded_comp.push(0);
        }
        let total_len = (48 + table_dir.len() + padded_comp.len()) as u32;

        let mut out = Vec::new();
        out.extend_from_slice(b"wOF2");
        out.extend_from_slice(&sfnt[0..4]); // flavor
        out.extend_from_slice(&total_len.to_be_bytes());
        out.extend_from_slice(&(num_tables as u16).to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // reserved
        out.extend_from_slice(&(sfnt.len() as u32).to_be_bytes()); // totalSfntSize
        out.extend_from_slice(&total_compressed_size.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        out.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        out.extend_from_slice(&[0u8; 20]); // meta + priv
        out.extend_from_slice(&table_dir);
        out.extend_from_slice(&padded_comp);
        out
    }

    fn count_dark_pixels(img: &DynamicImage) -> usize {
        img.to_rgb8()
            .pixels()
            .filter(|p| p[0] < 160 && p[1] < 160 && p[2] < 160)
            .count()
    }

    #[test]
    fn renders_synthetic_ttf_woff1_and_woff2_with_non_blank_glyphs_and_metadata() {
        let ttf = synthetic_ttf("Suzaku Sans", "Bold");
        assert!(looks_like_font_bytes(&ttf));
        let meta = inspect_font_bytes(&ttf).expect("inspect ttf");
        assert_eq!(meta.family.as_deref(), Some("Suzaku Sans"));
        assert_eq!(meta.subfamily.as_deref(), Some("Bold"));
        assert_eq!(meta.format, "TTF");
        assert_eq!(meta.glyph_count, 7);

        let img = render_font_specimen_bytes(&ttf, 512, None).expect("render ttf specimen");
        assert_eq!((img.width(), img.height()), (512, 384));
        assert!(
            count_dark_pixels(&img) > 500,
            "specimen must render visible glyph ink"
        );

        let custom =
            render_font_specimen_bytes(&ttf, 512, Some("AaBb 01")).expect("render custom sample");
        assert_ne!(img.as_bytes(), custom.as_bytes());
        assert!(count_dark_pixels(&custom) > 500);

        let woff = wrap_woff1(&ttf);
        assert!(looks_like_font_bytes(&woff));
        let woff_meta = inspect_font_bytes(&woff).expect("inspect woff1");
        assert_eq!(woff_meta.format, "WOFF");
        assert_eq!(woff_meta.family.as_deref(), Some("Suzaku Sans"));
        let woff_img = render_font_specimen_bytes(&woff, 512, None).expect("render woff1");
        assert!(count_dark_pixels(&woff_img) > 500);

        let woff2 = wrap_woff2(&ttf);
        assert!(looks_like_font_bytes(&woff2));
        let woff2_meta = inspect_font_bytes(&woff2).expect("inspect woff2");
        assert_eq!(woff2_meta.format, "WOFF2");
        assert_eq!(woff2_meta.family.as_deref(), Some("Suzaku Sans"));
        let woff2_img = render_font_specimen_bytes(&woff2, 512, None).expect("render woff2");
        assert!(count_dark_pixels(&woff2_img) > 500);
    }

    #[test]
    fn rejects_corrupt_fonts_and_woff_decompression_bombs() {
        use std::io::Write as _;
        assert!(render_font_specimen_bytes(b"", 512, None).is_none());
        assert!(render_font_specimen_bytes(b"not a font at all", 512, None).is_none());
        assert!(render_font_specimen_bytes(b"OTTO\0\0\0\0corrupt", 512, None).is_none());
        assert!(render_font_specimen_bytes(b"wOFF\0\x01\0\0\0\0\0\x2c", 512, None).is_none());
        assert!(render_font_specimen_bytes(b"wOF2\0\x01\0\0\0\0\0\x30", 512, None).is_none());

        // WOFF1 header claiming 200 MiB totalSfntSize must be rejected up front.
        let mut bomb_woff1 = vec![0u8; 64];
        bomb_woff1[0..4].copy_from_slice(b"wOFF");
        bomb_woff1[8..12].copy_from_slice(&(64u32).to_be_bytes());
        bomb_woff1[12..14].copy_from_slice(&(1u16).to_be_bytes());
        bomb_woff1[16..20].copy_from_slice(&(200u32 * 1024 * 1024).to_be_bytes());
        assert!(unpack_font_bytes(&bomb_woff1).is_none());

        // WOFF1 with a real zlib stream that expands past declared origLength must be rejected.
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 64 * 1024]).unwrap();
        let compressed_zeros = enc.finish().unwrap();
        let mut padded_zeros = compressed_zeros.clone();
        while padded_zeros.len() % 4 != 0 {
            padded_zeros.push(0);
        }
        let mut mismatch_woff1 = Vec::new();
        let total_len = (44 + 20 + padded_zeros.len()) as u32;
        mismatch_woff1.extend_from_slice(b"wOFF");
        mismatch_woff1.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        mismatch_woff1.extend_from_slice(&total_len.to_be_bytes());
        mismatch_woff1.extend_from_slice(&1u16.to_be_bytes()); // numTables
        mismatch_woff1.extend_from_slice(&0u16.to_be_bytes());
        mismatch_woff1.extend_from_slice(&4096u32.to_be_bytes()); // totalSfntSize
        mismatch_woff1.extend_from_slice(&1u16.to_be_bytes());
        mismatch_woff1.extend_from_slice(&0u16.to_be_bytes());
        mismatch_woff1.extend_from_slice(&[0u8; 20]);
        mismatch_woff1.extend_from_slice(b"head");
        mismatch_woff1.extend_from_slice(&64u32.to_be_bytes()); // offset
        mismatch_woff1.extend_from_slice(&(compressed_zeros.len() as u32).to_be_bytes());
        mismatch_woff1.extend_from_slice(&1024u32.to_be_bytes()); // origLength << 64 KiB payload
        mismatch_woff1.extend_from_slice(&0u32.to_be_bytes());
        mismatch_woff1.extend_from_slice(&padded_zeros);
        assert!(unpack_font_bytes(&mismatch_woff1).is_none());

        // WOFF2 header claiming 200 MiB totalSfntSize must be rejected up front.
        let mut bomb_woff2 = vec![0u8; 64];
        bomb_woff2[0..4].copy_from_slice(b"wOF2");
        bomb_woff2[8..12].copy_from_slice(&(64u32).to_be_bytes());
        bomb_woff2[12..14].copy_from_slice(&(1u16).to_be_bytes());
        bomb_woff2[16..20].copy_from_slice(&(200u32 * 1024 * 1024).to_be_bytes());
        bomb_woff2[20..24].copy_from_slice(&(16u32).to_be_bytes());
        assert!(unpack_font_bytes(&bomb_woff2).is_none());
    }

    #[test]
    fn rejects_lied_bbox_extreme_coordinates_and_invalid_units_per_em() {
        // 1. Font with invalid unitsPerEm (< 16) is rejected cleanly.
        for bad_upem_val in [0u16, 1, 15] {
            let mut bad_upem = synthetic_ttf("TinyUPEM", "Regular");
            let num_tables = u16::from_be_bytes([bad_upem[4], bad_upem[5]]) as usize;
            for i in 0..num_tables {
                let base = 12 + i * 16;
                if &bad_upem[base..base + 4] == b"head" {
                    let off = u32::from_be_bytes(bad_upem[base + 8..base + 12].try_into().unwrap())
                        as usize;
                    bad_upem[off + 18..off + 20].copy_from_slice(&bad_upem_val.to_be_bytes());
                }
            }
            assert!(
                render_font_specimen_bytes(&bad_upem, 512, None).is_none(),
                "unitsPerEm={bad_upem_val} (< 16) must be rejected"
            );
        }

        // 2. Crafted extreme-coordinate font: header bbox claims [0, 0, 100, 100], while contour
        //    vertices jump to ±30,000. Must be rejected cleanly and quickly with zero CPU DoS
        //    both at unitsPerEm=1000 and at minimum valid unitsPerEm=16.
        for upem_val in [1000u16, 16u16] {
            let mut lied = synthetic_ttf("LiedBBox", "Regular");
            let num_tables = u16::from_be_bytes([lied[4], lied[5]]) as usize;
            let mut glyf_off = 0usize;
            let mut loca_off = 0usize;
            for i in 0..num_tables {
                let base = 12 + i * 16;
                let tag = &lied[base..base + 4];
                let off =
                    u32::from_be_bytes(lied[base + 8..base + 12].try_into().unwrap()) as usize;
                if tag == b"glyf" {
                    glyf_off = off;
                } else if tag == b"loca" {
                    loca_off = off;
                } else if tag == b"head" {
                    lied[off + 18..off + 20].copy_from_slice(&upem_val.to_be_bytes());
                }
            }
            assert!(glyf_off > 0 && loca_off > 0);
            for g_idx in 0..7usize {
                let g_rel = u32::from_be_bytes(
                    lied[loca_off + g_idx * 4..loca_off + (g_idx + 1) * 4]
                        .try_into()
                        .unwrap(),
                ) as usize;
                let g_start = glyf_off + g_rel;
                lied[g_start + 2..g_start + 4].copy_from_slice(&0i16.to_be_bytes());
                lied[g_start + 4..g_start + 6].copy_from_slice(&0i16.to_be_bytes());
                lied[g_start + 6..g_start + 8].copy_from_slice(&100i16.to_be_bytes());
                lied[g_start + 8..g_start + 10].copy_from_slice(&100i16.to_be_bytes());
                lied[g_start + 18..g_start + 20].copy_from_slice(&30_000i16.to_be_bytes());
                lied[g_start + 22..g_start + 24].copy_from_slice(&(-30_000i16).to_be_bytes());
                lied[g_start + 26..g_start + 28].copy_from_slice(&30_000i16.to_be_bytes());
                lied[g_start + 28..g_start + 30].copy_from_slice(&(-30_000i16).to_be_bytes());
            }
            let start = std::time::Instant::now();
            assert!(
                render_font_specimen_bytes(&lied, 512, None).is_none(),
                "extreme-coordinate glyphs must be rejected for unitsPerEm={upem_val}"
            );
            assert!(
                start.elapsed() < std::time::Duration::from_secs(1),
                "extreme-coordinate rejection must complete quickly without scanline CPU DoS"
            );
        }

        // 3. Direct GlyphRasterBuilder coordinate-bound guard: even if an outline emits huge or
        //    non-finite coordinates or control points far outside (bw, bh), map_point flags
        //    `overflowed` immediately and never feeds extreme lines/curves to ab_glyph_rasterizer.
        let make_builder = || GlyphRasterBuilder {
            rast: Rasterizer::new(32, 32),
            bw: 32.0,
            bh: 32.0,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            start: Point { x: 0.0, y: 0.0 },
            last: Point { x: 0.0, y: 0.0 },
            has_open: false,
            verbs: 0,
            overflowed: false,
        };

        let start = std::time::Instant::now();
        let mut b1 = make_builder();
        b1.move_to(0.0, 0.0);
        b1.line_to(1e9, -1e9);
        b1.close();
        assert!(b1.overflowed, "huge line_to coordinate must set overflowed");

        let mut b2 = make_builder();
        b2.move_to(4.0, -4.0);
        b2.curve_to(30_000.0, -30_000.0, -30_000.0, 30_000.0, 12.0, -12.0);
        b2.close();
        assert!(
            b2.overflowed,
            "extreme cubic control points outside margin must set overflowed"
        );

        let mut b3 = make_builder();
        b3.move_to(f32::NAN, 0.0);
        assert!(b3.overflowed, "NaN coordinate must set overflowed");

        let mut b4 = make_builder();
        b4.move_to(4.0, -4.0);
        b4.quad_to(f32::INFINITY, 0.0, 8.0, -8.0);
        assert!(b4.overflowed, "infinite control point must set overflowed");

        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "bounded coordinate guard must skip out-of-range scanlining instantly"
        );
    }

    /// Points `tag` at `data`, appended to the end of a valid SFNT.
    fn with_table(mut sfnt: Vec<u8>, tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        while !sfnt.len().is_multiple_of(4) {
            sfnt.push(0);
        }
        let offset = sfnt.len() as u32;
        let count = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
        let record = (0..count)
            .map(|i| 12 + i * 16)
            .find(|at| &sfnt[*at..*at + 4] == tag)
            .expect("table record");
        sfnt[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
        sfnt[record + 12..record + 16].copy_from_slice(&(data.len() as u32).to_be_bytes());
        sfnt.extend_from_slice(data);
        sfnt
    }

    /// A Windows full-Unicode `cmap` with one format 12 group.
    fn cmap12(start: u32, end: u32, first_glyph: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [0u16, 1, 3, 10] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(&12u32.to_be_bytes());
        out.extend_from_slice(&[0, 12, 0, 0]);
        for v in [28u32, 0, 1, start, end, first_glyph] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out
    }

    /// A font whose 'A' is a composite of two copies of the next glyph, 30 levels deep.
    fn composite_bomb(leaf: &[u8]) -> Vec<u8> {
        const LEVELS: u16 = 30;
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for gid in 0..=LEVELS {
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
            if gid == LEVELS {
                glyf.extend_from_slice(leaf);
            } else {
                glyf.extend_from_slice(&(-1i16).to_be_bytes());
                glyf.extend_from_slice(&[0; 8]);
                for more in [0x20u16, 0] {
                    // ARGS_ARE_XY_VALUES with byte offsets.
                    glyf.extend_from_slice(&(0x0002 | more).to_be_bytes());
                    glyf.extend_from_slice(&(gid + 1).to_be_bytes());
                    glyf.extend_from_slice(&[0, 0]);
                }
            }
            while glyf.len() % 4 != 0 {
                glyf.push(0);
            }
        }
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        let mut maxp = vec![0u8; 32];
        maxp[1] = 1;
        maxp[4..6].copy_from_slice(&(LEVELS + 1).to_be_bytes());
        let sfnt = synthetic_ttf("Bomb", "Regular");
        let sfnt = with_table(sfnt, b"maxp", &maxp);
        let sfnt = with_table(sfnt, b"loca", &loca);
        with_table(sfnt, b"glyf", &glyf)
    }

    #[test]
    fn a_cmap_group_covering_every_code_point_is_not_walked() {
        // Nothing the group maps to exists, so the specimen samples the cmap, then glyph ids.
        let font = with_table(
            synthetic_ttf("Huge Cmap", "Regular"),
            b"cmap",
            &cmap12(0, u32::MAX, 40_000),
        );
        let started = Instant::now();
        let card = render_font_specimen_bytes(&font, 256, None).expect("glyph id fallback");
        assert!(count_dark_pixels(&card) > 0);
        assert!(started.elapsed() < FONT_TIME_LIMIT);
    }

    #[test]
    fn exponential_composite_glyphs_stop_at_the_time_limit() {
        let mut rect = Vec::new();
        for v in [1i16, 0, 0, 500, 700, 3, 0] {
            rect.extend_from_slice(&v.to_be_bytes());
        }
        rect.extend_from_slice(&[1, 1, 1, 1]);
        for v in [0i16, 500, 0, -500, 0, 0, 700, 0] {
            rect.extend_from_slice(&v.to_be_bytes());
        }
        // The second leaf has no contours, so the parser never calls back while it walks.
        for leaf in [rect, vec![0u8; 12]] {
            let started = Instant::now();
            let limit = Duration::from_millis(200);
            assert!(render_font_specimen_vec(composite_bomb(&leaf), 256, None, limit).is_none());
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        // The same file is refused at once from now on, and other fonts still render.
        let started = Instant::now();
        assert!(render_font_specimen_bytes(&composite_bomb(&[0u8; 12]), 256, None).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(render_font_specimen_bytes(&synthetic_ttf("Fine", "Bold"), 256, None).is_some());
    }
}
