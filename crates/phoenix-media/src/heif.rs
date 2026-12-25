//! Bounded, pure-Rust HEIC / HEIF (`zune-heic`) and AVIF (`heifer`) decoding shared across
//! ingest probing, thumbnail generation, dominant OKLab palette extraction, pHash clustering,
//! desktop previews, and the daemon companion API.
//!
//! Both decoders apply container-level geometric transforms (`irot`, `imir`, `clap`) natively;
//! callers must not re-apply EXIF orientation a second time or rotated camera shots will double
//! rotate.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Mutex;

use image::{DynamicImage, GrayAlphaImage, GrayImage, RgbImage, RgbaImage};
use zune_heic::HeifDecoder;
use zune_heic::zune_core::bytestream::ZCursor;
use zune_heic::zune_core::colorspace::ColorSpace;

/// Largest HEIC / HEIF / AVIF file read into memory (128 MiB).
pub const MAX_HEIF_INPUT_BYTES: u64 = 128 * 1024 * 1024;
/// Largest decoded pixel buffer accepted (256 MiB: fits a 48 MP iPhone HEIC as RGB/RGBA while
/// rejecting decompression bombs).
pub const MAX_HEIF_DECODED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum single edge dimension accepted (32,768 px).
pub const MAX_HEIF_DIMENSION: u32 = 32_768;
/// Maximum pixel count accepted (64M px, matching 256 MiB of RGBA8).
pub const MAX_HEIF_PIXELS: u64 = 64 * 1024 * 1024;

/// Serialize heavy HEIF/AVIF decodes one at a time so overlapping thumbnails, uploads, and
/// similarity searches keep peak memory bounded on desktops.
static DECODE_LOCK: Mutex<()> = Mutex::new(());

/// Decoded HEIC/HEIF/AVIF image paired with its embedded ICC colour profile and EXIF block.
#[derive(Debug, Clone)]
pub struct DecodedHeif {
    pub image: DynamicImage,
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
}

/// Container family detected from an ISO BMFF `ftyp` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeifKind {
    Heic,
    Avif,
    GenericMif,
}

/// Returns `true` when `input` and `decoded` byte counts fit within the shared decode limits.
pub fn within_limits(input: u64, decoded: u64) -> bool {
    input <= MAX_HEIF_INPUT_BYTES && decoded <= MAX_HEIF_DECODED_BYTES
}

/// Returns `true` when `ext` (with or without leading dot, case-insensitive) is `.heic` or `.heif`.
pub fn is_heic_ext(ext: &str) -> bool {
    matches!(
        ext.trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "heic" | "heif"
    )
}

/// Returns `true` when `ext` (with or without leading dot, case-insensitive) is `.avif`.
pub fn is_avif_ext(ext: &str) -> bool {
    ext.trim()
        .trim_start_matches('.')
        .eq_ignore_ascii_case("avif")
}

/// Returns `true` when `ext` is `.heic`, `.heif`, or `.avif`.
pub fn is_heif_or_avif_ext(ext: &str) -> bool {
    is_heic_ext(ext) || is_avif_ext(ext)
}

/// Returns `true` when `path` carries a `.heic`, `.heif`, or `.avif` extension.
pub fn is_heif_or_avif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(is_heif_or_avif_ext)
}

/// Inspects an ISO BMFF `ftyp` box (major brand plus up to 64 compatible brands) and returns the
/// detected HEIF/AVIF container kind.
pub fn sniff_heif_kind(bytes: &[u8]) -> Option<HeifKind> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let major = &bytes[8..12];
    if is_avif_brand(major) {
        return Some(HeifKind::Avif);
    }
    if is_heic_brand(major) {
        return Some(HeifKind::Heic);
    }

    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = if box_size >= 16 {
        box_size.min(bytes.len())
    } else {
        bytes.len().min(64)
    };
    let mut saw_mif = is_mif_brand(major);
    let mut saw_heic = false;
    if end > 16 {
        for brand in bytes[16..end].as_chunks::<4>().0.iter().take(64) {
            if is_avif_brand(brand) {
                return Some(HeifKind::Avif);
            }
            if is_heic_brand(brand) {
                saw_heic = true;
            }
            if is_mif_brand(brand) {
                saw_mif = true;
            }
        }
    }
    if saw_heic {
        Some(HeifKind::Heic)
    } else if saw_mif {
        Some(HeifKind::GenericMif)
    } else {
        None
    }
}

/// Returns `true` when `bytes` begins with an ISO BMFF `ftyp` box for HEIC, HEIF, or AVIF.
pub fn looks_like_heif_or_avif_bytes(bytes: &[u8]) -> bool {
    sniff_heif_kind(bytes).is_some()
}

fn is_avif_brand(brand: &[u8]) -> bool {
    matches!(brand, b"avif" | b"avis")
}

fn is_heic_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs"
    )
}

fn is_mif_brand(brand: &[u8]) -> bool {
    matches!(brand, b"mif1" | b"mif2" | b"msf1")
}

/// Decodes an in-memory HEIC, HEIF, or AVIF buffer with bounded memory and metadata extraction.
pub fn decode_heif_or_avif_bytes_with_meta(bytes: &[u8]) -> Option<DecodedHeif> {
    decode_heif_or_avif_bytes_limited(bytes, MAX_HEIF_INPUT_BYTES, MAX_HEIF_DECODED_BYTES)
}

/// Decodes an in-memory HEIC, HEIF, or AVIF buffer into a `DynamicImage`.
pub fn decode_heif_or_avif_bytes(bytes: &[u8]) -> Option<DynamicImage> {
    decode_heif_or_avif_bytes_with_meta(bytes).map(|d| d.image)
}

/// Decodes a HEIC, HEIF, or AVIF file on disk with bounded memory and metadata extraction.
pub fn decode_heif_or_avif_file_with_meta(path: &Path) -> Option<DecodedHeif> {
    decode_heif_or_avif_file_limited(path, MAX_HEIF_INPUT_BYTES, MAX_HEIF_DECODED_BYTES)
}

/// Decodes a HEIC, HEIF, or AVIF file on disk into a `DynamicImage`.
pub fn decode_heif_or_avif_file(path: &Path) -> Option<DynamicImage> {
    decode_heif_or_avif_file_with_meta(path).map(|d| d.image)
}

/// Decodes a HEIC, HEIF, or AVIF file on disk under tighter caller-supplied input and decoded
/// pixel-buffer caps (clamped to [`MAX_HEIF_INPUT_BYTES`] / [`MAX_HEIF_DECODED_BYTES`]).
pub fn decode_heif_or_avif_file_limited(
    path: &Path,
    max_input_bytes: u64,
    max_decoded_bytes: u64,
) -> Option<DecodedHeif> {
    let input_cap = max_input_bytes.min(MAX_HEIF_INPUT_BYTES);
    let decoded_cap = max_decoded_bytes.min(MAX_HEIF_DECODED_BYTES);
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() < 12 || meta.len() > input_cap {
        return None;
    }
    let mut data = Vec::with_capacity((meta.len() as usize).min(4 * 1024 * 1024));
    file.take(input_cap + 1).read_to_end(&mut data).ok()?;
    if (data.len() as u64) > input_cap {
        return None;
    }
    decode_heif_or_avif_bytes_limited(&data, input_cap, decoded_cap)
}

/// Decodes an in-memory HEIC, HEIF, or AVIF buffer under explicit input/decoded caps.
pub fn decode_heif_or_avif_bytes_limited(
    bytes: &[u8],
    max_input_bytes: u64,
    max_decoded_bytes: u64,
) -> Option<DecodedHeif> {
    let input_cap = max_input_bytes.min(MAX_HEIF_INPUT_BYTES);
    let decoded_cap = max_decoded_bytes.min(MAX_HEIF_DECODED_BYTES);
    if bytes.len() < 12 || (bytes.len() as u64) > input_cap {
        return None;
    }
    let kind = sniff_heif_kind(bytes)?;
    let _guard = DECODE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match kind {
        HeifKind::Avif => decode_avif_inner(bytes, decoded_cap),
        HeifKind::Heic => decode_heic_inner(bytes, decoded_cap),
        HeifKind::GenericMif => {
            decode_heic_inner(bytes, decoded_cap).or_else(|| decode_avif_inner(bytes, decoded_cap))
        }
    }))
    .ok()
    .flatten()
}

fn check_dimensions(w: u32, h: u32, max_decoded_bytes: u64) -> bool {
    if w == 0 || h == 0 || w > MAX_HEIF_DIMENSION || h > MAX_HEIF_DIMENSION {
        return false;
    }
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    pixels <= MAX_HEIF_PIXELS && pixels.saturating_mul(4) <= max_decoded_bytes
}

fn decode_heic_inner(data: &[u8], max_decoded_bytes: u64) -> Option<DecodedHeif> {
    let mut decoder = HeifDecoder::new(ZCursor::new(data));
    decoder.decode_headers().ok()?;
    let w = u32::try_from(decoder.width()?).ok()?;
    let h = u32::try_from(decoder.height()?).ok()?;
    let out_bytes = decoder.output_buffer_size()? as u64;
    if w == 0
        || h == 0
        || w > MAX_HEIF_DIMENSION
        || h > MAX_HEIF_DIMENSION
        || u64::from(w).saturating_mul(u64::from(h)) > MAX_HEIF_PIXELS
        || out_bytes > max_decoded_bytes
    {
        return None;
    }
    let space = decoder.colorspace()?;
    let pixels_raw = decoder.decode().ok()?;
    let image = match space {
        ColorSpace::RGB => DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, pixels_raw)?),
        ColorSpace::RGBA => DynamicImage::ImageRgba8(RgbaImage::from_raw(w, h, pixels_raw)?),
        ColorSpace::Luma => DynamicImage::ImageLuma8(GrayImage::from_raw(w, h, pixels_raw)?),
        ColorSpace::LumaA => DynamicImage::ImageLumaA8(GrayAlphaImage::from_raw(w, h, pixels_raw)?),
        _ => return None,
    };
    Some(DecodedHeif {
        image,
        icc: decoder.icc_data().cloned(),
        exif: decoder.exif_data().cloned(),
    })
}

fn decode_avif_inner(data: &[u8], max_decoded_bytes: u64) -> Option<DecodedHeif> {
    let info = heifer::read_info(data).ok()?;
    if !check_dimensions(info.width, info.height, max_decoded_bytes) {
        return None;
    }
    let max_pixels = (max_decoded_bytes / 4).clamp(1, MAX_HEIF_PIXELS);
    let options = heifer::Options::new()
        .with_max_threads(1)
        .with_max_pixels(max_pixels)
        .with_max_memory_bytes(max_decoded_bytes.saturating_mul(3));
    // Converted pixels are plain sRGB, so the embedded profile no longer describes them and must
    // not travel on into an edited or exported copy. It stays only when heifer cannot convert.
    let (decoded, converted) = match heifer::decode_srgb_rgba8(data, &options) {
        Ok(decoded) => (decoded, true),
        Err(heifer::Error::Unsupported(_)) => {
            let options = options.with_fallback_to_coded_color(true);
            (heifer::decode_srgb_rgba8(data, &options).ok()?, false)
        }
        Err(_) => return None,
    };
    if !check_dimensions(decoded.width, decoded.height, max_decoded_bytes) {
        return None;
    }
    let expected = (decoded.width as usize)
        .checked_mul(decoded.height as usize)?
        .checked_mul(4)?;
    if decoded.data.len() != expected {
        return None;
    }
    let image = if decoded.has_alpha {
        DynamicImage::ImageRgba8(RgbaImage::from_raw(
            decoded.width,
            decoded.height,
            decoded.data,
        )?)
    } else {
        let mut rgb = Vec::with_capacity((decoded.width as usize) * (decoded.height as usize) * 3);
        for px in decoded.data.as_chunks::<4>().0 {
            rgb.push(px[0]);
            rgb.push(px[1]);
            rgb.push(px[2]);
        }
        DynamicImage::ImageRgb8(RgbImage::from_raw(decoded.width, decoded.height, rgb)?)
    };
    let meta = heifer::read_metadata(data).ok();
    Some(DecodedHeif {
        image,
        icc: meta
            .as_ref()
            .filter(|_| !converted)
            .and_then(|m| m.icc_profile.clone()),
        exif: meta.as_ref().and_then(|m| m.exif.clone()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_avif_rgb(width: u32, height: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                let r = ((x * 255) / width.max(1)) as u8;
                let g = ((y * 255) / height.max(1)) as u8;
                let b = 180u8;
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        let opts = heifer::EncodeOptions::new()
            .with_codec(heifer::EncodeCodec::Av1)
            .with_quality(85);
        heifer::encode_rgb8(width, height, &rgb, &opts).expect("encode synthetic avif")
    }

    fn sample_avif_rgba(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let alpha = if x < width / 2 { 255 } else { 96 };
                rgba.extend_from_slice(&[220, 60, (y * 8) as u8, alpha]);
            }
        }
        let opts = heifer::EncodeOptions::new()
            .with_codec(heifer::EncodeCodec::Av1)
            .with_quality(85);
        heifer::encode_rgba8(width, height, &rgba, &opts).expect("encode synthetic alpha avif")
    }

    #[test]
    fn sniffs_heic_avif_and_mif1_compatible_brands() {
        assert_eq!(
            sniff_heif_kind(b"\0\0\0\x18ftypheic\0\0\0\0heic"),
            Some(HeifKind::Heic)
        );
        assert_eq!(
            sniff_heif_kind(b"\0\0\0\x18ftypavif\0\0\0\0avif"),
            Some(HeifKind::Avif)
        );
        assert_eq!(
            sniff_heif_kind(b"\0\0\0\x1cftypmif1\0\0\0\0mif1avif"),
            Some(HeifKind::Avif)
        );
        assert_eq!(
            sniff_heif_kind(b"\0\0\0\x1cftypmif1\0\0\0\0mif1heic"),
            Some(HeifKind::Heic)
        );
        assert_eq!(
            sniff_heif_kind(b"\0\0\0\x18ftypmif1\0\0\0\0mif1"),
            Some(HeifKind::GenericMif)
        );
        assert_eq!(sniff_heif_kind(b"\0\0\0\x18ftypisom\0\0\0\0mp42"), None);
        assert_eq!(sniff_heif_kind(b"not an ftyp"), None);
    }

    #[test]
    fn decodes_synthetic_avif_rgb_and_alpha() {
        let avif = sample_avif_rgb(64, 48);
        assert_eq!(sniff_heif_kind(&avif), Some(HeifKind::Avif));
        let decoded = decode_heif_or_avif_bytes(&avif).expect("decode opaque avif");
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
        assert!(!decoded.color().has_alpha(), "opaque AVIF stays RGB8");

        let alpha_avif = sample_avif_rgba(32, 32);
        let decoded_alpha = decode_heif_or_avif_bytes(&alpha_avif).expect("decode alpha avif");
        assert_eq!((decoded_alpha.width(), decoded_alpha.height()), (32, 32));
        assert!(
            decoded_alpha.color().has_alpha(),
            "alpha AVIF preserves RGBA8"
        );
        let rgba = decoded_alpha.to_rgba8();
        assert!(rgba.get_pixel(2, 2)[3] > 200);
        assert!(rgba.get_pixel(28, 2)[3] < 160);
    }

    #[test]
    fn decodes_heic_fixture_and_rejects_corrupt_or_oversized_inputs() {
        let heic = include_bytes!("../../phoenixd/tests/fixtures/gradient.heic");
        assert_eq!(sniff_heif_kind(heic), Some(HeifKind::Heic));
        let decoded = decode_heif_or_avif_bytes_with_meta(heic).expect("decode heic fixture");
        assert!(decoded.image.width() > 0 && decoded.image.height() > 0);

        // Truncated / malformed inputs must fail cleanly without panicking.
        assert!(decode_heif_or_avif_bytes(b"").is_none());
        assert!(decode_heif_or_avif_bytes(b"\0\0\0\x18ftypheic\0\0\0\0").is_none());
        assert!(decode_heif_or_avif_bytes(b"\0\0\0\x18ftypavif\0\0\0\0corrupt").is_none());
        assert!(decode_heif_or_avif_bytes(&heic[..heic.len() / 2]).is_none());

        // Tighter decode limit rejects files that exceed it.
        let avif = sample_avif_rgb(64, 48);
        assert!(decode_heif_or_avif_bytes_limited(&avif, 10, MAX_HEIF_DECODED_BYTES).is_none());
        assert!(decode_heif_or_avif_bytes_limited(&avif, MAX_HEIF_INPUT_BYTES, 64).is_none());
    }

    #[test]
    fn within_limits_allows_48mp_iphone_heic_and_rejects_bombs() {
        let mp = 1_000_000_u64;
        assert!(within_limits(8 * mp, 48 * mp * 3));
        assert!(within_limits(8 * mp, 48 * mp * 4));
        assert!(!within_limits(8 * mp, 100 * mp * 4));
        assert!(!within_limits(MAX_HEIF_INPUT_BYTES + 1, 1));
    }

    /// A minimal matrix/TRC display profile with Display P3 primaries and gamma 2.2.
    fn p3_profile() -> Vec<u8> {
        fn xyz(v: [f64; 3]) -> Vec<u8> {
            let mut out = b"XYZ \0\0\0\0".to_vec();
            for c in v {
                out.extend_from_slice(&((c * 65536.0).round() as i32).to_be_bytes());
            }
            out
        }
        let curve = b"curv\0\0\0\0\0\0\0\x01\x02\x33\0\0".to_vec();
        let tags: [(&[u8; 4], Vec<u8>); 7] = [
            (b"wtpt", xyz([0.9642, 1.0, 0.8249])),
            (b"rXYZ", xyz([0.51512, 0.2412, -0.00105])),
            (b"gXYZ", xyz([0.29198, 0.69225, 0.04189])),
            (b"bXYZ", xyz([0.1571, 0.06657, 0.78407])),
            (b"rTRC", curve.clone()),
            (b"gTRC", curve.clone()),
            (b"bTRC", curve),
        ];
        let mut directory = (tags.len() as u32).to_be_bytes().to_vec();
        let mut body = Vec::new();
        for (tag, data) in &tags {
            directory.extend_from_slice(*tag);
            let offset = 128 + 4 + tags.len() * 12 + body.len();
            directory.extend_from_slice(&(offset as u32).to_be_bytes());
            directory.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
        }
        let mut out = vec![0u8; 128];
        out[8..12].copy_from_slice(&[4, 0x30, 0, 0]);
        out[12..24].copy_from_slice(b"mntrRGB XYZ ");
        out[36..40].copy_from_slice(b"acsp");
        out[68..80].copy_from_slice(&xyz([0.9642, 1.0, 0.8249])[8..]);
        out.extend_from_slice(&directory);
        out.extend_from_slice(&body);
        let len = (out.len() as u32).to_be_bytes();
        out[0..4].copy_from_slice(&len);
        out
    }

    #[test]
    fn avif_pixels_converted_to_srgb_do_not_keep_the_source_profile() {
        let (w, h) = (32u32, 32u32);
        let rgb = [40u8, 200, 60].repeat((w * h) as usize);
        let opts = heifer::EncodeOptions::new()
            .with_codec(heifer::EncodeCodec::Av1)
            .with_quality(95);
        let plain = heifer::encode_rgb8(w, h, &rgb, &opts).expect("plain avif");
        let tagged = heifer::encode_with_metadata(
            &heifer::decode(&plain).expect("decode plain"),
            &heifer::Metadata::default().with_icc_profile(p3_profile()),
            &opts,
        )
        .expect("tagged avif");
        let plain = decode_avif_inner(&plain, 1 << 30).expect("decode plain");
        assert!(
            heifer::read_metadata(&tagged)
                .expect("metadata")
                .icc_profile
                .is_some()
        );
        let decoded = decode_avif_inner(&tagged, 1 << 30).expect("decode tagged");
        assert!(decoded.icc.is_none(), "converted pixels are sRGB");
        let green = |d: &DecodedHeif| d.image.to_rgb8().get_pixel(16, 16).0;
        assert_ne!(green(&plain), green(&decoded), "the profile was applied");
    }
}
