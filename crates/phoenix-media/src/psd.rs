//! Pure-Rust Photoshop `.psd` preview decoder for ingest probing, thumbnail generation,
//! dominant OKLab palette extraction, pHash clustering, and desktop/daemon previews.
//!
//! Supports standard PSD v1 (`8BPS` version 1) files with zero extra crate dependencies:
//! - Merged/composite Image Data Section (Raw compression `0` and PackBits RLE `1`) across
//!   RGB/RGBA, Grayscale/Grayscale+Alpha, CMYK/CMYKA, Indexed (palette), Duotone, and 1-bit
//!   Bitmap colour modes at 1, 8, 16, and 32 bits per channel.
//! - Honors Photoshop's merged-transparency flag (negative layer count in the Layer Info section)
//!   so saved selection / spot channels do not make thumbnails transparent.
//! - Embedded JPEG thumbnail Image Resource blocks (`1036` RGB JFIF and `1033` BGR JFIF) as a
//!   bounded fallback when a PSD exceeds the composite pixel budget or lacks a decodable
//!   composite image (e.g. saved without Maximize Compatibility).
//! - Streams over `Read + Seek` so the Layer and Mask Information section is skipped in O(1)
//!   without loading multi-gigabyte layer stacks into memory.

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use image::{DynamicImage, ImageFormat, ImageReader, Limits, RgbImage, RgbaImage};

/// Maximum PSD file size inspected from disk (512 MiB; layer section is skipped via seek).
pub const MAX_PSD_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum composite dimension decoded directly before falling back to embedded thumbnail.
const MAX_PSD_COMPOSITE_DIM: u32 = 16_384;
/// Maximum uncompressed RGBA8 composite buffer decoded directly for non-streaming modes (128 MiB).
const MAX_PSD_RGBA_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum source pixel count processed by streaming area-downscaling modes (64M px, e.g. 8K×8K)
/// so adversarial huge RLE streams stay CPU-bounded.
const MAX_PSD_STREAM_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum Image Resources section size scanned for embedded thumbnails (32 MiB).
const MAX_RESOURCES_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum embedded JPEG thumbnail resource size accepted (16 MiB).
const MAX_EMBEDDED_THUMB_BYTES: usize = 16 * 1024 * 1024;
/// Maximum decoded pixel allocation accepted for an embedded JPEG thumbnail (32 MiB).
const MAX_EMBEDDED_THUMB_ALLOC_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum dimension accepted for an embedded JPEG thumbnail.
const MAX_EMBEDDED_THUMB_DIM: u32 = 4096;
/// Maximum number of image resource blocks scanned to prevent adversarial loops.
const MAX_RESOURCE_BLOCKS: usize = 4096;
/// Maximum RLE compressed row byte count accepted for a single scanline (64 MiB).
const MAX_RLE_ROW_BYTES: usize = 64 * 1024 * 1024;
/// Default longest edge when callers do not pass a tighter bound.
pub const DEFAULT_PSD_MAX_EDGE: u32 = 2048;

/// Returns `true` when `path` carries a `.psd` extension.
pub fn is_psd_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("psd"))
}

/// Sniffs whether `bytes` begins with a valid PSD v1 header (`8BPS\0\x01`).
pub fn looks_like_psd_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 26 && &bytes[0..4] == b"8BPS" && u16::from_be_bytes([bytes[4], bytes[5]]) == 1
}

/// Reads the `(width, height)` header dimensions of a PSD v1 buffer without decoding pixels.
pub fn psd_dimensions_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    if !looks_like_psd_bytes(bytes) {
        return None;
    }
    let height = u32::from_be_bytes(bytes[14..18].try_into().ok()?);
    let width = u32::from_be_bytes(bytes[18..22].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// Reads the `(width, height)` header dimensions of a PSD v1 file on disk without decoding pixels.
pub fn psd_dimensions_file(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut hdr = [0u8; 26];
    file.read_exact(&mut hdr).ok()?;
    psd_dimensions_bytes(&hdr)
}

/// Decodes a PSD byte buffer into a `DynamicImage` (bounded to [`DEFAULT_PSD_MAX_EDGE`]).
pub fn decode_psd_bytes(bytes: &[u8]) -> Option<DynamicImage> {
    decode_psd_bytes_bounded(bytes, DEFAULT_PSD_MAX_EDGE)
}

/// Decodes a PSD byte buffer into a `DynamicImage`, downscaling to `max_edge` when non-zero.
pub fn decode_psd_bytes_bounded(bytes: &[u8], max_edge: u32) -> Option<DynamicImage> {
    if !looks_like_psd_bytes(bytes) {
        return None;
    }
    let mut cursor = Cursor::new(bytes);
    decode_psd_reader(&mut cursor, bytes.len() as u64, max_edge)
}

/// Opens and decodes a PSD file from disk under bounded memory, downscaling to `max_edge` when
/// non-zero. Returns `None` for non-PSD files, corrupt inputs, or oversized files.
pub fn decode_psd_file(path: &Path, max_edge: u32) -> Option<DynamicImage> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() < 26 || meta.len() > MAX_PSD_FILE_BYTES {
        return None;
    }
    let mut reader = BufReader::new(file);
    decode_psd_reader(&mut reader, meta.len(), max_edge)
}

#[derive(Debug, Clone, Copy)]
struct PsdHeader {
    channels: u16,
    height: u32,
    width: u32,
    depth: u16,
    color_mode: u16,
}

#[derive(Debug, Clone)]
struct EmbeddedThumb {
    bgr: bool,
    jpeg_bytes: Vec<u8>,
}

fn read_u16_be<R: Read>(r: &mut R) -> Option<u16> {
    let mut buf = [0u8; 2];
    r.read_exact(&mut buf).ok()?;
    Some(u16::from_be_bytes(buf))
}

fn read_u32_be<R: Read>(r: &mut R) -> Option<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf).ok()?;
    Some(u32::from_be_bytes(buf))
}

fn read_header<R: Read>(r: &mut R) -> Option<PsdHeader> {
    let mut hdr = [0u8; 26];
    r.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"8BPS" {
        return None;
    }
    let version = u16::from_be_bytes([hdr[4], hdr[5]]);
    if version != 1 {
        return None;
    }
    let channels = u16::from_be_bytes([hdr[12], hdr[13]]);
    let height = u32::from_be_bytes([hdr[14], hdr[15], hdr[16], hdr[17]]);
    let width = u32::from_be_bytes([hdr[18], hdr[19], hdr[20], hdr[21]]);
    let depth = u16::from_be_bytes([hdr[22], hdr[23]]);
    let color_mode = u16::from_be_bytes([hdr[24], hdr[25]]);
    if channels == 0 || channels > 56 || width == 0 || height == 0 {
        return None;
    }
    if !matches!(depth, 1 | 8 | 16 | 32) {
        return None;
    }
    Some(PsdHeader {
        channels,
        height,
        width,
        depth,
        color_mode,
    })
}

/// Scans the Image Resources section for embedded thumbnail resources (`1036` RGB or `1033` BGR).
fn scan_image_resources<R: Read + Seek>(
    r: &mut R,
    section_len: u32,
    file_len: u64,
) -> Option<EmbeddedThumb> {
    let start = r.stream_position().ok()?;
    let end = start.checked_add(u64::from(section_len))?;
    if end > file_len || u64::from(section_len) > MAX_RESOURCES_BYTES {
        let _ = r.seek(SeekFrom::Start(end.min(file_len)));
        return None;
    }
    let mut found: Option<EmbeddedThumb> = None;
    for _ in 0..MAX_RESOURCE_BLOCKS {
        let pos = r.stream_position().ok()?;
        if pos + 12 > end {
            break;
        }
        let mut sig = [0u8; 4];
        if r.read_exact(&mut sig).is_err() || &sig != b"8BIM" {
            break;
        }
        let Some(res_id) = read_u16_be(r) else {
            break;
        };
        let mut name_len = [0u8; 1];
        if r.read_exact(&mut name_len).is_err() {
            break;
        }
        let padded_name = usize::from(name_len[0]) + 1;
        let skip_name = if padded_name.is_multiple_of(2) {
            usize::from(name_len[0])
        } else {
            usize::from(name_len[0]) + 1
        };
        if r.seek(SeekFrom::Current(skip_name as i64)).is_err() {
            break;
        }
        let Some(data_len) = read_u32_be(r) else {
            break;
        };
        let data_pos = match r.stream_position() {
            Ok(p) => p,
            Err(_) => break,
        };
        let padded_data = u64::from(data_len) + u64::from(data_len % 2);
        let next_pos = match data_pos.checked_add(padded_data) {
            Some(p) if p <= end => p,
            _ => break,
        };
        if matches!(res_id, 1036 | 1033)
            && data_len > 28
            && (data_len as usize) <= MAX_EMBEDDED_THUMB_BYTES
        {
            let mut raw = vec![0u8; data_len as usize];
            if r.read_exact(&mut raw).is_ok() {
                let format = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
                if format == 1 {
                    let candidate = EmbeddedThumb {
                        bgr: res_id == 1033,
                        jpeg_bytes: raw[28..].to_vec(),
                    };
                    // Prefer 1036 (Photoshop 5.0+ RGB) over 1033 (4.0 BGR).
                    if res_id == 1036 || found.is_none() {
                        found = Some(candidate);
                    }
                }
            }
        }
        if r.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }
    let _ = r.seek(SeekFrom::Start(end));
    found
}

/// Decodes an embedded JPEG thumbnail under strict pixel and memory limits.
fn decode_embedded_thumb(thumb: &EmbeddedThumb) -> Option<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(&thumb.jpeg_bytes), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_EMBEDDED_THUMB_ALLOC_BYTES);
    limits.max_image_width = Some(MAX_EMBEDDED_THUMB_DIM);
    limits.max_image_height = Some(MAX_EMBEDDED_THUMB_DIM);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    if !thumb.bgr {
        return Some(decoded);
    }
    let mut rgb = decoded.to_rgb8();
    for px in rgb.pixels_mut() {
        px.0.swap(0, 2);
    }
    Some(DynamicImage::ImageRgb8(rgb))
}

/// Inspects the first 6 bytes of the Layer and Mask Information section to determine whether the
/// merged Image Data Section includes a transparency alpha channel (Photoshop sets the signed
/// 16-bit layer count negative when the first alpha channel holds merged transparency).
fn inspect_merged_alpha_flag<R: Read + Seek>(
    r: &mut R,
    layer_section_len: u32,
    section_start: u64,
    file_len: u64,
) -> bool {
    if layer_section_len < 6 {
        return false;
    }
    if section_start.saturating_add(6) > file_len {
        return false;
    }
    let Some(layer_info_len) = read_u32_be(r) else {
        return false;
    };
    if layer_info_len < 2 || u64::from(layer_info_len) > u64::from(layer_section_len) {
        return false;
    }
    let Some(raw_count) = read_u16_be(r) else {
        return false;
    };
    (raw_count as i16) < 0
}

fn decode_psd_reader<R: Read + Seek>(
    r: &mut R,
    file_len: u64,
    max_edge: u32,
) -> Option<DynamicImage> {
    let header = read_header(r)?;

    // Section 2: Color Mode Data
    let color_mode_len = read_u32_be(r)?;
    let pos = r.stream_position().ok()?;
    let color_mode_end = pos.checked_add(u64::from(color_mode_len))?;
    if color_mode_end > file_len {
        return None;
    }
    let palette = if header.color_mode == 2 && color_mode_len >= 768 {
        let mut pal = vec![0u8; 768];
        r.read_exact(&mut pal).ok()?;
        if color_mode_len > 768 {
            r.seek(SeekFrom::Start(color_mode_end)).ok()?;
        }
        Some(pal)
    } else {
        r.seek(SeekFrom::Start(color_mode_end)).ok()?;
        None
    };

    // Section 3: Image Resources (scan for embedded thumbnail 1036/1033)
    let resources_len = read_u32_be(r)?;
    let embedded_thumb = scan_image_resources(r, resources_len, file_len);

    // Section 4: Layer and Mask Information — read 6-byte layer count header for merged alpha
    // flag, then skip the remainder in O(1).
    let layer_info_len = read_u32_be(r)?;
    let layer_start = r.stream_position().ok()?;
    let has_merged_alpha = inspect_merged_alpha_flag(r, layer_info_len, layer_start, file_len);
    let image_data_pos = layer_start.checked_add(u64::from(layer_info_len))?;

    let composite = if image_data_pos < file_len {
        r.seek(SeekFrom::Start(image_data_pos)).ok().and_then(|_| {
            decode_composite(
                r,
                header,
                has_merged_alpha,
                palette.as_deref(),
                file_len,
                max_edge,
            )
        })
    } else {
        None
    };

    if let Some(image) = composite {
        return Some(image);
    }
    let fallback = embedded_thumb.as_ref().and_then(decode_embedded_thumb)?;
    Some(downscale_if_needed(fallback, max_edge))
}

fn target_dimensions(src_w: u32, src_h: u32, max_edge: u32) -> (u32, u32) {
    if max_edge == 0 {
        return (src_w, src_h);
    }
    let longest = src_w.max(src_h);
    if longest <= max_edge {
        return (src_w, src_h);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let dst_w = ((f64::from(src_w) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(src_h) * scale).round() as u32).max(1);
    (dst_w, dst_h)
}

fn downscale_if_needed(image: DynamicImage, max_edge: u32) -> DynamicImage {
    let (dst_w, dst_h) = target_dimensions(image.width(), image.height(), max_edge);
    if dst_w == image.width() && dst_h == image.height() {
        return image;
    }
    let longest = image.width().max(image.height());
    let filter = if longest >= max_edge.saturating_mul(2) {
        image::imageops::FilterType::Triangle
    } else {
        image::imageops::FilterType::CatmullRom
    };
    image.resize_exact(dst_w, dst_h, filter)
}

/// Division-free exact area/box downscaler for a single 8-bit channel plane.
///
/// Streams one source scanline at a time with `O(dst_w)` scratch memory (no full-resolution plane
/// allocation) and exact integer area weights so constant regions map bit-identically and strong
/// reductions stay free of aliasing and ringing.
struct PlaneAreaDownscaler {
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    row_acc: Vec<u32>,
    cur_acc: Vec<u64>,
    cur_dy: usize,
    out: Vec<u8>,
}

impl PlaneAreaDownscaler {
    fn new(src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> Option<Self> {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || dst_w > src_w || dst_h > src_h {
            return None;
        }
        let out_pixels = dst_w.checked_mul(dst_h)?;
        Some(Self {
            src_w,
            src_h,
            dst_w,
            dst_h,
            row_acc: vec![0u32; dst_w],
            cur_acc: vec![0u64; dst_w],
            cur_dy: 0,
            out: Vec::with_capacity(out_pixels),
        })
    }

    fn push_row(&mut self, sy: usize, row: &[u8]) {
        self.row_acc.fill(0);
        let src_w = self.src_w;
        let dst_w = self.dst_w;
        if dst_w == src_w {
            let w = src_w as u32;
            for (dst, &sample) in self.row_acc.iter_mut().zip(row.iter().take(src_w)) {
                *dst = u32::from(sample) * w;
            }
        } else {
            let mut dx = 0usize;
            let mut x0 = 0usize;
            let mut next_b = src_w;
            let dst_w_u32 = dst_w as u32;
            for &sample in row.iter().take(src_w) {
                let v = u32::from(sample);
                let x1 = x0 + dst_w;
                if x1 <= next_b {
                    self.row_acc[dx] += v * dst_w_u32;
                    if x1 == next_b {
                        dx += 1;
                        next_b += src_w;
                    }
                } else {
                    let w0 = (next_b - x0) as u32;
                    let w1 = (x1 - next_b) as u32;
                    self.row_acc[dx] += v * w0;
                    dx += 1;
                    next_b += src_w;
                    self.row_acc[dx] += v * w1;
                }
                x0 = x1;
            }
        }

        let y0 = sy * self.dst_h;
        let y1 = y0 + self.dst_h;
        let next_y_b = (self.cur_dy + 1) * self.src_h;
        let denom = (self.src_w as u64) * (self.src_h as u64);
        let half = denom / 2;
        if y1 <= next_y_b {
            let wy = self.dst_h as u64;
            for (acc, &rx) in self.cur_acc.iter_mut().zip(&self.row_acc) {
                *acc += u64::from(rx) * wy;
            }
            if y1 == next_y_b {
                for acc in &mut self.cur_acc {
                    self.out.push(((*acc + half) / denom).min(255) as u8);
                    *acc = 0;
                }
                self.cur_dy += 1;
            }
        } else {
            let w0 = (next_y_b - y0) as u64;
            let w1 = (y1 - next_y_b) as u64;
            for (acc, &rx) in self.cur_acc.iter_mut().zip(&self.row_acc) {
                let v = u64::from(rx);
                *acc += v * w0;
                self.out.push(((*acc + half) / denom).min(255) as u8);
                *acc = v * w1;
            }
            self.cur_dy += 1;
        }
    }

    fn finish(self) -> Vec<u8> {
        self.out
    }
}

/// Fused RGB/RGBA exact area/box downscaler that operates directly on planar or converted rows
/// without allocating a full-resolution interleaved RGBA buffer. When `premultiply_alpha` is set,
/// RGB contributions are weighted by alpha to avoid dark halos around transparent edges.
fn area_downscale_interleaved<F>(
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    with_alpha: bool,
    mut fill_row: F,
) -> Option<DynamicImage>
where
    F: FnMut(usize, &mut [[u8; 4]]),
{
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || dst_w > src_w || dst_h > src_h {
        return None;
    }
    let channels = if with_alpha { 4usize } else { 3usize };
    let out_len = dst_w.checked_mul(dst_h)?.checked_mul(channels)?;
    let mut out = Vec::with_capacity(out_len);
    let mut src_row = vec![[0u8; 4]; src_w];
    let mut row_acc = vec![[0u64; 4]; dst_w];
    let mut cur_acc = vec![[0u64; 4]; dst_w];
    let mut cur_dy = 0usize;
    let denom = (src_w as u64) * (src_h as u64);
    let half = denom / 2;

    let emit_pixel = |out: &mut Vec<u8>, acc: [u64; 4]| {
        if with_alpha {
            let a_acc = acc[3];
            let a = ((a_acc + half) / denom).min(255) as u8;
            if a == 0 || a_acc == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let a_half = a_acc / 2;
                let r = ((acc[0] + a_half) / a_acc).min(255) as u8;
                let g = ((acc[1] + a_half) / a_acc).min(255) as u8;
                let b = ((acc[2] + a_half) / a_acc).min(255) as u8;
                out.extend_from_slice(&[r, g, b, a]);
            }
        } else {
            let r = ((acc[0] + half) / denom).min(255) as u8;
            let g = ((acc[1] + half) / denom).min(255) as u8;
            let b = ((acc[2] + half) / denom).min(255) as u8;
            out.extend_from_slice(&[r, g, b]);
        }
    };

    for sy in 0..src_h {
        fill_row(sy, &mut src_row);
        row_acc.fill([0u64; 4]);
        let mut dx = 0usize;
        let mut x0 = 0usize;
        let mut next_b = src_w;
        let dst_w_u64 = dst_w as u64;
        for px in &src_row {
            let (r, g, b, a) = if with_alpha {
                let a = u64::from(px[3]);
                (
                    u64::from(px[0]) * a,
                    u64::from(px[1]) * a,
                    u64::from(px[2]) * a,
                    a,
                )
            } else {
                (u64::from(px[0]), u64::from(px[1]), u64::from(px[2]), 0)
            };
            let x1 = x0 + dst_w;
            if x1 <= next_b {
                let acc = &mut row_acc[dx];
                acc[0] += r * dst_w_u64;
                acc[1] += g * dst_w_u64;
                acc[2] += b * dst_w_u64;
                acc[3] += a * dst_w_u64;
                if x1 == next_b {
                    dx += 1;
                    next_b += src_w;
                }
            } else {
                let w0 = (next_b - x0) as u64;
                let w1 = (x1 - next_b) as u64;
                let acc0 = &mut row_acc[dx];
                acc0[0] += r * w0;
                acc0[1] += g * w0;
                acc0[2] += b * w0;
                acc0[3] += a * w0;
                dx += 1;
                next_b += src_w;
                let acc1 = &mut row_acc[dx];
                acc1[0] += r * w1;
                acc1[1] += g * w1;
                acc1[2] += b * w1;
                acc1[3] += a * w1;
            }
            x0 = x1;
        }

        let y0 = sy * dst_h;
        let y1 = y0 + dst_h;
        let next_y_b = (cur_dy + 1) * src_h;
        if y1 <= next_y_b {
            let wy = dst_h as u64;
            for (acc, rx) in cur_acc.iter_mut().zip(&row_acc) {
                acc[0] += rx[0] * wy;
                acc[1] += rx[1] * wy;
                acc[2] += rx[2] * wy;
                acc[3] += rx[3] * wy;
            }
            if y1 == next_y_b {
                for acc in &mut cur_acc {
                    emit_pixel(&mut out, *acc);
                    *acc = [0u64; 4];
                }
                cur_dy += 1;
            }
        } else {
            let w0 = (next_y_b - y0) as u64;
            let w1 = (y1 - next_y_b) as u64;
            for (acc, rx) in cur_acc.iter_mut().zip(&row_acc) {
                let done = [
                    acc[0] + rx[0] * w0,
                    acc[1] + rx[1] * w0,
                    acc[2] + rx[2] * w0,
                    acc[3] + rx[3] * w0,
                ];
                emit_pixel(&mut out, done);
                *acc = [rx[0] * w1, rx[1] * w1, rx[2] * w1, rx[3] * w1];
            }
            cur_dy += 1;
        }
    }

    let dw = u32::try_from(dst_w).ok()?;
    let dh = u32::try_from(dst_h).ok()?;
    if with_alpha {
        RgbaImage::from_raw(dw, dh, out).map(DynamicImage::ImageRgba8)
    } else {
        RgbImage::from_raw(dw, dh, out).map(DynamicImage::ImageRgb8)
    }
}

/// `(needed_channels, alpha_channel_index)` for constructing RGBA8 from the merged Image Data
/// Section. Extra channels beyond the base colour channels are only treated as alpha when
/// `has_merged_alpha` is set (negative layer count in the Layer Info header), so saved selection
/// or spot channels never turn the preview transparent.
fn channel_layout(header: PsdHeader, has_merged_alpha: bool) -> Option<(usize, Option<usize>)> {
    let ch = usize::from(header.channels);
    match header.color_mode {
        0 => (header.depth == 1 && ch >= 1).then_some((1, None)), // Bitmap
        1 | 8 => {
            if ch < 1 {
                return None;
            }
            if has_merged_alpha && ch >= 2 {
                Some((2, Some(1)))
            } else {
                Some((1, None))
            }
        }
        2 => (header.depth == 8 && ch >= 1).then_some((1, None)), // Indexed
        3 => {
            if ch < 3 {
                return None;
            }
            if has_merged_alpha && ch >= 4 {
                Some((4, Some(3)))
            } else {
                Some((3, None))
            }
        }
        4 => {
            if ch < 4 {
                return None;
            }
            if has_merged_alpha && ch >= 5 {
                Some((5, Some(4)))
            } else {
                Some((4, None))
            }
        }
        _ => None,
    }
}

fn row_byte_len(width: u32, depth: u16) -> Option<usize> {
    let w = usize::try_from(width).ok()?;
    match depth {
        1 => Some(w.div_ceil(8)),
        8 => Some(w),
        16 => w.checked_mul(2),
        32 => w.checked_mul(4),
        _ => None,
    }
}

fn decode_composite<R: Read + Seek>(
    r: &mut R,
    header: PsdHeader,
    has_merged_alpha: bool,
    palette: Option<&[u8]>,
    file_len: u64,
    max_edge: u32,
) -> Option<DynamicImage> {
    if header.width > MAX_PSD_COMPOSITE_DIM || header.height > MAX_PSD_COMPOSITE_DIM {
        return None;
    }
    let pixel_count = u64::from(header.width).checked_mul(u64::from(header.height))?;
    if header.color_mode == 2 && palette.is_none() {
        return None;
    }
    let (need, alpha_ch) = channel_layout(header, has_merged_alpha)?;
    let (dst_w_u32, dst_h_u32) = target_dimensions(header.width, header.height, max_edge);
    let downscaling = dst_w_u32 < header.width || dst_h_u32 < header.height;
    let out_pixels = u64::from(dst_w_u32).checked_mul(u64::from(dst_h_u32))?;
    if out_pixels.checked_mul(4)? > MAX_PSD_RGBA_BYTES {
        return None;
    }

    // Bitmap, opaque Grayscale/Duotone, and opaque RGB can stream-downscale each plane directly
    // into `dst_w × dst_h` without ever allocating full-resolution channel planes.
    let can_stream_planes =
        downscaling && alpha_ch.is_none() && matches!(header.color_mode, 0 | 1 | 3 | 8);
    if can_stream_planes {
        if pixel_count > MAX_PSD_STREAM_PIXELS {
            return None;
        }
    } else if pixel_count.checked_mul(4)? > MAX_PSD_RGBA_BYTES {
        return None;
    }

    let row_bytes = row_byte_len(header.width, header.depth)?;
    let height = usize::try_from(header.height).ok()?;
    let width = usize::try_from(header.width).ok()?;
    let dst_w = usize::try_from(dst_w_u32).ok()?;
    let dst_h = usize::try_from(dst_h_u32).ok()?;
    let total_channels = usize::from(header.channels);

    let compression = read_u16_be(r)?;
    let (plane_w, plane_h) = if can_stream_planes {
        (dst_w, dst_h)
    } else {
        (width, height)
    };
    let planes: Vec<Vec<u8>> = match compression {
        0 => read_raw_planes(
            r,
            need,
            alpha_ch,
            height,
            width,
            plane_h,
            plane_w,
            header.depth,
            row_bytes,
            file_len,
        )?,
        1 => read_rle_planes(
            r,
            total_channels,
            need,
            alpha_ch,
            height,
            width,
            plane_h,
            plane_w,
            header.depth,
            row_bytes,
            file_len,
        )?,
        _ => return None,
    };

    // If downscaling was not performed during planar streaming (e.g. RGBA, CMYK, Indexed), fuse
    // color-space conversion and exact area downscaling directly into the final target image so
    // we never allocate a full-resolution interleaved RGBA buffer or run Lanczos3.
    if downscaling && !can_stream_planes {
        let with_alpha = alpha_ch.is_some();
        return match header.color_mode {
            1 | 8 => {
                let gray = &planes[0];
                let alpha = alpha_ch.and_then(|idx| planes.get(idx));
                area_downscale_interleaved(width, height, dst_w, dst_h, with_alpha, |sy, dst| {
                    let row_off = sy * width;
                    for (x, px) in dst.iter_mut().enumerate() {
                        let g = gray[row_off + x];
                        let a = alpha.map_or(255, |ap| ap[row_off + x]);
                        *px = [g, g, g, a];
                    }
                })
            }
            2 => {
                let pal = palette?;
                let idx_plane = &planes[0];
                area_downscale_interleaved(width, height, dst_w, dst_h, false, |sy, dst| {
                    let row_off = sy * width;
                    for (x, px) in dst.iter_mut().enumerate() {
                        let idx = usize::from(idx_plane[row_off + x]);
                        *px = [pal[idx], pal[256 + idx], pal[512 + idx], 255];
                    }
                })
            }
            3 => {
                let (rp, gp, bp) = (&planes[0], &planes[1], &planes[2]);
                let alpha = alpha_ch.and_then(|idx| planes.get(idx));
                area_downscale_interleaved(width, height, dst_w, dst_h, with_alpha, |sy, dst| {
                    let row_off = sy * width;
                    for (x, px) in dst.iter_mut().enumerate() {
                        let i = row_off + x;
                        let a = alpha.map_or(255, |ap| ap[i]);
                        *px = [rp[i], gp[i], bp[i], a];
                    }
                })
            }
            4 => {
                let (cp, mp, yp, kp) = (&planes[0], &planes[1], &planes[2], &planes[3]);
                let alpha = alpha_ch.and_then(|idx| planes.get(idx));
                area_downscale_interleaved(width, height, dst_w, dst_h, with_alpha, |sy, dst| {
                    let row_off = sy * width;
                    for (x, px) in dst.iter_mut().enumerate() {
                        let i = row_off + x;
                        let c = u32::from(cp[i]);
                        let m = u32::from(mp[i]);
                        let y = u32::from(yp[i]);
                        let k = u32::from(kp[i]);
                        let r = ((c * k + 127) / 255) as u8;
                        let g = ((m * k + 127) / 255) as u8;
                        let b = ((y * k + 127) / 255) as u8;
                        let a = alpha.map_or(255, |ap| ap[i]);
                        *px = [r, g, b, a];
                    }
                })
            }
            _ => None,
        };
    }

    let pixels = plane_w.checked_mul(plane_h)?;
    let out_w = u32::try_from(plane_w).ok()?;
    let out_h = u32::try_from(plane_h).ok()?;

    if let Some(alpha_idx) = alpha_ch {
        let alpha = &planes[alpha_idx];
        let mut rgba = vec![0u8; pixels.checked_mul(4)?];
        match header.color_mode {
            1 | 8 => {
                let gray = &planes[0];
                for (i, dst) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let g = gray[i];
                    *dst = [g, g, g, alpha[i]];
                }
            }
            3 => {
                let (rp, gp, bp) = (&planes[0], &planes[1], &planes[2]);
                for (i, dst) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *dst = [rp[i], gp[i], bp[i], alpha[i]];
                }
            }
            4 => {
                let (cp, mp, yp, kp) = (&planes[0], &planes[1], &planes[2], &planes[3]);
                for (i, dst) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let c = u32::from(cp[i]);
                    let m = u32::from(mp[i]);
                    let y = u32::from(yp[i]);
                    let k = u32::from(kp[i]);
                    let r = ((c * k + 127) / 255) as u8;
                    let g = ((m * k + 127) / 255) as u8;
                    let b = ((y * k + 127) / 255) as u8;
                    *dst = [r, g, b, alpha[i]];
                }
            }
            _ => return None,
        }
        RgbaImage::from_raw(out_w, out_h, rgba).map(DynamicImage::ImageRgba8)
    } else {
        // Opaque PSD: emit `ImageRgb8` directly (25% less memory than RGBA8, and callers such as
        // compact JPEG/ingest thumbnail encoders skip alpha scanning completely).
        let mut rgb = vec![0u8; pixels.checked_mul(3)?];
        match header.color_mode {
            0 | 1 | 8 => {
                let plane = &planes[0];
                for (i, dst) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    let v = plane[i];
                    *dst = [v, v, v];
                }
            }
            2 => {
                let pal = palette?;
                let idx_plane = &planes[0];
                for (i, dst) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    let idx = usize::from(idx_plane[i]);
                    *dst = [pal[idx], pal[256 + idx], pal[512 + idx]];
                }
            }
            3 => {
                let (rp, gp, bp) = (&planes[0], &planes[1], &planes[2]);
                for (i, dst) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    *dst = [rp[i], gp[i], bp[i]];
                }
            }
            4 => {
                let (cp, mp, yp, kp) = (&planes[0], &planes[1], &planes[2], &planes[3]);
                for (i, dst) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    let c = u32::from(cp[i]);
                    let m = u32::from(mp[i]);
                    let y = u32::from(yp[i]);
                    let k = u32::from(kp[i]);
                    let r = ((c * k + 127) / 255) as u8;
                    let g = ((m * k + 127) / 255) as u8;
                    let b = ((y * k + 127) / 255) as u8;
                    *dst = [r, g, b];
                }
            }
            _ => return None,
        }
        RgbImage::from_raw(out_w, out_h, rgb).map(DynamicImage::ImageRgb8)
    }
}

#[allow(clippy::too_many_arguments)]
fn read_raw_planes<R: Read + Seek>(
    r: &mut R,
    need: usize,
    alpha_ch: Option<usize>,
    height: usize,
    width: usize,
    dst_height: usize,
    dst_width: usize,
    depth: u16,
    row_bytes: usize,
    file_len: u64,
) -> Option<Vec<Vec<u8>>> {
    let plane_bytes = u64::try_from(row_bytes)
        .ok()?
        .checked_mul(u64::try_from(height).ok()?)?;
    let needed_bytes = plane_bytes.checked_mul(u64::try_from(need).ok()?)?;
    let pos = r.stream_position().ok()?;
    if pos.checked_add(needed_bytes)? > file_len {
        return None;
    }
    let stream_scale = dst_width < width || dst_height < height;
    let pixels = dst_width.checked_mul(dst_height)?;
    let mut row_buf = vec![0u8; row_bytes];
    let mut row_samples = if stream_scale {
        Vec::with_capacity(width)
    } else {
        Vec::new()
    };
    let mut planes = Vec::with_capacity(need);
    for ch in 0..need {
        let is_alpha = alpha_ch == Some(ch);
        if stream_scale {
            let mut downscaler = PlaneAreaDownscaler::new(width, height, dst_width, dst_height)?;
            for sy in 0..height {
                r.read_exact(&mut row_buf).ok()?;
                row_samples.clear();
                append_row_samples(&row_buf, width, depth, is_alpha, &mut row_samples)?;
                downscaler.push_row(sy, &row_samples);
            }
            planes.push(downscaler.finish());
        } else {
            let mut plane = Vec::with_capacity(pixels);
            for _ in 0..height {
                r.read_exact(&mut row_buf).ok()?;
                append_row_samples(&row_buf, width, depth, is_alpha, &mut plane)?;
            }
            planes.push(plane);
        }
    }
    Some(planes)
}

#[allow(clippy::too_many_arguments)]
fn read_rle_planes<R: Read + Seek>(
    r: &mut R,
    total_channels: usize,
    need: usize,
    alpha_ch: Option<usize>,
    height: usize,
    width: usize,
    dst_height: usize,
    dst_width: usize,
    depth: u16,
    row_bytes: usize,
    file_len: u64,
) -> Option<Vec<Vec<u8>>> {
    let total_rows = total_channels.checked_mul(height)?;
    let table_bytes = u64::try_from(total_rows).ok()?.checked_mul(2)?;
    let pos = r.stream_position().ok()?;
    if pos.checked_add(table_bytes)? > file_len {
        return None;
    }
    let mut counts_raw = vec![0u8; total_rows.checked_mul(2)?];
    r.read_exact(&mut counts_raw).ok()?;
    let needed_rows = need.checked_mul(height)?;
    let mut row_counts = Vec::with_capacity(needed_rows);
    for chunk in counts_raw[..needed_rows.checked_mul(2)?].as_chunks::<2>().0 {
        let count = usize::from(u16::from_be_bytes(*chunk));
        if count > MAX_RLE_ROW_BYTES {
            return None;
        }
        row_counts.push(count);
    }

    let stream_scale = dst_width < width || dst_height < height;
    let pixels = dst_width.checked_mul(dst_height)?;
    let mut compressed = Vec::new();
    let mut unpacked = vec![0u8; row_bytes];
    let mut row_samples = if stream_scale {
        Vec::with_capacity(width)
    } else {
        Vec::new()
    };
    let mut planes = Vec::with_capacity(need);
    for ch in 0..need {
        let is_alpha = alpha_ch == Some(ch);
        if stream_scale {
            let mut downscaler = PlaneAreaDownscaler::new(width, height, dst_width, dst_height)?;
            for sy in 0..height {
                let count = row_counts[ch * height + sy];
                compressed.resize(count, 0);
                r.read_exact(&mut compressed).ok()?;
                decode_packbits_row(&compressed, &mut unpacked)?;
                row_samples.clear();
                append_row_samples(&unpacked, width, depth, is_alpha, &mut row_samples)?;
                downscaler.push_row(sy, &row_samples);
            }
            planes.push(downscaler.finish());
        } else {
            let mut plane = Vec::with_capacity(pixels);
            for y in 0..height {
                let count = row_counts[ch * height + y];
                compressed.resize(count, 0);
                r.read_exact(&mut compressed).ok()?;
                decode_packbits_row(&compressed, &mut unpacked)?;
                append_row_samples(&unpacked, width, depth, is_alpha, &mut plane)?;
            }
            planes.push(plane);
        }
    }
    Some(planes)
}

/// Decodes a single PackBits RLE scanline into `dst` (which must be `row_bytes` long).
fn decode_packbits_row(src: &[u8], dst: &mut [u8]) -> Option<()> {
    let mut si = 0usize;
    let mut di = 0usize;
    while si < src.len() && di < dst.len() {
        let ctrl = src[si] as i8;
        si += 1;
        if ctrl >= 0 {
            let run = usize::from(ctrl as u8) + 1;
            if si + run > src.len() || di + run > dst.len() {
                return None;
            }
            dst[di..di + run].copy_from_slice(&src[si..si + run]);
            si += run;
            di += run;
        } else if ctrl != -128 {
            let run = usize::from(ctrl.unsigned_abs()) + 1;
            let byte = *src.get(si)?;
            si += 1;
            if di + run > dst.len() {
                return None;
            }
            dst[di..di + run].fill(byte);
            di += run;
        }
    }
    (di == dst.len()).then_some(())
}

/// Normalizes one scanline at `depth` (1, 8, 16, or 32 bpc) to 8-bit samples.
/// For 32-bit float channels, color channels receive `1/2.2` sRGB gamma while alpha channels stay
/// linear.
fn append_row_samples(
    row: &[u8],
    width: usize,
    depth: u16,
    is_alpha: bool,
    dst: &mut Vec<u8>,
) -> Option<()> {
    match depth {
        1 => {
            for x in 0..width {
                let byte = *row.get(x / 8)?;
                let bit = (byte >> (7 - (x % 8))) & 1;
                dst.push(if bit == 0 { 255 } else { 0 });
            }
            Some(())
        }
        8 => {
            if row.len() < width {
                return None;
            }
            dst.extend_from_slice(&row[..width]);
            Some(())
        }
        16 => {
            if row.len() < width.checked_mul(2)? {
                return None;
            }
            for pair in row[..width * 2].as_chunks::<2>().0 {
                // High byte of big-endian 16-bit sample maps 0..=65535 -> 0..=255.
                dst.push(pair[0]);
            }
            Some(())
        }
        32 => {
            if row.len() < width.checked_mul(4)? {
                return None;
            }
            for quad in row[..width * 4].as_chunks::<4>().0 {
                let f = f32::from_be_bytes(*quad);
                let out = if f.is_finite() {
                    let clamped = f.clamp(0.0, 1.0);
                    let mapped = if is_alpha {
                        clamped
                    } else {
                        clamped.powf(1.0 / 2.2)
                    };
                    (mapped * 255.0).round() as u8
                } else {
                    0
                };
                dst.push(out);
            }
            Some(())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder};

    #[allow(clippy::too_many_arguments)]
    fn build_psd_with_layer_section(
        width: u32,
        height: u32,
        channels: u16,
        depth: u16,
        color_mode: u16,
        color_mode_data: &[u8],
        resources: &[u8],
        layer_section: &[u8],
        compression: u16,
        image_data: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"8BPS");
        out.extend_from_slice(&1u16.to_be_bytes()); // version 1
        out.extend_from_slice(&[0u8; 6]); // reserved
        out.extend_from_slice(&channels.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&depth.to_be_bytes());
        out.extend_from_slice(&color_mode.to_be_bytes());
        // Color mode data
        out.extend_from_slice(&(color_mode_data.len() as u32).to_be_bytes());
        out.extend_from_slice(color_mode_data);
        // Image resources
        out.extend_from_slice(&(resources.len() as u32).to_be_bytes());
        out.extend_from_slice(resources);
        // Layer and mask info
        out.extend_from_slice(&(layer_section.len() as u32).to_be_bytes());
        out.extend_from_slice(layer_section);
        // Image data
        out.extend_from_slice(&compression.to_be_bytes());
        out.extend_from_slice(image_data);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn build_psd(
        width: u32,
        height: u32,
        channels: u16,
        depth: u16,
        color_mode: u16,
        color_mode_data: &[u8],
        resources: &[u8],
        compression: u16,
        image_data: &[u8],
    ) -> Vec<u8> {
        build_psd_with_layer_section(
            width,
            height,
            channels,
            depth,
            color_mode,
            color_mode_data,
            resources,
            &[],
            compression,
            image_data,
        )
    }

    /// Minimal Layer & Mask section whose signed 16-bit layer count is negative (`-1`),
    /// indicating the first extra channel in the merged image holds merged transparency.
    fn merged_alpha_layer_section() -> [u8; 6] {
        let mut buf = [0u8; 6];
        buf[0..4].copy_from_slice(&2u32.to_be_bytes());
        buf[4..6].copy_from_slice(&(-1i16).to_be_bytes());
        buf
    }

    fn packbits_literal(row: &[u8]) -> Vec<u8> {
        assert!(!row.is_empty() && row.len() <= 128);
        let mut out = Vec::with_capacity(row.len() + 1);
        out.push((row.len() - 1) as u8);
        out.extend_from_slice(row);
        out
    }

    fn packbits_repeat(val: u8, count: usize) -> Vec<u8> {
        assert!((2..=128).contains(&count));
        vec![(257 - count) as u8, val]
    }

    #[test]
    fn decodes_raw_rgba_psd_only_when_merged_alpha_flag_is_set() {
        // 2x2 RGBA8: red, green, blue, semi-transparent white
        let r = [255, 0, 0, 255];
        let g = [0, 255, 0, 255];
        let b = [0, 0, 255, 255];
        let extra = [255, 255, 255, 128];
        let mut data = Vec::new();
        data.extend_from_slice(&r);
        data.extend_from_slice(&g);
        data.extend_from_slice(&b);
        data.extend_from_slice(&extra);

        // With negative layer count: 4th channel IS merged transparency.
        let alpha_psd = build_psd_with_layer_section(
            2,
            2,
            4,
            8,
            3,
            &[],
            &[],
            &merged_alpha_layer_section(),
            0,
            &data,
        );
        assert!(looks_like_psd_bytes(&alpha_psd));
        assert_eq!(psd_dimensions_bytes(&alpha_psd), Some((2, 2)));

        let img = decode_psd_bytes(&alpha_psd).expect("decode raw rgba psd");
        let rgba = img.to_rgba8();
        assert_eq!(rgba.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(rgba.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(rgba.get_pixel(0, 1).0, [0, 0, 255, 255]);
        assert_eq!(rgba.get_pixel(1, 1).0, [255, 255, 255, 128]);

        // Without negative layer count (saved selection / spot channel of all zeros):
        // the extra channel must NOT turn pixels transparent!
        let mut sel_data = Vec::new();
        sel_data.extend_from_slice(&r);
        sel_data.extend_from_slice(&g);
        sel_data.extend_from_slice(&b);
        sel_data.extend_from_slice(&[0, 0, 0, 0]);
        let selection_psd = build_psd(2, 2, 4, 8, 3, &[], &[], 0, &sel_data);
        let opaque = decode_psd_bytes(&selection_psd)
            .expect("decode rgb + selection psd")
            .to_rgba8();
        assert_eq!(opaque.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(opaque.get_pixel(1, 1).0, [255, 255, 255, 255]);
    }

    #[test]
    fn decodes_16bit_and_32bit_float_psd_with_linear_alpha() {
        // 16-bit RGB (1x1): R=0xC000, G=0x8000, B=0x4000
        let mut data16 = Vec::new();
        data16.extend_from_slice(&0xC000u16.to_be_bytes());
        data16.extend_from_slice(&0x8000u16.to_be_bytes());
        data16.extend_from_slice(&0x4000u16.to_be_bytes());
        let psd16 = build_psd(1, 1, 3, 16, 3, &[], &[], 0, &data16);
        let px16 = decode_psd_bytes(&psd16).expect("decode 16-bit").to_rgba8();
        assert_eq!(px16.get_pixel(0, 0).0, [0xC0, 0x80, 0x40, 255]);

        // 32-bit float RGBA (1x1) with merged alpha:
        // R=0.5 (gamma ~186), G=0.0 (0), B=1.0 (255), A=0.5 (linear 128, NOT gamma ~186!).
        let mut data32 = Vec::new();
        data32.extend_from_slice(&0.5f32.to_be_bytes());
        data32.extend_from_slice(&0.0f32.to_be_bytes());
        data32.extend_from_slice(&1.0f32.to_be_bytes());
        data32.extend_from_slice(&0.5f32.to_be_bytes());
        let psd32 = build_psd_with_layer_section(
            1,
            1,
            4,
            32,
            3,
            &[],
            &[],
            &merged_alpha_layer_section(),
            0,
            &data32,
        );
        let px32 = decode_psd_bytes(&psd32).expect("decode 32-bit").to_rgba8();
        let [r, g, b, a] = px32.get_pixel(0, 0).0;
        assert!((185..=187).contains(&r), "r={r}");
        assert_eq!(g, 0);
        assert_eq!(b, 255);
        assert_eq!(a, 128, "alpha must remain linear, not gamma-encoded");
    }

    #[test]
    fn decodes_rle_packbits_rgb_psd() {
        // 4x2 RGB8 with PackBits RLE (repeated runs + literals)
        let r0 = packbits_repeat(200, 4);
        let r1 = packbits_literal(&[10, 20, 30, 40]);
        let g0 = packbits_repeat(100, 4);
        let g1 = packbits_repeat(50, 4);
        let b0 = packbits_repeat(25, 4);
        let b1 = packbits_literal(&[1, 2, 3, 4]);

        let rows = [&r0, &r1, &g0, &g1, &b0, &b1];
        let mut data = Vec::new();
        for row in &rows {
            data.extend_from_slice(&(row.len() as u16).to_be_bytes());
        }
        for row in &rows {
            data.extend_from_slice(row);
        }

        let psd = build_psd(4, 2, 3, 8, 3, &[], &[], 1, &data);
        let img = decode_psd_bytes(&psd).expect("decode rle rgb psd");
        let rgba = img.to_rgba8();
        assert_eq!(rgba.get_pixel(0, 0).0, [200, 100, 25, 255]);
        assert_eq!(rgba.get_pixel(3, 0).0, [200, 100, 25, 255]);
        assert_eq!(rgba.get_pixel(0, 1).0, [10, 50, 1, 255]);
        assert_eq!(rgba.get_pixel(3, 1).0, [40, 50, 4, 255]);
    }

    #[test]
    fn decodes_grayscale_and_cmyk_psd() {
        // 2x1 Grayscale + merged Alpha
        let gray_psd = build_psd_with_layer_section(
            2,
            1,
            2,
            8,
            1,
            &[],
            &[],
            &merged_alpha_layer_section(),
            0,
            &[42, 200, 255, 120],
        );
        let gray = decode_psd_bytes(&gray_psd)
            .expect("decode grayscale")
            .to_rgba8();
        assert_eq!(gray.get_pixel(0, 0).0, [42, 42, 42, 255]);
        assert_eq!(gray.get_pixel(1, 0).0, [200, 200, 200, 120]);

        // 2x1 CMYK: pixel 0 = white (255,255,255,255), pixel 1 = pure cyan (0,255,255,255)
        let cmyk_data = [
            255, 0, // C
            255, 255, // M
            255, 255, // Y
            255, 255, // K
        ];
        let cmyk_psd = build_psd(2, 1, 4, 8, 4, &[], &[], 0, &cmyk_data);
        let cmyk = decode_psd_bytes(&cmyk_psd).expect("decode cmyk").to_rgba8();
        assert_eq!(cmyk.get_pixel(0, 0).0, [255, 255, 255, 255]);
        assert_eq!(cmyk.get_pixel(1, 0).0, [0, 255, 255, 255]);
    }

    #[test]
    fn falls_back_to_embedded_thumbnail_resource_1036_and_reads_real_header_dims() {
        // Create a valid 8x6 JPEG embedded inside resource 1036 while composite data is truncated.
        let mut jpeg = Vec::new();
        let rgb = [180u8, 60, 220].repeat(8 * 6);
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .write_image(&rgb, 8, 6, ExtendedColorType::Rgb8)
            .expect("encode jpeg");

        let mut thumb_payload = Vec::new();
        thumb_payload.extend_from_slice(&1u32.to_be_bytes()); // kJpegRGB
        thumb_payload.extend_from_slice(&8u32.to_be_bytes()); // width
        thumb_payload.extend_from_slice(&6u32.to_be_bytes()); // height
        thumb_payload.extend_from_slice(&24u32.to_be_bytes()); // widthbytes
        thumb_payload.extend_from_slice(&(8 * 6 * 3u32).to_be_bytes()); // total_size
        thumb_payload.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
        thumb_payload.extend_from_slice(&24u16.to_be_bytes()); // bpp
        thumb_payload.extend_from_slice(&1u16.to_be_bytes()); // planes
        thumb_payload.extend_from_slice(&jpeg);

        let mut resources = Vec::new();
        resources.extend_from_slice(b"8BIM");
        resources.extend_from_slice(&1036u16.to_be_bytes());
        resources.extend_from_slice(&[0u8, 0u8]); // empty pascal string (padded to 2 bytes)
        resources.extend_from_slice(&(thumb_payload.len() as u32).to_be_bytes());
        resources.extend_from_slice(&thumb_payload);
        if thumb_payload.len() % 2 == 1 {
            resources.push(0);
        }

        // Unsupported compression 99 forces fallback to the embedded 1036 thumbnail.
        let psd = build_psd(4000, 3000, 3, 8, 3, &[], &resources, 99, &[]);
        assert_eq!(psd_dimensions_bytes(&psd), Some((4000, 3000)));
        let img = decode_psd_bytes(&psd).expect("fallback to resource 1036");
        assert_eq!((img.width(), img.height()), (8, 6));

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("art.psd");
        std::fs::write(&path, &psd).expect("write psd");
        assert_eq!(psd_dimensions_file(&path), Some((4000, 3000)));
    }

    #[test]
    fn rejects_malformed_and_oversized_psd_without_panicking() {
        assert!(decode_psd_bytes(b"not a psd").is_none());
        assert!(decode_psd_bytes(b"8BPS\x00\x02").is_none());
        // Huge 30000x30000 PSD with no embedded thumbnail must be rejected safely.
        let huge = build_psd(30_000, 30_000, 4, 8, 3, &[], &[], 0, &[]);
        assert!(decode_psd_bytes(&huge).is_none());
        // Truncated PackBits RLE
        let truncated = build_psd(8, 2, 3, 8, 3, &[], &[], 1, &[0, 4, 0, 4]);
        assert!(decode_psd_bytes(&truncated).is_none());
    }

    #[test]
    fn streaming_area_downscale_preserves_colors_and_avoids_alpha_halos() {
        // 1. Opaque RGB PSD returns ImageRgb8 without alpha and downscales odd dimensions accurately.
        let (w, h) = (15usize, 9usize);
        let mut rgb_data = Vec::with_capacity(w * h * 3);
        rgb_data.extend(std::iter::repeat_n(200u8, w * h)); // R
        rgb_data.extend(std::iter::repeat_n(100u8, w * h)); // G
        rgb_data.extend(std::iter::repeat_n(50u8, w * h)); // B
        let rgb_psd = build_psd(w as u32, h as u32, 3, 8, 3, &[], &[], 0, &rgb_data);
        let down = decode_psd_bytes_bounded(&rgb_psd, 5).expect("downscale opaque rgb");
        assert!(!down.color().has_alpha(), "opaque PSD emits RGB8");
        assert_eq!((down.width(), down.height()), (5, 3));
        assert_eq!(down.to_rgb8().get_pixel(2, 1).0, [200, 100, 50]);

        // 2. RGBA PSD with merged transparency: left half solid red, right half transparent black.
        //    Premultiplied area downscale must keep red pure (no dark halo from transparent zeros).
        let (aw, ah) = (4usize, 2usize);
        let mut r = Vec::with_capacity(aw * ah);
        let mut g = Vec::with_capacity(aw * ah);
        let mut b = Vec::with_capacity(aw * ah);
        let mut a = Vec::with_capacity(aw * ah);
        for _ in 0..ah {
            r.extend_from_slice(&[255, 0, 0, 0]);
            g.extend_from_slice(&[0, 0, 0, 0]);
            b.extend_from_slice(&[0, 0, 0, 0]);
            a.extend_from_slice(&[255, 0, 0, 0]);
        }
        let mut rgba_data = Vec::new();
        rgba_data.extend_from_slice(&r);
        rgba_data.extend_from_slice(&g);
        rgba_data.extend_from_slice(&b);
        rgba_data.extend_from_slice(&a);
        let rgba_psd = build_psd_with_layer_section(
            aw as u32,
            ah as u32,
            4,
            8,
            3,
            &[],
            &[],
            &merged_alpha_layer_section(),
            0,
            &rgba_data,
        );
        let down_rgba = decode_psd_bytes_bounded(&rgba_psd, 2)
            .expect("downscale rgba")
            .to_rgba8();
        assert_eq!((down_rgba.width(), down_rgba.height()), (2, 1));
        let left = down_rgba.get_pixel(0, 0).0;
        assert_eq!(left[0], 255, "no dark fringe on premultiplied downscale");
        assert_eq!(left[1], 0);
        assert_eq!(left[2], 0);
        assert_eq!(left[3], 128);
        assert_eq!(down_rgba.get_pixel(1, 0).0, [0, 0, 0, 0]);
    }

    #[test]
    fn streams_large_rle_opaque_rgb_psd_past_128mib_full_rgba_budget() {
        // 6000×6000 RGB8 would be 144 MiB if expanded to full-res RGBA8 (exceeding 128 MiB),
        // but streaming planar area downscaling decodes it into 256×256 in tiny bounded RAM.
        let (w, h) = (6000usize, 6000usize);
        let encode_solid_row = |val: u8| -> Vec<u8> {
            let mut out = Vec::new();
            let mut rem = w;
            while rem > 0 {
                let run = rem.min(128);
                out.extend_from_slice(&packbits_repeat(val, run));
                rem -= run;
            }
            out
        };
        let row_r = encode_solid_row(42);
        let row_g = encode_solid_row(180);
        let row_b = encode_solid_row(220);

        let mut data = Vec::new();
        for row in [&row_r, &row_g, &row_b] {
            let len_be = (row.len() as u16).to_be_bytes();
            for _ in 0..h {
                data.extend_from_slice(&len_be);
            }
        }
        for row in [&row_r, &row_g, &row_b] {
            for _ in 0..h {
                data.extend_from_slice(row);
            }
        }
        let psd = build_psd(w as u32, h as u32, 3, 8, 3, &[], &[], 1, &data);
        let img = decode_psd_bytes_bounded(&psd, 256).expect("stream-downscale 6000x6000 RLE PSD");
        assert_eq!((img.width(), img.height()), (256, 256));
        assert!(!img.color().has_alpha());
        assert_eq!(img.to_rgb8().get_pixel(128, 128).0, [42, 180, 220]);
    }
}
