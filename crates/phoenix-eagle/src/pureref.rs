//! Clean-room PureRef `.pur` scene parser and image extractor (PureRef 1.x and 2.x).
//!
//! PureRef stores scenes using Qt `QDataStream` big-endian binary serialization and `qCompress`
//! (4-byte big-endian uncompressed length prefix followed by an RFC 1950 zlib stream):
//!
//! - **PureRef 1.x**: `PUR\0` (major = 1) or legacy `PUR1` / `QDataStream` version-string header
//!   followed by a `qCompress`-compressed or uncompressed scene stream containing global canvas
//!   properties (`QColor` background, viewport), image items (`QTransform`, position, size,
//!   z-value, opacity, grayscale, crop mode, linked path, and embedded PNG/JPEG/WebP/GIF/BMP,
//!   Qt `QImage`, `qCompress`, or raw pixel payloads), text notes, and optional unsupported records.
//! - **PureRef 2.x**: `PUR\0` (major = 2) or `PUR2` chunked container with length-delimited
//!   4-byte tagged chunks (`SCEN`, `IMGD` shared image table, `IMAG` image placements, `NOTE`/`TEXT`
//!   sticky notes, `DRAW`/`STRK` freehand drawings, and unknown future chunks skipped cleanly).
//!   Any chunk may be individually `qCompress`-compressed.
//!
//! Security invariants:
//! - Zero `unsafe` code.
//! - All length prefixes and `qCompress` declared uncompressed sizes are checked against
//!   [`PurerefLimits`] *before* allocating, and zlib streams are decoded via bounded `Read::take`
//!   with decompression-ratio enforcement so zip bombs can never OOM.
//! - Embedded images are extracted into a private `TempDir` (`0o700` on Unix) owned by
//!   [`ExtractedPurerefScene`]; dropping it removes all temporary files automatically.
//! - Linked local image paths reject NUL bytes, control characters, relative traversal (`..`),
//!   symlinks / reparse points, and non-regular files, recording skipped entries in the report
//!   without failing the rest of the board.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::ZlibDecoder;
use phoenix_core::board::{
    DEFAULT_NOTE_HEIGHT, DEFAULT_NOTE_WIDTH, MAX_BOARD_NOTE_CHARS, MAX_COORD_ABS, MAX_ITEM_EXTENT,
    MAX_ITEMS_PER_BOARD, MAX_VIEWPORT_ZOOM, MIN_ITEM_EXTENT, MIN_VIEWPORT_ZOOM, is_valid_hex_color,
    sanitize_board_note,
};
use phoenix_core::{PhoenixError, Result, sanitize_filename};

/// Magic prefix for PureRef container files (`PUR\0`).
pub const PUR_MAGIC: &[u8; 4] = b"PUR\0";
/// Legacy v1 alternate magic prefix (`PUR1`).
pub const PUR1_MAGIC: &[u8; 4] = b"PUR1";
/// Modern v2 alternate magic prefix (`PUR2`).
pub const PUR2_MAGIC: &[u8; 4] = b"PUR2";

/// Minimum opacity kept on imported canvas items so cards remain visible and interactive.
pub const MIN_PUREREF_OPACITY: f32 = 0.05;

/// Small-payload floor (64 KiB) below which decompression-ratio checks do not trigger on tiny
/// compressible headers.
const RATIO_CHECK_FLOOR_BYTES: u64 = 64 * 1024;
/// Maximum initial Vec pre-allocation when decoding untrusted compressed or byte-array lengths.
const MAX_PREALLOC_BYTES: usize = 64 * 1024;
/// Maximum UTF-16 byte length for any single `QString` field (names, paths, notes).
const MAX_QSTRING_BYTES: u64 = 1024 * 1024;

/// Strict security and resource limits enforced while parsing a `.pur` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PurerefLimits {
    /// Maximum `.pur` file size on disk.
    pub max_file_bytes: u64,
    /// Maximum uncompressed bytes for any single `qCompress` / zlib stream.
    pub max_uncompressed_bytes: u64,
    /// Maximum bytes allowed for any single embedded or linked image.
    pub max_single_image_bytes: u64,
    /// Maximum total bytes written across all extracted embedded images.
    pub max_total_extracted_bytes: u64,
    /// Maximum number of placed items (images + notes) kept for the board.
    pub max_items: usize,
    /// Hard upper bound on raw records / chunks declared by a file before rejecting as corrupt.
    pub max_raw_records: usize,
    /// Maximum Unicode scalar values kept per note.
    pub max_note_chars: usize,
    /// Maximum allowed decompression expansion ratio (output / compressed) above 64 KiB.
    pub max_decompression_ratio: u64,
}

impl Default for PurerefLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 512 * 1024 * 1024,             // 512 MiB
            max_uncompressed_bytes: 512 * 1024 * 1024,     // 512 MiB
            max_single_image_bytes: 128 * 1024 * 1024,     // 128 MiB
            max_total_extracted_bytes: 1024 * 1024 * 1024, // 1 GiB
            max_items: MAX_ITEMS_PER_BOARD,
            max_raw_records: 10_000,
            max_note_chars: MAX_BOARD_NOTE_CHARS,
            max_decompression_ratio: 100,
        }
    }
}

/// Detected PureRef scene format version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurerefVersion {
    V1 { minor: u16, patch: u16 },
    V2 { minor: u16, patch: u16 },
}

impl std::fmt::Display for PurerefVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::V1 { minor, patch } => write!(f, "1.{minor}.{patch}"),
            Self::V2 { minor, patch } => write!(f, "2.{minor}.{patch}"),
        }
    }
}

/// Where an imported PureRef image's bytes live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PurerefImageSource {
    /// Embedded image extracted into the private `TempDir` owned by [`ExtractedPurerefScene`].
    Embedded(PathBuf),
    /// Existing local regular file referenced by path (validated against traversal and symlinks).
    Linked(PathBuf),
}

impl PurerefImageSource {
    pub fn path(&self) -> &Path {
        match self {
            Self::Embedded(p) | Self::Linked(p) => p.as_path(),
        }
    }
}

/// One parsed image item from a PureRef `.pur` scene.
#[derive(Debug, Clone, PartialEq)]
pub struct PurerefImageItem {
    pub name: String,
    pub source: PurerefImageSource,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub z_index: i32,
    pub flip_h: bool,
    pub grayscale: bool,
    pub rotation_deg: f32,
    pub opacity: f32,
    pub has_non_rectangular_crop: bool,
}

/// One parsed standalone text note from a PureRef `.pur` scene.
#[derive(Debug, Clone, PartialEq)]
pub struct PurerefNoteItem {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub z_index: i32,
    pub rotation_deg: f32,
    pub opacity: f32,
}

/// Structured counts of elements skipped or degraded during `.pur` parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurerefSkipped {
    /// Linked local image files that do not exist on disk.
    pub missing_linked: usize,
    /// Linked local image paths rejected for safety (traversal, NUL, symlink, non-regular file).
    pub unsafe_linked: usize,
    /// PureRef 2.x freehand drawings / strokes skipped cleanly.
    pub unsupported_drawings: usize,
    /// Image items carrying non-rectangular crop masks (imported uncropped with warning).
    pub non_rectangular_crops: usize,
    /// Unknown chunk or item types skipped cleanly.
    pub unknown_elements: usize,
    /// Items beyond `limits.max_items` (`MAX_ITEMS_PER_BOARD`) omitted to fit board bounds.
    pub truncated_over_limit: usize,
    /// Embedded images that were empty, malformed, or unsupported.
    pub invalid_images: usize,
}

impl PurerefSkipped {
    pub fn total_skipped(&self) -> usize {
        self.missing_linked
            + self.unsafe_linked
            + self.unsupported_drawings
            + self.unknown_elements
            + self.truncated_over_limit
            + self.invalid_images
    }
}

/// Safely extracted `.pur` scene inside a private temporary directory.
/// Dropping this value removes the temporary directory automatically.
#[derive(Debug)]
pub struct ExtractedPurerefScene {
    _temp_dir: tempfile::TempDir,
    pub version: PurerefVersion,
    pub background_hex: Option<String>,
    pub viewport: Option<(f32, f32, f32)>,
    pub images: Vec<PurerefImageItem>,
    pub notes: Vec<PurerefNoteItem>,
    pub skipped: PurerefSkipped,
    pub warnings: Vec<String>,
}

/// Returns `true` when `path` has a `.pur` extension (case-insensitive).
pub fn is_pureref_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pur"))
}

/// Parses and extracts a PureRef `.pur` scene file using default [`PurerefLimits`].
pub fn extract_pureref(path: &Path) -> Result<ExtractedPurerefScene> {
    extract_pureref_with_limits(path, PurerefLimits::default())
}

/// Parses and extracts a PureRef `.pur` scene file enforcing strict security `limits`.
pub fn extract_pureref_with_limits(
    path: &Path,
    limits: PurerefLimits,
) -> Result<ExtractedPurerefScene> {
    phoenix_db::layout::require_plain(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(PhoenixError::InvalidInput(
            "PureRef scene path is not a regular file".into(),
        ));
    }
    if meta.len() == 0 {
        return Err(PhoenixError::InvalidInput(
            "PureRef scene file is empty".into(),
        ));
    }
    if meta.len() > limits.max_file_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef scene exceeds maximum file size ({} bytes)",
            limits.max_file_bytes
        )));
    }

    let file = File::open(path)?;
    let raw = read_bounded(file, limits.max_file_bytes)?;
    parse_pureref_bytes(&raw, limits)
}

/// Parses a PureRef `.pur` byte buffer into a validated [`ExtractedPurerefScene`].
pub fn parse_pureref_bytes(raw: &[u8], limits: PurerefLimits) -> Result<ExtractedPurerefScene> {
    parse_pureref_bytes_in(raw, limits, None)
}

fn parse_pureref_bytes_in(
    raw: &[u8],
    limits: PurerefLimits,
    temp_parent: Option<&Path>,
) -> Result<ExtractedPurerefScene> {
    if raw.len() as u64 > limits.max_file_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef scene exceeds maximum file size ({} bytes)",
            limits.max_file_bytes
        )));
    }
    if raw.len() < 8 {
        return Err(PhoenixError::InvalidInput(
            "truncated PureRef .pur file header".into(),
        ));
    }

    let temp_dir = create_private_tempdir_in(temp_parent)?;
    let mut ctx = ExtractCtx {
        root: temp_dir.path().to_path_buf(),
        limits,
        total_extracted_bytes: 0,
        next_image_seq: 1,
        images: Vec::new(),
        notes: Vec::new(),
        skipped: PurerefSkipped::default(),
        warnings: Vec::new(),
        background_hex: None,
        viewport: None,
    };

    let version = if &raw[..4] == PUR_MAGIC {
        let mut cursor = QtStream::new(&raw[4..]);
        let major = cursor.read_u16("header.major")?;
        let minor = cursor.read_u16("header.minor")?;
        let patch = cursor.read_u16("header.patch")?;
        let flags = cursor.read_u16("header.flags")?;
        match major {
            1 => {
                parse_v1_body(&mut cursor, flags, &mut ctx)?;
                PurerefVersion::V1 { minor, patch }
            }
            2 => {
                parse_v2_body(&mut cursor, flags, &mut ctx)?;
                PurerefVersion::V2 { minor, patch }
            }
            other => {
                return Err(PhoenixError::InvalidInput(format!(
                    "unsupported PureRef format major version {other}"
                )));
            }
        }
    } else if &raw[..4] == PUR1_MAGIC {
        let mut cursor = QtStream::new(&raw[4..]);
        let minor = cursor.read_u16("pur1.minor")?;
        let patch = cursor.read_u16("pur1.patch")?;
        let flags = cursor.read_u16("pur1.flags")?;
        parse_v1_body(&mut cursor, flags, &mut ctx)?;
        PurerefVersion::V1 { minor, patch }
    } else if &raw[..4] == PUR2_MAGIC {
        let mut cursor = QtStream::new(&raw[4..]);
        let minor = cursor.read_u16("pur2.minor")?;
        let patch = cursor.read_u16("pur2.patch")?;
        let flags = cursor.read_u16("pur2.flags")?;
        parse_v2_body(&mut cursor, flags, &mut ctx)?;
        PurerefVersion::V2 { minor, patch }
    } else if let Some((ver, flags, rest_offset)) = try_parse_legacy_qdatastream_header(raw)? {
        let mut cursor = QtStream::new(&raw[rest_offset..]);
        match ver {
            PurerefVersion::V1 { .. } => parse_v1_body(&mut cursor, flags, &mut ctx)?,
            PurerefVersion::V2 { .. } => parse_v2_body(&mut cursor, flags, &mut ctx)?,
        }
        ver
    } else {
        return Err(PhoenixError::InvalidInput(
            "invalid PureRef .pur file: unrecognized magic header".into(),
        ));
    };

    Ok(ExtractedPurerefScene {
        _temp_dir: temp_dir,
        version,
        background_hex: ctx.background_hex,
        viewport: ctx.viewport,
        images: ctx.images,
        notes: ctx.notes,
        skipped: ctx.skipped,
        warnings: ctx.warnings,
    })
}

/// Checks for legacy Qt `QDataStream` PureRef 1.x headers that start with a UTF-16BE `QString`
/// version tag (e.g. `"PureRef 1.11.1"` or `"1.11.1"`) followed by `u16` flags.
fn try_parse_legacy_qdatastream_header(raw: &[u8]) -> Result<Option<(PurerefVersion, u16, usize)>> {
    if raw.len() < 12 {
        return Ok(None);
    }
    let byte_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    // Reasonable version string: 3..=32 UTF-16 code units (6..=64 bytes, even).
    if !(6..=64).contains(&byte_len) || !byte_len.is_multiple_of(2) || raw.len() < 4 + byte_len + 2
    {
        return Ok(None);
    }
    let mut cursor = QtStream::new(raw);
    let Some(tag) = cursor.read_qstring(64)? else {
        return Ok(None);
    };
    let trimmed = tag.trim();
    let ver_str = trimmed
        .strip_prefix("PureRef")
        .or_else(|| trimmed.strip_prefix("PUREREF"))
        .map(str::trim)
        .unwrap_or(trimmed);
    let mut parts = ver_str.split('.');
    let Ok(major) = parts.next().unwrap_or("").parse::<u16>() else {
        return Ok(None);
    };
    let Ok(minor) = parts.next().unwrap_or("").parse::<u16>() else {
        return Ok(None);
    };
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if major != 1 && major != 2 {
        return Ok(None);
    }
    let flags = cursor.read_u16("legacy.flags")?;
    let version = if major == 1 {
        PurerefVersion::V1 { minor, patch }
    } else {
        PurerefVersion::V2 { minor, patch }
    };
    Ok(Some((version, flags, cursor.pos)))
}

// ── PureRef 1.x parser ───────────────────────────────────────────────────────────────────────

const FLAG_COMPRESSED: u16 = 0x0001;

const V1_REC_IMAGE: u8 = 1;
const V1_REC_NOTE: u8 = 2;
const V1_REC_DRAWING: u8 = 3;

const CROP_NONE: u8 = 0;
const CROP_RECT: u8 = 1;
const CROP_NON_RECT: u8 = 2;

fn parse_v1_body(cursor: &mut QtStream<'_>, flags: u16, ctx: &mut ExtractCtx) -> Result<()> {
    let owned_body: Vec<u8>;
    let body_slice: &[u8] = if flags & FLAG_COMPRESSED != 0 {
        let compressed = cursor.read_remaining();
        owned_body = quncompress_bounded(
            compressed,
            ctx.limits.max_uncompressed_bytes,
            ctx.limits.max_decompression_ratio,
        )?;
        &owned_body
    } else {
        cursor.read_remaining()
    };

    let mut s = QtStream::new(body_slice);
    ctx.background_hex = s.read_qcolor()?;
    let has_viewport = s.read_bool("v1.has_viewport")?;
    if has_viewport {
        let vx = s.read_f64("v1.viewport_x")?;
        let vy = s.read_f64("v1.viewport_y")?;
        let vz = s.read_f64("v1.viewport_zoom")?;
        ctx.viewport = sanitize_viewport(vx, vy, vz);
    }

    let record_count = s.read_u32("v1.record_count")? as usize;
    if record_count > ctx.limits.max_raw_records {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef scene declares {record_count} items, exceeding safety limit of {}",
            ctx.limits.max_raw_records
        )));
    }

    for idx in 0..record_count {
        let rec_type = s.read_u8("v1.record_type")?;
        match rec_type {
            V1_REC_IMAGE => {
                let name = s.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let linked_path = s.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let transform = s.read_qtransform()?;
                let pos_x = s.read_f64("v1.img.pos_x")?;
                let pos_y = s.read_f64("v1.img.pos_y")?;
                let base_w = s.read_f64("v1.img.base_w")?;
                let base_h = s.read_f64("v1.img.base_h")?;
                let z_val = s.read_f64("v1.img.z")?;
                let opacity = s.read_f64("v1.img.opacity")?;
                let grayscale = s.read_bool("v1.img.grayscale")?;
                let crop_mode = s.read_u8("v1.img.crop_mode")?;
                let payload = s.read_qbytearray(ctx.limits.max_single_image_bytes)?;

                if ctx.placed_count() >= ctx.limits.max_items {
                    ctx.skipped.truncated_over_limit += 1;
                    continue;
                }

                let geom = ItemGeometryInput {
                    name,
                    linked_path,
                    transform,
                    pos_x,
                    pos_y,
                    base_w,
                    base_h,
                    z_val,
                    opacity,
                    grayscale,
                    crop_mode,
                };
                ctx.ingest_image_record(geom, payload.as_deref(), None)?;
            }
            V1_REC_NOTE => {
                let raw_text = s.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let pos_x = s.read_f64("v1.note.pos_x")?;
                let pos_y = s.read_f64("v1.note.pos_y")?;
                let width = s.read_f64("v1.note.width")?;
                let height = s.read_f64("v1.note.height")?;
                let z_val = s.read_f64("v1.note.z")?;
                let rotation_deg = s.read_f64("v1.note.rotation")?;
                let opacity = s.read_f64("v1.note.opacity")?;

                if ctx.placed_count() >= ctx.limits.max_items {
                    ctx.skipped.truncated_over_limit += 1;
                    continue;
                }

                ctx.ingest_note_record(
                    &raw_text,
                    pos_x,
                    pos_y,
                    width,
                    height,
                    z_val,
                    rotation_deg,
                    opacity,
                );
            }
            V1_REC_DRAWING => {
                let _ = s.read_qbytearray(ctx.limits.max_uncompressed_bytes)?;
                ctx.skipped.unsupported_drawings += 1;
                ctx.push_warning(format!(
                    "Skipped unsupported freehand drawing record #{idx}"
                ));
            }
            other => {
                let _ = s.read_qbytearray(ctx.limits.max_uncompressed_bytes)?;
                ctx.skipped.unknown_elements += 1;
                ctx.push_warning(format!("Skipped unknown PureRef 1.x record type {other}"));
            }
        }
    }

    if ctx.skipped.truncated_over_limit > 0 {
        ctx.push_warning(format!(
            "Truncated {} item(s) beyond board limit ({})",
            ctx.skipped.truncated_over_limit, ctx.limits.max_items
        ));
    }

    Ok(())
}

// ── PureRef 2.x chunked container parser ─────────────────────────────────────────────────────

const V2_SRC_ASSET_REF: u8 = 0;
const V2_SRC_INLINE: u8 = 1;
const V2_SRC_LINKED: u8 = 2;

struct ExtractedAsset {
    path: PathBuf,
    natural_size: Option<(u32, u32)>,
    name: String,
}

fn parse_v2_body(cursor: &mut QtStream<'_>, flags: u16, ctx: &mut ExtractCtx) -> Result<()> {
    let owned_body: Vec<u8>;
    let body_slice: &[u8] = if flags & FLAG_COMPRESSED != 0 {
        let compressed = cursor.read_remaining();
        owned_body = quncompress_bounded(
            compressed,
            ctx.limits.max_uncompressed_bytes,
            ctx.limits.max_decompression_ratio,
        )?;
        &owned_body
    } else {
        cursor.read_remaining()
    };

    let mut s = QtStream::new(body_slice);
    let chunk_count = s.read_u32("v2.chunk_count")? as usize;
    if chunk_count > ctx.limits.max_raw_records {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef 2.x scene declares {chunk_count} chunks, exceeding safety limit of {}",
            ctx.limits.max_raw_records
        )));
    }

    let mut shared_assets: HashMap<u32, ExtractedAsset> = HashMap::new();

    for chunk_idx in 0..chunk_count {
        let tag_bytes = s.read_bytes(4, "v2.chunk.tag")?;
        let tag: [u8; 4] = [tag_bytes[0], tag_bytes[1], tag_bytes[2], tag_bytes[3]];
        let chunk_flags = s.read_u16("v2.chunk.flags")?;
        let payload_len = s.read_u32("v2.chunk.len")? as usize;
        if payload_len as u64 > ctx.limits.max_uncompressed_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef chunk #{chunk_idx} declares {payload_len} bytes, exceeding limit ({})",
                ctx.limits.max_uncompressed_bytes
            )));
        }
        let raw_payload = s.read_bytes(payload_len, "v2.chunk.payload")?;

        // Fast skip for unsupported/unknown chunks before decompressing unless needed.
        match &tag {
            b"DRAW" | b"STRK" => {
                ctx.skipped.unsupported_drawings += 1;
                ctx.push_warning(format!(
                    "Skipped unsupported PureRef 2.x freehand drawing chunk #{chunk_idx}"
                ));
                continue;
            }
            b"SCEN" | b"IMGD" | b"IMAG" | b"NOTE" | b"TEXT" => {}
            _ => {
                ctx.skipped.unknown_elements += 1;
                let tag_label = String::from_utf8_lossy(&tag);
                ctx.push_warning(format!(
                    "Skipped unknown PureRef 2.x chunk `{tag_label}` (#{chunk_idx})"
                ));
                continue;
            }
        }

        let owned_chunk: Vec<u8>;
        let chunk_bytes: &[u8] = if chunk_flags & FLAG_COMPRESSED != 0 {
            owned_chunk = quncompress_bounded(
                raw_payload,
                ctx.limits.max_uncompressed_bytes,
                ctx.limits.max_decompression_ratio,
            )?;
            &owned_chunk
        } else {
            raw_payload
        };

        let mut c = QtStream::new(chunk_bytes);
        match &tag {
            b"SCEN" => {
                let _version_str = c.read_qstring(256)?;
                let has_bg = c.read_bool("v2.scen.has_bg")?;
                if has_bg {
                    ctx.background_hex = c.read_qcolor()?;
                }
                let has_viewport = c.read_bool("v2.scen.has_viewport")?;
                if has_viewport {
                    let vx = c.read_f64("v2.scen.viewport_x")?;
                    let vy = c.read_f64("v2.scen.viewport_y")?;
                    let vz = c.read_f64("v2.scen.viewport_zoom")?;
                    ctx.viewport = sanitize_viewport(vx, vy, vz);
                }
            }
            b"IMGD" => {
                let asset_id = c.read_u32("v2.imgd.asset_id")?;
                let name = c.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let payload = c.read_qbytearray(ctx.limits.max_single_image_bytes)?;
                if let Some(bytes) = payload.as_deref() {
                    if let Some(written) = ctx.write_embedded_image(bytes, &name)? {
                        shared_assets.insert(
                            asset_id,
                            ExtractedAsset {
                                path: written.path,
                                natural_size: written.natural_size,
                                name,
                            },
                        );
                    } else {
                        ctx.skipped.invalid_images += 1;
                        ctx.push_warning(format!(
                            "Skipped malformed embedded image asset #{asset_id}"
                        ));
                    }
                } else {
                    ctx.skipped.invalid_images += 1;
                    ctx.push_warning(format!("Skipped empty embedded image asset #{asset_id}"));
                }
            }
            b"IMAG" => {
                let src_kind = c.read_u8("v2.imag.src_kind")?;
                let (asset_ref, inline_bytes) = match src_kind {
                    V2_SRC_ASSET_REF => {
                        let asset_id = c.read_u32("v2.imag.asset_id")?;
                        (Some(asset_id), None)
                    }
                    V2_SRC_INLINE => {
                        let data = c.read_qbytearray(ctx.limits.max_single_image_bytes)?;
                        (None, data)
                    }
                    V2_SRC_LINKED => (None, None),
                    other => {
                        ctx.skipped.unknown_elements += 1;
                        ctx.push_warning(format!(
                            "Skipped image chunk with unknown source kind {other}"
                        ));
                        continue;
                    }
                };
                let name = c.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let linked_path = c.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let transform = c.read_qtransform()?;
                let pos_x = c.read_f64("v2.imag.pos_x")?;
                let pos_y = c.read_f64("v2.imag.pos_y")?;
                let base_w = c.read_f64("v2.imag.base_w")?;
                let base_h = c.read_f64("v2.imag.base_h")?;
                let z_val = c.read_f64("v2.imag.z")?;
                let opacity = c.read_f64("v2.imag.opacity")?;
                let grayscale = c.read_bool("v2.imag.grayscale")?;
                let crop_mode = c.read_u8("v2.imag.crop_mode")?;

                if ctx.placed_count() >= ctx.limits.max_items {
                    ctx.skipped.truncated_over_limit += 1;
                    continue;
                }

                let geom = ItemGeometryInput {
                    name,
                    linked_path,
                    transform,
                    pos_x,
                    pos_y,
                    base_w,
                    base_h,
                    z_val,
                    opacity,
                    grayscale,
                    crop_mode,
                };
                let resolved_asset = asset_ref.and_then(|id| shared_assets.get(&id));
                ctx.ingest_image_record(geom, inline_bytes.as_deref(), resolved_asset)?;
            }
            b"NOTE" | b"TEXT" => {
                let raw_text = c.read_qstring(MAX_QSTRING_BYTES)?.unwrap_or_default();
                let pos_x = c.read_f64("v2.note.pos_x")?;
                let pos_y = c.read_f64("v2.note.pos_y")?;
                let width = c.read_f64("v2.note.width")?;
                let height = c.read_f64("v2.note.height")?;
                let z_val = c.read_f64("v2.note.z")?;
                let rotation_deg = c.read_f64("v2.note.rotation")?;
                let opacity = c.read_f64("v2.note.opacity")?;

                if ctx.placed_count() >= ctx.limits.max_items {
                    ctx.skipped.truncated_over_limit += 1;
                    continue;
                }

                ctx.ingest_note_record(
                    &raw_text,
                    pos_x,
                    pos_y,
                    width,
                    height,
                    z_val,
                    rotation_deg,
                    opacity,
                );
            }
            _ => unreachable!("filtered above"),
        }
    }

    if ctx.skipped.truncated_over_limit > 0 {
        ctx.push_warning(format!(
            "Truncated {} item(s) beyond board limit ({})",
            ctx.skipped.truncated_over_limit, ctx.limits.max_items
        ));
    }

    Ok(())
}

// ── Extraction Context & Normalization ───────────────────────────────────────────────────────

struct ExtractCtx {
    root: PathBuf,
    limits: PurerefLimits,
    total_extracted_bytes: u64,
    next_image_seq: usize,
    images: Vec<PurerefImageItem>,
    notes: Vec<PurerefNoteItem>,
    skipped: PurerefSkipped,
    warnings: Vec<String>,
    background_hex: Option<String>,
    viewport: Option<(f32, f32, f32)>,
}

struct ItemGeometryInput {
    name: String,
    linked_path: String,
    transform: DecomposedTransform,
    pos_x: f64,
    pos_y: f64,
    base_w: f64,
    base_h: f64,
    z_val: f64,
    opacity: f64,
    grayscale: bool,
    crop_mode: u8,
}

struct WrittenImage {
    path: PathBuf,
    natural_size: Option<(u32, u32)>,
}

impl ExtractCtx {
    fn placed_count(&self) -> usize {
        self.images.len() + self.notes.len()
    }

    fn push_warning(&mut self, msg: String) {
        if self.warnings.len() < 64 {
            self.warnings.push(msg);
        }
    }

    fn write_embedded_image(
        &mut self,
        raw_payload: &[u8],
        hint_name: &str,
    ) -> Result<Option<WrittenImage>> {
        if raw_payload.is_empty() {
            return Ok(None);
        }
        let Some((img_bytes, ext)) = decode_embedded_image_payload(raw_payload, &self.limits)?
        else {
            return Ok(None);
        };
        if img_bytes.len() as u64 > self.limits.max_single_image_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "embedded image exceeds maximum single-image size ({} bytes)",
                self.limits.max_single_image_bytes
            )));
        }
        let new_total = self
            .total_extracted_bytes
            .saturating_add(img_bytes.len() as u64);
        if new_total > self.limits.max_total_extracted_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "total extracted images exceed limit ({} bytes)",
                self.limits.max_total_extracted_bytes
            )));
        }

        let natural_size = probe_dimensions_from_bytes(&img_bytes);
        let seq = self.next_image_seq;
        self.next_image_seq += 1;

        let stem = sanitize_image_stem(hint_name, seq);
        let file_name = format!("{stem}_{seq:04}.{ext}");
        let dest = self.root.join(&file_name);
        let mut out = File::create(&dest)?;
        out.write_all(&img_bytes)?;
        self.total_extracted_bytes = new_total;

        Ok(Some(WrittenImage {
            path: dest,
            natural_size,
        }))
    }

    fn ingest_image_record(
        &mut self,
        geom: ItemGeometryInput,
        inline_bytes: Option<&[u8]>,
        shared_asset: Option<&ExtractedAsset>,
    ) -> Result<()> {
        let mut effective_name = geom.name.clone();
        let (source, natural_size) = if let Some(asset) = shared_asset {
            if effective_name.trim().is_empty() {
                effective_name = asset.name.clone();
            }
            (
                PurerefImageSource::Embedded(asset.path.clone()),
                asset.natural_size,
            )
        } else if let Some(bytes) = inline_bytes.filter(|b| !b.is_empty()) {
            match self.write_embedded_image(bytes, &effective_name)? {
                Some(written) => (
                    PurerefImageSource::Embedded(written.path),
                    written.natural_size,
                ),
                None => {
                    self.skipped.invalid_images += 1;
                    self.push_warning("Skipped image with unrecognized embedded format".into());
                    return Ok(());
                }
            }
        } else if !geom.linked_path.trim().is_empty() {
            match validate_linked_image_path(&geom.linked_path, self.limits.max_single_image_bytes)
            {
                LinkedPathCheck::Valid(canon) => {
                    let dims = image::ImageReader::open(&canon)
                        .ok()
                        .and_then(|r| r.with_guessed_format().ok())
                        .and_then(|r| r.into_dimensions().ok());
                    if effective_name.trim().is_empty()
                        && let Some(stem) = canon.file_stem().and_then(|s| s.to_str())
                    {
                        effective_name = stem.to_string();
                    }
                    (PurerefImageSource::Linked(canon), dims)
                }
                LinkedPathCheck::Missing(label) => {
                    self.skipped.missing_linked += 1;
                    self.push_warning(format!("Skipped missing linked image: {label}"));
                    return Ok(());
                }
                LinkedPathCheck::Unsafe(reason) => {
                    self.skipped.unsafe_linked += 1;
                    self.push_warning(format!("Skipped unsafe linked image path: {reason}"));
                    return Ok(());
                }
            }
        } else {
            self.skipped.invalid_images += 1;
            self.push_warning(
                "Skipped image item with neither embedded data nor linked path".into(),
            );
            return Ok(());
        };

        let has_non_rectangular_crop = geom.crop_mode == CROP_NON_RECT;
        if has_non_rectangular_crop {
            self.skipped.non_rectangular_crops += 1;
            self.push_warning(format!(
                "Image `{}` has a non-rectangular crop mask; imported uncropped",
                if effective_name.trim().is_empty() {
                    "untitled"
                } else {
                    effective_name.trim()
                }
            ));
        } else if geom.crop_mode != CROP_NONE && geom.crop_mode != CROP_RECT {
            self.skipped.non_rectangular_crops += 1;
            self.push_warning(format!(
                "Image `{}` has an unsupported crop mode ({}); imported uncropped",
                if effective_name.trim().is_empty() {
                    "untitled"
                } else {
                    effective_name.trim()
                },
                geom.crop_mode
            ));
        }

        let (fallback_w, fallback_h) = natural_size
            .filter(|&(w, h)| w > 0 && h > 0)
            .map_or((320.0, 240.0), |(w, h)| (f64::from(w), f64::from(h)));

        let base_w = if geom.base_w.is_finite() && geom.base_w > 0.0 {
            geom.base_w
        } else {
            fallback_w
        };
        let base_h = if geom.base_h.is_finite() && geom.base_h > 0.0 {
            geom.base_h
        } else {
            fallback_h
        };

        let width = clamp_extent((base_w * geom.transform.sx) as f32);
        let height = clamp_extent((base_h * geom.transform.sy) as f32);
        let x = clamp_coord((geom.pos_x + geom.transform.tx) as f32);
        let y = clamp_coord((geom.pos_y + geom.transform.ty) as f32);
        let rotation_deg = normalize_rotation(geom.transform.rotation_deg);
        let opacity = clamp_opacity(geom.opacity);
        let z_index = normalize_z(geom.z_val, self.placed_count());

        let name = if effective_name.trim().is_empty() {
            format!("pureref_image_{:04}", self.images.len() + 1)
        } else {
            effective_name.trim().to_string()
        };

        self.images.push(PurerefImageItem {
            name,
            source,
            x,
            y,
            width,
            height,
            z_index,
            flip_h: geom.transform.flip_h,
            grayscale: geom.grayscale,
            rotation_deg,
            opacity,
            has_non_rectangular_crop,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_note_record(
        &mut self,
        raw_text: &str,
        pos_x: f64,
        pos_y: f64,
        width: f64,
        height: f64,
        z_val: f64,
        rotation_deg: f64,
        opacity: f64,
    ) {
        let plain = strip_simple_html(raw_text);
        let Some(mut text) = sanitize_board_note(&plain) else {
            return;
        };
        if text.chars().count() > self.limits.max_note_chars {
            text = text.chars().take(self.limits.max_note_chars).collect();
        }
        let w = if width.is_finite() && width > 0.0 {
            clamp_extent(width as f32)
        } else {
            DEFAULT_NOTE_WIDTH
        };
        let h = if height.is_finite() && height > 0.0 {
            clamp_extent(height as f32)
        } else {
            DEFAULT_NOTE_HEIGHT
        };
        self.notes.push(PurerefNoteItem {
            text,
            x: clamp_coord(pos_x as f32),
            y: clamp_coord(pos_y as f32),
            width: w,
            height: h,
            z_index: normalize_z(z_val, self.placed_count()),
            rotation_deg: normalize_rotation(rotation_deg),
            opacity: clamp_opacity(opacity),
        });
    }
}

// ── Qt QDataStream Big-Endian Reader ─────────────────────────────────────────────────────────

struct QtStream<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> QtStream<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_remaining(&mut self) -> &'a [u8] {
        let slice = &self.data[self.pos..];
        self.pos = self.data.len();
        slice
    }

    fn read_bytes(&mut self, len: usize, field: &str) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or_else(|| {
            PhoenixError::InvalidInput(format!("truncated PureRef field `{field}`"))
        })?;
        if end > self.data.len() {
            return Err(PhoenixError::InvalidInput(format!(
                "truncated PureRef field `{field}` (needed {len} bytes, {} remaining)",
                self.remaining()
            )));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self, field: &str) -> Result<u8> {
        Ok(self.read_bytes(1, field)?[0])
    }

    fn read_i8(&mut self, field: &str) -> Result<i8> {
        Ok(self.read_u8(field)? as i8)
    }

    fn read_bool(&mut self, field: &str) -> Result<bool> {
        Ok(self.read_u8(field)? != 0)
    }

    fn read_u16(&mut self, field: &str) -> Result<u16> {
        let b = self.read_bytes(2, field)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self, field: &str) -> Result<u32> {
        let b = self.read_bytes(4, field)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_f64(&mut self, field: &str) -> Result<f64> {
        let b = self.read_bytes(8, field)?;
        Ok(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads a Qt `QByteArray` (`u32` BE length; `0xFFFF_FFFF` denotes null).
    fn read_qbytearray(&mut self, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let len = self.read_u32("QByteArray.len")?;
        if len == u32::MAX {
            return Ok(None);
        }
        if u64::from(len) > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef QByteArray declares {len} bytes, exceeding limit ({max_bytes} bytes)"
            )));
        }
        let slice = self.read_bytes(len as usize, "QByteArray.data")?;
        Ok(Some(slice.to_vec()))
    }

    /// Reads a Qt `QString` (`u32` BE byte length of UTF-16BE units; `0xFFFF_FFFF` denotes null).
    fn read_qstring(&mut self, max_bytes: u64) -> Result<Option<String>> {
        let len = self.read_u32("QString.len")?;
        if len == u32::MAX {
            return Ok(None);
        }
        if u64::from(len) > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef QString declares {len} bytes, exceeding limit ({max_bytes} bytes)"
            )));
        }
        if !len.is_multiple_of(2) {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef QString has odd UTF-16 byte length ({len})"
            )));
        }
        let raw = self.read_bytes(len as usize, "QString.utf16")?;
        let mut units = Vec::with_capacity((len as usize / 2).min(MAX_PREALLOC_BYTES / 2));
        for &pair in raw.as_chunks::<2>().0 {
            units.push(u16::from_be_bytes(pair));
        }
        Ok(Some(String::from_utf16_lossy(&units)))
    }

    /// Reads a Qt `QDataStream << QColor` (11 bytes: spec, alpha, red, green, blue, pad).
    fn read_qcolor(&mut self) -> Result<Option<String>> {
        let spec = self.read_i8("QColor.spec")?;
        let _alpha = self.read_u16("QColor.alpha")?;
        let red = self.read_u16("QColor.red")?;
        let green = self.read_u16("QColor.green")?;
        let blue = self.read_u16("QColor.blue")?;
        let _pad = self.read_u16("QColor.pad")?;
        match spec {
            0 => Ok(None), // QColor::Invalid
            1 | 5 => {
                // QColor::Rgb / QColor::ExtendedRgb
                let r = (red >> 8) as u8;
                let g = (green >> 8) as u8;
                let b = (blue >> 8) as u8;
                let hex = format!("#{r:02X}{g:02X}{b:02X}");
                Ok(is_valid_hex_color(&hex).then_some(hex))
            }
            _ => Ok(None),
        }
    }

    /// Reads a Qt `QDataStream << QTransform` (9 big-endian `f64`s) and decomposes affine fields.
    fn read_qtransform(&mut self) -> Result<DecomposedTransform> {
        let m11 = self.read_f64("QTransform.m11")?;
        let m12 = self.read_f64("QTransform.m12")?;
        let _m13 = self.read_f64("QTransform.m13")?;
        let m21 = self.read_f64("QTransform.m21")?;
        let m22 = self.read_f64("QTransform.m22")?;
        let _m23 = self.read_f64("QTransform.m23")?;
        let m31 = self.read_f64("QTransform.m31")?;
        let m32 = self.read_f64("QTransform.m32")?;
        let _m33 = self.read_f64("QTransform.m33")?;
        Ok(decompose_qtransform(m11, m12, m21, m22, m31, m32))
    }
}

/// Decomposed 2D affine properties from a Qt `QTransform`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecomposedTransform {
    pub tx: f64,
    pub ty: f64,
    pub sx: f64,
    pub sy: f64,
    pub rotation_deg: f64,
    pub flip_h: bool,
}

/// Decomposes a Qt row-vector 2D affine `QTransform` matrix into translation, positive scales,
/// clockwise rotation in degrees, and horizontal mirror (`flip_h`).
pub fn decompose_qtransform(
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    m31: f64,
    m32: f64,
) -> DecomposedTransform {
    if ![m11, m12, m21, m22, m31, m32].iter().all(|v| v.is_finite()) {
        return DecomposedTransform {
            tx: 0.0,
            ty: 0.0,
            sx: 1.0,
            sy: 1.0,
            rotation_deg: 0.0,
            flip_h: false,
        };
    }
    let det = m11 * m22 - m12 * m21;
    let flip_h = det < 0.0;
    let sx = m11.hypot(m12);
    let sy = m21.hypot(m22);
    let sx = if sx > 1e-6 { sx } else { 1.0 };
    let sy = if sy > 1e-6 { sy } else { 1.0 };

    // For Qt row-vector `scale(±sx, sy) * rotate(θ)`:
    //   m21 = -sy * sin(θ), m22 = sy * cos(θ) => atan2(-m21, m22) == θ for both flipped & unflipped.
    let rotation_deg = (-m21).atan2(m22).to_degrees();
    DecomposedTransform {
        tx: m31,
        ty: m32,
        sx,
        sy,
        rotation_deg,
        flip_h,
    }
}

// ── Bounded Qt qUncompress (Zip-Bomb Proof) ──────────────────────────────────────────────────

/// Decompresses a Qt `qCompress` block (4-byte big-endian uncompressed length + RFC 1950 zlib
/// stream) with strict pre-allocation capping, streaming `Read::take`, and expansion-ratio checks.
pub fn quncompress_bounded(data: &[u8], max_bytes: u64, max_ratio: u64) -> Result<Vec<u8>> {
    if data.len() < 6 {
        return Err(PhoenixError::InvalidInput(
            "truncated PureRef qCompress block".into(),
        ));
    }
    let declared_len = u64::from(u32::from_be_bytes([data[0], data[1], data[2], data[3]]));
    if declared_len > max_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "PureRef compressed block declares {declared_len} uncompressed bytes, exceeding limit ({max_bytes} bytes)"
        )));
    }
    let compressed = &data[4..];
    if !looks_like_zlib_header(compressed) {
        return Err(PhoenixError::InvalidInput(
            "invalid zlib header in PureRef compressed block".into(),
        ));
    }

    let compressed_len = compressed.len() as u64;
    let decoder = ZlibDecoder::new(Cursor::new(compressed));
    let mut limited = decoder.take(max_bytes.saturating_add(1));

    let init_cap = (declared_len as usize).min(MAX_PREALLOC_BYTES);
    let mut out = Vec::with_capacity(init_cap);
    let mut buf = [0u8; 32 * 1024];

    loop {
        let n = limited.read(&mut buf).map_err(|e| {
            PhoenixError::InvalidInput(format!("corrupt zlib stream in PureRef scene: {e}"))
        })?;
        if n == 0 {
            break;
        }
        let next_total = (out.len() as u64).saturating_add(n as u64);
        if next_total > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef compressed stream exceeds maximum uncompressed size ({max_bytes} bytes)"
            )));
        }
        if max_ratio > 0
            && next_total > RATIO_CHECK_FLOOR_BYTES
            && next_total > compressed_len.saturating_mul(max_ratio)
        {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef compressed stream exceeds maximum decompression ratio ({max_ratio}x)"
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }

    // Ensure the zlib stream actually consumed valid input (catches trailing garbage / truncation).
    let inner = limited.into_inner();
    if inner.total_in() == 0 && declared_len > 0 {
        return Err(PhoenixError::InvalidInput(
            "empty or corrupt zlib stream in PureRef scene".into(),
        ));
    }

    Ok(out)
}

fn looks_like_zlib_header(bytes: &[u8]) -> bool {
    if bytes.len() < 2 {
        return false;
    }
    let cmf = bytes[0];
    let flg = bytes[1];
    let cm = cmf & 0x0F;
    let cinfo = (cmf >> 4) & 0x0F;
    let fdict = (flg >> 5) & 0x01;
    cm == 8 && cinfo <= 7 && fdict == 0 && ((u16::from(cmf) << 8) | u16::from(flg)) % 31 == 0
}

// ── Image Payload Extraction & Magic Detection ───────────────────────────────────────────────

/// Decodes an embedded image payload from PureRef 1.x or 2.x into `(file_bytes, extension)`.
///
/// Supports:
/// - Direct encoded images (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, HEIC)
/// - Qt `QDataStream << QImage` non-null marker (`0x0000_0001` followed by PNG/BMP/JPEG)
/// - `QRAW` raw pixel buffers (`QRAW` + `u32 w` + `u32 h` + `u8 fmt` [0=RGBA8, 1=RGB8, 2=ARGB32])
/// - `qCompress`-wrapped image payloads (4-byte BE length + zlib stream)
fn decode_embedded_image_payload(
    payload: &[u8],
    limits: &PurerefLimits,
) -> Result<Option<(Vec<u8>, &'static str)>> {
    if let Some(ext) = detect_image_ext(payload) {
        return Ok(Some((payload.to_vec(), ext)));
    }
    // Qt QImage stream prefix: i32(1) followed by embedded PNG/BMP/JPEG bytes.
    if payload.len() > 8 && payload[..4] == [0, 0, 0, 1] {
        let rest = &payload[4..];
        if let Some(ext) = detect_image_ext(rest) {
            return Ok(Some((rest.to_vec(), ext)));
        }
    }
    // Raw pixel payload (`QRAW` + u32 width + u32 height + u8 format + raw pixel bytes).
    if payload.len() >= 13 && &payload[..4] == b"QRAW" {
        return encode_qraw_to_png(&payload[4..], limits);
    }
    // qCompress-wrapped image payload (PureRef 1.x).
    if payload.len() >= 6 && looks_like_zlib_header(&payload[4..]) {
        let inflated = quncompress_bounded(
            payload,
            limits.max_single_image_bytes,
            limits.max_decompression_ratio,
        )?;
        if let Some(ext) = detect_image_ext(&inflated) {
            return Ok(Some((inflated, ext)));
        }
        if inflated.len() > 8 && inflated[..4] == [0, 0, 0, 1] {
            let rest = &inflated[4..];
            if let Some(ext) = detect_image_ext(rest) {
                return Ok(Some((rest.to_vec(), ext)));
            }
        }
        if inflated.len() >= 13 && &inflated[..4] == b"QRAW" {
            return encode_qraw_to_png(&inflated[4..], limits);
        }
    }
    Ok(None)
}

fn encode_qraw_to_png(
    raw: &[u8],
    limits: &PurerefLimits,
) -> Result<Option<(Vec<u8>, &'static str)>> {
    if raw.len() < 9 {
        return Ok(None);
    }
    let width = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let height = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let fmt = raw[8];
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid raw PureRef image dimensions ({width}x{height})"
        )));
    }
    let pixels = &raw[9..];
    let pixel_count = (width as u64).saturating_mul(height as u64);
    let bpp: u64 = match fmt {
        0 | 2 => 4, // RGBA8 or Qt ARGB32 (big-endian A,R,G,B)
        1 => 3,     // RGB8
        _ => return Ok(None),
    };
    let expected = pixel_count.saturating_mul(bpp);
    if expected > limits.max_single_image_bytes || pixels.len() as u64 != expected {
        return Ok(None);
    }
    let mut rgba = Vec::with_capacity((pixel_count * 4) as usize);
    match fmt {
        0 => rgba.extend_from_slice(pixels),
        1 => {
            for &[r, g, b] in pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        2 => {
            for &[a, r, g, b] in pixels.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[r, g, b, a]);
            }
        }
        _ => unreachable!(),
    }
    let Some(img) = image::RgbaImage::from_raw(width, height, rgba) else {
        return Ok(None);
    };
    let mut png_bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| PhoenixError::Storage(format!("encode raw PureRef image as PNG: {e}")))?;
    Ok(Some((png_bytes, "png")))
}

/// Detects an image file extension from magic header bytes.
pub fn detect_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("bmp");
    }
    if bytes.len() >= 4
        && (&bytes[..4] == b"II*\0" || &bytes[..4] == b"MM\0*" || &bytes[..4] == b"II+\0")
    {
        return Some("tif");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if brand == b"avif" || brand == b"avis" {
            return Some("avif");
        }
        if matches!(brand, b"heic" | b"heix" | b"hevc" | b"mif1" | b"msf1") {
            return Some("heic");
        }
    }
    None
}

fn probe_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

// ── Linked Local Path Security Validation ────────────────────────────────────────────────────

enum LinkedPathCheck {
    Valid(PathBuf),
    Missing(String),
    Unsafe(String),
}

fn validate_linked_image_path(raw: &str, max_bytes: u64) -> LinkedPathCheck {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return LinkedPathCheck::Missing("(empty)".into());
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return LinkedPathCheck::Unsafe("contains NUL or control characters".into());
    }
    // Reject any `..` traversal segment across both POSIX and Windows separators.
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return LinkedPathCheck::Unsafe(format!("relative traversal (`..`) in `{trimmed}`"));
        }
    }

    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return LinkedPathCheck::Unsafe(format!("non-absolute linked path `{trimmed}`"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return LinkedPathCheck::Unsafe(format!("parent traversal in `{trimmed}`"));
    }

    let sym_meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LinkedPathCheck::Missing(trimmed.to_string());
        }
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot stat `{trimmed}`: {e}"));
        }
    };

    // Never follow a symlinked target file.
    if phoenix_db::layout::require_plain(path).is_err() || sym_meta.file_type().is_symlink() {
        return LinkedPathCheck::Unsafe(format!("symlink rejected (`{trimmed}`)"));
    }
    if !sym_meta.is_file() {
        return LinkedPathCheck::Unsafe(format!("not a regular file (`{trimmed}`)"));
    }
    if sym_meta.len() == 0 {
        return LinkedPathCheck::Unsafe(format!("empty file (`{trimmed}`)"));
    }
    if sym_meta.len() > max_bytes {
        return LinkedPathCheck::Unsafe(format!(
            "linked image exceeds size limit ({max_bytes} bytes): `{trimmed}`"
        ));
    }

    let canon = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot canonicalize `{trimmed}`: {e}"));
        }
    };
    let Ok(meta) = std::fs::metadata(&canon) else {
        return LinkedPathCheck::Missing(trimmed.to_string());
    };
    if !meta.is_file() {
        return LinkedPathCheck::Unsafe(format!(
            "canonical target is not a regular file: `{trimmed}`"
        ));
    }

    // Verify the linked file is a recognized image by sniffing magic bytes (fast 16-byte read).
    let mut header = [0u8; 16];
    let n = match File::open(&canon).and_then(|mut f| f.read(&mut header)) {
        Ok(n) => n,
        Err(e) => {
            return LinkedPathCheck::Unsafe(format!("cannot read `{trimmed}`: {e}"));
        }
    };
    if detect_image_ext(&header[..n]).is_none() {
        return LinkedPathCheck::Unsafe(format!("not a supported image file (`{trimmed}`)"));
    }

    LinkedPathCheck::Valid(canon)
}

// ── Small Pure Helpers ───────────────────────────────────────────────────────────────────────

fn read_bounded(reader: impl Read, max_bytes: u64) -> Result<Vec<u8>> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if (out.len() as u64).saturating_add(n as u64) > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "PureRef scene exceeds maximum size ({max_bytes} bytes)"
            )));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn create_private_tempdir_in(parent: Option<&Path>) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("suzaku-pureref-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    match parent {
        Some(dir) => Ok(builder.tempdir_in(dir)?),
        None => Ok(builder.tempdir()?),
    }
}

fn sanitize_image_stem(raw: &str, seq: usize) -> String {
    let base = Path::new(raw)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(raw);
    let cleaned = sanitize_filename(base).unwrap_or_default();
    let ascii_safe: String = cleaned
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect();
    if ascii_safe.is_empty() {
        format!("pureref_img_{seq:04}")
    } else {
        ascii_safe
    }
}

fn clamp_coord(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-MAX_COORD_ABS, MAX_COORD_ABS)
    } else {
        0.0
    }
}

fn clamp_extent(v: f32) -> f32 {
    if v.is_finite() {
        v.abs().clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT)
    } else {
        240.0
    }
}

fn clamp_opacity(v: f64) -> f32 {
    if v.is_finite() {
        (v as f32).clamp(MIN_PUREREF_OPACITY, 1.0)
    } else {
        1.0
    }
}

fn normalize_rotation(deg: f64) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    let norm = deg.rem_euclid(360.0);
    let rounded = if (norm - 360.0).abs() < 1e-4 || norm.abs() < 1e-4 {
        0.0
    } else {
        norm
    };
    rounded as f32
}

fn normalize_z(z: f64, fallback_order: usize) -> i32 {
    if !z.is_finite() {
        return (fallback_order + 1).min(i32::MAX as usize) as i32;
    }
    let clamped = z.round().clamp(-1_000_000.0, 1_000_000.0);
    clamped as i32
}

fn sanitize_viewport(vx: f64, vy: f64, vz: f64) -> Option<(f32, f32, f32)> {
    if !vx.is_finite() || !vy.is_finite() || !vz.is_finite() {
        return None;
    }
    let zoom = (vz as f32).clamp(MIN_VIEWPORT_ZOOM, MAX_VIEWPORT_ZOOM);
    Some((clamp_coord(vx as f32), clamp_coord(vy as f32), zoom))
}

/// Strips simple Qt rich-text HTML markup (`<p>`, `<br>`, `<span>`, etc.) into readable plain
/// text while preserving line breaks and common HTML entities.
fn strip_simple_html(raw: &str) -> String {
    if !raw.contains('<') || !raw.contains('>') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                if tag.len() < 32 {
                    tag.push(tc);
                }
            }
            let lower = tag.trim().to_ascii_lowercase();
            let name = lower.split_whitespace().next().unwrap_or("");
            if matches!(name, "br" | "br/" | "/p" | "/div" | "/li")
                && !out.ends_with('\n')
                && !out.is_empty()
            {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .trim_end_matches('\n')
        .to_string()
}

// ── Clean-Room Synthetic Fixture Builder (for unit & desktop integration tests) ──────────────

/// Synthetic PureRef 1.x / 2.x binary scene builder used by unit and integration tests.
#[doc(hidden)]
pub mod fixture {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;

    use super::{
        CROP_NON_RECT, CROP_NONE, CROP_RECT, FLAG_COMPRESSED, PUR_MAGIC, V1_REC_DRAWING,
        V1_REC_IMAGE, V1_REC_NOTE, V2_SRC_ASSET_REF, V2_SRC_INLINE, V2_SRC_LINKED,
    };

    /// Encodes `payload` into a Qt `qCompress` block (4-byte BE uncompressed length + zlib stream).
    pub fn qcompress(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() / 2 + 16);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).expect("zlib encode");
        out.extend_from_slice(&enc.finish().expect("zlib finish"));
        out
    }

    pub fn write_qstring(buf: &mut Vec<u8>, s: &str) {
        let units: Vec<u16> = s.encode_utf16().collect();
        let byte_len = (units.len() * 2) as u32;
        buf.extend_from_slice(&byte_len.to_be_bytes());
        for u in units {
            buf.extend_from_slice(&u.to_be_bytes());
        }
    }

    pub fn write_qbytearray(buf: &mut Vec<u8>, bytes: Option<&[u8]>) {
        match bytes {
            None => buf.extend_from_slice(&u32::MAX.to_be_bytes()),
            Some(b) => {
                buf.extend_from_slice(&(b.len() as u32).to_be_bytes());
                buf.extend_from_slice(b);
            }
        }
    }

    pub fn write_qcolor_rgb(buf: &mut Vec<u8>, rgb: Option<(u8, u8, u8)>) {
        match rgb {
            None => {
                buf.push(0); // Invalid
                buf.extend_from_slice(&[0u8; 10]);
            }
            Some((r, g, b)) => {
                buf.push(1); // QColor::Rgb
                buf.extend_from_slice(&u16::MAX.to_be_bytes()); // alpha
                buf.extend_from_slice(&(u16::from(r) * 257).to_be_bytes());
                buf.extend_from_slice(&(u16::from(g) * 257).to_be_bytes());
                buf.extend_from_slice(&(u16::from(b) * 257).to_be_bytes());
                buf.extend_from_slice(&0u16.to_be_bytes()); // pad
            }
        }
    }

    /// Writes a Qt `QTransform` representing `scale(flip_h ? -sx : sx, sy) * rotate(rot_deg)` + translation `(tx, ty)`.
    pub fn write_qtransform(
        buf: &mut Vec<u8>,
        sx: f64,
        sy: f64,
        rot_deg: f64,
        flip_h: bool,
        tx: f64,
        ty: f64,
    ) {
        let rad = rot_deg.to_radians();
        let cos = rad.cos();
        let sin = rad.sin();
        let signed_sx = if flip_h { -sx } else { sx };
        let m11 = signed_sx * cos;
        let m12 = signed_sx * sin;
        let m21 = -sy * sin;
        let m22 = sy * cos;
        for v in [m11, m12, 0.0, m21, m22, 0.0, tx, ty, 1.0] {
            buf.extend_from_slice(&v.to_be_bytes());
        }
    }

    #[derive(Debug, Clone)]
    pub struct FixtureImage {
        pub name: String,
        pub linked_path: String,
        pub payload: Option<Vec<u8>>,
        pub x: f64,
        pub y: f64,
        pub base_w: f64,
        pub base_h: f64,
        pub sx: f64,
        pub sy: f64,
        pub rotation_deg: f64,
        pub flip_h: bool,
        pub z_index: f64,
        pub opacity: f64,
        pub grayscale: bool,
        pub non_rect_crop: bool,
    }

    impl Default for FixtureImage {
        fn default() -> Self {
            Self {
                name: "ref".to_string(),
                linked_path: String::new(),
                payload: None,
                x: 0.0,
                y: 0.0,
                base_w: 200.0,
                base_h: 150.0,
                sx: 1.0,
                sy: 1.0,
                rotation_deg: 0.0,
                flip_h: false,
                z_index: 1.0,
                opacity: 1.0,
                grayscale: false,
                non_rect_crop: false,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct FixtureNote {
        pub text: String,
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64,
        pub z_index: f64,
        pub rotation_deg: f64,
        pub opacity: f64,
    }

    /// Builds a valid PureRef 1.x `.pur` file buffer.
    pub fn build_v1(
        compressed: bool,
        bg_rgb: Option<(u8, u8, u8)>,
        viewport: Option<(f64, f64, f64)>,
        images: &[FixtureImage],
        notes: &[FixtureNote],
        drawings: usize,
        unknowns: usize,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        write_qcolor_rgb(&mut body, bg_rgb);
        match viewport {
            None => body.push(0),
            Some((vx, vy, vz)) => {
                body.push(1);
                body.extend_from_slice(&vx.to_be_bytes());
                body.extend_from_slice(&vy.to_be_bytes());
                body.extend_from_slice(&vz.to_be_bytes());
            }
        }
        let total = (images.len() + notes.len() + drawings + unknowns) as u32;
        body.extend_from_slice(&total.to_be_bytes());

        for img in images {
            body.push(V1_REC_IMAGE);
            write_qstring(&mut body, &img.name);
            write_qstring(&mut body, &img.linked_path);
            write_qtransform(
                &mut body,
                img.sx,
                img.sy,
                img.rotation_deg,
                img.flip_h,
                0.0,
                0.0,
            );
            body.extend_from_slice(&img.x.to_be_bytes());
            body.extend_from_slice(&img.y.to_be_bytes());
            body.extend_from_slice(&img.base_w.to_be_bytes());
            body.extend_from_slice(&img.base_h.to_be_bytes());
            body.extend_from_slice(&img.z_index.to_be_bytes());
            body.extend_from_slice(&img.opacity.to_be_bytes());
            body.push(u8::from(img.grayscale));
            body.push(if img.non_rect_crop {
                CROP_NON_RECT
            } else {
                CROP_NONE
            });
            write_qbytearray(&mut body, img.payload.as_deref());
        }
        for note in notes {
            body.push(V1_REC_NOTE);
            write_qstring(&mut body, &note.text);
            body.extend_from_slice(&note.x.to_be_bytes());
            body.extend_from_slice(&note.y.to_be_bytes());
            body.extend_from_slice(&note.width.to_be_bytes());
            body.extend_from_slice(&note.height.to_be_bytes());
            body.extend_from_slice(&note.z_index.to_be_bytes());
            body.extend_from_slice(&note.rotation_deg.to_be_bytes());
            body.extend_from_slice(&note.opacity.to_be_bytes());
        }
        for _ in 0..drawings {
            body.push(V1_REC_DRAWING);
            write_qbytearray(&mut body, Some(b"stroke-data"));
        }
        for _ in 0..unknowns {
            body.push(99);
            write_qbytearray(&mut body, Some(b"future-record"));
        }

        let mut out = Vec::new();
        out.extend_from_slice(PUR_MAGIC);
        out.extend_from_slice(&1u16.to_be_bytes()); // major
        out.extend_from_slice(&11u16.to_be_bytes()); // minor
        out.extend_from_slice(&1u16.to_be_bytes()); // patch
        out.extend_from_slice(&if compressed { FLAG_COMPRESSED } else { 0 }.to_be_bytes());
        if compressed {
            out.extend_from_slice(&qcompress(&body));
        } else {
            out.extend_from_slice(&body);
        }
        out
    }

    pub enum V2ChunkSpec {
        SharedAsset {
            asset_id: u32,
            name: String,
            bytes: Vec<u8>,
            compressed: bool,
        },
        ImageFromAsset {
            asset_id: u32,
            item: FixtureImage,
            compressed: bool,
        },
        ImageInline {
            item: FixtureImage,
            compressed: bool,
        },
        ImageLinked {
            item: FixtureImage,
            compressed: bool,
        },
        Note {
            note: FixtureNote,
            compressed: bool,
        },
        Drawing {
            payload: Vec<u8>,
        },
        Unknown {
            tag: [u8; 4],
            payload: Vec<u8>,
        },
    }

    fn push_v2_chunk(out: &mut Vec<u8>, tag: [u8; 4], payload: &[u8], compressed: bool) {
        out.extend_from_slice(&tag);
        let flags: u16 = if compressed { FLAG_COMPRESSED } else { 0 };
        out.extend_from_slice(&flags.to_be_bytes());
        let data = if compressed {
            qcompress(payload)
        } else {
            payload.to_vec()
        };
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(&data);
    }

    fn write_v2_image_fields(buf: &mut Vec<u8>, img: &FixtureImage) {
        write_qstring(buf, &img.name);
        write_qstring(buf, &img.linked_path);
        write_qtransform(buf, img.sx, img.sy, img.rotation_deg, img.flip_h, 0.0, 0.0);
        buf.extend_from_slice(&img.x.to_be_bytes());
        buf.extend_from_slice(&img.y.to_be_bytes());
        buf.extend_from_slice(&img.base_w.to_be_bytes());
        buf.extend_from_slice(&img.base_h.to_be_bytes());
        buf.extend_from_slice(&img.z_index.to_be_bytes());
        buf.extend_from_slice(&img.opacity.to_be_bytes());
        buf.push(u8::from(img.grayscale));
        buf.push(if img.non_rect_crop {
            CROP_NON_RECT
        } else {
            CROP_RECT
        });
    }

    /// Builds a valid PureRef 2.x chunked `.pur` file buffer.
    pub fn build_v2(
        bg_rgb: Option<(u8, u8, u8)>,
        viewport: Option<(f64, f64, f64)>,
        chunks: &[V2ChunkSpec],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        let total_chunks = (1 + chunks.len()) as u32;
        body.extend_from_slice(&total_chunks.to_be_bytes());

        // SCEN chunk
        let mut scen = Vec::new();
        write_qstring(&mut scen, "2.0.3");
        match bg_rgb {
            None => scen.push(0),
            Some(rgb) => {
                scen.push(1);
                write_qcolor_rgb(&mut scen, Some(rgb));
            }
        }
        match viewport {
            None => scen.push(0),
            Some((vx, vy, vz)) => {
                scen.push(1);
                scen.extend_from_slice(&vx.to_be_bytes());
                scen.extend_from_slice(&vy.to_be_bytes());
                scen.extend_from_slice(&vz.to_be_bytes());
            }
        }
        push_v2_chunk(&mut body, *b"SCEN", &scen, false);

        for spec in chunks {
            match spec {
                V2ChunkSpec::SharedAsset {
                    asset_id,
                    name,
                    bytes,
                    compressed,
                } => {
                    let mut p = Vec::new();
                    p.extend_from_slice(&asset_id.to_be_bytes());
                    write_qstring(&mut p, name);
                    write_qbytearray(&mut p, Some(bytes));
                    push_v2_chunk(&mut body, *b"IMGD", &p, *compressed);
                }
                V2ChunkSpec::ImageFromAsset {
                    asset_id,
                    item,
                    compressed,
                } => {
                    let mut p = Vec::new();
                    p.push(V2_SRC_ASSET_REF);
                    p.extend_from_slice(&asset_id.to_be_bytes());
                    write_v2_image_fields(&mut p, item);
                    push_v2_chunk(&mut body, *b"IMAG", &p, *compressed);
                }
                V2ChunkSpec::ImageInline { item, compressed } => {
                    let mut p = Vec::new();
                    p.push(V2_SRC_INLINE);
                    write_qbytearray(&mut p, item.payload.as_deref());
                    write_v2_image_fields(&mut p, item);
                    push_v2_chunk(&mut body, *b"IMAG", &p, *compressed);
                }
                V2ChunkSpec::ImageLinked { item, compressed } => {
                    let mut p = Vec::new();
                    p.push(V2_SRC_LINKED);
                    write_v2_image_fields(&mut p, item);
                    push_v2_chunk(&mut body, *b"IMAG", &p, *compressed);
                }
                V2ChunkSpec::Note { note, compressed } => {
                    let mut p = Vec::new();
                    write_qstring(&mut p, &note.text);
                    p.extend_from_slice(&note.x.to_be_bytes());
                    p.extend_from_slice(&note.y.to_be_bytes());
                    p.extend_from_slice(&note.width.to_be_bytes());
                    p.extend_from_slice(&note.height.to_be_bytes());
                    p.extend_from_slice(&note.z_index.to_be_bytes());
                    p.extend_from_slice(&note.rotation_deg.to_be_bytes());
                    p.extend_from_slice(&note.opacity.to_be_bytes());
                    push_v2_chunk(&mut body, *b"NOTE", &p, *compressed);
                }
                V2ChunkSpec::Drawing { payload } => {
                    push_v2_chunk(&mut body, *b"DRAW", payload, false);
                }
                V2ChunkSpec::Unknown { tag, payload } => {
                    push_v2_chunk(&mut body, *tag, payload, false);
                }
            }
        }

        let mut out = Vec::new();
        out.extend_from_slice(PUR_MAGIC);
        out.extend_from_slice(&2u16.to_be_bytes()); // major
        out.extend_from_slice(&0u16.to_be_bytes()); // minor
        out.extend_from_slice(&3u16.to_be_bytes()); // patch
        out.extend_from_slice(&0u16.to_be_bytes()); // flags
        out.extend_from_slice(&body);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{
        FixtureImage, FixtureNote, V2ChunkSpec, build_v1, build_v2, qcompress, write_qstring,
    };
    use super::*;

    fn tiny_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .expect("encode png");
        out
    }

    fn tiny_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb(rgb));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        out
    }

    fn tiny_webp_bytes() -> Vec<u8> {
        // Valid RIFF/WEBP header + minimal VP8L lossless 1x1 payload via image crate.
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([20, 120, 220, 255]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::WebP)
            .expect("encode webp");
        out
    }

    #[test]
    fn pureref_path_extension_detection() {
        assert!(is_pureref_path(Path::new("board.pur")));
        assert!(is_pureref_path(Path::new("/tmp/Character Refs.PUR")));
        assert!(!is_pureref_path(Path::new("board.pure")));
        assert!(!is_pureref_path(Path::new("board.eaglepack")));
        assert!(!is_pureref_path(Path::new("board")));
    }

    #[test]
    fn decompose_qtransform_handles_rotation_flip_and_scale() {
        // Identity
        let id = decompose_qtransform(1.0, 0.0, 0.0, 1.0, 10.0, -20.0);
        assert!(!id.flip_h);
        assert!((id.sx - 1.0).abs() < 1e-6);
        assert!((id.sy - 1.0).abs() < 1e-6);
        assert!(id.rotation_deg.abs() < 1e-6);
        assert_eq!((id.tx, id.ty), (10.0, -20.0));

        // Horizontal mirror + 45 deg clockwise rotation + scale (2.0, 1.5)
        let rad = 45.0_f64.to_radians();
        let m11 = -2.0 * rad.cos();
        let m12 = -2.0 * rad.sin();
        let m21 = -1.5 * rad.sin();
        let m22 = 1.5 * rad.cos();
        let d = decompose_qtransform(m11, m12, m21, m22, 0.0, 0.0);
        assert!(d.flip_h);
        assert!((d.sx - 2.0).abs() < 1e-6);
        assert!((d.sy - 1.5).abs() < 1e-6);
        assert!((d.rotation_deg - 45.0).abs() < 1e-4);

        // Non-finite inputs degrade safely without NaN.
        let bad = decompose_qtransform(f64::NAN, 0.0, 0.0, f64::INFINITY, 0.0, 0.0);
        assert_eq!((bad.sx, bad.sy, bad.rotation_deg), (1.0, 1.0, 0.0));
    }

    #[test]
    fn parses_pureref_v1_compressed_scene_with_transforms_qimage_qraw_and_notes() {
        let png = tiny_png(16, 12, [200, 40, 60, 255]);
        let jpg = tiny_jpeg(20, 10, [40, 160, 80]);

        // Qt QImage marker-prefixed PNG payload
        let mut qimage_payload = vec![0, 0, 0, 1];
        qimage_payload.extend_from_slice(&png);

        // Raw QRAW 2x2 RGBA payload wrapped in qCompress (PureRef 1.x style)
        let mut qraw = b"QRAW".to_vec();
        qraw.extend_from_slice(&2u32.to_be_bytes());
        qraw.extend_from_slice(&2u32.to_be_bytes());
        qraw.push(0); // RGBA8
        qraw.extend_from_slice(&[
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ]);
        let qraw_compressed = qcompress(&qraw);

        let bytes = build_v1(
            true,
            Some((0x1E, 0x20, 0x24)),
            Some((-120.0, 45.0, 1.25)),
            &[
                FixtureImage {
                    name: "hero_pose".into(),
                    payload: Some(qimage_payload),
                    x: 100.0,
                    y: -50.0,
                    base_w: 200.0,
                    base_h: 150.0,
                    sx: 1.5,
                    sy: 1.5,
                    rotation_deg: 30.0,
                    flip_h: true,
                    z_index: 5.0,
                    opacity: 0.75,
                    grayscale: true,
                    ..Default::default()
                },
                FixtureImage {
                    name: "lighting_ref".into(),
                    payload: Some(jpg),
                    x: 420.0,
                    y: 80.0,
                    base_w: 320.0,
                    base_h: 180.0,
                    z_index: 2.0,
                    opacity: 0.01, // clamped up to MIN_PUREREF_OPACITY
                    ..Default::default()
                },
                FixtureImage {
                    name: "raw_swatch".into(),
                    payload: Some(qraw_compressed),
                    x: 0.0,
                    y: 300.0,
                    base_w: 64.0,
                    base_h: 64.0,
                    z_index: 1.0,
                    ..Default::default()
                },
            ],
            &[FixtureNote {
                text: "<p>Rim light &amp; warm bounce</p><p>Keep shadow\x07 crisp</p>".into(),
                x: -80.0,
                y: 220.0,
                width: 260.0,
                height: 140.0,
                z_index: 10.0,
                rotation_deg: 0.0,
                opacity: 0.9,
            }],
            1, // 1 drawing skipped
            1, // 1 unknown skipped
        );

        let dir = tempfile::tempdir().unwrap();
        let pur_path = dir.path().join("character_study.pur");
        std::fs::write(&pur_path, &bytes).unwrap();

        let extracted = extract_pureref(&pur_path).expect("parse v1 .pur");
        assert_eq!(
            extracted.version,
            PurerefVersion::V1 {
                minor: 11,
                patch: 1
            }
        );
        assert_eq!(extracted.background_hex.as_deref(), Some("#1E2024"));
        assert_eq!(extracted.viewport, Some((-120.0, 45.0, 1.25)));
        assert_eq!(extracted.images.len(), 3);
        assert_eq!(extracted.notes.len(), 1);
        assert_eq!(extracted.skipped.unsupported_drawings, 1);
        assert_eq!(extracted.skipped.unknown_elements, 1);

        let img0 = &extracted.images[0];
        assert_eq!(img0.name, "hero_pose");
        assert_eq!(img0.x, 100.0);
        assert_eq!(img0.y, -50.0);
        assert!((img0.width - 300.0).abs() < 1e-3);
        assert!((img0.height - 225.0).abs() < 1e-3);
        assert!(img0.flip_h);
        assert!(img0.grayscale);
        assert!((img0.rotation_deg - 30.0).abs() < 1e-2);
        assert!((img0.opacity - 0.75).abs() < 1e-4);
        assert_eq!(img0.z_index, 5);
        assert!(img0.source.path().extension().and_then(|e| e.to_str()) == Some("png"));
        assert!(img0.source.path().is_file());

        let img1 = &extracted.images[1];
        assert_eq!(
            img1.source.path().extension().and_then(|e| e.to_str()),
            Some("jpg")
        );
        assert!((img1.opacity - MIN_PUREREF_OPACITY).abs() < 1e-5);

        let img2 = &extracted.images[2];
        assert_eq!(
            img2.source.path().extension().and_then(|e| e.to_str()),
            Some("png")
        );
        assert_eq!(
            image::ImageReader::open(img2.source.path())
                .unwrap()
                .into_dimensions()
                .unwrap(),
            (2, 2)
        );

        let note = &extracted.notes[0];
        assert_eq!(note.text, "Rim light & warm bounce\nKeep shadow crisp");
        assert_eq!(note.z_index, 10);

        // Dropping ExtractedPurerefScene removes its private temp directory completely.
        let extracted_tmp_dir = extracted.images[0]
            .source
            .path()
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(extracted_tmp_dir.exists());
        drop(extracted);
        assert!(!extracted_tmp_dir.exists());
    }

    #[test]
    fn parses_pureref_v2_chunked_scene_shared_assets_webp_linked_and_partial_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let linked_ok = dir.path().join("linked_local.png");
        std::fs::write(&linked_ok, tiny_png(8, 8, [10, 200, 150, 255])).unwrap();
        let missing_path = dir.path().join("does_not_exist.png");

        let png = tiny_png(12, 12, [90, 30, 210, 255]);
        let webp = tiny_webp_bytes();

        let bytes = build_v2(
            Some((0x2B, 0x2D, 0x31)),
            None,
            &[
                V2ChunkSpec::SharedAsset {
                    asset_id: 7,
                    name: "shared_pose".into(),
                    bytes: png,
                    compressed: true,
                },
                V2ChunkSpec::ImageFromAsset {
                    asset_id: 7,
                    item: FixtureImage {
                        name: "pose_left".into(),
                        x: 0.0,
                        y: 0.0,
                        base_w: 240.0,
                        base_h: 240.0,
                        z_index: 1.0,
                        ..Default::default()
                    },
                    compressed: false,
                },
                V2ChunkSpec::ImageFromAsset {
                    asset_id: 7,
                    item: FixtureImage {
                        name: "pose_mirrored".into(),
                        x: 280.0,
                        y: 0.0,
                        base_w: 240.0,
                        base_h: 240.0,
                        flip_h: true,
                        z_index: 2.0,
                        non_rect_crop: true,
                        ..Default::default()
                    },
                    compressed: true,
                },
                V2ChunkSpec::ImageInline {
                    item: FixtureImage {
                        name: "webp_ref".into(),
                        payload: Some(webp),
                        x: 0.0,
                        y: 300.0,
                        base_w: 160.0,
                        base_h: 120.0,
                        rotation_deg: 90.0,
                        z_index: 3.0,
                        ..Default::default()
                    },
                    compressed: false,
                },
                V2ChunkSpec::ImageLinked {
                    item: FixtureImage {
                        name: "linked_ok".into(),
                        linked_path: linked_ok.to_string_lossy().into_owned(),
                        x: 200.0,
                        y: 300.0,
                        base_w: 128.0,
                        base_h: 128.0,
                        z_index: 4.0,
                        ..Default::default()
                    },
                    compressed: false,
                },
                V2ChunkSpec::ImageLinked {
                    item: FixtureImage {
                        name: "missing_ref".into(),
                        linked_path: missing_path.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    compressed: false,
                },
                V2ChunkSpec::Note {
                    note: FixtureNote {
                        text: "Color palette key".into(),
                        x: 560.0,
                        y: 20.0,
                        width: 220.0,
                        height: 120.0,
                        z_index: 9.0,
                        rotation_deg: 0.0,
                        opacity: 1.0,
                    },
                    compressed: true,
                },
                V2ChunkSpec::Drawing {
                    payload: vec![1, 2, 3, 4],
                },
                V2ChunkSpec::Unknown {
                    tag: *b"CUST",
                    payload: b"future-chunk".to_vec(),
                },
            ],
        );

        let pur_path = dir.path().join("v2_board.pur");
        std::fs::write(&pur_path, &bytes).unwrap();

        let extracted = extract_pureref(&pur_path).expect("parse v2 .pur");
        assert_eq!(extracted.version, PurerefVersion::V2 { minor: 0, patch: 3 });
        assert_eq!(extracted.background_hex.as_deref(), Some("#2B2D31"));
        assert_eq!(extracted.images.len(), 4);
        assert_eq!(extracted.notes.len(), 1);
        assert_eq!(extracted.skipped.missing_linked, 1);
        assert_eq!(extracted.skipped.unsupported_drawings, 1);
        assert_eq!(extracted.skipped.non_rectangular_crops, 1);
        assert_eq!(extracted.skipped.unknown_elements, 1);

        // Shared asset placements point to the exact same extracted file.
        assert_eq!(extracted.images[0].source, extracted.images[1].source);
        assert!(extracted.images[1].flip_h);
        assert!(extracted.images[1].has_non_rectangular_crop);
        assert_eq!(
            extracted.images[2]
                .source
                .path()
                .extension()
                .and_then(|e| e.to_str()),
            Some("webp")
        );
        assert!(matches!(
            extracted.images[3].source,
            PurerefImageSource::Linked(_)
        ));
    }

    #[test]
    fn linked_path_security_rejects_traversal_nul_non_regular_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target_png = dir.path().join("real.png");
        std::fs::write(&target_png, tiny_png(4, 4, [1, 2, 3, 255])).unwrap();
        let subdir = dir.path().join("subdir");
        std::fs::create_dir(&subdir).unwrap();

        let mut specs = vec![
            // Relative traversal
            V2ChunkSpec::ImageLinked {
                item: FixtureImage {
                    name: "traversal".into(),
                    linked_path: format!("{}/../real.png", subdir.display()),
                    ..Default::default()
                },
                compressed: false,
            },
            // NUL byte
            V2ChunkSpec::ImageLinked {
                item: FixtureImage {
                    name: "nul".into(),
                    linked_path: format!("{}\0.png", target_png.display()),
                    ..Default::default()
                },
                compressed: false,
            },
            // Directory (non-regular)
            V2ChunkSpec::ImageLinked {
                item: FixtureImage {
                    name: "dir".into(),
                    linked_path: subdir.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                compressed: false,
            },
        ];

        #[cfg(unix)]
        {
            let link = dir.path().join("evil_link.png");
            std::os::unix::fs::symlink(&target_png, &link).unwrap();
            specs.push(V2ChunkSpec::ImageLinked {
                item: FixtureImage {
                    name: "symlink".into(),
                    linked_path: link.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                compressed: false,
            });
        }

        let bytes = build_v2(None, None, &specs);
        let extracted =
            parse_pureref_bytes(&bytes, PurerefLimits::default()).expect("graceful skip");
        assert!(extracted.images.is_empty());
        let expected_unsafe = if cfg!(unix) { 4 } else { 3 };
        assert_eq!(extracted.skipped.unsafe_linked, expected_unsafe);
    }

    #[test]
    fn adversarial_inputs_fail_cleanly_without_panic_or_oom() {
        // 1. Empty / truncated / bad magic
        assert!(parse_pureref_bytes(b"", PurerefLimits::default()).is_err());
        assert!(parse_pureref_bytes(b"PUR\0", PurerefLimits::default()).is_err());
        assert!(parse_pureref_bytes(b"NOTAPURFILE1234", PurerefLimits::default()).is_err());

        // 2. Truncated v1 / v2 payloads
        let valid_v2 = build_v2(
            None,
            None,
            &[V2ChunkSpec::Drawing {
                payload: vec![1; 32],
            }],
        );
        for cut in [4, 8, 12, 16, valid_v2.len() - 1] {
            let _ = parse_pureref_bytes(&valid_v2[..cut], PurerefLimits::default());
        }

        // 3. Corrupted zlib stream in compressed v1 scene
        let mut corrupt_zlib = Vec::new();
        corrupt_zlib.extend_from_slice(PUR_MAGIC);
        corrupt_zlib.extend_from_slice(&1u16.to_be_bytes());
        corrupt_zlib.extend_from_slice(&11u16.to_be_bytes());
        corrupt_zlib.extend_from_slice(&0u16.to_be_bytes());
        corrupt_zlib.extend_from_slice(&FLAG_COMPRESSED.to_be_bytes());
        corrupt_zlib.extend_from_slice(&1024u32.to_be_bytes()); // declared len
        corrupt_zlib.extend_from_slice(&[0x78, 0x9C, 0xFF, 0xAA, 0xBB, 0xCC]); // bad deflate
        assert!(parse_pureref_bytes(&corrupt_zlib, PurerefLimits::default()).is_err());

        // 4. Zip-bomb declared uncompressed size (2 GiB declared) rejected BEFORE allocating
        let mut declared_bomb = Vec::new();
        declared_bomb.extend_from_slice(PUR_MAGIC);
        declared_bomb.extend_from_slice(&1u16.to_be_bytes());
        declared_bomb.extend_from_slice(&11u16.to_be_bytes());
        declared_bomb.extend_from_slice(&0u16.to_be_bytes());
        declared_bomb.extend_from_slice(&FLAG_COMPRESSED.to_be_bytes());
        declared_bomb.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
        declared_bomb.extend_from_slice(&[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let limits = PurerefLimits {
            max_uncompressed_bytes: 64 * 1024,
            ..PurerefLimits::default()
        };
        assert!(parse_pureref_bytes(&declared_bomb, limits).is_err());

        // 5. Actual decompression bomb: header lies (claims 100 bytes), zlib actually inflates 2 MiB
        let big_zeros = vec![0u8; 2 * 1024 * 1024];
        let mut compressed_bomb = qcompress(&big_zeros);
        // Tamper the 4-byte declared length prefix to lie (100 bytes)
        compressed_bomb[..4].copy_from_slice(&100u32.to_be_bytes());
        let mut actual_bomb = Vec::new();
        actual_bomb.extend_from_slice(PUR_MAGIC);
        actual_bomb.extend_from_slice(&1u16.to_be_bytes());
        actual_bomb.extend_from_slice(&11u16.to_be_bytes());
        actual_bomb.extend_from_slice(&0u16.to_be_bytes());
        actual_bomb.extend_from_slice(&FLAG_COMPRESSED.to_be_bytes());
        actual_bomb.extend_from_slice(&compressed_bomb);
        let err = parse_pureref_bytes(&actual_bomb, limits).expect_err("must reject actual bomb");
        assert!(
            err.to_string().contains("exceeds maximum"),
            "unexpected error: {err}"
        );

        // 6. Oversized single image rejected cleanly
        let png = tiny_png(64, 64, [255, 10, 20, 255]);
        let v1_big = build_v1(
            false,
            None,
            None,
            &[FixtureImage {
                name: "too_big".into(),
                payload: Some(png.clone()),
                ..Default::default()
            }],
            &[],
            0,
            0,
        );
        let tiny_img_limit = PurerefLimits {
            max_single_image_bytes: (png.len() / 2) as u64,
            ..PurerefLimits::default()
        };
        assert!(parse_pureref_bytes(&v1_big, tiny_img_limit).is_err());

        // 7. Declared record count exceeding `max_raw_records` rejected cleanly before looping
        let mut huge_count = Vec::new();
        huge_count.extend_from_slice(PUR_MAGIC);
        huge_count.extend_from_slice(&2u16.to_be_bytes());
        huge_count.extend_from_slice(&0u16.to_be_bytes());
        huge_count.extend_from_slice(&0u16.to_be_bytes());
        huge_count.extend_from_slice(&0u16.to_be_bytes());
        huge_count.extend_from_slice(&1_000_000u32.to_be_bytes());
        assert!(parse_pureref_bytes(&huge_count, PurerefLimits::default()).is_err());

        // 8. Legacy QDataStream header with valid v1 payload parses cleanly
        let mut legacy = Vec::new();
        write_qstring(&mut legacy, "PureRef 1.10.4");
        legacy.extend_from_slice(&0u16.to_be_bytes()); // uncompressed
        let v1_raw = build_v1(false, Some((0x11, 0x22, 0x33)), None, &[], &[], 0, 0);
        // Strip the 12-byte PUR\0 header from v1_raw to reuse its exact body
        legacy.extend_from_slice(&v1_raw[12..]);
        let parsed_legacy = parse_pureref_bytes(&legacy, PurerefLimits::default())
            .expect("legacy QDataStream header");
        assert_eq!(
            parsed_legacy.version,
            PurerefVersion::V1 {
                minor: 10,
                patch: 4
            }
        );
        assert_eq!(parsed_legacy.background_hex.as_deref(), Some("#112233"));
    }

    #[test]
    fn enforces_max_items_per_board_truncation_cap() {
        let png = tiny_png(4, 4, [12, 34, 56, 255]);
        let images: Vec<FixtureImage> = (0..12)
            .map(|i| FixtureImage {
                name: format!("img_{i}"),
                payload: Some(png.clone()),
                x: (i as f64) * 50.0,
                y: 0.0,
                ..Default::default()
            })
            .collect();
        let bytes = build_v1(false, None, None, &images, &[], 0, 0);
        let limits = PurerefLimits {
            max_items: 5,
            ..PurerefLimits::default()
        };
        let extracted = parse_pureref_bytes(&bytes, limits).expect("truncate over max_items");
        assert_eq!(extracted.images.len(), 5);
        assert_eq!(extracted.skipped.truncated_over_limit, 7);
        assert!(
            extracted
                .warnings
                .iter()
                .any(|w| w.contains("Truncated 7 item(s)"))
        );
    }

    #[test]
    fn enforces_total_extracted_bytes_symlink_rejection_and_cleans_up_tempdir_on_error() {
        let png = tiny_png(32, 32, [40, 80, 120, 255]);
        let bytes = build_v1(
            false,
            None,
            None,
            &[
                FixtureImage {
                    name: "one".into(),
                    payload: Some(png.clone()),
                    ..Default::default()
                },
                FixtureImage {
                    name: "two".into(),
                    payload: Some(png.clone()),
                    ..Default::default()
                },
            ],
            &[],
            0,
            0,
        );

        let temp_probe = tempfile::tempdir().unwrap();
        let count_leftovers = || std::fs::read_dir(temp_probe.path()).unwrap().count();

        // Limit total extracted bytes to 1.5x one PNG so the second image fails cleanly.
        let limits = PurerefLimits {
            max_total_extracted_bytes: (png.len() + png.len() / 2) as u64,
            ..PurerefLimits::default()
        };
        let err = parse_pureref_bytes_in(&bytes, limits, Some(temp_probe.path()))
            .expect_err("total extracted cap must fail");
        assert!(
            err.to_string()
                .contains("total extracted images exceed limit"),
            "unexpected error: {err}"
        );
        // Failed parse must not leak its temporary extraction directory.
        assert_eq!(count_leftovers(), 0);

        // Fuzz-style truncation across every byte boundary of both v1 and v2 scenes never panics.
        let v1_comp = build_v1(
            true,
            Some((10, 20, 30)),
            Some((0.0, 0.0, 1.0)),
            &[FixtureImage {
                name: "fuzz".into(),
                payload: Some(png.clone()),
                ..Default::default()
            }],
            &[FixtureNote {
                text: "Note".into(),
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 80.0,
                z_index: 1.0,
                rotation_deg: 0.0,
                opacity: 1.0,
            }],
            1,
            1,
        );
        for cut in 0..v1_comp.len() {
            let _ = parse_pureref_bytes_in(
                &v1_comp[..cut],
                PurerefLimits::default(),
                Some(temp_probe.path()),
            );
        }
        let v2_scene = build_v2(
            Some((10, 20, 30)),
            None,
            &[V2ChunkSpec::ImageInline {
                item: FixtureImage {
                    name: "fuzz2".into(),
                    payload: Some(png),
                    ..Default::default()
                },
                compressed: true,
            }],
        );
        for cut in 0..v2_scene.len() {
            let _ = parse_pureref_bytes_in(
                &v2_scene[..cut],
                PurerefLimits::default(),
                Some(temp_probe.path()),
            );
        }
        assert_eq!(count_leftovers(), 0);

        // Symlinked `.pur` source path is refused cleanly.
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("real.pur");
            std::fs::write(&real, &v2_scene).unwrap();
            let link = dir.path().join("link.pur");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(extract_pureref(&link).is_err());
        }
    }
}
