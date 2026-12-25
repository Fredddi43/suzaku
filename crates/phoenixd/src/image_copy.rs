//! Read-only decoding and rendering for the companion. HEIF/AVIF item transforms are already
//! applied by `phoenix_media::heif`. Applying EXIF orientation a second time would rotate iPhone
//! shots.
use crate::api::ApiError;
use image::{DynamicImage, ImageDecoder, ImageFormat};
use phoenix_core::ItemEdit;
use phoenix_media::heif::{
    MAX_HEIF_DECODED_BYTES as MAX_DECODED, decode_heif_or_avif_file_with_meta, is_heif_or_avif_ext,
};
use std::{fs::File, io::BufReader, path::Path};

pub struct Source {
    pub pixels: DynamicImage,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
}

fn heif_path(path: &Path) -> Option<Source> {
    decode_heif_or_avif_file_with_meta(path).map(|decoded| Source {
        pixels: decoded.image,
        icc: decoded.icc,
        exif: decoded.exif,
    })
}

pub fn still_webp(path: &Path) -> Result<(), ApiError> {
    let file = File::open(path).map_err(|_| ApiError::not_found("Original missing"))?;
    let decoder = image::codecs::webp::WebPDecoder::new(BufReader::new(file))
        .map_err(|_| ApiError::bad_request("Cannot read WebP"))?;
    if decoder.has_animation() {
        return Err(ApiError::bad_request(
            "Image edits would remove the animation",
        ));
    }
    Ok(())
}

fn decode(path: &Path, ext: &str) -> Result<Source, ApiError> {
    if is_heif_or_avif_ext(ext) {
        return heif_path(path).ok_or_else(|| {
            ApiError::bad_request("Cannot decode this HEIF/AVIF image within the size limits")
        });
    }
    if phoenix_media::raw::is_raw_ext(ext) {
        let pixels = phoenix_media::raw::decode_raw_file(path, 0).ok_or_else(|| {
            ApiError::bad_request("Cannot decode this Camera RAW image within the size limits")
        })?;
        return Ok(Source {
            pixels,
            icc: None,
            exif: None,
        });
    }
    if ext == "webp" {
        still_webp(path)?;
    }
    let invalid = |_| ApiError::bad_request("Cannot decode this image");
    let reader =
        image::ImageReader::open(path).map_err(|_| ApiError::not_found("Original missing"))?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)
    ) {
        return Err(ApiError::bad_request("Unsupported image"));
    }
    let mut decoder = reader.into_decoder().map_err(invalid)?;
    if decoder.total_bytes() > MAX_DECODED {
        return Err(ApiError::bad_request(
            "Use the desktop for images over 256 MiB decoded",
        ));
    }
    let orientation = decoder.orientation().map_err(invalid)?;
    let icc = decoder.icc_profile().ok().flatten();
    let exif = decoder.exif_metadata().ok().flatten();
    let mut pixels = DynamicImage::from_decoder(decoder).map_err(invalid)?;
    pixels.apply_orientation(orientation);
    Ok(Source { pixels, icc, exif })
}

/// The container of an edited copy a phone may ask for. HEIC is not offered: there is no HEIC
/// encoder in the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    Jpg,
    Png,
    Webp,
}

impl CopyFormat {
    /// The `imageCopyFormats` the daemon advertises.
    pub const ADVERTISED: [&'static str; 3] = ["jpg", "png", "webp"];

    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Ok(Self::Jpg),
            "png" => Ok(Self::Png),
            "webp" => Ok(Self::Webp),
            _ => Err(ApiError::bad_request(
                "Unsupported copy format. Choose jpg, png or webp.",
            )),
        }
    }
}

/// What the phone asked for besides the edit itself. Without a `format` the copy keeps the
/// source's family (WebP stays lossless WebP, HEIC becomes JPEG, the rest PNG).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyOptions {
    pub format: Option<CopyFormat>,
    /// Drop the GPS position from the copy's EXIF.
    pub remove_location: bool,
}

pub fn render(
    path: &Path,
    ext: &str,
    edit: ItemEdit,
    options: CopyOptions,
) -> Result<(&'static str, Vec<u8>), ApiError> {
    let Source {
        mut pixels,
        icc,
        exif,
    } = decode(path, ext)?;
    if let Some(crop) = edit.crop {
        let (x, y, w, h) = crop.pixel_rect(pixels.width(), pixels.height());
        pixels = pixels.crop_imm(x, y, w, h);
    }
    pixels = match edit.turns {
        1 => pixels.rotate90(),
        2 => pixels.rotate180(),
        3 => pixels.rotate270(),
        _ => pixels,
    };
    if edit.flip_h {
        pixels = pixels.fliph();
    }
    let format = options.format.unwrap_or(match ext {
        "webp" => CopyFormat::Webp,
        "heic" | "heif" | "avif" => CopyFormat::Jpg,
        other if phoenix_media::raw::is_raw_ext(other) => CopyFormat::Jpg,
        _ => CopyFormat::Png,
    });
    let shared_format = match format {
        CopyFormat::Webp => phoenix_media::image_copy::CopyFormat::WebP,
        CopyFormat::Jpg => phoenix_media::image_copy::CopyFormat::Jpeg,
        CopyFormat::Png => phoenix_media::image_copy::CopyFormat::Png,
    };
    let encoded = phoenix_media::image_copy::encode_copy(
        &pixels,
        shared_format,
        phoenix_media::image_copy::ImageMeta { icc, exif },
        phoenix_media::image_copy::EncodeOptions {
            remove_location: options.remove_location,
        },
    )
    .map_err(|_| ApiError::internal("Cannot encode copy"))?;
    Ok((shared_format.extension(), encoded.bytes))
}

#[cfg(test)]
mod limit_tests {
    use phoenix_media::heif::{MAX_HEIF_INPUT_BYTES, within_limits};

    #[test]
    fn a_48_megapixel_iphone_heic_fits_and_a_bomb_does_not() {
        let mp = 1_000_000_u64;
        assert!(within_limits(8 * mp, 48 * mp * 3), "48 MP RGB");
        assert!(within_limits(8 * mp, 48 * mp * 4), "48 MP RGBA");
        assert!(!within_limits(8 * mp, 100 * mp * 4), "100 MP RGBA");
        assert!(
            !within_limits(MAX_HEIF_INPUT_BYTES + 1, 1),
            "an oversized file"
        );
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    #[test]
    fn copy_formats_parse_and_heic_is_not_one() {
        assert_eq!(CopyFormat::parse("JPG").unwrap(), CopyFormat::Jpg);
        assert_eq!(CopyFormat::parse("jpeg").unwrap(), CopyFormat::Jpg);
        assert_eq!(CopyFormat::parse(" webp ").unwrap(), CopyFormat::Webp);
        assert!(CopyFormat::parse("heic").is_err());
        assert!(CopyFormat::parse("gif").is_err());
        for advertised in CopyFormat::ADVERTISED {
            assert!(CopyFormat::parse(advertised).is_ok());
        }
    }
}
