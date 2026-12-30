//! Image decoding, EXIF orientation normalization, and resize helpers.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use image::codecs::gif::GifDecoder;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    AnimationDecoder, ExtendedColorType, ImageDecoder as _, ImageEncoder, ImageFormat, ImageReader,
};
use phoenix_core::{PhoenixError, Result};

/// One decoded frame of an animated image (GIF, APNG, or animated WebP).
#[derive(Debug, Clone)]
pub struct AnimatedFrame {
    pub image: DecodedImage,
    /// Frame display duration in milliseconds (normalized to at least 20 ms).
    pub delay_ms: u32,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// Tightly-packed `RGBA8` pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

pub trait ImageDecoder: Send + Sync {
    fn decode_file(&self, path: &Path) -> Result<DecodedImage>;
    fn decode_resized(&self, path: &Path, max_edge: u32) -> Result<DecodedImage>;
}

pub struct DefaultImageDecoder;

impl ImageDecoder for DefaultImageDecoder {
    fn decode_file(&self, path: &Path) -> Result<DecodedImage> {
        let is_svg = crate::svg::is_svg_path(path);
        let is_psd = crate::psd::is_psd_path(path);
        let is_heif = crate::heif::is_heif_or_avif_path(path);
        let is_raw = crate::raw::is_raw_path(path);
        let is_font = crate::font::is_font_path(path);
        let is_model3d = crate::model3d::is_model3d_path(path);
        if is_svg
            && let Some(decoded) =
                crate::svg::decode_svg_file(path, 0, crate::svg::DEFAULT_SVG_MAX_EDGE)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if is_psd
            && let Some(decoded) =
                crate::psd::decode_psd_file(path, crate::psd::DEFAULT_PSD_MAX_EDGE)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if is_heif && let Some(decoded) = crate::heif::decode_heif_or_avif_file(path) {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if is_raw && let Some(decoded) = crate::raw::decode_raw_file(path, 0) {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if is_font
            && let Some(decoded) = crate::font::render_font_specimen_file(
                path,
                crate::font::DEFAULT_FONT_MAX_EDGE,
                None,
            )
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if is_model3d
            && let Some(decoded) = crate::model3d::render_model_preview_image_file(
                path,
                crate::model3d::DEFAULT_MODEL3D_MAX_EDGE,
            )
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        let reader = ImageReader::open(path)
            .map_err(|err| {
                PhoenixError::InvalidInput(format!("cannot open {}: {err}", path.display()))
            })?
            .with_guessed_format()
            .map_err(|err| {
                PhoenixError::InvalidInput(format!("cannot sniff {}: {err}", path.display()))
            })?;
        let decoder = match reader.into_decoder() {
            Ok(decoder) => decoder,
            Err(err) => {
                if !is_svg
                    && let Some(decoded) =
                        crate::svg::decode_svg_file(path, 0, crate::svg::DEFAULT_SVG_MAX_EDGE)
                {
                    return Ok(into_decoded(decoded.to_rgba8()));
                }
                if !is_psd
                    && let Some(decoded) =
                        crate::psd::decode_psd_file(path, crate::psd::DEFAULT_PSD_MAX_EDGE)
                {
                    return Ok(into_decoded(decoded.to_rgba8()));
                }
                if !is_heif && let Some(decoded) = crate::heif::decode_heif_or_avif_file(path) {
                    return Ok(into_decoded(decoded.to_rgba8()));
                }
                if !is_raw && let Some(decoded) = crate::raw::decode_raw_file(path, 0) {
                    return Ok(into_decoded(decoded.to_rgba8()));
                }
                if !is_font
                    && let Some(decoded) = crate::font::render_font_specimen_file(
                        path,
                        crate::font::DEFAULT_FONT_MAX_EDGE,
                        None,
                    )
                {
                    return Ok(into_decoded(decoded.to_rgba8()));
                }
                return Err(PhoenixError::InvalidInput(format!(
                    "cannot decode {}: {err}",
                    path.display()
                )));
            }
        };
        let mut decoder = decoder;
        let mut limits = image::Limits::default();
        limits.reserve(decoder.total_bytes()).map_err(|err| {
            PhoenixError::InvalidInput(format!("{} exceeds decode limits: {err}", path.display()))
        })?;
        decoder.set_limits(limits).map_err(|err| {
            PhoenixError::InvalidInput(format!(
                "cannot apply decode limits to {}: {err}",
                path.display()
            ))
        })?;
        let orientation = decoder.orientation().unwrap_or_else(|err| {
            tracing::debug!(
                %err,
                path = %path.display(),
                "ignoring unreadable exif orientation"
            );
            Orientation::NoTransforms
        });
        let mut decoded = image::DynamicImage::from_decoder(decoder).map_err(|err| {
            PhoenixError::InvalidInput(format!("cannot decode {}: {err}", path.display()))
        })?;
        if !matches!(orientation, Orientation::NoTransforms) {
            decoded.apply_orientation(orientation);
        }
        Ok(into_decoded(decoded.to_rgba8()))
    }

    fn decode_resized(&self, path: &Path, max_edge: u32) -> Result<DecodedImage> {
        if max_edge == 0 {
            return Err(PhoenixError::InvalidInput(
                "max_edge must be greater than zero".into(),
            ));
        }
        if crate::svg::is_svg_path(path)
            && let Some(decoded) = crate::svg::decode_svg_file(path, 0, max_edge)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if crate::psd::is_psd_path(path)
            && let Some(decoded) = crate::psd::decode_psd_file(path, max_edge)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if crate::raw::is_raw_path(path)
            && let Some(decoded) = crate::raw::decode_raw_file(path, max_edge)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if crate::font::is_font_path(path)
            && let Some(decoded) = crate::font::render_font_specimen_file(path, max_edge, None)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        if crate::model3d::is_model3d_path(path)
            && let Some(decoded) = crate::model3d::render_model_preview_image_file(path, max_edge)
        {
            return Ok(into_decoded(decoded.to_rgba8()));
        }
        let decoded = self.decode_file(path)?;
        Ok(resize_to_fit(decoded, max_edge))
    }
}

/// Downscales `img` so its longest edge is at most `max_edge`, preserving aspect ratio.
///
/// Images already within the bound are returned untouched, so this never upscales.
pub fn resize_to_fit(img: DecodedImage, max_edge: u32) -> DecodedImage {
    let longest = img.width.max(img.height);
    if longest <= max_edge {
        return img;
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let target_w = scaled_edge(img.width, scale);
    let target_h = scaled_edge(img.height, scale);

    let buffer =
        image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(img.width, img.height, img.rgba)
            .expect("decoded RGBA buffer length matches dimensions");
    let resized = image::imageops::resize(
        &buffer,
        target_w,
        target_h,
        downscale_filter(longest, max_edge),
    );
    into_decoded(resized)
}

/// Rounds a scaled edge to at least one pixel while never exceeding `max_edge`.
fn scaled_edge(edge: u32, scale: f64) -> u32 {
    ((f64::from(edge) * scale).round() as u32).max(1)
}

/// `Triangle` keeps strong reductions free of ringing; `Lanczos3` keeps mid-range downscales
/// crisp.
fn downscale_filter(src_edge: u32, dst_edge: u32) -> FilterType {
    if src_edge >= dst_edge.saturating_mul(4) {
        FilterType::Triangle
    } else {
        FilterType::Lanczos3
    }
}

fn into_decoded(buffer: image::RgbaImage) -> DecodedImage {
    let (width, height) = buffer.dimensions();
    DecodedImage {
        width,
        height,
        rgba: buffer.into_raw(),
    }
}

/// Encodes `img` as lossless WebP, falling back to PNG when the WebP encoder rejects the frame.
///
/// Returns the MIME type alongside the encoded bytes.
pub fn encode_webp_or_png(img: &DecodedImage) -> Result<(String, Vec<u8>)> {
    let expected = img.width as usize * img.height as usize * 4;
    if img.width == 0 || img.height == 0 || img.rgba.len() != expected {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid RGBA frame: {}x{} with {} bytes",
            img.width,
            img.height,
            img.rgba.len()
        )));
    }

    let mut webp = Vec::new();
    let encoded = image::codecs::webp::WebPEncoder::new_lossless(&mut webp).write_image(
        &img.rgba,
        img.width,
        img.height,
        ExtendedColorType::Rgba8,
    );
    match encoded {
        Ok(()) => return Ok(("image/webp".into(), webp)),
        Err(err) => {
            tracing::debug!(%err, "webp encode failed, falling back to png");
        }
    }

    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&img.rgba, img.width, img.height, ExtendedColorType::Rgba8)
        .map_err(|err| PhoenixError::Storage(format!("png encode failed: {err}")))?;
    Ok(("image/png".into(), png))
}

/// Returns `true` when `img` has an alpha channel and at least one pixel with alpha `< 255`.
///
/// Images without an alpha channel (such as `ImageRgb8` / `ImageLuma8`) return `false` in O(1)
/// without scanning pixels.
pub fn has_transparent_pixels(img: &image::DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return false;
    }
    match img {
        image::DynamicImage::ImageRgba8(buf) => {
            buf.as_raw().as_chunks::<4>().0.iter().any(|px| px[3] < 255)
        }
        image::DynamicImage::ImageLumaA8(buf) => {
            buf.as_raw().as_chunks::<2>().0.iter().any(|px| px[1] < 255)
        }
        other => other
            .to_rgba8()
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] < 255),
    }
}

/// Encodes `img` as lossless WebP (`image/webp`), falling back to PNG (`image/png`) only if the
/// WebP encoder rejects the frame. Preserves alpha transparency when any pixel is non-opaque, and
/// encodes RGB8 without an unnecessary alpha plane when fully opaque.
pub fn encode_thumbnail_webp_or_png(img: &image::DynamicImage) -> Result<(&'static str, Vec<u8>)> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid image dimensions: {w}x{h}"
        )));
    }
    encode_thumbnail_webp_or_png_with_alpha(img, has_transparent_pixels(img))
}

fn encode_thumbnail_webp_or_png_with_alpha(
    img: &image::DynamicImage,
    alpha: bool,
) -> Result<(&'static str, Vec<u8>)> {
    let (w, h) = (img.width(), img.height());
    if alpha {
        let owned;
        let rgba: &[u8] = match img {
            image::DynamicImage::ImageRgba8(buf) => buf.as_raw(),
            other => {
                owned = other.to_rgba8();
                owned.as_raw()
            }
        };
        let mut webp = Vec::new();
        if image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(rgba, w, h, ExtendedColorType::Rgba8)
            .is_ok()
        {
            return Ok(("image/webp", webp));
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(rgba, w, h, ExtendedColorType::Rgba8)
            .map_err(|err| PhoenixError::Storage(format!("png encode failed: {err}")))?;
        Ok(("image/png", png))
    } else {
        let owned;
        let rgb: &[u8] = match img {
            image::DynamicImage::ImageRgb8(buf) => buf.as_raw(),
            other => {
                owned = other.to_rgb8();
                owned.as_raw()
            }
        };
        let mut webp = Vec::new();
        if image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(rgb, w, h, ExtendedColorType::Rgb8)
            .is_ok()
        {
            return Ok(("image/webp", webp));
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(rgb, w, h, ExtendedColorType::Rgb8)
            .map_err(|err| PhoenixError::Storage(format!("png encode failed: {err}")))?;
        Ok(("image/png", png))
    }
}

/// Encodes `img` for thumbnail delivery: lossless WebP (`image/webp`, PNG fallback) when any pixel
/// has alpha `< 255`, or compact JPEG (`image/jpeg`) at `jpeg_quality` when fully opaque.
pub fn encode_thumbnail_compact(
    img: &image::DynamicImage,
    jpeg_quality: u8,
) -> Result<(&'static str, Vec<u8>)> {
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid image dimensions: {w}x{h}"
        )));
    }
    if has_transparent_pixels(img) {
        return encode_thumbnail_webp_or_png_with_alpha(img, true);
    }
    let owned;
    let rgb: &[u8] = match img {
        image::DynamicImage::ImageRgb8(buf) => buf.as_raw(),
        other => {
            owned = other.to_rgb8();
            owned.as_raw()
        }
    };
    let mut jpeg = Vec::new();
    let quality = jpeg_quality.clamp(1, 100);
    if image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
        .write_image(rgb, w, h, ExtendedColorType::Rgb8)
        .is_ok()
    {
        return Ok(("image/jpeg", jpeg));
    }
    encode_thumbnail_webp_or_png_with_alpha(img, false)
}

fn normalize_frame_delay(delay: image::Delay) -> u32 {
    let (num, den) = delay.numer_denom_ms();
    let ms = (u64::from(num) / u64::from(den.max(1))) as u32;
    if ms < 20 { 100 } else { ms }
}

/// Decoded animation frames paired with a flag indicating whether extra frames were truncated
/// by `max_frames` or `max_total_bytes`.
#[derive(Debug, Clone)]
pub struct DecodedAnimation {
    pub frames: Vec<AnimatedFrame>,
    pub truncated: bool,
}

/// Default memory budget (256 MiB) for decoded uncompressed RGBA8 animation frames.
pub const DEFAULT_ANIMATION_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Maximum canvas width or height accepted when decoding animated images.
const MAX_ANIMATION_DIMENSION: u32 = 16_384;

/// Maximum single-frame decoded RGBA8 size accepted before downscaling (256 MiB).
const MAX_ANIMATION_FRAME_BYTES: u64 = 256 * 1024 * 1024;

/// Multiplier applied to [`MAX_ANIMATION_FRAME_BYTES`] for `image::Limits::max_alloc`,
/// accounting for internal canvas, disposal, and scratch buffers held simultaneously by
/// GIF/APNG/WebP decoders so in-budget canvases do not hit spurious allocation failures.
const ANIMATION_DECODER_ALLOC_MULTIPLIER: u64 = 3;

fn resized_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if max_edge == 0 || longest <= max_edge {
        return (width, height);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    (scaled_edge(width, scale), scaled_edge(height, scale))
}

fn prepare_animation_decoder<D: image::ImageDecoder>(
    decoder: &mut D,
    path: &Path,
    max_edge: u32,
    max_total_bytes: usize,
) -> Result<()> {
    prepare_animation_decoder_with_frame_cap(
        decoder,
        path,
        max_edge,
        max_total_bytes,
        MAX_ANIMATION_FRAME_BYTES,
    )
}

fn prepare_animation_decoder_with_frame_cap<D: image::ImageDecoder>(
    decoder: &mut D,
    path: &Path,
    max_edge: u32,
    max_total_bytes: usize,
    max_frame_bytes: u64,
) -> Result<()> {
    if max_total_bytes == 0 {
        return Err(PhoenixError::InvalidInput(format!(
            "animation byte budget must be greater than zero for {}",
            path.display()
        )));
    }
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(PhoenixError::InvalidInput(format!(
            "{} declares invalid animation dimensions: {width}x{height}",
            path.display()
        )));
    }
    if width > MAX_ANIMATION_DIMENSION || height > MAX_ANIMATION_DIMENSION {
        return Err(PhoenixError::InvalidInput(format!(
            "{} animation dimensions {width}x{height} exceed limit ({MAX_ANIMATION_DIMENSION}px)",
            path.display()
        )));
    }
    let raw_frame_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| {
            PhoenixError::InvalidInput(format!(
                "{} animation dimensions {width}x{height} overflow frame size",
                path.display()
            ))
        })?;
    if raw_frame_bytes > max_frame_bytes || decoder.total_bytes() > max_frame_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "{} animation canvas ({width}x{height}, {raw_frame_bytes} bytes) exceeds decode limit ({max_frame_bytes} bytes)",
            path.display()
        )));
    }
    let (out_w, out_h) = resized_dimensions(width, height, max_edge);
    let out_frame_bytes = u64::from(out_w)
        .checked_mul(u64::from(out_h))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| {
            PhoenixError::InvalidInput(format!(
                "{} resized animation dimensions {out_w}x{out_h} overflow frame size",
                path.display()
            ))
        })?;
    if out_frame_bytes > max_total_bytes as u64 {
        return Err(PhoenixError::InvalidInput(format!(
            "{} animation frame ({out_w}x{out_h}, {out_frame_bytes} bytes) exceeds byte budget ({max_total_bytes} bytes)",
            path.display()
        )));
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ANIMATION_DIMENSION);
    limits.max_image_height = Some(MAX_ANIMATION_DIMENSION);
    limits.max_alloc = Some(max_frame_bytes.saturating_mul(ANIMATION_DECODER_ALLOC_MULTIPLIER));
    decoder.set_limits(limits).map_err(|err| {
        PhoenixError::InvalidInput(format!(
            "cannot apply animation decode limits to {}: {err}",
            path.display()
        ))
    })?;
    Ok(())
}

fn resize_animation_frame(img: DecodedImage, max_edge: u32) -> DecodedImage {
    let (target_w, target_h) = resized_dimensions(img.width, img.height, max_edge);
    if target_w == img.width && target_h == img.height {
        return img;
    }
    let buffer =
        image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(img.width, img.height, img.rgba)
            .expect("decoded RGBA buffer length matches dimensions");
    // Use `FilterType::Triangle` across multi-frame animations so 240-frame clips decode 3-5x
    // faster without Lanczos3 stalls.
    let resized = image::imageops::resize(&buffer, target_w, target_h, FilterType::Triangle);
    into_decoded(resized)
}

fn collect_frames_bounded<'a>(
    mut frames: image::Frames<'a>,
    max_frames: usize,
    max_edge: u32,
    max_total_bytes: usize,
) -> Result<DecodedAnimation> {
    if max_total_bytes == 0 {
        return Err(PhoenixError::InvalidInput(
            "animation byte budget must be greater than zero".into(),
        ));
    }
    let cap = max_frames.max(1);
    let budget = max_total_bytes;
    let mut out = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;
    while out.len() < cap {
        let Some(frame_res) = frames.next() else {
            return Ok(DecodedAnimation {
                frames: out,
                truncated: false,
            });
        };
        let frame = frame_res.map_err(|err| {
            PhoenixError::InvalidInput(format!("cannot decode animation frame: {err}"))
        })?;
        let delay_ms = normalize_frame_delay(frame.delay());
        let decoded = into_decoded(frame.into_buffer());
        let image = resize_animation_frame(decoded, max_edge);
        let frame_bytes = image.rgba.len();
        if used_bytes.saturating_add(frame_bytes) > budget {
            if out.is_empty() {
                return Err(PhoenixError::InvalidInput(format!(
                    "animation frame ({frame_bytes} bytes) exceeds byte budget ({budget} bytes)"
                )));
            }
            truncated = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(frame_bytes);
        out.push(AnimatedFrame { image, delay_ms });
    }
    if !truncated && out.len() >= cap && frames.next().is_some() {
        truncated = true;
    }
    Ok(DecodedAnimation {
        frames: out,
        truncated,
    })
}

/// Decodes up to `max_frames` frames (bounded by `max_total_bytes` of RGBA8 pixel buffers) from
/// an animated GIF, APNG, or WebP file using a single buffered file handle, reporting whether
/// additional frames were truncated.
pub fn decode_animation_stream(
    path: &Path,
    max_frames: usize,
    max_edge: u32,
    max_total_bytes: usize,
) -> Result<DecodedAnimation> {
    use std::io::{Seek, SeekFrom};
    if max_total_bytes == 0 {
        return Err(PhoenixError::InvalidInput(format!(
            "animation byte budget must be greater than zero for {}",
            path.display()
        )));
    }
    let file = File::open(path).map_err(|err| {
        PhoenixError::InvalidInput(format!("cannot open {}: {err}", path.display()))
    })?;
    let reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(|err| {
            PhoenixError::InvalidInput(format!("cannot sniff {}: {err}", path.display()))
        })?;
    let format = reader.format();
    let mut buf = reader.into_inner();
    buf.seek(SeekFrom::Start(0)).map_err(|err| {
        PhoenixError::InvalidInput(format!("cannot rewind {}: {err}", path.display()))
    })?;

    match format {
        Some(ImageFormat::Gif) => {
            let mut decoder = GifDecoder::new(buf).map_err(|err| {
                PhoenixError::InvalidInput(format!("cannot decode gif {}: {err}", path.display()))
            })?;
            prepare_animation_decoder(&mut decoder, path, max_edge, max_total_bytes)?;
            let anim = collect_frames_bounded(
                decoder.into_frames(),
                max_frames,
                max_edge,
                max_total_bytes,
            )?;
            if !anim.frames.is_empty() {
                return Ok(anim);
            }
        }
        Some(ImageFormat::WebP) => {
            let mut decoder = WebPDecoder::new(buf).map_err(|err| {
                PhoenixError::InvalidInput(format!("cannot decode webp {}: {err}", path.display()))
            })?;
            if decoder.has_animation() {
                prepare_animation_decoder(&mut decoder, path, max_edge, max_total_bytes)?;
                let anim = collect_frames_bounded(
                    decoder.into_frames(),
                    max_frames,
                    max_edge,
                    max_total_bytes,
                )?;
                if !anim.frames.is_empty() {
                    return Ok(anim);
                }
            }
        }
        Some(ImageFormat::Png) => {
            let mut decoder = PngDecoder::new(buf).map_err(|err| {
                PhoenixError::InvalidInput(format!("cannot decode png {}: {err}", path.display()))
            })?;
            if decoder.is_apng().unwrap_or(false) {
                prepare_animation_decoder(&mut decoder, path, max_edge, max_total_bytes)?;
                let apng = decoder.apng().map_err(|err| {
                    PhoenixError::InvalidInput(format!(
                        "cannot decode apng {}: {err}",
                        path.display()
                    ))
                })?;
                let anim = collect_frames_bounded(
                    apng.into_frames(),
                    max_frames,
                    max_edge,
                    max_total_bytes,
                )?;
                if !anim.frames.is_empty() {
                    return Ok(anim);
                }
            }
        }
        _ => {}
    }

    let single = if max_edge > 0 {
        DefaultImageDecoder.decode_resized(path, max_edge)?
    } else {
        DefaultImageDecoder.decode_file(path)?
    };
    if single.rgba.len() > max_total_bytes {
        return Err(PhoenixError::InvalidInput(format!(
            "{} frame ({} bytes) exceeds byte budget ({max_total_bytes} bytes)",
            path.display(),
            single.rgba.len()
        )));
    }
    Ok(DecodedAnimation {
        frames: vec![AnimatedFrame {
            image: single,
            delay_ms: 100,
        }],
        truncated: false,
    })
}

/// Decodes up to `max_frames` frames from an animated GIF, APNG, or WebP file, resizing each
/// frame to fit within `max_edge` (when non-zero). Static images return a single 100 ms frame.
#[cfg(test)]
pub(crate) fn decode_animation_frames(
    path: &Path,
    max_frames: usize,
    max_edge: u32,
) -> Result<Vec<AnimatedFrame>> {
    decode_animation_stream(path, max_frames, max_edge, DEFAULT_ANIMATION_MAX_BYTES)
        .map(|anim| anim.frames)
}

/// Estimates the page count of a PDF file by scanning its header and `/Type /Page` or `/Count`
/// entries (bounded to the first 4 MiB). Returns `None` for non-PDF files or unreadable inputs.
pub fn inspect_pdf_page_count(path: &Path) -> Option<usize> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(4 * 1024 * 1024).read_to_end(&mut buf).ok()?;
    inspect_pdf_page_count_bytes(&buf)
}

fn inspect_pdf_page_count_bytes(data: &[u8]) -> Option<usize> {
    if !data.starts_with(b"%PDF-") {
        return None;
    }
    let text = String::from_utf8_lossy(data);
    // Count `/Type /Page` (not followed by `s` as in `/Pages`).
    let mut page_objs = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 5 < bytes.len() {
        if &bytes[i..i + 5] == b"/Type" {
            let mut j = i + 5;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j + 5 <= bytes.len() && &bytes[j..j + 5] == b"/Page" {
                let next = bytes.get(j + 5).copied();
                if next != Some(b's') && !next.is_some_and(|b| b.is_ascii_alphabetic()) {
                    page_objs += 1;
                }
                i = j + 5;
                continue;
            }
        }
        i += 1;
    }
    if page_objs > 0 {
        return Some(page_objs);
    }
    // Fallback for compressed object streams: look for `/Count <N>` in the page tree root.
    let mut best_count = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("/Count") {
        let mut j = pos + rel + 6;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > start
            && let Ok(n) = text[start..j].parse::<usize>()
            && n > best_count
        {
            best_count = n;
        }
        pos = j.max(pos + rel + 6);
    }
    (best_count > 0).then_some(best_count)
}

struct ScopedPdfWorkDir(tempfile::TempDir);

impl ScopedPdfWorkDir {
    fn create() -> Option<Self> {
        tempfile::Builder::new()
            .prefix("suzaku-pdf-")
            .tempdir()
            .ok()
            .map(Self)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

fn run_pdf_command(mut cmd: std::process::Command, timeout: std::time::Duration) -> bool {
    use std::process::Stdio;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Rasterizes 1-based `page` of a PDF file into an RGBA8 [`DecodedImage`] bounded by `max_edge`,
/// enforcing `timeout` and `CREATE_NO_WINDOW` on Windows, with native macOS (CoreGraphics /
/// PDFKit) and Windows (`Windows.Data.Pdf.PdfDocument`) fallbacks when `pdftoppm` is absent.
pub fn render_pdf_page_image(
    path: &Path,
    page: usize,
    max_edge: u32,
    timeout: std::time::Duration,
) -> Option<DecodedImage> {
    if page == 0 || !path.is_file() {
        return None;
    }
    let edge = max_edge.max(256);
    let work = ScopedPdfWorkDir::create()?;
    let png_path = work.path().join("page.png");
    let page_str = page.to_string();
    let prefix = work.path().join("page");

    let mut pdftoppm = std::process::Command::new("pdftoppm");
    pdftoppm
        .args([
            "-png",
            "-r",
            "144",
            "-singlefile",
            "-f",
            &page_str,
            "-l",
            &page_str,
        ])
        .arg(path)
        .arg(&prefix);
    let mut rendered = run_pdf_command(pdftoppm, timeout) && png_path.is_file();

    #[cfg(target_os = "macos")]
    if !rendered {
        if page == 1 {
            let mut sips = std::process::Command::new("/usr/bin/sips");
            sips.args(["-s", "format", "png", "-Z", &edge.to_string()])
                .arg(path)
                .arg("--out")
                .arg(&png_path);
            rendered = run_pdf_command(sips, timeout) && png_path.is_file();
        }
        if !rendered {
            let script = r#"
import AppKit
import Foundation
import PDFKit
let args = CommandLine.arguments
guard args.count >= 5,
      let pageIdx = Int(args[2]), pageIdx >= 1,
      let maxEdge = Double(args[4]),
      let doc = PDFDocument(url: URL(fileURLWithPath: args[1])),
      let page = doc.page(at: pageIdx - 1) else { exit(1) }
let box = page.bounds(for: .mediaBox)
let longest = max(Double(box.width), Double(box.height), 1.0)
let scale = min(maxEdge / longest, 3.0)
let size = NSSize(width: max(1.0, Double(box.width) * scale), height: max(1.0, Double(box.height) * scale))
let img = page.thumbnail(of: size, for: .mediaBox)
guard let tiff = img.tiffRepresentation,
      let rep = NSBitmapImageRep(data: tiff),
      let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
try png.write(to: URL(fileURLWithPath: args[3]))
"#;
            let mut swift = std::process::Command::new("/usr/bin/swift");
            swift
                .arg("-e")
                .arg(script)
                .arg(path)
                .arg(&page_str)
                .arg(&png_path)
                .arg(edge.to_string());
            rendered = run_pdf_command(swift, timeout) && png_path.is_file();
        }
    }

    #[cfg(not(target_os = "macos"))]
    if !rendered {
        let mut mutool = std::process::Command::new("mutool");
        mutool
            .arg("draw")
            .arg("-o")
            .arg(&png_path)
            .args(["-r", "144"])
            .arg(path)
            .arg(&page_str);
        rendered = run_pdf_command(mutool, timeout) && png_path.is_file();
        #[cfg(windows)]
        if !rendered {
            let ps_script = r#"
param([string]$PdfPath, [int]$PageNum, [string]$OutPng, [int]$MaxEdge)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$asTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' })[0]
function Await($op, [Type]$t) { $task = $asTask.MakeGenericMethod($t).Invoke($null, @($op)); $task.Wait(); return $task.Result }
$null = [Windows.Storage.StorageFile,Windows.Storage,ContentType=WindowsRuntime]
$null = [Windows.Data.Pdf.PdfDocument,Windows.Data.Pdf,ContentType=WindowsRuntime]
$null = [Windows.Storage.Streams.InMemoryRandomAccessStream,Windows.Storage.Streams,ContentType=WindowsRuntime]
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($PdfPath)) ([Windows.Storage.StorageFile])
$doc = Await ([Windows.Data.Pdf.PdfDocument]::LoadFromFileAsync($file)) ([Windows.Data.Pdf.PdfDocument])
if ($PageNum -lt 1 -or $PageNum -gt $doc.PageCount) { exit 1 }
$page = $doc.GetPage([uint32]($PageNum - 1))
$opts = New-Object Windows.Data.Pdf.PdfPageRenderOptions
$longest = [Math]::Max($page.Size.Width, $page.Size.Height)
if ($longest -gt 0) {
  $scale = $MaxEdge / $longest
  $opts.DestinationWidth = [uint32][Math]::Max(1, [Math]::Round($page.Size.Width * $scale))
  $opts.DestinationHeight = [uint32][Math]::Max(1, [Math]::Round($page.Size.Height * $scale))
}
$stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
$actionTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncAction' })[0]
$actionTask.Invoke($null, @($page.RenderToStreamAsync($stream, $opts))).Wait()
$netStream = [System.IO.WindowsRuntimeStreamExtensions]::AsStreamForRead($stream)
$outFile = [System.IO.File]::Create($OutPng)
$netStream.Seek(0, [System.IO.SeekOrigin]::Begin) | Out-Null
$netStream.CopyTo($outFile)
$outFile.Dispose(); $netStream.Dispose(); $stream.Dispose(); $page.Dispose()
"#;
            let script_path = work.path().join("render_pdf.ps1");
            if std::fs::write(&script_path, ps_script).is_ok() {
                let mut ps = std::process::Command::new("powershell.exe");
                ps.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script_path)
                .arg(path)
                .arg(&page_str)
                .arg(&png_path)
                .arg(edge.to_string());
                rendered = run_pdf_command(ps, timeout) && png_path.is_file();
            }
        }
    }

    if !rendered {
        return None;
    }
    DefaultImageDecoder.decode_resized(&png_path, edge).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::webp::WebPEncoder;
    use std::path::PathBuf;

    fn gradient_png(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
        let path = dir.join(name);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 255 / width.max(1)) as u8,
                    (y * 255 / height.max(1)) as u8,
                    ((x + y) % 256) as u8,
                    255,
                ]);
            }
        }
        let file = std::fs::File::create(&path).expect("create png");
        PngEncoder::new(file)
            .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
            .expect("encode png");
        path
    }

    #[test]
    fn decodes_png_and_jpeg_to_rgba8() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png = gradient_png(dir.path(), "gradient.png", 64, 32);
        let decoded = DefaultImageDecoder.decode_file(&png).expect("decode png");
        assert_eq!((decoded.width, decoded.height), (64, 32));
        assert_eq!(decoded.rgba.len(), 64 * 32 * 4);
        assert_eq!(&decoded.rgba[..4], &[0, 0, 0, 255]);

        let jpeg = dir.path().join("gradient.jpg");
        let mut rgb = Vec::with_capacity(64 * 32 * 3);
        for pixel in decoded.rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
        }
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 80)
            .write_image(&rgb, 64, 32, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        std::fs::write(&jpeg, &jpeg_bytes).expect("write jpeg");
        let from_jpeg = DefaultImageDecoder.decode_file(&jpeg).expect("decode jpeg");
        assert_eq!((from_jpeg.width, from_jpeg.height), (64, 32));
        assert_eq!(from_jpeg.rgba.len(), 64 * 32 * 4);
    }

    /// Prepends an EXIF `APP1` segment carrying just an orientation tag.
    fn inject_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&34_u16.to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(b"II");
        app1.extend_from_slice(&42_u16.to_le_bytes());
        app1.extend_from_slice(&8_u32.to_le_bytes());
        app1.extend_from_slice(&1_u16.to_le_bytes());
        app1.extend_from_slice(&0x0112_u16.to_le_bytes());
        app1.extend_from_slice(&3_u16.to_le_bytes());
        app1.extend_from_slice(&1_u32.to_le_bytes());
        app1.extend_from_slice(&u32::from(orientation).to_le_bytes());
        app1.extend_from_slice(&0_u32.to_le_bytes());

        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn gradient_jpeg(dir: &Path, width: u32, height: u32) -> Vec<u8> {
        let png = gradient_png(dir, "orientation-source.png", width, height);
        let decoded = DefaultImageDecoder.decode_file(&png).expect("decode png");
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for pixel in decoded.rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90)
            .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        jpeg
    }

    #[test]
    fn applies_exif_orientation_before_resizing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let landscape = gradient_jpeg(dir.path(), 64, 32);

        let straight = DefaultImageDecoder.decode_file(&dir.path().join("orientation-source.png"));
        assert_eq!(
            straight.map(|img| (img.width, img.height)).expect("png"),
            (64, 32)
        );

        let rotated_path = dir.path().join("rotated.jpg");
        std::fs::write(&rotated_path, inject_exif_orientation(&landscape, 6))
            .expect("write rotated");
        let rotated = DefaultImageDecoder
            .decode_file(&rotated_path)
            .expect("decode rotated");
        assert_eq!((rotated.width, rotated.height), (32, 64));

        let resized = DefaultImageDecoder
            .decode_resized(&rotated_path, 32)
            .expect("resize rotated");
        assert_eq!((resized.width, resized.height), (16, 32));
        assert_eq!(resized.rgba.len(), 16 * 32 * 4);
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// A PNG signature plus an IHDR declaring `width`x`height` 8-bit RGBA, so dimension and
    /// allocation checks run without materializing pixels.
    fn png_header_only(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13_u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&ihdr);
        let mut crc_input = b"IHDR".to_vec();
        crc_input.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        png.extend_from_slice(&0_u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&crc32(b"IDAT").to_be_bytes());
        png.extend_from_slice(&0_u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&crc32(b"IEND").to_be_bytes());
        png
    }

    #[test]
    fn rejects_images_above_the_default_allocation_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let huge = dir.path().join("huge.png");
        // 60000 x 60000 RGBA is ~13.4 GiB, well past the 512 MiB default limit.
        std::fs::write(&huge, png_header_only(60_000, 60_000)).expect("write header");
        let err = DefaultImageDecoder
            .decode_file(&huge)
            .expect_err("oversized image must be rejected");
        assert!(
            err.to_string().contains("Memory limit exceeded"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn decodes_webp_and_gif_inputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = gradient_png(dir.path(), "source.png", 24, 16);
        let decoded = DefaultImageDecoder
            .decode_file(&source)
            .expect("decode png");

        let mut webp = Vec::new();
        WebPEncoder::new_lossless(&mut webp)
            .write_image(
                &decoded.rgba,
                decoded.width,
                decoded.height,
                ExtendedColorType::Rgba8,
            )
            .expect("encode webp");
        let webp_path = dir.path().join("frame.webp");
        std::fs::write(&webp_path, &webp).expect("write webp");
        let from_webp = DefaultImageDecoder
            .decode_file(&webp_path)
            .expect("decode webp");
        assert_eq!((from_webp.width, from_webp.height), (24, 16));
        assert_eq!(from_webp.rgba, decoded.rgba);

        let gif_path = dir.path().join("frame.gif");
        let buffer = image::RgbaImage::from_raw(decoded.width, decoded.height, decoded.rgba)
            .expect("rgba buffer");
        let gif_file = std::fs::File::create(&gif_path).expect("create gif");
        GifEncoder::new(gif_file)
            .encode_frame(image::Frame::new(buffer))
            .expect("encode gif");
        let from_gif = DefaultImageDecoder
            .decode_file(&gif_path)
            .expect("decode gif");
        assert_eq!((from_gif.width, from_gif.height), (24, 16));
        assert_eq!(from_gif.rgba.len(), 24 * 16 * 4);
    }

    #[test]
    fn decodes_multi_frame_gif_animation_and_normalizes_delays() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gif_path = dir.path().join("anim.gif");
        let f1 = image::RgbaImage::from_pixel(16, 12, image::Rgba([255, 0, 0, 255]));
        let f2 = image::RgbaImage::from_pixel(16, 12, image::Rgba([0, 0, 255, 255]));
        {
            let file = std::fs::File::create(&gif_path).expect("create anim gif");
            let mut enc = GifEncoder::new(file);
            enc.encode_frame(image::Frame::from_parts(
                f1,
                0,
                0,
                image::Delay::from_numer_denom_ms(0, 1),
            ))
            .expect("frame 1");
            enc.encode_frame(image::Frame::from_parts(
                f2,
                0,
                0,
                image::Delay::from_numer_denom_ms(120, 1),
            ))
            .expect("frame 2");
        }
        let frames = decode_animation_frames(&gif_path, 60, 0).expect("decode anim");
        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].image.width, frames[0].image.height), (16, 12));
        // 0 ms delay is normalized to 100 ms.
        assert_eq!(frames[0].delay_ms, 100);
        assert_eq!(frames[1].delay_ms, 120);
    }

    #[test]
    fn inspects_pdf_page_count_from_page_objects_and_count_fallback() {
        let sample = b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 3 >> endobj\n\
            2 0 obj << /Type /Page >> endobj\n\
            3 0 obj << /Type /Page >> endobj\n\
            4 0 obj << /Type /Page >> endobj\n";
        assert_eq!(inspect_pdf_page_count_bytes(sample), Some(3));

        let compressed = b"%PDF-1.7\n1 0 obj << /Type /Pages /Count 7 >> endobj\n";
        assert_eq!(inspect_pdf_page_count_bytes(compressed), Some(7));

        assert_eq!(inspect_pdf_page_count_bytes(b"not a pdf"), None);
    }

    #[test]
    fn decode_resized_preserves_aspect_and_never_upscales() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wide = gradient_png(dir.path(), "wide.png", 400, 200);
        let resized = DefaultImageDecoder
            .decode_resized(&wide, 100)
            .expect("resize wide");
        assert_eq!((resized.width, resized.height), (100, 50));
        assert_eq!(resized.rgba.len(), 100 * 50 * 4);

        let tall = gradient_png(dir.path(), "tall.png", 120, 480);
        let resized = DefaultImageDecoder
            .decode_resized(&tall, 120)
            .expect("resize tall");
        assert_eq!((resized.width, resized.height), (30, 120));

        let small = gradient_png(dir.path(), "small.png", 20, 10);
        let untouched = DefaultImageDecoder
            .decode_resized(&small, 256)
            .expect("no upscale");
        assert_eq!((untouched.width, untouched.height), (20, 10));

        let longest_untouched = DefaultImageDecoder
            .decode_resized(&wide, 400)
            .expect("exact bound");
        assert_eq!(
            (longest_untouched.width, longest_untouched.height),
            (400, 200)
        );

        assert!(matches!(
            DefaultImageDecoder.decode_resized(&wide, 0),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn heavy_downscale_uses_triangle_and_stays_within_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let huge = gradient_png(dir.path(), "huge.png", 1024, 768);
        let tiny = DefaultImageDecoder
            .decode_resized(&huge, 64)
            .expect("heavy downscale");
        assert_eq!((tiny.width, tiny.height), (64, 48));
        assert!(tiny.width <= 64 && tiny.height <= 64);
        assert_eq!(downscale_filter(1024, 64), FilterType::Triangle);
        assert_eq!(downscale_filter(400, 100), FilterType::Triangle);
        assert_eq!(downscale_filter(200, 100), FilterType::Lanczos3);
    }

    #[test]
    fn encodes_webp_or_png_that_decodes_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = gradient_png(dir.path(), "source.png", 32, 24);
        let decoded = DefaultImageDecoder.decode_file(&source).expect("decode");

        let (mime, bytes) = encode_webp_or_png(&decoded).expect("encode");
        assert!(mime == "image/webp" || mime == "image/png", "mime {mime}");
        let ext = if mime == "image/webp" { "webp" } else { "png" };
        let encoded_path = dir.path().join(format!("roundtrip.{ext}"));
        std::fs::write(&encoded_path, &bytes).expect("write encoded");

        let roundtrip = DefaultImageDecoder
            .decode_file(&encoded_path)
            .expect("decode encoded");
        assert_eq!((roundtrip.width, roundtrip.height), (32, 24));
        assert_eq!(roundtrip.rgba, decoded.rgba, "lossless round-trip");
    }

    #[test]
    fn rejects_malformed_frames_and_missing_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nope.png");
        assert!(matches!(
            DefaultImageDecoder.decode_file(&missing),
            Err(PhoenixError::InvalidInput(_))
        ));

        let garbage = dir.path().join("garbage.png");
        std::fs::write(&garbage, b"not an image at all").expect("write garbage");
        assert!(matches!(
            DefaultImageDecoder.decode_file(&garbage),
            Err(PhoenixError::InvalidInput(_))
        ));

        let bad = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![0; 3],
        };
        assert!(matches!(
            encode_webp_or_png(&bad),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn decode_animation_stream_reports_frame_and_memory_truncation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gif_path = dir.path().join("trunc.gif");
        {
            let file = std::fs::File::create(&gif_path).expect("create trunc gif");
            let mut enc = GifEncoder::new(file);
            for c in [0_u8, 80, 160, 240] {
                let frame = image::RgbaImage::from_pixel(32, 32, image::Rgba([c, 10, 20, 255]));
                enc.encode_frame(image::Frame::from_parts(
                    frame,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(60, 1),
                ))
                .expect("encode frame");
            }
        }
        let capped =
            decode_animation_stream(&gif_path, 2, 16, DEFAULT_ANIMATION_MAX_BYTES).expect("capped");
        assert_eq!(capped.frames.len(), 2);
        assert!(capped.truncated);
        assert_eq!(
            (capped.frames[0].image.width, capped.frames[0].image.height),
            (16, 16)
        );

        let full =
            decode_animation_stream(&gif_path, 10, 16, DEFAULT_ANIMATION_MAX_BYTES).expect("full");
        assert_eq!(full.frames.len(), 4);
        assert!(!full.truncated);

        // Tight byte budget: 16x16 RGBA8 = 1024 bytes/frame; 2048 bytes fits 2 frames and truncates.
        let mem_capped = decode_animation_stream(&gif_path, 10, 16, 2048).expect("mem capped");
        assert_eq!(mem_capped.frames.len(), 2);
        assert!(mem_capped.truncated);

        // Byte budget smaller than frame 1 must be rejected before decoding/returning a frame.
        let too_tight = decode_animation_stream(&gif_path, 10, 16, 512)
            .expect_err("frame 1 exceeding byte budget must fail");
        assert!(
            too_tight.to_string().contains("byte budget"),
            "unexpected error: {too_tight}"
        );

        // Missing or zero-page PDF render requests return None cleanly without panicking.
        assert!(
            render_pdf_page_image(
                &dir.path().join("missing.pdf"),
                1,
                800,
                std::time::Duration::from_secs(1),
            )
            .is_none()
        );
        assert!(
            render_pdf_page_image(&gif_path, 0, 800, std::time::Duration::from_secs(1),).is_none()
        );
    }

    #[test]
    fn decode_animation_stream_rejects_oversized_crafted_gif_and_apng_headers() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Crafted GIF89a header claiming a 65535x65535 canvas (~16 GiB per frame).
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&65_535_u16.to_le_bytes());
        gif.extend_from_slice(&65_535_u16.to_le_bytes());
        // Packed byte (no global color table), bg color index, pixel aspect ratio, trailer.
        gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
        let gif_path = dir.path().join("bomb.gif");
        std::fs::write(&gif_path, &gif).expect("write bomb gif");

        let gif_err = decode_animation_stream(&gif_path, 4, 256, DEFAULT_ANIMATION_MAX_BYTES)
            .expect_err("oversized GIF header must be rejected");
        assert!(
            gif_err.to_string().contains("exceed")
                || gif_err.to_string().contains("limit")
                || gif_err.to_string().contains("cannot decode gif"),
            "unexpected GIF error: {gif_err}"
        );

        // Crafted APNG header claiming 30000x30000 canvas + acTL animation control chunk.
        let mut apng = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut push_chunk = |tag: &[u8; 4], data: &[u8]| {
            apng.extend_from_slice(&(data.len() as u32).to_be_bytes());
            apng.extend_from_slice(tag);
            apng.extend_from_slice(data);
            let mut crc_in = Vec::with_capacity(4 + data.len());
            crc_in.extend_from_slice(tag);
            crc_in.extend_from_slice(data);
            apng.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        };
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&30_000_u32.to_be_bytes());
        ihdr.extend_from_slice(&30_000_u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(b"IHDR", &ihdr);
        let mut actl = Vec::new();
        actl.extend_from_slice(&2_u32.to_be_bytes()); // num_frames
        actl.extend_from_slice(&0_u32.to_be_bytes()); // num_plays
        push_chunk(b"acTL", &actl);
        push_chunk(b"IDAT", &[]);
        push_chunk(b"IEND", &[]);
        let apng_path = dir.path().join("bomb.png");
        std::fs::write(&apng_path, &apng).expect("write bomb apng");

        let apng_err = decode_animation_stream(&apng_path, 4, 256, DEFAULT_ANIMATION_MAX_BYTES)
            .expect_err("oversized APNG header must be rejected");
        assert!(
            apng_err.to_string().contains("exceed")
                || apng_err.to_string().contains("limit")
                || apng_err.to_string().contains("cannot decode"),
            "unexpected APNG error: {apng_err}"
        );
    }

    #[test]
    fn thumbnail_encoders_pick_webp_for_alpha_and_jpeg_for_opaque() {
        let opaque_rgb =
            image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(32, 16, |x, y| {
                image::Rgb([(x * 7) as u8, (y * 15) as u8, 180])
            }));
        assert!(!has_transparent_pixels(&opaque_rgb));

        let (mime_w, bytes_w) =
            encode_thumbnail_webp_or_png(&opaque_rgb).expect("encode opaque webp");
        assert_eq!(mime_w, "image/webp");
        assert_eq!(&bytes_w[0..4], b"RIFF");
        assert_eq!(&bytes_w[8..12], b"WEBP");

        let (mime_c, bytes_c) =
            encode_thumbnail_compact(&opaque_rgb, 85).expect("encode opaque compact");
        assert_eq!(mime_c, "image/jpeg");
        assert!(bytes_c.starts_with(&[0xFF, 0xD8, 0xFF]));

        // RGBA image whose alpha channel is all 255 is still detected as opaque.
        let opaque_rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            16,
            16,
            image::Rgba([40, 120, 200, 255]),
        ));
        assert!(!has_transparent_pixels(&opaque_rgba));
        let (mime_oa, _) = encode_thumbnail_compact(&opaque_rgba, 85).expect("opaque rgba");
        assert_eq!(mime_oa, "image/jpeg");

        // Transparent RGBA preserves alpha cleanly via lossless WebP.
        let mut trans = image::RgbaImage::from_pixel(16, 16, image::Rgba([220, 40, 60, 255]));
        trans.put_pixel(3, 5, image::Rgba([10, 200, 90, 128]));
        let trans_img = image::DynamicImage::ImageRgba8(trans);
        assert!(has_transparent_pixels(&trans_img));

        let (mime_t, bytes_t) =
            encode_thumbnail_compact(&trans_img, 85).expect("transparent compact");
        assert_eq!(mime_t, "image/webp");
        assert_eq!(&bytes_t[0..4], b"RIFF");
        assert_eq!(&bytes_t[8..12], b"WEBP");
        let decoded = image::load_from_memory(&bytes_t)
            .expect("decode webp")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(3, 5).0, [10, 200, 90, 128]);
        assert_eq!(decoded.get_pixel(0, 0).0, [220, 40, 60, 255]);
    }

    #[test]
    fn animation_decoder_max_alloc_allows_in_budget_canvas_and_rejects_over_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gif_path = dir.path().join("canvas.gif");
        // 128x128 RGBA8 = 65,536 bytes per frame. GIF decoders hold canvas + disposal + output
        // buffers simultaneously (~2x-3x one frame). Setting `max_frame_bytes = 96 KiB` means
        // this 64 KiB canvas is in-budget (max_alloc = 288 KiB), whereas a 1x `max_alloc` of
        // 96 KiB would fail spuriously during multi-frame decode.
        {
            let file = std::fs::File::create(&gif_path).expect("create gif");
            let mut enc = GifEncoder::new(file);
            for c in [10_u8, 120, 240] {
                let frame = image::RgbaImage::from_pixel(128, 128, image::Rgba([c, 50, 90, 255]));
                enc.encode_frame(image::Frame::from_parts(
                    frame,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(60, 1),
                ))
                .expect("encode frame");
            }
        }

        let in_budget_cap: u64 = 96 * 1024;
        let file = File::open(&gif_path).expect("open gif");
        let mut decoder = GifDecoder::new(BufReader::new(file)).expect("gif decoder");
        prepare_animation_decoder_with_frame_cap(
            &mut decoder,
            &gif_path,
            64,
            DEFAULT_ANIMATION_MAX_BYTES,
            in_budget_cap,
        )
        .expect("in-budget canvas must pass pre-check");
        let anim =
            collect_frames_bounded(decoder.into_frames(), 10, 64, DEFAULT_ANIMATION_MAX_BYTES)
                .expect("in-budget animation must decode without spurious max_alloc failure");
        assert_eq!(anim.frames.len(), 3);

        // A canvas whose single frame (64 KiB) exceeds `max_frame_bytes` (32 KiB) is rejected.
        let file = File::open(&gif_path).expect("open gif");
        let mut decoder = GifDecoder::new(BufReader::new(file)).expect("gif decoder");
        let err = prepare_animation_decoder_with_frame_cap(
            &mut decoder,
            &gif_path,
            64,
            DEFAULT_ANIMATION_MAX_BYTES,
            32 * 1024,
        )
        .expect_err("over-budget canvas must be rejected");
        assert!(
            err.to_string().contains("exceeds decode limit"),
            "unexpected error: {err}"
        );
    }
}
