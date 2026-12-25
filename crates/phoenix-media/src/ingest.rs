//! What a new file is probed for when it enters a library: upright dimensions, a dominant
//! palette, a small thumbnail and a perceptual hash (images), or size, length and a poster frame
//! (videos). Shared by the desktop import and the daemon upload so both produce the same catalog
//! fields; the desktop's pHash backfill uses [`item_phash_file`] so items hashed later (from
//! their stored thumbnail) land in the same hash space as items hashed on ingest.

use std::io::{BufRead, Seek};
use std::path::Path;

use image::{DynamicImage, ImageDecoder as _, ImageReader};
use phoenix_core::ColorSwatch;

use crate::video::{FfmpegVideoPipeline, VideoPipeline as _};

/// Longest edge of the thumbnail written next to a new item.
pub const THUMB_EDGE: u32 = 512;

/// Dominant colours kept per item.
const PALETTE_COLORS: usize = 5;

/// An encoded thumbnail: `ext` is `"jpg"` or `"webp"` (lossless, for images with alpha).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumb {
    pub ext: &'static str,
    pub bytes: Vec<u8>,
}

/// What probing a new image or video found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaProbe {
    pub width: u32,
    pub height: u32,
    /// Clip length (videos only; `None` when zero or unknown).
    pub duration_ms: Option<u64>,
    pub palettes: Vec<ColorSwatch>,
    pub thumb: Option<Thumb>,
    /// 64-bit DCT perceptual hash for `items.phash` (images only; see [`item_phash`]).
    pub phash: Option<u64>,
}

/// Decodes an image with its EXIF orientation applied, so a sideways camera JPEG gets upright
/// dimensions and an upright thumbnail (viewers and edited copies use the same space).
pub fn decode_oriented<R: BufRead + Seek>(reader: ImageReader<R>) -> Option<DynamicImage> {
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let mut decoded = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        decoded.apply_orientation(orientation);
    }
    Some(decoded)
}

/// [`decode_oriented`] for an image held in memory, format guessed from its bytes (falling back
/// to HEIC/HEIF/AVIF, Camera RAW preview extraction, pure-Rust vector SVG/SVGZ rasterization, and
/// PSD preview decoding).
pub fn decode_oriented_bytes(bytes: &[u8]) -> Option<DynamicImage> {
    if crate::psd::looks_like_psd_bytes(bytes)
        && let Some(psd) = crate::psd::decode_psd_bytes(bytes)
    {
        return Some(psd);
    }
    if crate::heif::looks_like_heif_or_avif_bytes(bytes)
        && let Some(heif) = crate::heif::decode_heif_or_avif_bytes(bytes)
    {
        return Some(heif);
    }
    if crate::raw::looks_like_unambiguous_raw_bytes(bytes)
        && let Some(raw) = crate::raw::decode_raw_bytes(bytes)
    {
        return Some(raw);
    }
    if let Ok(reader) = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()
        && let Some(decoded) = decode_oriented(reader)
    {
        return Some(decoded);
    }
    crate::raw::decode_raw_bytes(bytes).or_else(|| crate::svg::decode_svg_bytes(bytes))
}

/// [`decode_oriented`] for an image file on disk, falling back to HEIC/HEIF/AVIF decoding,
/// Camera RAW preview extraction, pure-Rust vector SVG/SVGZ rasterization, or Photoshop `.psd`
/// preview decoding.
pub fn decode_oriented_file(path: &Path) -> Option<DynamicImage> {
    let is_svg = crate::svg::is_svg_path(path);
    let is_psd = crate::psd::is_psd_path(path);
    let is_heif = crate::heif::is_heif_or_avif_path(path);
    let is_raw = crate::raw::is_raw_path(path);
    if is_svg
        && let Some(svg) = crate::svg::decode_svg_file(path, 0, crate::svg::DEFAULT_SVG_MAX_EDGE)
    {
        return Some(svg);
    }
    if is_psd && let Some(psd) = crate::psd::decode_psd_file(path, crate::psd::DEFAULT_PSD_MAX_EDGE)
    {
        return Some(psd);
    }
    if is_heif && let Some(heif) = crate::heif::decode_heif_or_avif_file(path) {
        return Some(heif);
    }
    if is_raw && let Some(raw) = crate::raw::decode_raw_file(path, 0) {
        return Some(raw);
    }
    if let Ok(reader) = ImageReader::open(path).and_then(ImageReader::with_guessed_format)
        && let Some(decoded) = decode_oriented(reader)
    {
        return Some(decoded);
    }
    (!is_heif)
        .then(|| crate::heif::decode_heif_or_avif_file(path))
        .flatten()
        .or_else(|| {
            (!is_raw)
                .then(|| crate::raw::decode_raw_file(path, 0))
                .flatten()
        })
        .or_else(|| {
            (!is_svg)
                .then(|| crate::svg::decode_svg_file(path, 0, crate::svg::DEFAULT_SVG_MAX_EDGE))
                .flatten()
        })
        .or_else(|| {
            (!is_psd)
                .then(|| crate::psd::decode_psd_file(path, crate::psd::DEFAULT_PSD_MAX_EDGE))
                .flatten()
        })
}

/// The catalog perceptual hash (`items.phash`) of an upright image.
///
/// The hash is always taken from the image fitted into a [`THUMB_EDGE`] box (as
/// [`DynamicImage::thumbnail`] fits it, upscaling smaller images), exactly the thumbnail
/// [`probe_image`] writes next to the item: hashing a full decode on ingest and the stored
/// thumbnail in the backfill then gives the same (or a within-a-bit-or-two) value, so
/// near-duplicate clusters do not split by which path hashed an item. `None` for an empty image.
pub fn item_phash(image: &DynamicImage) -> Option<u64> {
    phash_of_thumb(&image.thumbnail(THUMB_EDGE, THUMB_EDGE).to_rgba8())
}

fn phash_of_thumb(rgba: &image::RgbaImage) -> Option<u64> {
    crate::hash::compute_phash_rgba(rgba.as_raw(), rgba.width(), rgba.height()).ok()
}

/// Largest preview file [`item_phash_file`] reads, and the decoder's allocation cap.
const PHASH_FILE_MAX_BYTES: u64 = 32 * 1024 * 1024;
const PHASH_DECODE_MAX_ALLOC: u64 = 64 * 1024 * 1024;

/// [`item_phash`] of an image file (an item's stored thumbnail, or a small original that has
/// none), decoded with its EXIF orientation under bounded memory. `None` when the file is
/// missing, too large or not a decodable image.
pub fn item_phash_file(path: &Path) -> Option<u64> {
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let is_raw = crate::raw::is_raw_path(path);
    // Camera RAW originals often exceed 32 MiB on disk, but preview extraction seeks straight to
    // the embedded JPEG preview without slurping sensor data into RAM.
    if is_raw
        && let Some(raw) = crate::raw::decode_raw_file_limited(
            path,
            THUMB_EDGE,
            crate::raw::MAX_RAW_INPUT_BYTES,
            PHASH_DECODE_MAX_ALLOC,
        )
    {
        return item_phash(&raw);
    }
    if meta.len() > PHASH_FILE_MAX_BYTES {
        return None;
    }
    let is_svg = crate::svg::is_svg_path(path);
    let is_psd = crate::psd::is_psd_path(path);
    let is_heif = crate::heif::is_heif_or_avif_path(path);
    if is_svg && let Some(svg) = crate::svg::decode_svg_file(path, 0, THUMB_EDGE) {
        return item_phash(&svg);
    }
    if is_psd && let Some(psd) = crate::psd::decode_psd_file(path, THUMB_EDGE) {
        return item_phash(&psd);
    }
    if is_heif
        && let Some(heif) = crate::heif::decode_heif_or_avif_file_limited(
            path,
            PHASH_FILE_MAX_BYTES,
            PHASH_DECODE_MAX_ALLOC,
        )
    {
        return item_phash(&heif.image);
    }
    if let Ok(mut reader) = ImageReader::new(std::io::BufReader::new(file)).with_guessed_format() {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(PHASH_DECODE_MAX_ALLOC);
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        reader.limits(limits);
        if let Some(decoded) = decode_oriented(reader) {
            return item_phash(&decoded);
        }
    }
    (!is_heif)
        .then(|| {
            crate::heif::decode_heif_or_avif_file_limited(
                path,
                PHASH_FILE_MAX_BYTES,
                PHASH_DECODE_MAX_ALLOC,
            )
            .map(|d| d.image)
        })
        .flatten()
        .or_else(|| {
            (!is_raw)
                .then(|| {
                    crate::raw::decode_raw_file_limited(
                        path,
                        THUMB_EDGE,
                        PHASH_FILE_MAX_BYTES,
                        PHASH_DECODE_MAX_ALLOC,
                    )
                })
                .flatten()
        })
        .or_else(|| {
            (!is_svg)
                .then(|| crate::svg::decode_svg_file(path, 0, THUMB_EDGE))
                .flatten()
        })
        .or_else(|| {
            (!is_psd)
                .then(|| crate::psd::decode_psd_file(path, THUMB_EDGE))
                .flatten()
        })
        .as_ref()
        .and_then(item_phash)
}

/// Dimensions, palette, perceptual hash and a [`THUMB_EDGE`] thumbnail of an already decoded
/// (and oriented) image. The thumbnail is lossless WebP when the image has alpha, JPEG
/// otherwise; it is `None` only when encoding fails.
pub fn probe_image(decoded: &DynamicImage) -> MediaProbe {
    probe_image_with_dimensions(decoded, None)
}

/// Like [`probe_image`], but overrides the reported `(width, height)` when `true_dimensions` is
/// supplied (e.g. a Photoshop `.psd` whose preview decode was capped or came from an embedded
/// thumbnail while its header stores the full canvas dimensions).
pub fn probe_image_with_dimensions(
    decoded: &DynamicImage,
    true_dimensions: Option<(u32, u32)>,
) -> MediaProbe {
    let thumb = decoded.thumbnail(THUMB_EDGE, THUMB_EDGE);
    let rgba = thumb.to_rgba8();
    // The same buffer `item_phash` hashes (`thumbnail(THUMB_EDGE, THUMB_EDGE)`), without a
    // second resize.
    let phash = phash_of_thumb(&rgba);
    let palettes = crate::palette::extract_palette_rgba(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
        PALETTE_COLORS,
    );
    let encoded = if decoded.color().has_alpha() {
        let mut out = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .encode(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                image::ExtendedColorType::Rgba8,
            )
            .ok()
            .map(|()| Thumb {
                ext: "webp",
                bytes: out,
            })
    } else {
        encode_jpeg(&thumb)
    };
    let (width, height) = match true_dimensions {
        Some((w, h)) if w > 0 && h > 0 => (w, h),
        _ => (decoded.width(), decoded.height()),
    };
    MediaProbe {
        width,
        height,
        duration_ms: None,
        palettes,
        thumb: encoded,
        phash,
    }
}

/// Decodes and probes an image file on disk, preserving true header dimensions for PSD files
/// even when the preview image was downscaled or decoded from an embedded JPEG thumbnail.
pub fn probe_image_file(path: &Path) -> Option<MediaProbe> {
    let psd_dims = crate::psd::psd_dimensions_file(path);
    let decoded = decode_oriented_file(path)?;
    Some(probe_image_with_dimensions(&decoded, psd_dims))
}

/// Decodes and probes an in-memory image buffer, preserving true header dimensions for PSD files.
pub fn probe_image_bytes(bytes: &[u8]) -> Option<MediaProbe> {
    let psd_dims = crate::psd::psd_dimensions_bytes(bytes);
    let decoded = decode_oriented_bytes(bytes)?;
    Some(probe_image_with_dimensions(&decoded, psd_dims))
}

/// Renders a specimen thumbnail for a font file (`.ttf`, `.otf`, `.woff`, `.woff2`, `.ttc`).
/// Leaves `width`/`height` at `0` and `phash` at `None` so font assets do not pollute image
/// resolution filters or perceptual-duplicate clusters while still getting a crisp specimen
/// thumbnail on ingest.
pub fn probe_font_file(path: &Path) -> Option<MediaProbe> {
    let specimen = crate::font::render_font_specimen_file(path, THUMB_EDGE, None)?;
    let thumb = encode_specimen_thumb(&specimen)?;
    Some(MediaProbe {
        width: 0,
        height: 0,
        duration_ms: None,
        palettes: Vec::new(),
        thumb: Some(thumb),
        phash: None,
    })
}

/// Renders a specimen thumbnail from in-memory font bytes.
pub fn probe_font_bytes(bytes: &[u8]) -> Option<MediaProbe> {
    let specimen = crate::font::render_font_specimen_bytes(bytes, THUMB_EDGE, None)?;
    let thumb = encode_specimen_thumb(&specimen)?;
    Some(MediaProbe {
        width: 0,
        height: 0,
        duration_ms: None,
        palettes: Vec::new(),
        thumb: Some(thumb),
        phash: None,
    })
}

/// Renders a studio-lit 3D preview thumbnail for a `.glb`/`.gltf`/`.obj`/`.fbx`/`.stl` file.
/// Leaves `width`/`height` at `0` and `phash` at `None` (matching [`probe_font_file`]) so 3D
/// assets do not pollute image resolution filters or perceptual-duplicate clusters while still
/// getting crisp studio thumbnails on import/upload.
pub fn probe_model3d_file(path: &Path) -> Option<MediaProbe> {
    let preview = crate::model3d::render_model_preview_image_file(path, THUMB_EDGE)?;
    let thumb = encode_specimen_thumb(&preview)?;
    Some(MediaProbe {
        width: 0,
        height: 0,
        duration_ms: None,
        palettes: Vec::new(),
        thumb: Some(thumb),
        phash: None,
    })
}

/// Like [`probe_model3d_file`], but disables external sibling buffer resolution (`base_dir = None`)
/// and takes an explicit `ext_hint`. Use for untrusted or shared staging paths (such as
/// `uploads/staging/*.partial`) so a staged `.gltf` can never read sibling files from staging.
pub fn probe_model3d_isolated_file(path: &Path, ext_hint: &str) -> Option<MediaProbe> {
    let rendered = crate::model3d::render_model_preview_isolated_file(
        path,
        Some(ext_hint),
        THUMB_EDGE,
        crate::model3d::CameraView::default(),
    )?;
    let thumb = encode_specimen_thumb(&rendered.image)?;
    Some(MediaProbe {
        width: 0,
        height: 0,
        duration_ms: None,
        palettes: Vec::new(),
        thumb: Some(thumb),
        phash: None,
    })
}

/// Renders a studio-lit 3D preview thumbnail from in-memory 3D model bytes.
pub fn probe_model3d_bytes(bytes: &[u8], ext_hint: Option<&str>) -> Option<MediaProbe> {
    let rendered = crate::model3d::render_model_preview_bytes(
        bytes,
        ext_hint,
        THUMB_EDGE,
        crate::model3d::CameraView::default(),
    )?;
    let thumb = encode_specimen_thumb(&rendered.image)?;
    Some(MediaProbe {
        width: 0,
        height: 0,
        duration_ms: None,
        palettes: Vec::new(),
        thumb: Some(thumb),
        phash: None,
    })
}

fn encode_specimen_thumb(specimen: &DynamicImage) -> Option<Thumb> {
    let (mime, bytes) = crate::decode::encode_thumbnail_webp_or_png(specimen).ok()?;
    let ext = if mime == "image/webp" { "webp" } else { "png" };
    Some(Thumb { ext, bytes })
}

/// Reads a video's size and length with `ffprobe` and renders a JPEG poster from a frame a
/// little into the clip (the very first one is often black). `None` when the tools are missing
/// or the file is not a readable video, so the caller can still keep the file.
pub fn probe_video(pipeline: &FfmpegVideoPipeline, path: &Path) -> Option<MediaProbe> {
    let probe = match pipeline.probe(path) {
        Ok(probe) => probe,
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "video probe unavailable");
            return None;
        }
    };
    // Capped so long clips still seek fast; falls back to the first frame when that seek fails.
    let at = (probe.duration_ms as f64 / 1_000.0 * 0.1).min(3.0);
    let frame = pipeline
        .extract_scrub_frame(path, at, THUMB_EDGE)
        .ok()
        .or_else(|| {
            (at > 0.0)
                .then(|| pipeline.extract_scrub_frame(path, 0.0, THUMB_EDGE).ok())
                .flatten()
        });
    let (palettes, thumb) = frame
        .and_then(|f| image::RgbaImage::from_raw(f.width, f.height, f.rgba))
        .map(|rgba| {
            let palettes = crate::palette::extract_palette_rgba(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                PALETTE_COLORS,
            );
            (palettes, encode_jpeg(&DynamicImage::ImageRgba8(rgba)))
        })
        .unwrap_or_default();
    Some(MediaProbe {
        width: probe.width,
        height: probe.height,
        duration_ms: (probe.duration_ms > 0).then_some(probe.duration_ms),
        palettes,
        thumb,
        // A poster frame says little about whether two clips are the same: videos are not
        // clustered by perceptual hash.
        phash: None,
    })
}

fn encode_jpeg(image: &DynamicImage) -> Option<Thumb> {
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()
        .map(|()| Thumb {
            ext: "jpg",
            bytes: out,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(image: &DynamicImage) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut out, image::ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    #[test]
    fn opaque_images_get_a_bounded_jpeg_thumbnail_and_a_palette() {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_fn(1200, 600, |x, _| {
            image::Rgb([u8::try_from(x % 256).unwrap(), 40, 200])
        }));
        let decoded = decode_oriented_bytes(&png(&image)).expect("decodes");
        let probe = probe_image(&decoded);
        assert_eq!((probe.width, probe.height), (1200, 600));
        assert_eq!(probe.duration_ms, None);
        assert!(!probe.palettes.is_empty());
        let thumb = probe.thumb.expect("thumbnail");
        assert_eq!(thumb.ext, "jpg");
        let small = image::load_from_memory(&thumb.bytes).expect("thumbnail decodes");
        assert_eq!(
            (small.width(), small.height()),
            (THUMB_EDGE, THUMB_EDGE / 2)
        );
    }

    #[test]
    fn images_with_alpha_get_a_lossless_webp_thumbnail() {
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            4,
            image::Rgba([10, 20, 30, 128]),
        ));
        let probe = probe_image(&decode_oriented_bytes(&png(&image)).expect("decodes"));
        assert_eq!((probe.width, probe.height), (8, 4));
        assert_eq!(probe.thumb.expect("thumbnail").ext, "webp");
    }

    /// A photo-like test image: smooth gradients, a few soft blobs and fine texture, so the
    /// hash has real structure to keep (a flat or striped image would agree trivially).
    fn photo_like(width: u32, height: u32, seed: u32) -> DynamicImage {
        let blobs: Vec<(f32, f32, f32, [f32; 3])> = (0..6u32)
            .map(|i| {
                let h = (seed.wrapping_mul(2_654_435_761).wrapping_add(i * 40_503)) % 10_007;
                let fx = (h % 97) as f32 / 97.0;
                let fy = (h % 89) as f32 / 89.0;
                let r = 0.08 + (h % 31) as f32 / 150.0;
                let c = [
                    (h % 255) as f32,
                    ((h / 7) % 255) as f32,
                    ((h / 13) % 255) as f32,
                ];
                (fx, fy, r, c)
            })
            .collect();
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |x, y| {
            let (u, v) = (x as f32 / width as f32, y as f32 / height as f32);
            let mut px = [60.0 + 120.0 * u, 40.0 + 150.0 * v, 200.0 - 120.0 * u * v];
            for (bx, by, r, c) in &blobs {
                let d = ((u - bx).powi(2) + (v - by).powi(2)).sqrt();
                let w = (1.0 - d / r).clamp(0.0, 1.0);
                for k in 0..3 {
                    px[k] = px[k] * (1.0 - w) + c[k] * w;
                }
            }
            let grain = ((x.wrapping_mul(7_919) ^ y.wrapping_mul(104_729)) % 9) as f32 - 4.0;
            image::Rgb(px.map(|c| (c + grain).clamp(0.0, 255.0) as u8))
        }))
    }

    fn jpeg(image: &DynamicImage, quality: u8) -> Vec<u8> {
        let rgb = image.to_rgb8();
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
            .encode(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode jpeg");
        out
    }

    #[test]
    fn ingest_and_thumbnail_backfill_hash_an_item_within_the_strict_radius() {
        use crate::hash::{NEAR_DUPLICATE_STRICT, hamming_distance};
        // Includes images smaller than the thumbnail edge (upscaled into it on both paths).
        for (seed, (w, h)) in [
            (1u32, (2400u32, 1600u32)),
            (2, (1080, 1920)),
            (3, (4000, 3000)),
            (4, (300, 200)),
            (5, (120, 480)),
        ] {
            let original = photo_like(w, h, seed);
            // Ingest: the full decode of the original is probed.
            let decoded = decode_oriented_bytes(&png(&original)).expect("decodes");
            let probe = probe_image(&decoded);
            let ingest = probe.phash.expect("ingest computes a pHash");
            assert_eq!(
                item_phash(&decoded),
                Some(ingest),
                "probe and item_phash agree"
            );
            // Backfill: the stored thumbnail is read back from disk and hashed.
            let thumb = probe.thumb.expect("thumbnail");
            let dir = tempfile::tempdir().expect("dir");
            let path = dir.path().join(format!("t_thumbnail.{}", thumb.ext));
            std::fs::write(&path, &thumb.bytes).expect("write thumb");
            let backfill = item_phash_file(&path).expect("backfill hashes the thumbnail");
            let d = hamming_distance(ingest, backfill);
            assert!(
                d <= NEAR_DUPLICATE_STRICT,
                "seed {seed}: ingest vs thumbnail hash differ by {d} bits"
            );
        }
    }

    #[test]
    fn resized_recompressed_copies_stay_near_and_other_images_stay_far() {
        use crate::hash::{NEAR_DUPLICATE_BALANCED, NEAR_DUPLICATE_LOOSE, hamming_distance};
        let original = photo_like(3000, 2000, 7);
        let base = item_phash(&original).expect("hash");
        let smaller = original.resize(1200, 800, image::imageops::FilterType::Triangle);
        let recompressed = decode_oriented_bytes(&jpeg(&smaller, 40)).expect("decodes");
        let copy = item_phash(&recompressed).expect("hash");
        let d = hamming_distance(base, copy);
        assert!(
            d <= NEAR_DUPLICATE_BALANCED,
            "resized + q40 copy differs by {d} bits"
        );
        for seed in [11u32, 12, 13] {
            let other = item_phash(&photo_like(3000, 2000, seed)).expect("hash");
            let far = hamming_distance(base, other);
            assert!(
                far > NEAR_DUPLICATE_LOOSE,
                "unrelated image {seed} only {far} bits away"
            );
        }
    }

    #[test]
    fn phash_file_rejects_missing_and_undecodable_files() {
        let dir = tempfile::tempdir().expect("dir");
        assert!(item_phash_file(&dir.path().join("missing.jpg")).is_none());
        let junk = dir.path().join("junk.jpg");
        std::fs::write(&junk, b"not an image").expect("write");
        assert!(item_phash_file(&junk).is_none());
        assert!(
            item_phash_file(dir.path()).is_none(),
            "a directory is not an image"
        );
    }

    #[test]
    fn undecodable_bytes_are_not_an_image() {
        assert!(decode_oriented_bytes(b"not an image").is_none());
    }

    #[test]
    fn video_probe_degrades_gracefully_without_ffmpeg() {
        let dir = tempfile::tempdir().expect("dir");
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"not really a video").expect("write");
        let missing = FfmpegVideoPipeline::with_programs(
            "/nonexistent/suzaku-ffprobe",
            "/nonexistent/suzaku-ffmpeg",
        );
        assert!(probe_video(&missing, &clip).is_none());
        // With real tools installed, garbage is rejected without failing the caller either.
        assert!(probe_video(&FfmpegVideoPipeline::new(), &clip).is_none());
    }

    #[test]
    fn probes_heic_avif_and_font_files_end_to_end() {
        use crate::decode::{DefaultImageDecoder, ImageDecoder as _};

        let dir = tempfile::tempdir().expect("dir");

        // 1. Real HEIC fixture -> dimensions, palette, pHash, thumbnail, and DefaultImageDecoder.
        let heic_path = dir.path().join("photo.heic");
        std::fs::write(
            &heic_path,
            include_bytes!("../../phoenixd/tests/fixtures/gradient.heic"),
        )
        .expect("write heic");
        let heic_probe = probe_image_file(&heic_path).expect("probe heic");
        assert!(heic_probe.width > 0 && heic_probe.height > 0);
        assert!(!heic_probe.palettes.is_empty());
        assert!(heic_probe.thumb.is_some());
        assert!(heic_probe.phash.is_some());
        assert_eq!(item_phash_file(&heic_path), heic_probe.phash);
        let decoded_heic = DefaultImageDecoder
            .decode_resized(&heic_path, 64)
            .expect("decode heic");
        assert!(decoded_heic.width > 0 && decoded_heic.width <= 64);

        // 2. Synthetic AVIF -> dimensions, palette, pHash, thumbnail, and DefaultImageDecoder.
        let avif_path = dir.path().join("banner.avif");
        let rgb: Vec<u8> = (0..64 * 48)
            .flat_map(|i| [(i % 255) as u8, ((i / 64) * 5) as u8, 190])
            .collect();
        let avif_bytes = heifer::encode_rgb8(
            64,
            48,
            &rgb,
            &heifer::EncodeOptions::new()
                .with_codec(heifer::EncodeCodec::Av1)
                .with_quality(85),
        )
        .expect("encode avif");
        std::fs::write(&avif_path, &avif_bytes).expect("write avif");
        let avif_probe = probe_image_file(&avif_path).expect("probe avif");
        assert_eq!((avif_probe.width, avif_probe.height), (64, 48));
        assert!(!avif_probe.palettes.is_empty());
        assert!(avif_probe.thumb.is_some());
        assert!(avif_probe.phash.is_some());
        assert_eq!(item_phash_file(&avif_path), avif_probe.phash);
        let decoded_avif = DefaultImageDecoder
            .decode_file(&avif_path)
            .expect("decode avif");
        assert_eq!((decoded_avif.width, decoded_avif.height), (64, 48));

        // 3. Synthetic TTF font -> specimen thumbnail with zero image dimensions / no pHash.
        let font_path = dir.path().join("suzaku.ttf");
        std::fs::write(
            &font_path,
            crate::font::tests::synthetic_ttf("Suzaku Sans", "Regular"),
        )
        .expect("write ttf");
        let font_probe = probe_font_file(&font_path).expect("probe font");
        assert_eq!((font_probe.width, font_probe.height), (0, 0));
        assert!(font_probe.phash.is_none());
        let thumb = font_probe.thumb.expect("font specimen thumb");
        let thumb_img = image::load_from_memory(&thumb.bytes).expect("decode font thumb");
        assert_eq!((thumb_img.width(), thumb_img.height()), (THUMB_EDGE, 384));
        let decoded_font = DefaultImageDecoder
            .decode_resized(&font_path, 256)
            .expect("decode font");
        assert_eq!((decoded_font.width, decoded_font.height), (256, 192));
    }

    #[test]
    fn probes_camera_raw_files_end_to_end() {
        use crate::decode::{DefaultImageDecoder, ImageDecoder as _};

        let dir = tempfile::tempdir().expect("dir");
        let fixtures: [(&str, Vec<u8>, (u32, u32)); 4] = [
            (
                "landscape.dng",
                crate::raw::tests::synthetic_tiff_raw_with_subifd(80, 60, None),
                (80, 60),
            ),
            (
                "canon.cr2",
                crate::raw::tests::synthetic_cr2(64, 48),
                (64, 48),
            ),
            (
                "fuji.raf",
                crate::raw::tests::synthetic_raf(96, 64),
                (96, 64),
            ),
            (
                "portrait.cr3",
                crate::raw::tests::synthetic_cr3(80, 40, Some(6)),
                (40, 80),
            ),
        ];

        for (name, bytes, expected_dims) in fixtures {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).expect("write raw");
            let probe = probe_image_file(&path).unwrap_or_else(|| panic!("probe {name}"));
            assert_eq!((probe.width, probe.height), expected_dims, "{name}");
            assert!(!probe.palettes.is_empty(), "{name} palette");
            assert!(probe.thumb.is_some(), "{name} thumb");
            assert!(probe.phash.is_some(), "{name} phash");
            assert_eq!(item_phash_file(&path), probe.phash, "{name} phash backfill");

            let decoded = DefaultImageDecoder
                .decode_file(&path)
                .unwrap_or_else(|e| panic!("decode {name}: {e}"));
            assert_eq!((decoded.width, decoded.height), expected_dims, "{name}");

            let resized = DefaultImageDecoder
                .decode_resized(&path, 32)
                .unwrap_or_else(|e| panic!("resize {name}: {e}"));
            assert!(resized.width <= 32 && resized.height <= 32, "{name}");
            assert!(resized.width.max(resized.height) == 32, "{name}");
        }
    }

    #[test]
    fn probes_3d_models_end_to_end() {
        use crate::decode::{DefaultImageDecoder, ImageDecoder as _};

        let dir = tempfile::tempdir().expect("dir");
        let fixtures: [(&str, Vec<u8>); 5] = [
            ("cube.obj", crate::model3d::tests::synthetic_obj_cube()),
            ("tetra.stl", crate::model3d::tests::synthetic_stl_binary()),
            ("tetra.glb", crate::model3d::tests::synthetic_glb()),
            (
                "tetra.gltf",
                crate::model3d::tests::synthetic_gltf_embedded(),
            ),
            (
                "tetra.fbx",
                crate::model3d::tests::synthetic_fbx_binary(7400, true),
            ),
        ];

        for (name, bytes) in fixtures {
            let path = dir.path().join(name);
            std::fs::write(&path, &bytes).expect("write 3d model");
            let probe = probe_model3d_file(&path).unwrap_or_else(|| panic!("probe {name}"));
            assert_eq!((probe.width, probe.height), (0, 0), "{name}");
            assert!(probe.phash.is_none(), "{name}");
            assert!(probe.palettes.is_empty(), "{name}");
            let thumb = probe.thumb.expect("3d thumb");
            let img = image::load_from_memory(&thumb.bytes).expect("decode 3d thumb");
            assert_eq!((img.width(), img.height()), (THUMB_EDGE, 384), "{name}");

            let decoded = DefaultImageDecoder
                .decode_resized(&path, 256)
                .unwrap_or_else(|e| panic!("decode {name}: {e}"));
            assert_eq!((decoded.width, decoded.height), (256, 192), "{name}");
        }
    }
}
