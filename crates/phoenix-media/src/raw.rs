//! Bounded, pure-Rust Camera RAW preview decoder shared across ingest probing, thumbnail
//! generation, dominant OKLab palette extraction, pHash clustering, desktop previews, and the
//! daemon companion API.
//!
//! Supports the major camera RAW container families with zero extra dependencies:
//! - **TIFF / IFD-based RAWs** (`DNG`, `CR2`, `NEF`, `ARW`, `PEF`, `SRW`, little- and big-endian),
//!   including embedded JPEG previews in `JpegInterchangeFormat` (`0x0201`/`0x0202`),
//!   `StripOffsets`/`StripByteCounts` (`Compression = 6 | 7`, skipping Bayer CFA strips), and
//!   nested `SubIFDs` (`0x014A`), selecting the highest-resolution displayable preview.
//! - **Olympus `ORF`** (`IIRO` / `IIRS` / `MMOR` TIFF-derived IFDs).
//! - **Panasonic `RW2`** (`II\x55\x00` TIFF-derived IFDs + `JpgFromRaw` tag `0x002E`).
//! - **Fujifilm `RAF`** (`FUJIFILMCCD-RAW ` header pointing to the embedded full-size JPEG).
//! - **Canon `CR3`** (ISO BMFF `ftyp crx ` container with `PRVW` / `THMB` preview boxes and
//!   `CMT1` IFD0 orientation).
//! - **Direct TIFF RGB fallback** for uncompressed / standard RGB DNG or TIFF-structured RAWs
//!   that carry no embedded JPEG preview.
//!
//! Disk reads traverse container headers via bounded `Read + Seek` so multi-hundred-megabyte
//! sensor payloads are never slurped into RAM when extracting a few-megabyte preview.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};

pub use phoenix_core::ingest::{RAW_EXTENSIONS, is_raw_ext};

/// Largest camera RAW file inspected on disk (256 MiB; headers/IFDs are traversed via bounded
/// `Read + Seek` so raw sensor data is skipped without loading it into RAM).
pub const MAX_RAW_INPUT_BYTES: u64 = 256 * 1024 * 1024;
/// Largest embedded preview byte slice read into memory (32 MiB).
pub const MAX_RAW_PREVIEW_BYTES: usize = 32 * 1024 * 1024;
/// Largest file size accepted for the direct uncompressed TIFF-RGB fallback (64 MiB).
pub const MAX_RAW_DIRECT_TIFF_BYTES: u64 = 64 * 1024 * 1024;
/// Largest decoded pixel buffer accepted (256 MiB: fits 64M px of RGBA8 while rejecting bombs).
pub const MAX_RAW_DECODED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum single edge dimension accepted (32,768 px).
pub const MAX_RAW_DIMENSION: u32 = 32_768;
/// Maximum pixel count accepted (64M px, matching 256 MiB of RGBA8).
pub const MAX_RAW_PIXELS: u64 = 64 * 1024 * 1024;
/// Default longest edge when callers request a bounded preview.
pub const DEFAULT_RAW_MAX_EDGE: u32 = 2048;

// Structural parser DoS caps.
const MAX_IFD_COUNT: usize = 64;
const MAX_IFD_DEPTH: usize = 6;
const MAX_IFD_ENTRIES: usize = 512;
const MAX_SUBIFD_POINTERS: usize = 32;
const MAX_ISOBMFF_BOXES: usize = 2048;
const MAX_ISOBMFF_DEPTH: usize = 8;
const MAX_PREVIEW_CANDIDATES: usize = 32;
const MAX_JPEG_MARKERS: usize = 128;
const MAX_JPEG_FILL_BYTES: usize = 64;
const MAX_CMT1_BYTES: u64 = 256 * 1024;

// TIFF tag numbers.
const TAG_PANASONIC_JPG_FROM_RAW: u16 = 0x002E;
const TAG_IMAGE_WIDTH: u16 = 0x0100;
const TAG_IMAGE_LENGTH: u16 = 0x0101;
const TAG_COMPRESSION: u16 = 0x0103;
const TAG_PHOTOMETRIC_INTERPRETATION: u16 = 0x0106;
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_JPEG_INTERCHANGE_FORMAT: u16 = 0x0201;
const TAG_JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 0x0202;

// TIFF PhotometricInterpretation values that indicate raw sensor CFA / LinearRaw data rather
// than a displayable preview.
const PHOTOMETRIC_CFA: u32 = 32803;
const PHOTOMETRIC_LINEAR_RAW: u32 = 34892;

// TIFF Compression values for embedded JPEG streams.
const COMPRESSION_OLD_JPEG: u32 = 6;
const COMPRESSION_JPEG: u32 = 7;

// Fujifilm RAF header constants.
const RAF_MAGIC: &[u8; 16] = b"FUJIFILMCCD-RAW ";
const RAF_HEADER_MIN_LEN: u64 = 92;

// Canon CR3 UUID box identifiers.
const CANON_CR3_META_UUID: [u8; 16] = [
    0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B, 0x6A, 0x48,
];
const CANON_CR3_PRVW_UUID: [u8; 16] = [
    0xEA, 0xF4, 0x2B, 0x5E, 0x1C, 0x98, 0x4B, 0x88, 0xB9, 0xFB, 0xB7, 0xDC, 0x40, 0x6E, 0x4D, 0x16,
];

/// Serialize heavy RAW decodes one at a time so concurrent thumbnail / upload / viewer work keeps
/// peak memory bounded on desktops.
static DECODE_LOCK: Mutex<()> = Mutex::new(());

/// Container family detected from camera RAW magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKind {
    /// Standard TIFF container (`II\x2a\x00` or `MM\x00\x2a`: DNG, NEF, ARW, PEF, SRW, or TIFF).
    TiffRaw,
    /// Canon CR2 (`II\x2a\x00` with `CR\x02\x00` signature at bytes 8..12).
    CanonCr2,
    /// Olympus ORF (`IIRO`, `IIRS`, or `MMOR`).
    OlympusOrf,
    /// Panasonic RW2 (`II\x55\x00`).
    PanasonicRw2,
    /// Fujifilm RAF (`FUJIFILMCCD-RAW `).
    FujiRaf,
    /// Canon CR3 (ISO BMFF `ftyp` with `crx ` brand).
    CanonCr3,
}

/// Returns `true` when `input` and `decoded` byte counts fit within the shared RAW decode limits.
pub fn within_limits(input: u64, decoded: u64) -> bool {
    input <= MAX_RAW_INPUT_BYTES && decoded <= MAX_RAW_DECODED_BYTES
}

/// Returns `true` when `path` carries a supported camera RAW extension.
pub fn is_raw_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_raw_ext)
}

/// Inspects the leading magic bytes of a file and returns the detected camera RAW container kind.
///
/// Note that standard TIFF headers (`II\x2a\x00` / `MM\x00\x2a`) are shared with plain `.tif`/`.tiff`
/// files and return [`RawKind::TiffRaw`]; use [`sniff_unambiguous_raw_kind`] when callers must
/// distinguish dedicated RAW containers from generic TIFF.
pub fn sniff_raw_kind(bytes: &[u8]) -> Option<RawKind> {
    if bytes.len() >= 16 && &bytes[0..16] == RAF_MAGIC {
        return Some(RawKind::FujiRaf);
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && has_cr3_brand(bytes) {
        return Some(RawKind::CanonCr3);
    }
    if bytes.len() >= 4 {
        if bytes.starts_with(&[b'I', b'I', 0x2A, 0x00]) {
            if bytes.len() >= 12 && &bytes[8..12] == b"CR\x02\x00" {
                return Some(RawKind::CanonCr2);
            }
            return Some(RawKind::TiffRaw);
        }
        if bytes.starts_with(&[b'M', b'M', 0x00, 0x2A]) {
            return Some(RawKind::TiffRaw);
        }
        if bytes.starts_with(b"IIRO") || bytes.starts_with(b"IIRS") || bytes.starts_with(b"MMOR") {
            return Some(RawKind::OlympusOrf);
        }
        if bytes.starts_with(&[b'I', b'I', 0x55, 0x00]) {
            return Some(RawKind::PanasonicRw2);
        }
    }
    None
}

/// Sniffs only unambiguous camera RAW containers (CR2, CR3, RAF, ORF, RW2), returning `None` for
/// generic TIFF headers that could also be ordinary `.tif`/`.tiff` images.
pub fn sniff_unambiguous_raw_kind(bytes: &[u8]) -> Option<RawKind> {
    match sniff_raw_kind(bytes)? {
        RawKind::TiffRaw => None,
        other => Some(other),
    }
}

/// Returns `true` when `bytes` begins with a camera RAW container signature (including TIFF-based
/// RAW containers).
pub fn looks_like_raw_bytes(bytes: &[u8]) -> bool {
    sniff_raw_kind(bytes).is_some()
}

/// Returns `true` when `bytes` begins with an unambiguous camera RAW signature (CR2, CR3, RAF,
/// ORF, or RW2).
pub fn looks_like_unambiguous_raw_bytes(bytes: &[u8]) -> bool {
    sniff_unambiguous_raw_kind(bytes).is_some()
}

fn has_cr3_brand(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    if &bytes[8..12] == b"crx " {
        return true;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = if box_size >= 16 {
        box_size.min(bytes.len())
    } else if box_size == 0 {
        bytes.len().min(64)
    } else {
        return false;
    };
    if end > 16 {
        for brand in bytes[16..end].as_chunks::<4>().0.iter().take(64) {
            if brand == b"crx " {
                return true;
            }
        }
    }
    false
}

/// Decodes a camera RAW file on disk into a `DynamicImage`, downscaling to `max_edge` when
/// non-zero (`0` preserves the full preview resolution within [`MAX_RAW_DIMENSION`]).
pub fn decode_raw_file(path: &Path, max_edge: u32) -> Option<DynamicImage> {
    decode_raw_file_limited(path, max_edge, MAX_RAW_INPUT_BYTES, MAX_RAW_DECODED_BYTES)
}

/// Decodes a camera RAW file on disk under tighter caller-supplied input and decoded-buffer caps
/// (clamped to [`MAX_RAW_INPUT_BYTES`] / [`MAX_RAW_DECODED_BYTES`]).
pub fn decode_raw_file_limited(
    path: &Path,
    max_edge: u32,
    max_input_bytes: u64,
    max_decoded_bytes: u64,
) -> Option<DynamicImage> {
    let input_cap = max_input_bytes.min(MAX_RAW_INPUT_BYTES);
    let decoded_cap = max_decoded_bytes.min(MAX_RAW_DECODED_BYTES);
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() < 12 || meta.len() > input_cap {
        return None;
    }
    let file_len = meta.len();
    let mut reader = BufReader::new(file);
    decode_raw_reader(&mut reader, file_len, max_edge, input_cap, decoded_cap)
}

/// Decodes an in-memory camera RAW buffer at full preview resolution.
pub fn decode_raw_bytes(bytes: &[u8]) -> Option<DynamicImage> {
    decode_raw_bytes_bounded(bytes, 0)
}

/// Decodes an in-memory camera RAW buffer, downscaling to `max_edge` when non-zero.
pub fn decode_raw_bytes_bounded(bytes: &[u8], max_edge: u32) -> Option<DynamicImage> {
    decode_raw_bytes_limited(bytes, max_edge, MAX_RAW_INPUT_BYTES, MAX_RAW_DECODED_BYTES)
}

/// Decodes an in-memory camera RAW buffer under explicit input/decoded byte caps.
pub fn decode_raw_bytes_limited(
    bytes: &[u8],
    max_edge: u32,
    max_input_bytes: u64,
    max_decoded_bytes: u64,
) -> Option<DynamicImage> {
    let input_cap = max_input_bytes.min(MAX_RAW_INPUT_BYTES);
    let decoded_cap = max_decoded_bytes.min(MAX_RAW_DECODED_BYTES);
    let len = bytes.len() as u64;
    if len < 12 || len > input_cap {
        return None;
    }
    let mut cursor = Cursor::new(bytes);
    decode_raw_reader(&mut cursor, len, max_edge, input_cap, decoded_cap)
}

fn decode_raw_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    max_edge: u32,
    input_cap: u64,
    decoded_cap: u64,
) -> Option<DynamicImage> {
    if file_len < 12 || file_len > input_cap {
        return None;
    }
    let head_len = (file_len as usize).min(272);
    let mut head = vec![0u8; head_len];
    reader.seek(SeekFrom::Start(0)).ok()?;
    reader.read_exact(&mut head).ok()?;
    let kind = sniff_raw_kind(&head)?;

    let _guard = DECODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decode_raw_inner(reader, file_len, kind, max_edge, input_cap, decoded_cap)
    }))
    .ok()
    .flatten()
}

#[derive(Debug, Clone, Copy)]
struct PreviewCandidate {
    offset: u64,
    length: u64,
    /// Optional priority tie-breaker (e.g. CR3 `PRVW` over `THMB`).
    priority: u8,
}

#[derive(Debug, Default)]
struct ExtractedContainer {
    candidates: Vec<PreviewCandidate>,
    orientation: Option<Orientation>,
    outer_dims: Option<(u32, u32)>,
}

fn decode_raw_inner<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    kind: RawKind,
    max_edge: u32,
    input_cap: u64,
    decoded_cap: u64,
) -> Option<DynamicImage> {
    let extracted = match kind {
        RawKind::TiffRaw | RawKind::CanonCr2 | RawKind::OlympusOrf | RawKind::PanasonicRw2 => {
            extract_tiff_container(reader, file_len, kind == RawKind::PanasonicRw2)
        }
        RawKind::FujiRaf => extract_raf_container(reader, file_len),
        RawKind::CanonCr3 => extract_cr3_container(reader, file_len),
    };

    if let Some(container) = extracted {
        // Probe candidate JPEG dimensions without reading full blobs into RAM so we skip
        // Lossless JPEG Bayer CFA streams and always pick the highest-resolution display preview.
        let mut ranked: Vec<(u64, u8, u64, PreviewCandidate)> = Vec::new();
        for cand in container.candidates {
            if cand.length < 4
                || cand.length > MAX_RAW_PREVIEW_BYTES as u64
                || cand
                    .offset
                    .checked_add(cand.length)
                    .is_none_or(|end| end > file_len)
            {
                continue;
            }
            if let Some((w, h)) = probe_jpeg_sof(reader, cand.offset, cand.length, decoded_cap) {
                let area = u64::from(w).saturating_mul(u64::from(h));
                ranked.push((area, cand.priority, cand.length, cand));
            }
        }
        ranked.sort_by_key(|a| std::cmp::Reverse((a.0, a.1, a.2)));

        for (_, _, _, cand) in ranked {
            if let Some(img) = decode_embedded_jpeg(
                reader,
                cand.offset,
                cand.length as usize,
                container.orientation,
                container.outer_dims,
                decoded_cap,
            ) {
                return Some(downscale_if_needed(img, max_edge));
            }
        }
    }

    // Fallback for uncompressed / standard RGB DNG or TIFF-structured RAWs with no embedded JPEG.
    if kind == RawKind::TiffRaw
        && file_len <= MAX_RAW_DIRECT_TIFF_BYTES.min(input_cap)
        && let Some(img) = decode_direct_tiff_fallback(reader, decoded_cap)
    {
        return Some(downscale_if_needed(img, max_edge));
    }

    None
}

fn check_dimensions(w: u32, h: u32, max_decoded_bytes: u64) -> bool {
    if w == 0 || h == 0 || w > MAX_RAW_DIMENSION || h > MAX_RAW_DIMENSION {
        return false;
    }
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    pixels <= MAX_RAW_PIXELS && pixels.saturating_mul(4) <= max_decoded_bytes
}

fn downscale_if_needed(img: DynamicImage, max_edge: u32) -> DynamicImage {
    if max_edge == 0 {
        return img;
    }
    let longest = img.width().max(img.height());
    if longest <= max_edge {
        return img;
    }
    let filter = if longest >= max_edge.saturating_mul(4) {
        FilterType::Triangle
    } else {
        FilterType::Lanczos3
    };
    img.resize(max_edge, max_edge, filter)
}

fn orientation_swaps_axes(o: Orientation) -> bool {
    matches!(
        o,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

fn decode_embedded_jpeg<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    length: usize,
    container_orientation: Option<Orientation>,
    outer_dims: Option<(u32, u32)>,
    max_decoded_bytes: u64,
) -> Option<DynamicImage> {
    if !(4..=MAX_RAW_PREVIEW_BYTES).contains(&length) {
        return None;
    }
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut jpeg = vec![0u8; length];
    reader.read_exact(&mut jpeg).ok()?;
    if jpeg.get(0..3) != Some(&[0xFF, 0xD8, 0xFF]) {
        return None;
    }
    let mut img_reader = ImageReader::with_format(Cursor::new(&jpeg), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_RAW_DIMENSION);
    limits.max_image_height = Some(MAX_RAW_DIMENSION);
    limits.max_alloc = Some(max_decoded_bytes);
    img_reader.limits(limits);

    let mut decoder = img_reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if !check_dimensions(w, h, max_decoded_bytes) || decoder.total_bytes() > max_decoded_bytes {
        return None;
    }
    let jpeg_orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).ok()?;

    // Apply orientation once — never double-rotate.
    if let Some(o) = jpeg_orientation
        && !matches!(o, Orientation::NoTransforms)
    {
        img.apply_orientation(o);
    } else if let Some(o) = container_orientation
        && !matches!(o, Orientation::NoTransforms)
    {
        let already_rotated = orientation_swaps_axes(o)
            && outer_dims.is_some_and(|(ow, oh)| {
                ow > 0 && oh > 0 && ow != oh && (ow > oh) != (img.width() > img.height())
            });
        if !already_rotated {
            img.apply_orientation(o);
        }
    }
    Some(img)
}

fn decode_direct_tiff_fallback<R: Read + Seek>(
    reader: &mut R,
    max_decoded_bytes: u64,
) -> Option<DynamicImage> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut img_reader = ImageReader::with_format(BufReader::new(reader), ImageFormat::Tiff);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_RAW_DIMENSION);
    limits.max_image_height = Some(MAX_RAW_DIMENSION);
    limits.max_alloc = Some(max_decoded_bytes);
    img_reader.limits(limits);

    let mut decoder = img_reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if !check_dimensions(w, h, max_decoded_bytes) || decoder.total_bytes() > max_decoded_bytes {
        return None;
    }
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(o) = orientation
        && !matches!(o, Orientation::NoTransforms)
    {
        img.apply_orientation(o);
    }
    Some(img)
}

/// Scans JPEG markers via bounded `Read + Seek` starting at `offset` to find a displayable DCT
/// SOF (`0xC0` / `0xC1` / `0xC2`) and return its `(width, height)`.
///
/// Rejects Lossless JPEG SOF (`0xC3` / `0xC7` / `0xCB` / `0xCF`), which cameras use to store raw
/// Bayer CFA strips inside DNG/CR2/NEF SubIFDs.
fn probe_jpeg_sof<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    length: u64,
    max_decoded_bytes: u64,
) -> Option<(u32, u32)> {
    let end = offset.checked_add(length)?;
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut soi = [0u8; 3];
    reader.read_exact(&mut soi).ok()?;
    if soi != [0xFF, 0xD8, 0xFF] {
        return None;
    }
    // Rewind to the first 0xFF marker byte after SOI.
    let mut pos = offset + 2;
    reader.seek(SeekFrom::Start(pos)).ok()?;

    for _ in 0..MAX_JPEG_MARKERS {
        if pos >= end {
            return None;
        }
        // Every JPEG marker segment must start on a 0xFF boundary; cap fill bytes so a crafted
        // candidate cannot spin 1-byte reads under DECODE_LOCK.
        let mut byte = [0u8; 1];
        reader.read_exact(&mut byte).ok()?;
        pos += 1;
        if byte[0] != 0xFF {
            return None;
        }
        let mut marker = None;
        for _ in 0..MAX_JPEG_FILL_BYTES {
            if pos >= end {
                return None;
            }
            reader.read_exact(&mut byte).ok()?;
            pos += 1;
            if byte[0] != 0xFF {
                marker = Some(byte[0]);
                break;
            }
        }
        let marker = marker?;

        match marker {
            0x00 | 0x01 | 0xD0..=0xD8 => continue,
            0xD9 | 0xDA => return None,
            // Lossless JPEG frames (raw Bayer CFA sensor data) are not display previews.
            0xC3 | 0xC7 | 0xCB | 0xCF => return None,
            0xC0..=0xC2 => {
                if pos.checked_add(7).is_none_or(|p| p > end) {
                    return None;
                }
                let mut sof = [0u8; 7];
                reader.read_exact(&mut sof).ok()?;
                let seg_len = u16::from_be_bytes([sof[0], sof[1]]);
                if seg_len < 7 {
                    return None;
                }
                let height = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
                let width = u32::from(u16::from_be_bytes([sof[5], sof[6]]));
                return check_dimensions(width, height, max_decoded_bytes)
                    .then_some((width, height));
            }
            _ => {
                if pos.checked_add(2).is_none_or(|p| p > end) {
                    return None;
                }
                let mut len_bytes = [0u8; 2];
                reader.read_exact(&mut len_bytes).ok()?;
                let seg_len = u64::from(u16::from_be_bytes(len_bytes));
                if seg_len < 2 {
                    return None;
                }
                let next = pos.checked_add(seg_len)?;
                if next > end {
                    return None;
                }
                pos = next;
                reader.seek(SeekFrom::Start(pos)).ok()?;
            }
        }
    }
    None
}

// -----------------------------------------------------------------------------------------------
// TIFF / IFD container parser (DNG, CR2, NEF, ARW, PEF, SRW, ORF, RW2)
// -----------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, b: [u8; 2]) -> u16 {
        match self {
            Self::Little => u16::from_le_bytes(b),
            Self::Big => u16::from_be_bytes(b),
        }
    }

    fn u32(self, b: [u8; 4]) -> u32 {
        match self {
            Self::Little => u32::from_le_bytes(b),
            Self::Big => u32::from_be_bytes(b),
        }
    }
}

fn parse_tiff_header(hdr: &[u8; 8]) -> Option<(Endian, u16, u64)> {
    let endian = match &hdr[0..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return None,
    };
    let magic = endian.u16([hdr[2], hdr[3]]);
    let valid_magic = match (endian, magic) {
        (_, 42) => true,
        (Endian::Little, 0x4F52 | 0x5352 | 0x0055) => true, // Olympus IIRO/IIRS, Panasonic IIU\0
        (Endian::Big, 0x4F52) => true,                      // Olympus MMOR
        _ => false,
    };
    if !valid_magic {
        return None;
    }
    let ifd0_offset = u64::from(endian.u32([hdr[4], hdr[5], hdr[6], hdr[7]]));
    Some((endian, magic, ifd0_offset))
}

fn extract_tiff_container<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    is_rw2: bool,
) -> Option<ExtractedContainer> {
    if file_len < 8 {
        return None;
    }
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let (endian, _magic, ifd0_offset) = parse_tiff_header(&hdr)?;

    let mut visited = HashSet::new();
    let mut ifds_visited = 0usize;
    let mut out = ExtractedContainer::default();

    walk_ifd_chain(
        reader,
        file_len,
        endian,
        ifd0_offset,
        0,
        true,
        is_rw2,
        &mut visited,
        &mut ifds_visited,
        &mut out,
    );
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn walk_ifd_chain<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    endian: Endian,
    start_offset: u64,
    depth: usize,
    is_root_chain: bool,
    is_rw2: bool,
    visited: &mut HashSet<u64>,
    ifds_visited: &mut usize,
    out: &mut ExtractedContainer,
) {
    let mut offset = start_offset;
    let mut is_ifd0 = is_root_chain;

    while offset >= 8
        && offset.checked_add(2).is_some_and(|e| e <= file_len)
        && depth <= MAX_IFD_DEPTH
        && *ifds_visited < MAX_IFD_COUNT
        && out.candidates.len() < MAX_PREVIEW_CANDIDATES
    {
        if !visited.insert(offset) {
            // Cyclic IFD pointer detected — abort traversal cleanly.
            break;
        }
        *ifds_visited += 1;

        if reader.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
        let mut count_buf = [0u8; 2];
        if reader.read_exact(&mut count_buf).is_err() {
            break;
        }
        let raw_entry_count = usize::from(endian.u16(count_buf));
        let entry_count = raw_entry_count.min(MAX_IFD_ENTRIES);
        let available_entries = ((file_len - (offset + 2)) / 12) as usize;
        let to_read = entry_count.min(available_entries);
        let mut entries_buf = vec![0u8; to_read * 12];
        if reader.read_exact(&mut entries_buf).is_err() {
            break;
        }

        let mut width: Option<u32> = None;
        let mut height: Option<u32> = None;
        let mut compression: Option<u32> = None;
        let mut photometric: Option<u32> = None;
        let mut jpeg_offset: Option<u64> = None;
        let mut jpeg_len: Option<u64> = None;
        let mut strip_offset: Option<u64> = None;
        let mut strip_len: Option<u64> = None;
        let mut rw2_jpg: Option<(u64, u64)> = None;
        let mut sub_ifds: Vec<u64> = Vec::new();

        for chunk in entries_buf.as_chunks::<12>().0 {
            let tag = endian.u16([chunk[0], chunk[1]]);
            let field_type = endian.u16([chunk[2], chunk[3]]);
            let count = endian.u32([chunk[4], chunk[5], chunk[6], chunk[7]]);
            let val = [chunk[8], chunk[9], chunk[10], chunk[11]];

            match tag {
                TAG_IMAGE_WIDTH => width = inline_uint(endian, field_type, count, val),
                TAG_IMAGE_LENGTH => height = inline_uint(endian, field_type, count, val),
                TAG_COMPRESSION => compression = inline_uint(endian, field_type, count, val),
                TAG_PHOTOMETRIC_INTERPRETATION => {
                    photometric = inline_uint(endian, field_type, count, val);
                }
                TAG_ORIENTATION if is_ifd0 && out.orientation.is_none() => {
                    if let Some(code) = inline_uint(endian, field_type, count, val)
                        && let Ok(code8) = u8::try_from(code)
                    {
                        out.orientation = Orientation::from_exif(code8);
                    }
                }
                TAG_JPEG_INTERCHANGE_FORMAT => {
                    jpeg_offset = inline_uint(endian, field_type, count, val).map(u64::from);
                }
                TAG_JPEG_INTERCHANGE_FORMAT_LENGTH => {
                    jpeg_len = inline_uint(endian, field_type, count, val).map(u64::from);
                }
                TAG_STRIP_OFFSETS if count == 1 => {
                    strip_offset = inline_uint(endian, field_type, count, val).map(u64::from);
                }
                TAG_STRIP_BYTE_COUNTS if count == 1 => {
                    strip_len = inline_uint(endian, field_type, count, val).map(u64::from);
                }
                TAG_PANASONIC_JPG_FROM_RAW if is_rw2 && count > 4 => {
                    let off = u64::from(endian.u32(val));
                    rw2_jpg = Some((off, u64::from(count)));
                }
                TAG_SUB_IFDS if count >= 1 => {
                    sub_ifds.extend(read_uint_array(
                        reader,
                        file_len,
                        endian,
                        field_type,
                        count,
                        val,
                        MAX_SUBIFD_POINTERS,
                    ));
                }
                _ => {}
            }
        }

        if is_ifd0 && out.outer_dims.is_none() {
            out.outer_dims = width.zip(height);
        }

        if let (Some(off), Some(len)) = (jpeg_offset, jpeg_len)
            && out.candidates.len() < MAX_PREVIEW_CANDIDATES
        {
            out.candidates.push(PreviewCandidate {
                offset: off,
                length: len,
                priority: 2,
            });
        }

        if let Some((off, len)) = rw2_jpg
            && out.candidates.len() < MAX_PREVIEW_CANDIDATES
        {
            out.candidates.push(PreviewCandidate {
                offset: off,
                length: len,
                priority: 3,
            });
        }

        if let (Some(off), Some(len)) = (strip_offset, strip_len)
            && matches!(compression, Some(COMPRESSION_OLD_JPEG | COMPRESSION_JPEG))
            && !matches!(photometric, Some(PHOTOMETRIC_CFA | PHOTOMETRIC_LINEAR_RAW))
            && out.candidates.len() < MAX_PREVIEW_CANDIDATES
        {
            out.candidates.push(PreviewCandidate {
                offset: off,
                length: len,
                priority: 2,
            });
        }

        // Read the next-IFD pointer before descending into SubIFDs.
        let next_ifd_pos = offset
            .checked_add(2)
            .and_then(|p| p.checked_add((raw_entry_count as u64).checked_mul(12)?));
        let next_offset = if raw_entry_count <= MAX_IFD_ENTRIES
            && let Some(pos) = next_ifd_pos
            && pos.checked_add(4).is_some_and(|e| e <= file_len)
            && reader.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut next_buf = [0u8; 4];
            if reader.read_exact(&mut next_buf).is_ok() {
                u64::from(endian.u32(next_buf))
            } else {
                0
            }
        } else {
            0
        };

        for sub_off in sub_ifds {
            walk_ifd_chain(
                reader,
                file_len,
                endian,
                sub_off,
                depth + 1,
                false,
                is_rw2,
                visited,
                ifds_visited,
                out,
            );
        }

        is_ifd0 = false;
        if next_offset == 0 {
            break;
        }
        offset = next_offset;
    }
}

fn inline_uint(endian: Endian, field_type: u16, count: u32, raw: [u8; 4]) -> Option<u32> {
    if count != 1 {
        return None;
    }
    match field_type {
        1 => Some(u32::from(raw[0])),                       // BYTE
        3 => Some(u32::from(endian.u16([raw[0], raw[1]]))), // SHORT
        4 | 13 => Some(endian.u32(raw)),                    // LONG / IFD
        _ => None,
    }
}

fn read_uint_array<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    endian: Endian,
    field_type: u16,
    count: u32,
    raw: [u8; 4],
    max_items: usize,
) -> Vec<u64> {
    if count == 0 {
        return Vec::new();
    }
    if count == 1 {
        return inline_uint(endian, field_type, 1, raw)
            .map(|v| vec![u64::from(v)])
            .unwrap_or_default();
    }
    let elem_size: usize = match field_type {
        3 => 2,      // SHORT
        4 | 13 => 4, // LONG / IFD
        _ => return Vec::new(),
    };
    let n = (count as usize).min(max_items);
    let total_bytes = n * elem_size;
    if total_bytes <= 4 {
        // Two SHORTs fit inline inside `raw`.
        return (0..n)
            .map(|i| u64::from(endian.u16([raw[i * 2], raw[i * 2 + 1]])))
            .collect();
    }
    let arr_off = u64::from(endian.u32(raw));
    if arr_off < 8
        || arr_off
            .checked_add(total_bytes as u64)
            .is_none_or(|end| end > file_len)
    {
        return Vec::new();
    }
    if reader.seek(SeekFrom::Start(arr_off)).is_err() {
        return Vec::new();
    }
    let mut buf = vec![0u8; total_bytes];
    if reader.read_exact(&mut buf).is_err() {
        return Vec::new();
    }
    match elem_size {
        2 => buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u64::from(endian.u16([c[0], c[1]])))
            .collect(),
        4 => buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u64::from(endian.u32([c[0], c[1], c[2], c[3]])))
            .collect(),
        _ => Vec::new(),
    }
}

// -----------------------------------------------------------------------------------------------
// Fujifilm RAF container parser
// -----------------------------------------------------------------------------------------------

/// Extracts the `(offset, length)` range of the embedded JPEG preview inside a Fujifilm `RAF`
/// stream, enforcing header and file-length bounds.
pub(crate) fn extract_raf_jpeg_range<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Option<(u64, u64)> {
    if file_len < RAF_HEADER_MIN_LEN {
        return None;
    }
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut hdr = [0u8; RAF_HEADER_MIN_LEN as usize];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[0..16] != RAF_MAGIC {
        return None;
    }
    let jpeg_offset = u64::from(u32::from_be_bytes([hdr[84], hdr[85], hdr[86], hdr[87]]));
    let jpeg_len = u64::from(u32::from_be_bytes([hdr[88], hdr[89], hdr[90], hdr[91]]));
    if jpeg_offset < RAF_HEADER_MIN_LEN
        || jpeg_len < 4
        || jpeg_len > MAX_RAW_PREVIEW_BYTES as u64
        || jpeg_offset
            .checked_add(jpeg_len)
            .is_none_or(|e| e > file_len)
    {
        return None;
    }
    Some((jpeg_offset, jpeg_len))
}

fn extract_raf_container<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Option<ExtractedContainer> {
    let (offset, length) = extract_raf_jpeg_range(reader, file_len)?;
    Some(ExtractedContainer {
        candidates: vec![PreviewCandidate {
            offset,
            length,
            priority: 3,
        }],
        orientation: None,
        outer_dims: None,
    })
}

// -----------------------------------------------------------------------------------------------
// Canon CR3 (ISO BMFF) container parser
// -----------------------------------------------------------------------------------------------

/// Raw `CMT1` (IFD0), `CMT2` (ExifIFD), and `CMT4` (GPS IFD) TIFF blocks extracted from a Canon
/// `CR3` stream.
#[derive(Debug, Default)]
pub(crate) struct Cr3ExifBlocks {
    pub cmt1: Option<Vec<u8>>,
    pub cmt2: Option<Vec<u8>>,
    pub cmt4: Option<Vec<u8>>,
}

fn extract_cr3_container<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Option<ExtractedContainer> {
    let mut out = ExtractedContainer::default();
    let mut boxes_visited = 0usize;
    let mut exif_blocks = Cr3ExifBlocks::default();
    walk_cr3_boxes(
        reader,
        0,
        file_len,
        0,
        &mut boxes_visited,
        &mut out,
        &mut exif_blocks,
    );
    if let Some(cmt1) = exif_blocks.cmt1 {
        parse_cmt1_orientation(&cmt1, &mut out);
    }
    Some(out)
}

/// Extracts the raw `CMT1` (TIFF IFD0) and `CMT2` (ExifIFD) metadata payloads from a Canon `CR3`
/// stream (each bounded to `MAX_CMT1_BYTES`) for camera EXIF inspection.
pub(crate) fn extract_cr3_exif_blocks<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Option<Cr3ExifBlocks> {
    let mut out = ExtractedContainer::default();
    let mut boxes_visited = 0usize;
    let mut exif_blocks = Cr3ExifBlocks::default();
    walk_cr3_boxes(
        reader,
        0,
        file_len,
        0,
        &mut boxes_visited,
        &mut out,
        &mut exif_blocks,
    );
    (exif_blocks.cmt1.is_some() || exif_blocks.cmt2.is_some() || exif_blocks.cmt4.is_some())
        .then_some(exif_blocks)
}

fn looks_like_child_box(peek: &[u8; 8], avail: u64) -> bool {
    let child_size = u32::from_be_bytes([peek[0], peek[1], peek[2], peek[3]]);
    let child_fourcc = &peek[4..8];
    u64::from(child_size) >= 8
        && u64::from(child_size) <= avail
        && child_fourcc
            .iter()
            .all(|b| b.is_ascii_graphic() || *b == b' ')
}

fn walk_cr3_boxes<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: usize,
    boxes_visited: &mut usize,
    out: &mut ExtractedContainer,
    exif_blocks: &mut Cr3ExifBlocks,
) {
    if depth > MAX_ISOBMFF_DEPTH || start >= end {
        return;
    }
    let mut pos = start;
    while pos.checked_add(8).is_some_and(|p| p <= end) && *boxes_visited < MAX_ISOBMFF_BOXES {
        *boxes_visited += 1;
        if reader.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (header_len, box_size) = match size32 {
            0 => (8u64, end - pos),
            1 => {
                if pos.checked_add(16).is_none_or(|p| p > end) {
                    break;
                }
                let mut large = [0u8; 8];
                if reader.read_exact(&mut large).is_err() {
                    break;
                }
                let sz = u64::from_be_bytes(large);
                if sz < 16 {
                    break;
                }
                (16u64, sz)
            }
            2..=7 => break,
            n => (8u64, u64::from(n)),
        };

        let Some(box_end) = pos.checked_add(box_size) else {
            break;
        };
        if box_end > end || box_end <= pos {
            break;
        }
        let payload_start = pos + header_len;
        let payload_len = box_end - payload_start;

        match &box_type {
            b"PRVW" | b"THMB" => {
                if out.candidates.len() < MAX_PREVIEW_CANDIDATES
                    && payload_len >= 4
                    && let Some((jpeg_off, jpeg_len)) =
                        locate_cr3_preview_jpeg(reader, &box_type, payload_start, payload_len)
                {
                    out.candidates.push(PreviewCandidate {
                        offset: jpeg_off,
                        length: jpeg_len,
                        priority: if &box_type == b"PRVW" { 3 } else { 1 },
                    });
                }
            }
            b"CMT1" => {
                if exif_blocks.cmt1.is_none() && (8..=MAX_CMT1_BYTES).contains(&payload_len) {
                    let mut buf = vec![0u8; payload_len as usize];
                    if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut buf).is_ok()
                    {
                        exif_blocks.cmt1 = Some(buf);
                    }
                }
            }
            b"CMT2" => {
                if exif_blocks.cmt2.is_none() && (8..=MAX_CMT1_BYTES).contains(&payload_len) {
                    let mut buf = vec![0u8; payload_len as usize];
                    if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut buf).is_ok()
                    {
                        exif_blocks.cmt2 = Some(buf);
                    }
                }
            }
            b"CMT4" => {
                if exif_blocks.cmt4.is_none() && (8..=MAX_CMT1_BYTES).contains(&payload_len) {
                    let mut buf = vec![0u8; payload_len as usize];
                    if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut buf).is_ok()
                    {
                        exif_blocks.cmt4 = Some(buf);
                    }
                }
            }
            b"uuid" => {
                if payload_len > 24 {
                    let mut uuid_and_peek = [0u8; 24];
                    if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut uuid_and_peek).is_ok()
                    {
                        let uuid = &uuid_and_peek[0..16];
                        let peek16: [u8; 8] = uuid_and_peek[16..24].try_into().unwrap_or([0; 8]);
                        let child_at_16 = looks_like_child_box(&peek16, payload_len - 16);
                        if child_at_16 {
                            walk_cr3_boxes(
                                reader,
                                payload_start + 16,
                                box_end,
                                depth + 1,
                                boxes_visited,
                                out,
                                exif_blocks,
                            );
                        } else if uuid == CANON_CR3_PRVW_UUID && payload_len > 32 {
                            // Real Canon CR3 files place an 8-byte header (flags + entry count)
                            // between CANON_CR3_PRVW_UUID and the inner PRVW box.
                            let mut peek24 = [0u8; 8];
                            if reader.seek(SeekFrom::Start(payload_start + 24)).is_ok()
                                && reader.read_exact(&mut peek24).is_ok()
                                && looks_like_child_box(&peek24, payload_len - 24)
                            {
                                walk_cr3_boxes(
                                    reader,
                                    payload_start + 24,
                                    box_end,
                                    depth + 1,
                                    boxes_visited,
                                    out,
                                    exif_blocks,
                                );
                            }
                        } else if uuid == CANON_CR3_META_UUID {
                            walk_cr3_boxes(
                                reader,
                                payload_start + 16,
                                box_end,
                                depth + 1,
                                boxes_visited,
                                out,
                                exif_blocks,
                            );
                        }
                    }
                }
            }
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                walk_cr3_boxes(
                    reader,
                    payload_start,
                    box_end,
                    depth + 1,
                    boxes_visited,
                    out,
                    exif_blocks,
                );
            }
            b"meta" if payload_len >= 12 => {
                let mut ver = [0u8; 4];
                if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                    && reader.read_exact(&mut ver).is_ok()
                {
                    let child_start = if ver == [0, 0, 0, 0] {
                        payload_start + 4
                    } else {
                        payload_start
                    };
                    walk_cr3_boxes(
                        reader,
                        child_start,
                        box_end,
                        depth + 1,
                        boxes_visited,
                        out,
                        exif_blocks,
                    );
                }
            }
            _ => {}
        }

        pos = box_end;
    }
}

fn locate_cr3_preview_jpeg<R: Read + Seek>(
    reader: &mut R,
    box_type: &[u8; 4],
    payload_start: u64,
    payload_len: u64,
) -> Option<(u64, u64)> {
    let probe_len = payload_len.min(64) as usize;
    let mut probe = vec![0u8; probe_len];
    reader.seek(SeekFrom::Start(payload_start)).ok()?;
    reader.read_exact(&mut probe).ok()?;

    // Standard Canon PRVW layout: 16-byte header with BE u32 jpeg_size at bytes 12..16.
    if box_type == b"PRVW" && probe.len() >= 19 && probe[16..19] == [0xFF, 0xD8, 0xFF] {
        let declared = u64::from(u32::from_be_bytes([
            probe[12], probe[13], probe[14], probe[15],
        ]));
        let avail = payload_len - 16;
        let len = if (4..=avail).contains(&declared) {
            declared
        } else {
            avail
        };
        return Some((payload_start + 16, len));
    }

    // Standard Canon THMB layout: 16-byte (v1) or 12-byte (v0) header with BE u32 jpeg_size at
    // bytes 8..12.
    if box_type == b"THMB" {
        for hdr_len in [16usize, 12usize] {
            if probe.len() >= hdr_len + 3 && probe[hdr_len..hdr_len + 3] == [0xFF, 0xD8, 0xFF] {
                let declared = u64::from(u32::from_be_bytes([
                    probe[8], probe[9], probe[10], probe[11],
                ]));
                let avail = payload_len - hdr_len as u64;
                let len = if (4..=avail).contains(&declared) {
                    declared
                } else {
                    avail
                };
                return Some((payload_start + hdr_len as u64, len));
            }
        }
    }

    // Fallback: locate the JPEG SOI marker anywhere within the first 64 bytes of the box payload.
    for i in 0..probe.len().saturating_sub(2) {
        if probe[i] == 0xFF && probe[i + 1] == 0xD8 && probe[i + 2] == 0xFF {
            return Some((payload_start + i as u64, payload_len - i as u64));
        }
    }
    None
}

fn parse_cmt1_orientation(cmt1: &[u8], out: &mut ExtractedContainer) {
    let mut cursor = Cursor::new(cmt1);
    if let Some(parsed) = extract_tiff_container(&mut cursor, cmt1.len() as u64, false) {
        if out.orientation.is_none() {
            out.orientation = parsed.orientation;
        }
        if out.outer_dims.is_none() {
            out.outer_dims = parsed.outer_dims;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder as _, Rgb, RgbImage};

    /// Encodes a clean synthetic RGB JPEG fixture for embedding in RAW test containers.
    pub(crate) fn sample_jpeg(width: u32, height: u32, top_left: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_fn(width, height, |x, y| {
            if x < width / 2 && y < height / 2 {
                Rgb(top_left)
            } else {
                Rgb([
                    ((x * 255) / width.max(1)) as u8,
                    ((y * 255) / height.max(1)) as u8,
                    180,
                ])
            }
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90)
            .write_image(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .expect("encode sample jpeg");
        out
    }

    fn tiff_entry_le(tag: u16, ty: u16, count: u32, val: u32) -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_le_bytes());
        e[2..4].copy_from_slice(&ty.to_le_bytes());
        e[4..8].copy_from_slice(&count.to_le_bytes());
        e[8..12].copy_from_slice(&val.to_le_bytes());
        e
    }

    fn tiff_entry_be(tag: u16, ty: u16, count: u32, val: u32) -> [u8; 12] {
        let mut e = [0u8; 12];
        e[0..2].copy_from_slice(&tag.to_be_bytes());
        e[2..4].copy_from_slice(&ty.to_be_bytes());
        e[4..8].copy_from_slice(&count.to_be_bytes());
        if ty == 3 && count == 1 {
            e[8..10].copy_from_slice(&(val as u16).to_be_bytes());
        } else {
            e[8..12].copy_from_slice(&val.to_be_bytes());
        }
        e
    }

    /// Synthesizes a minimal TIFF-IFD RAW (`DNG`/`NEF`/`ARW`) with an embedded JPEG preview in
    /// `SubIFDs` (larger preview) plus a smaller IFD1 thumbnail, and optional IFD0 orientation.
    pub(crate) fn synthetic_tiff_raw_with_subifd(
        preview_w: u32,
        preview_h: u32,
        orientation: Option<u16>,
    ) -> Vec<u8> {
        let small_thumb = sample_jpeg(16, 12, [20, 20, 240]);
        let large_preview = sample_jpeg(preview_w, preview_h, [240, 30, 30]);

        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset

        // IFD0: ImageWidth, ImageLength, optional Orientation, SubIFDs -> next IFD = IFD1
        let ifd0_entries = if orientation.is_some() { 4u16 } else { 3u16 };
        let ifd0_size = 2 + usize::from(ifd0_entries) * 12 + 4;
        let ifd1_offset = 8 + ifd0_size;
        // IFD1: JpegInterchangeFormat + JpegInterchangeFormatLength (small thumb)
        let ifd1_size = 2 + 2 * 12 + 4;
        let subifd_offset = ifd1_offset + ifd1_size;
        // SubIFD: JpegInterchangeFormat + JpegInterchangeFormatLength (large preview)
        let subifd_size = 2 + 2 * 12 + 4;
        let small_off = subifd_offset + subifd_size;
        let large_off = small_off + small_thumb.len();

        buf.extend_from_slice(&ifd0_entries.to_le_bytes());
        buf.extend_from_slice(&tiff_entry_le(TAG_IMAGE_WIDTH, 4, 1, preview_w));
        buf.extend_from_slice(&tiff_entry_le(TAG_IMAGE_LENGTH, 4, 1, preview_h));
        if let Some(o) = orientation {
            buf.extend_from_slice(&tiff_entry_le(TAG_ORIENTATION, 3, 1, u32::from(o)));
        }
        buf.extend_from_slice(&tiff_entry_le(TAG_SUB_IFDS, 4, 1, subifd_offset as u32));
        buf.extend_from_slice(&(ifd1_offset as u32).to_le_bytes());

        assert_eq!(buf.len(), ifd1_offset);
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT,
            4,
            1,
            small_off as u32,
        ));
        buf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
            4,
            1,
            small_thumb.len() as u32,
        ));
        buf.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(buf.len(), subifd_offset);
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT,
            4,
            1,
            large_off as u32,
        ));
        buf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
            4,
            1,
            large_preview.len() as u32,
        ));
        buf.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(buf.len(), small_off);
        buf.extend_from_slice(&small_thumb);
        assert_eq!(buf.len(), large_off);
        buf.extend_from_slice(&large_preview);
        buf
    }

    /// Synthesizes a minimal Canon `CR2` file (`II\x2a\x00` + `CR\x02\x00`) with a `Compression=6`
    /// strip preview in IFD0.
    pub(crate) fn synthetic_cr2(width: u32, height: u32) -> Vec<u8> {
        let jpeg = sample_jpeg(width, height, [40, 220, 80]);
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        buf.extend_from_slice(&42u16.to_le_bytes());
        buf.extend_from_slice(&16u32.to_le_bytes()); // IFD0 offset after CR2 header
        buf.extend_from_slice(b"CR\x02\x00");
        buf.extend_from_slice(&0u32.to_le_bytes()); // RAW IFD offset placeholder

        assert_eq!(buf.len(), 16);
        let ifd0_size = 2 + 3 * 12 + 4;
        let jpeg_off = 16 + ifd0_size;
        buf.extend_from_slice(&3u16.to_le_bytes());
        buf.extend_from_slice(&tiff_entry_le(TAG_COMPRESSION, 3, 1, COMPRESSION_OLD_JPEG));
        buf.extend_from_slice(&tiff_entry_le(TAG_STRIP_OFFSETS, 4, 1, jpeg_off as u32));
        buf.extend_from_slice(&tiff_entry_le(
            TAG_STRIP_BYTE_COUNTS,
            4,
            1,
            jpeg.len() as u32,
        ));
        buf.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(buf.len(), jpeg_off);
        buf.extend_from_slice(&jpeg);
        buf
    }

    /// Synthesizes a minimal Fujifilm `RAF` file containing an embedded JPEG preview.
    pub(crate) fn synthetic_raf(width: u32, height: u32) -> Vec<u8> {
        let jpeg = sample_jpeg(width, height, [20, 140, 240]);
        let mut buf = vec![0u8; 128];
        buf[0..16].copy_from_slice(RAF_MAGIC);
        let jpeg_off = 128u32;
        let jpeg_len = jpeg.len() as u32;
        buf[84..88].copy_from_slice(&jpeg_off.to_be_bytes());
        buf[88..92].copy_from_slice(&jpeg_len.to_be_bytes());
        buf.extend_from_slice(&jpeg);
        buf
    }

    fn isobmff_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    /// Synthesizes a minimal Canon `CR3` file (`ftyp crx ` + `moov`/`uuid`/`CMT1`+`THMB` +
    /// top-level `uuid`/`PRVW` box).
    pub(crate) fn synthetic_cr3(width: u32, height: u32, orientation: Option<u16>) -> Vec<u8> {
        let thumb = sample_jpeg(16, 12, [10, 10, 200]);
        let preview = sample_jpeg(width, height, [230, 160, 20]);

        // ftyp box: major brand "crx ", minor 0, compatible "crx ", "isom"
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(b"crx \0\0\0\0crx isom");
        let ftyp = isobmff_box(b"ftyp", &ftyp_payload);

        // CMT1 (minimal TIFF IFD0 with optional Orientation)
        let mut cmt1 = Vec::new();
        cmt1.extend_from_slice(b"II");
        cmt1.extend_from_slice(&42u16.to_le_bytes());
        cmt1.extend_from_slice(&8u32.to_le_bytes());
        if let Some(o) = orientation {
            cmt1.extend_from_slice(&3u16.to_le_bytes());
            cmt1.extend_from_slice(&tiff_entry_le(TAG_IMAGE_WIDTH, 4, 1, width));
            cmt1.extend_from_slice(&tiff_entry_le(TAG_IMAGE_LENGTH, 4, 1, height));
            cmt1.extend_from_slice(&tiff_entry_le(TAG_ORIENTATION, 3, 1, u32::from(o)));
        } else {
            cmt1.extend_from_slice(&2u16.to_le_bytes());
            cmt1.extend_from_slice(&tiff_entry_le(TAG_IMAGE_WIDTH, 4, 1, width));
            cmt1.extend_from_slice(&tiff_entry_le(TAG_IMAGE_LENGTH, 4, 1, height));
        }
        cmt1.extend_from_slice(&0u32.to_le_bytes());
        let cmt1_box = isobmff_box(b"CMT1", &cmt1);

        // THMB box (16-byte header + jpeg)
        let mut thmb_payload = vec![0u8; 16];
        thmb_payload[4..6].copy_from_slice(&16u16.to_be_bytes());
        thmb_payload[6..8].copy_from_slice(&12u16.to_be_bytes());
        thmb_payload[8..12].copy_from_slice(&(thumb.len() as u32).to_be_bytes());
        thmb_payload.extend_from_slice(&thumb);
        let thmb_box = isobmff_box(b"THMB", &thmb_payload);

        // moov -> uuid(CANON_CR3_META_UUID) -> [CMT1, THMB]
        let mut meta_uuid_payload = CANON_CR3_META_UUID.to_vec();
        meta_uuid_payload.extend_from_slice(&cmt1_box);
        meta_uuid_payload.extend_from_slice(&thmb_box);
        let meta_uuid = isobmff_box(b"uuid", &meta_uuid_payload);
        let moov = isobmff_box(b"moov", &meta_uuid);

        // Top-level uuid(CANON_CR3_PRVW_UUID) -> PRVW (16-byte header + jpeg)
        let mut prvw_payload = vec![0u8; 16];
        prvw_payload[6..8].copy_from_slice(&(width as u16).to_be_bytes());
        prvw_payload[8..10].copy_from_slice(&(height as u16).to_be_bytes());
        prvw_payload[12..16].copy_from_slice(&(preview.len() as u32).to_be_bytes());
        prvw_payload.extend_from_slice(&preview);
        let prvw_box = isobmff_box(b"PRVW", &prvw_payload);

        let mut prvw_uuid_payload = CANON_CR3_PRVW_UUID.to_vec();
        prvw_uuid_payload.extend_from_slice(&prvw_box);
        let prvw_uuid = isobmff_box(b"uuid", &prvw_uuid_payload);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&prvw_uuid);
        out
    }

    #[test]
    fn sniffs_camera_raw_container_signatures() {
        assert_eq!(
            sniff_raw_kind(b"II\x2a\x00\x08\0\0\0"),
            Some(RawKind::TiffRaw)
        );
        assert_eq!(sniff_unambiguous_raw_kind(b"II\x2a\x00\x08\0\0\0"), None);
        assert_eq!(
            sniff_raw_kind(b"II\x2a\x00\x10\0\0\0CR\x02\x00"),
            Some(RawKind::CanonCr2)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"II\x2a\x00\x10\0\0\0CR\x02\x00"),
            Some(RawKind::CanonCr2)
        );
        assert_eq!(
            sniff_raw_kind(b"MM\x00\x2a\0\0\0\x08"),
            Some(RawKind::TiffRaw)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"IIRO\x08\0\0\0"),
            Some(RawKind::OlympusOrf)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"IIRS\x08\0\0\0"),
            Some(RawKind::OlympusOrf)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"II\x55\x00\x08\0\0\0"),
            Some(RawKind::PanasonicRw2)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"FUJIFILMCCD-RAW 0201"),
            Some(RawKind::FujiRaf)
        );
        assert_eq!(
            sniff_unambiguous_raw_kind(b"\0\0\0\x18ftypcrx \0\0\0\0crx isom"),
            Some(RawKind::CanonCr3)
        );
        assert_eq!(sniff_raw_kind(b"\0\0\0\x18ftypheic\0\0\0\0heic"), None);
        assert_eq!(sniff_raw_kind(b"\0\0\0\x18ftypisom\0\0\0\0mp42"), None);
        // ftyp box_size == 12 has no compatible brands, so trailing bytes after 12 must not match.
        assert_eq!(sniff_raw_kind(b"\0\0\0\x0cftypisom\0\0\0\0crx "), None);
        assert_eq!(sniff_raw_kind(b"\x89PNG\r\n\x1a\n"), None);
    }

    #[test]
    fn decodes_tiff_raw_prefers_largest_subifd_preview_and_applies_orientation_once() {
        // Landscape 64x32 preview inside SubIFD beats 16x12 IFD1 thumbnail.
        let raw = synthetic_tiff_raw_with_subifd(64, 32, None);
        let img = decode_raw_bytes(&raw).expect("decode tiff raw");
        assert_eq!((img.width(), img.height()), (64, 32));

        // Orientation = 6 (90 deg CW) rotates 64x32 -> 32x64 once.
        let rotated = synthetic_tiff_raw_with_subifd(64, 32, Some(6));
        let rotated_img = decode_raw_bytes(&rotated).expect("decode rotated tiff raw");
        assert_eq!((rotated_img.width(), rotated_img.height()), (32, 64));

        // Bounded max_edge downscales preserving aspect ratio.
        let bounded = decode_raw_bytes_bounded(&raw, 32).expect("decode bounded");
        assert_eq!((bounded.width(), bounded.height()), (32, 16));
    }

    #[test]
    fn decodes_big_endian_tiff_raw_and_cr2_strip_preview() {
        // Big-endian TIFF RAW (MM) with embedded JPEG in IFD0.
        let jpeg = sample_jpeg(48, 32, [180, 40, 210]);
        let mut be = Vec::new();
        be.extend_from_slice(b"MM");
        be.extend_from_slice(&42u16.to_be_bytes());
        be.extend_from_slice(&8u32.to_be_bytes());
        let jpeg_off = 8 + 2 + 2 * 12 + 4;
        be.extend_from_slice(&2u16.to_be_bytes());
        be.extend_from_slice(&tiff_entry_be(
            TAG_JPEG_INTERCHANGE_FORMAT,
            4,
            1,
            jpeg_off as u32,
        ));
        be.extend_from_slice(&tiff_entry_be(
            TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
            4,
            1,
            jpeg.len() as u32,
        ));
        be.extend_from_slice(&0u32.to_be_bytes());
        be.extend_from_slice(&jpeg);
        let be_img = decode_raw_bytes(&be).expect("decode big-endian tiff raw");
        assert_eq!((be_img.width(), be_img.height()), (48, 32));

        // Canon CR2 with Compression=6 StripOffsets/StripByteCounts.
        let cr2 = synthetic_cr2(56, 40);
        assert_eq!(sniff_unambiguous_raw_kind(&cr2), Some(RawKind::CanonCr2));
        let cr2_img = decode_raw_bytes(&cr2).expect("decode cr2");
        assert_eq!((cr2_img.width(), cr2_img.height()), (56, 40));
    }

    #[test]
    fn decodes_olympus_orf_and_panasonic_rw2_previews() {
        // Olympus ORF (IIRO)
        let orf_jpeg = sample_jpeg(40, 30, [20, 200, 180]);
        let mut orf = Vec::new();
        orf.extend_from_slice(b"IIRO");
        orf.extend_from_slice(&8u32.to_le_bytes());
        let off = 8 + 2 + 2 * 12 + 4;
        orf.extend_from_slice(&2u16.to_le_bytes());
        orf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT,
            4,
            1,
            off as u32,
        ));
        orf.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
            4,
            1,
            orf_jpeg.len() as u32,
        ));
        orf.extend_from_slice(&0u32.to_le_bytes());
        orf.extend_from_slice(&orf_jpeg);
        let orf_img = decode_raw_bytes(&orf).expect("decode orf");
        assert_eq!((orf_img.width(), orf_img.height()), (40, 30));

        // Panasonic RW2 (II\x55\x00 + tag 0x002E JpgFromRaw)
        let rw2_jpeg = sample_jpeg(44, 28, [220, 200, 30]);
        let mut rw2 = Vec::new();
        rw2.extend_from_slice(&[b'I', b'I', 0x55, 0x00]);
        rw2.extend_from_slice(&8u32.to_le_bytes());
        let rw2_off = 8 + 2 + 12 + 4;
        rw2.extend_from_slice(&1u16.to_le_bytes());
        rw2.extend_from_slice(&tiff_entry_le(
            TAG_PANASONIC_JPG_FROM_RAW,
            7, // UNDEFINED
            rw2_jpeg.len() as u32,
            rw2_off as u32,
        ));
        rw2.extend_from_slice(&0u32.to_le_bytes());
        rw2.extend_from_slice(&rw2_jpeg);
        let rw2_img = decode_raw_bytes(&rw2).expect("decode rw2");
        assert_eq!((rw2_img.width(), rw2_img.height()), (44, 28));
    }

    #[test]
    fn decodes_fuji_raf_and_canon_cr3_previews() {
        let raf = synthetic_raf(64, 48);
        assert_eq!(sniff_unambiguous_raw_kind(&raf), Some(RawKind::FujiRaf));
        let raf_img = decode_raw_bytes(&raf).expect("decode raf");
        assert_eq!((raf_img.width(), raf_img.height()), (64, 48));

        // CR3 selects larger PRVW (80x40) over THMB (16x12).
        let cr3 = synthetic_cr3(80, 40, None);
        assert_eq!(sniff_unambiguous_raw_kind(&cr3), Some(RawKind::CanonCr3));
        let cr3_img = decode_raw_bytes(&cr3).expect("decode cr3");
        assert_eq!((cr3_img.width(), cr3_img.height()), (80, 40));

        // CR3 applies CMT1 orientation (6 = 90 deg CW -> 40x80) once.
        let cr3_rot = synthetic_cr3(80, 40, Some(6));
        let cr3_rot_img = decode_raw_bytes(&cr3_rot).expect("decode rotated cr3");
        assert_eq!((cr3_rot_img.width(), cr3_rot_img.height()), (40, 80));

        // Real Canon CR3 places an 8-byte header (00 00 00 00 00 00 00 01) between
        // CANON_CR3_PRVW_UUID and the inner PRVW box.
        let preview = sample_jpeg(96, 64, [240, 90, 40]);
        let ftyp = isobmff_box(b"ftyp", b"crx \0\0\0\0crx isom");
        let mut prvw_payload = vec![0u8; 16];
        prvw_payload[6..8].copy_from_slice(&96u16.to_be_bytes());
        prvw_payload[8..10].copy_from_slice(&64u16.to_be_bytes());
        prvw_payload[12..16].copy_from_slice(&(preview.len() as u32).to_be_bytes());
        prvw_payload.extend_from_slice(&preview);
        let prvw_box = isobmff_box(b"PRVW", &prvw_payload);
        let mut prvw_uuid_payload = CANON_CR3_PRVW_UUID.to_vec();
        prvw_uuid_payload.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        prvw_uuid_payload.extend_from_slice(&prvw_box);
        let mut real_cr3 = Vec::new();
        real_cr3.extend_from_slice(&ftyp);
        real_cr3.extend_from_slice(&isobmff_box(b"uuid", &prvw_uuid_payload));
        let real_cr3_img =
            decode_raw_bytes(&real_cr3).expect("decode CR3 with 8-byte PRVW UUID prefix");
        assert_eq!((real_cr3_img.width(), real_cr3_img.height()), (96, 64));
    }

    #[test]
    fn skips_lossless_cfa_subifd_and_falls_back_to_direct_rgb_tiff_dng() {
        // 1. Direct uncompressed RGB TIFF/DNG with NO embedded JPEG preview.
        let rgb = RgbImage::from_fn(24, 16, |x, y| Rgb([(x * 10) as u8, (y * 15) as u8, 90]));
        let mut tiff_bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(rgb)
            .write_to(&mut tiff_bytes, ImageFormat::Tiff)
            .expect("encode rgb tiff");
        let decoded = decode_raw_bytes(&tiff_bytes.into_inner()).expect("direct tiff fallback");
        assert_eq!((decoded.width(), decoded.height()), (24, 16));

        // 2. TIFF RAW whose SubIFD has a Lossless JPEG (SOF3) CFA strip alongside a valid
        //    display preview in IFD1: CFA strip must be skipped cleanly.
        let preview = sample_jpeg(32, 24, [90, 200, 120]);
        // Fake Lossless JPEG header (SOI + SOF3 0xFF 0xC3).
        let cfa_stream: Vec<u8> = vec![
            0xFF, 0xD8, 0xFF, 0xC3, 0x00, 0x0B, 0x0E, 0x10, 0x00, 0x18, 0x00, 0x01, 0x01, 0x11,
            0x00, 0xFF, 0xD9,
        ];
        let mut raw = Vec::new();
        raw.extend_from_slice(b"II");
        raw.extend_from_slice(&42u16.to_le_bytes());
        raw.extend_from_slice(&8u32.to_le_bytes());
        let ifd0_size = 2 + 4 * 12 + 4;
        let ifd1_off = 8 + ifd0_size;
        let ifd1_size = 2 + 2 * 12 + 4;
        let cfa_off = ifd1_off + ifd1_size;
        let preview_off = cfa_off + cfa_stream.len();

        raw.extend_from_slice(&4u16.to_le_bytes());
        raw.extend_from_slice(&tiff_entry_le(TAG_COMPRESSION, 3, 1, COMPRESSION_JPEG));
        raw.extend_from_slice(&tiff_entry_le(
            TAG_PHOTOMETRIC_INTERPRETATION,
            3,
            1,
            PHOTOMETRIC_CFA,
        ));
        raw.extend_from_slice(&tiff_entry_le(TAG_STRIP_OFFSETS, 4, 1, cfa_off as u32));
        raw.extend_from_slice(&tiff_entry_le(
            TAG_STRIP_BYTE_COUNTS,
            4,
            1,
            cfa_stream.len() as u32,
        ));
        raw.extend_from_slice(&(ifd1_off as u32).to_le_bytes());

        raw.extend_from_slice(&2u16.to_le_bytes());
        raw.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT,
            4,
            1,
            preview_off as u32,
        ));
        raw.extend_from_slice(&tiff_entry_le(
            TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
            4,
            1,
            preview.len() as u32,
        ));
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw.extend_from_slice(&cfa_stream);
        raw.extend_from_slice(&preview);

        let img = decode_raw_bytes(&raw).expect("skips CFA and decodes display preview");
        assert_eq!((img.width(), img.height()), (32, 24));
    }

    #[test]
    fn rejects_cyclic_ifds_truncated_files_and_oversized_limits() {
        // 1. Cyclic IFD: next_ifd points back to IFD0 (offset 8) AND SubIFDs points to offset 8.
        let mut cyclic = Vec::new();
        cyclic.extend_from_slice(b"II");
        cyclic.extend_from_slice(&42u16.to_le_bytes());
        cyclic.extend_from_slice(&8u32.to_le_bytes());
        cyclic.extend_from_slice(&1u16.to_le_bytes());
        cyclic.extend_from_slice(&tiff_entry_le(TAG_SUB_IFDS, 4, 1, 8));
        cyclic.extend_from_slice(&8u32.to_le_bytes()); // self-loop!
        assert!(decode_raw_bytes(&cyclic).is_none());

        // 2. Truncated RAF & CR3 & TIFF files fail cleanly without panicking.
        assert!(decode_raw_bytes(b"").is_none());
        assert!(decode_raw_bytes(b"FUJIFILMCCD-RAW truncated").is_none());
        let raf = synthetic_raf(64, 48);
        assert!(decode_raw_bytes(&raf[..raf.len() / 2]).is_none());
        let cr3 = synthetic_cr3(64, 48, None);
        assert!(decode_raw_bytes(&cr3[..48]).is_none());
        // Truncating mid-PRVW skips the incomplete box and falls back to the intact THMB (16x12).
        let fallback_cr3 =
            decode_raw_bytes(&cr3[..cr3.len() / 2]).expect("falls back to intact THMB");
        assert_eq!((fallback_cr3.width(), fallback_cr3.height()), (16, 12));

        // 3. Out-of-bounds preview length in RAF header is rejected.
        let mut bad_raf = vec![0u8; 128];
        bad_raf[0..16].copy_from_slice(RAF_MAGIC);
        bad_raf[84..88].copy_from_slice(&128u32.to_be_bytes());
        bad_raf[88..92].copy_from_slice(&(u32::MAX).to_be_bytes());
        assert!(decode_raw_bytes(&bad_raf).is_none());

        // 4. Oversized preview (> MAX_RAW_PREVIEW_BYTES) and tight limits are rejected.
        assert!(decode_raw_bytes_limited(&raf, 0, 10, MAX_RAW_DECODED_BYTES).is_none());
        assert!(decode_raw_bytes_limited(&raf, 0, MAX_RAW_INPUT_BYTES, 64).is_none());

        // 5. Corrupt JPEG payload (including 0xFF-flood or non-0xFF segment boundary) fails cleanly.
        let mut corrupt_raf = vec![0u8; 160];
        corrupt_raf[0..16].copy_from_slice(RAF_MAGIC);
        corrupt_raf[84..88].copy_from_slice(&128u32.to_be_bytes());
        corrupt_raf[88..92].copy_from_slice(&32u32.to_be_bytes());
        corrupt_raf[128..131].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
        assert!(decode_raw_bytes(&corrupt_raf).is_none());

        let mut ff_flood_raf = vec![0u8; 512];
        ff_flood_raf[0..16].copy_from_slice(RAF_MAGIC);
        ff_flood_raf[84..88].copy_from_slice(&128u32.to_be_bytes());
        ff_flood_raf[88..92].copy_from_slice(&384u32.to_be_bytes());
        ff_flood_raf[128] = 0xFF;
        ff_flood_raf[129] = 0xD8;
        ff_flood_raf[130..512].fill(0xFF);
        assert!(decode_raw_bytes(&ff_flood_raf).is_none());

        // 6. within_limits allows 48 MP RAW and rejects decompression bombs.
        let mp = 1_000_000_u64;
        assert!(within_limits(80 * mp, 48 * mp * 4));
        assert!(!within_limits(80 * mp, 100 * mp * 4));
        assert!(!within_limits(MAX_RAW_INPUT_BYTES + 1, 1));
    }

    #[test]
    fn decodes_raw_files_from_disk_via_bounded_seek() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dng_path = dir.path().join("shot.dng");
        let raf_path = dir.path().join("fuji.raf");
        let cr3_path = dir.path().join("canon.cr3");
        std::fs::write(&dng_path, synthetic_tiff_raw_with_subifd(48, 32, None)).unwrap();
        std::fs::write(&raf_path, synthetic_raf(64, 48)).unwrap();
        std::fs::write(&cr3_path, synthetic_cr3(72, 48, Some(6))).unwrap();

        assert!(is_raw_path(&dng_path));
        assert!(is_raw_path(&raf_path));
        assert!(is_raw_path(&cr3_path));

        let dng = decode_raw_file(&dng_path, 0).expect("dng");
        assert_eq!((dng.width(), dng.height()), (48, 32));
        let raf = decode_raw_file(&raf_path, 32).expect("raf bounded");
        assert_eq!((raf.width(), raf.height()), (32, 24));
        let cr3 = decode_raw_file(&cr3_path, 0).expect("cr3 rotated");
        assert_eq!((cr3.width(), cr3.height()), (48, 72));
    }
}
