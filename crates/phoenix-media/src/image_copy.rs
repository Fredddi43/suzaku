//! Shared metadata rewriting and image copy encoding for edited copies.
//!
//! Used by both `phoenix-desktop` and `phoenixd` so EXIF orientation reset, stale IFD1 preview
//! stripping, optional GPS removal, RGB ICC profile filtering, white-matte JPEG flattening, and
//! PNG / lossless WebP / JPEG encoding have one implementation.

use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageError, Rgb, RgbImage};

/// JPEG quality used for encoded image copies.
pub const JPEG_QUALITY: u8 = 92;

/// Container formats an encoded image copy can be written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyFormat {
    Png,
    Jpeg,
    WebP,
}

impl CopyFormat {
    /// Lowercase file extension without a leading dot.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }
}

/// Metadata extracted from a source image to carry over into an encoded copy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageMeta {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
}

/// Options controlling metadata handling while encoding a copy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Drop the GPS block (IFD0 tag `0x8825`) from the copied EXIF data.
    pub remove_location: bool,
}

/// What an encoded copy carried over from the original besides the pixels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaCarried {
    /// The colour profile was copied, so colours look the same.
    pub icc: bool,
    /// The EXIF block (camera, date, GPS …) was copied, with its orientation reset to upright
    /// because the pixels are already turned.
    pub exif: bool,
}

/// An encoded image copy together with its dimensions and metadata carry-over report.
#[derive(Debug, Clone)]
pub struct EncodedCopy {
    pub bytes: Vec<u8>,
    pub size: (u32, u32),
    pub meta: MetaCarried,
}

/// Encodes `img` into `format` (PNG, lossless WebP, or quality-92 JPEG flattened onto white),
/// carrying over any RGB-compatible ICC profile and rewritten EXIF block.
pub fn encode_copy(
    img: &DynamicImage,
    format: CopyFormat,
    meta: ImageMeta,
    options: EncodeOptions,
) -> Result<EncodedCopy, ImageError> {
    let size = (img.width(), img.height());
    // The pixels are written as RGB(A): a profile of another colour space would mislabel them.
    let icc = meta.icc.filter(|p| !p.is_empty() && icc_fits_rgb(p));
    let exif = meta
        .exif
        .and_then(|e| upright_exif(&e, options.remove_location));
    let mut bytes = Vec::new();
    let carried = match format {
        CopyFormat::Png => {
            let mut enc = image::codecs::png::PngEncoder::new(&mut bytes);
            let carried = apply_meta(&mut enc, icc, exif);
            if img.color().has_alpha() {
                let rgba = img.to_rgba8();
                enc.write_image(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                    ExtendedColorType::Rgba8,
                )?;
            } else {
                let rgb = img.to_rgb8();
                enc.write_image(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    ExtendedColorType::Rgb8,
                )?;
            }
            carried
        }
        CopyFormat::WebP => {
            let mut enc = image::codecs::webp::WebPEncoder::new_lossless(&mut bytes);
            let carried = apply_meta(&mut enc, icc, exif);
            let rgba = img.to_rgba8();
            enc.write_image(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                ExtendedColorType::Rgba8,
            )?;
            carried
        }
        CopyFormat::Jpeg => {
            // JPEG has no alpha: flatten onto white so transparent areas do not turn black.
            let rgb = flatten_white_rgb(img);
            let mut enc =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
            let carried = apply_meta(&mut enc, icc, exif);
            enc.write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )?;
            carried
        }
    };
    Ok(EncodedCopy {
        bytes,
        size,
        meta: carried,
    })
}

fn apply_meta(
    enc: &mut impl ImageEncoder,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
) -> MetaCarried {
    MetaCarried {
        icc: icc.is_some_and(|p| enc.set_icc_profile(p).is_ok()),
        exif: exif.is_some_and(|e| enc.set_exif_metadata(e).is_ok()),
    }
}

/// Flattens `img` onto a solid white background (`#FFFFFF`) as 8-bit RGB, so transparent areas
/// do not turn black in formats without an alpha channel (such as JPEG).
pub fn flatten_white_rgb(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (x, y, p) in rgba.enumerate_pixels() {
        let a = u32::from(p[3]);
        let blend = |c: u8| ((u32::from(c) * a + 255 * (255 - a)) / 255) as u8;
        rgb.put_pixel(x, y, Rgb([blend(p[0]), blend(p[1]), blend(p[2])]));
    }
    rgb
}

/// The EXIF block for an edited copy: the original's with its orientation tag reset to upright
/// (the pixels are already turned, so carrying the tag would turn the copy a second time). A
/// camera photo's second IFD (IFD1) describes an embedded preview picture of the *unedited*
/// image: that preview is blanked and unlinked (the next-IFD offset zeroed), while camera, date
/// and GPS stay unless `remove_location`, which empties the GPS block (its entries and the
/// values they point to are zeroed). `None` when the block cannot be parsed, so a copy that was
/// asked to lose its location never keeps an EXIF it could not clean.
pub fn upright_exif(raw: &[u8], remove_location: bool) -> Option<Vec<u8>> {
    let mut exif = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw).to_vec();
    let big = match exif.get(0..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let ifd0 = read_u32(&exif, 4, big)? as usize;
    let count = usize::from(read_u16(&exif, ifd0, big)?);
    let next_at = ifd0.checked_add(2)?.checked_add(count.checked_mul(12)?)?;
    let next = read_u32(&exif, next_at, big)? as usize;
    // The stale preview: IFD1's JPEGInterchangeFormat (0x0201) / Length (0x0202) name its bytes.
    let mut preview = None;
    if next != 0 {
        preview = thumbnail_span(&exif, next, big);
        exif.get_mut(next_at..next_at.checked_add(4)?)?.fill(0);
    }
    if remove_location {
        clear_gps(&mut exif, ifd0, count, big)?;
    }
    for i in 0..count {
        let entry = ifd0 + 2 + i * 12;
        if read_u16(&exif, entry, big)? == 0x0112 {
            let upright = if big {
                1u16.to_be_bytes()
            } else {
                1u16.to_le_bytes()
            };
            exif.get_mut(entry + 8..entry + 10)?
                .copy_from_slice(&upright);
        }
    }
    if let Some((start, len)) = preview {
        if start + len == exif.len() {
            // The usual layout: the preview is the tail of the block. Drop it (a 64 KiB block
            // limit would otherwise reject the whole EXIF for a photo with a big preview).
            exif.truncate(start);
        } else if let Some(span) = exif.get_mut(start..start + len) {
            span.fill(0);
        }
    }
    Some(exif)
}

/// Whether an ICC profile describes RGB data. A CMYK or grey profile (the source's own colour
/// space) must not label the RGB pixels of an edited copy; anything not clearly another colour
/// space is kept.
pub fn icc_fits_rgb(profile: &[u8]) -> bool {
    !matches!(
        profile.get(16..20),
        Some(
            b"CMYK"
                | b"GRAY"
                | b"Lab "
                | b"Luv "
                | b"XYZ "
                | b"YCbr"
                | b"Yxy "
                | b"HSV "
                | b"HLS "
                | b"CMY "
        )
    )
}

fn read_u16(b: &[u8], at: usize, big: bool) -> Option<u16> {
    let end = at.checked_add(2)?;
    let v: [u8; 2] = b.get(at..end)?.try_into().ok()?;
    Some(if big {
        u16::from_be_bytes(v)
    } else {
        u16::from_le_bytes(v)
    })
}

fn read_u32(b: &[u8], at: usize, big: bool) -> Option<u32> {
    let end = at.checked_add(4)?;
    let v: [u8; 4] = b.get(at..end)?.try_into().ok()?;
    Some(if big {
        u32::from_be_bytes(v)
    } else {
        u32::from_le_bytes(v)
    })
}

/// Empties every GPS IFD that IFD0 points to (tag `0x8825`): its entry count becomes 0 and every
/// entry and out-of-line value is zeroed, so the pointer leads to a valid, empty block.
fn clear_gps(exif: &mut [u8], ifd0: usize, count: usize, big: bool) -> Option<()> {
    for i in 0..count {
        let entry = ifd0 + 2 + i * 12;
        if read_u16(exif, entry, big)? != 0x8825 {
            continue;
        }
        let gps = read_u32(exif, entry + 8, big)? as usize;
        let entries = usize::from(read_u16(exif, gps, big)?);
        let entries_start = gps.checked_add(2)?;
        for j in 0..entries {
            let at = entries_start.checked_add(j.checked_mul(12)?)?;
            let unit = match read_u16(exif, at.checked_add(2)?, big)? {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 => 4,
                5 | 10 | 12 => 8,
                _ => 1,
            };
            let bytes = (read_u32(exif, at.checked_add(4)?, big)? as usize).checked_mul(unit)?;
            if bytes > 4 {
                let value = read_u32(exif, at.checked_add(8)?, big)? as usize;
                let end = value.checked_add(bytes)?;
                exif.get_mut(value..end)?.fill(0);
            }
            let entry_end = at.checked_add(12)?;
            exif.get_mut(at..entry_end)?.fill(0);
        }
        let count_end = gps.checked_add(2)?;
        exif.get_mut(gps..count_end)?.fill(0);
    }
    Some(())
}

/// The `(offset, length)` of the preview picture IFD1 at `ifd1` points to, when it is in bounds.
fn thumbnail_span(exif: &[u8], ifd1: usize, big: bool) -> Option<(usize, usize)> {
    let count = usize::from(read_u16(exif, ifd1, big)?);
    let entries_start = ifd1.checked_add(2)?;
    let (mut offset, mut length) = (None, None);
    for i in 0..count {
        let entry = entries_start.checked_add(i.checked_mul(12)?)?;
        match read_u16(exif, entry, big)? {
            0x0201 => offset = read_u32(exif, entry.checked_add(8)?, big),
            0x0202 => length = read_u32(exif, entry.checked_add(8)?, big),
            _ => {}
        }
    }
    let (start, len) = (offset? as usize, length? as usize);
    // Only a preview stored after its own IFD is ours to blank; anything else could be real data.
    (len > 0 && start > ifd1 && start.checked_add(len)? <= exif.len()).then_some((start, len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageDecoder as _, Rgba, RgbaImage};

    /// A tiny big-endian EXIF block with `orientation` and an optional non-zero next-IFD pointer.
    fn exif_with_orientation(orientation: u16, with_preview: bool) -> Vec<u8> {
        let mut e = b"MM\0\x2A\0\0\0\x08".to_vec();
        e.extend_from_slice(&[0, 1]); // one entry
        e.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]);
        e.extend_from_slice(&orientation.to_be_bytes());
        e.extend_from_slice(&[0, 0]);
        e.extend_from_slice(&if with_preview {
            [0, 0, 0, 0x20]
        } else {
            [0; 4]
        });
        e
    }

    /// A camera-style big-endian EXIF block: IFD0 (orientation 6 and Make "Canon"), then IFD1
    /// describing an embedded 16-byte preview picture stored at the very end.
    fn exif_with_ifd1_preview() -> Vec<u8> {
        let mut e = b"MM\0\x2A\0\0\0\x08".to_vec();
        e.extend_from_slice(&[0, 2]);
        e.extend_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 6, 0, 0, 0, 38]); // Make -> offset 38
        e.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]); // orientation 6
        e.extend_from_slice(&[0, 0, 0, 44]); // next IFD at 44
        e.extend_from_slice(b"Canon\0");
        assert_eq!(e.len(), 44);
        e.extend_from_slice(&[0, 2]);
        e.extend_from_slice(&[0x02, 0x01, 0, 4, 0, 0, 0, 1, 0, 0, 0, 74]); // preview offset
        e.extend_from_slice(&[0x02, 0x02, 0, 4, 0, 0, 0, 1, 0, 0, 0, 16]); // preview length
        e.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(e.len(), 74);
        e.extend_from_slice(&[
            0xFF, 0xD8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0xFF, 0xD9,
        ]);
        e
    }

    /// A little-endian TIFF block: IFD0 holds an orientation (6) and a GPS pointer; the GPS IFD
    /// holds a reference letter (inline) and a latitude (three rationals stored after it).
    fn exif_with_gps() -> Vec<u8> {
        let mut b = b"II*\0".to_vec();
        b.extend(8u32.to_le_bytes());
        let entry = |tag: u16, kind: u16, count: u32, value: [u8; 4]| {
            let mut e = tag.to_le_bytes().to_vec();
            e.extend(kind.to_le_bytes());
            e.extend(count.to_le_bytes());
            e.extend(value);
            e
        };
        b.extend(2u16.to_le_bytes());
        b.extend(entry(0x0112, 3, 1, [6, 0, 0, 0]));
        b.extend(entry(0x8825, 4, 1, 38u32.to_le_bytes()));
        b.extend(0u32.to_le_bytes());
        assert_eq!(b.len(), 38);
        b.extend(2u16.to_le_bytes());
        b.extend(entry(1, 2, 2, *b"N\0\0\0"));
        b.extend(entry(2, 5, 3, 68u32.to_le_bytes()));
        b.extend(0u32.to_le_bytes());
        assert_eq!(b.len(), 68);
        b.extend([0x5a; 24]);
        b
    }

    fn icc_profile(space: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 128];
        p[16..20].copy_from_slice(space);
        p
    }

    #[test]
    fn exif_orientation_is_reset_to_upright_and_prefix_is_stripped() {
        let kept = upright_exif(&exif_with_orientation(6, false), false).expect("kept");
        assert_eq!(&kept[18..20], &[0, 1], "orientation tag reset to upright");
        // The "Exif\0\0" prefix some decoders keep is stripped.
        let mut prefixed = b"Exif\0\0".to_vec();
        prefixed.extend(exif_with_orientation(8, false));
        let stripped = upright_exif(&prefixed, false).expect("stripped");
        assert!(stripped.starts_with(b"MM"));
        assert_eq!(&stripped[18..20], &[0, 1]);
        // An IFD1 pointer with no parseable IFD1 still unlinks and preserves IFD0.
        let unlinked = upright_exif(&exif_with_orientation(6, true), false).expect("unlinked");
        assert_eq!(&unlinked[22..26], &[0; 4]);
        assert!(upright_exif(b"not exif", false).is_none());
    }

    #[test]
    fn ifd1_preview_is_dropped_while_camera_tags_survive() {
        let kept = upright_exif(&exif_with_ifd1_preview(), false).expect("kept despite IFD1");
        assert_eq!(&kept[34..38], &[0; 4], "IFD1 is no longer linked");
        assert_eq!(&kept[8 + 2 + 12 + 8..8 + 2 + 12 + 10], &[0, 1], "upright");
        assert!(kept.windows(5).any(|w| w == b"Canon"), "camera make kept");
        assert!(
            !kept.windows(2).any(|w| w == [0xFF, 0xD8]),
            "the stale preview picture is gone"
        );
        // A preview that is not the tail of the block is blanked in place instead.
        let mut mid = exif_with_ifd1_preview();
        mid.extend_from_slice(&[9; 8]);
        let kept = upright_exif(&mid, false).expect("kept");
        assert_eq!(kept.len(), mid.len());
        assert!(kept[74..90].iter().all(|b| *b == 0));
        assert_eq!(&kept[90..], &[9; 8]);
    }

    #[test]
    fn removing_location_empties_gps_block_and_keeps_the_rest() {
        let raw = exif_with_gps();
        let kept = upright_exif(&raw, false).expect("kept");
        assert!(
            kept[68..92].iter().all(|b| *b == 0x5a),
            "location kept by default"
        );
        assert_eq!(
            &kept[8 + 2 + 8..8 + 2 + 10],
            &[1, 0],
            "orientation is reset either way"
        );
        let clean = upright_exif(&raw, true).expect("clean");
        assert!(
            !clean.windows(4).any(|w| w == [0x5a; 4]),
            "no latitude bytes are left"
        );
        assert_eq!(&clean[38..40], &[0, 0], "an empty GPS block");
        assert_eq!(&clean[8 + 2 + 8..8 + 2 + 10], &[1, 0]);
        // The pointer still leads to a valid (empty) block, so readers do not choke on it.
        assert_eq!(
            &clean[8 + 2 + 12 + 8..8 + 2 + 12 + 12],
            &38u32.to_le_bytes()
        );
        // An EXIF without GPS is untouched.
        let mut plain = raw.clone();
        plain[8 + 2 + 12..8 + 2 + 14].copy_from_slice(&0x0100u16.to_le_bytes());
        assert!(upright_exif(&plain, true).is_some());
        // Garbage or a truncated GPS IFD cannot be cleaned, so EXIF is dropped completely.
        assert!(upright_exif(b"nonsense", true).is_none());
        let truncated_gps = raw[..75].to_vec();
        assert!(upright_exif(&truncated_gps, true).is_none());
    }

    #[test]
    fn icc_filter_rejects_non_rgb_colour_spaces() {
        assert!(icc_fits_rgb(&icc_profile(b"RGB ")));
        assert!(icc_fits_rgb(&[7u8; 128]), "unknown header: kept");
        for space in [
            b"CMYK", b"GRAY", b"Lab ", b"Luv ", b"XYZ ", b"YCbr", b"Yxy ", b"HSV ", b"HLS ",
            b"CMY ",
        ] {
            assert!(!icc_fits_rgb(&icc_profile(space)), "{space:?}");
        }
    }

    #[test]
    fn white_matte_flattening_blends_alpha_onto_white() {
        let mut rgba = RgbaImage::new(4, 1);
        rgba.put_pixel(0, 0, Rgba([0, 0, 0, 0])); // fully transparent black -> white
        rgba.put_pixel(1, 0, Rgba([40, 80, 120, 0])); // fully transparent colour -> white
        rgba.put_pixel(2, 0, Rgba([0, 0, 0, 128])); // half-transparent black -> mid-grey
        rgba.put_pixel(3, 0, Rgba([10, 20, 30, 255])); // opaque -> unchanged
        let rgb = flatten_white_rgb(&DynamicImage::ImageRgba8(rgba));
        assert_eq!(*rgb.get_pixel(0, 0), Rgb([255, 255, 255]));
        assert_eq!(*rgb.get_pixel(1, 0), Rgb([255, 255, 255]));
        assert_eq!(*rgb.get_pixel(2, 0), Rgb([127, 127, 127]));
        assert_eq!(*rgb.get_pixel(3, 0), Rgb([10, 20, 30]));
        // Opaque RGB passes through identically.
        let opaque = RgbImage::from_pixel(2, 2, Rgb([12, 34, 56]));
        assert_eq!(
            flatten_white_rgb(&DynamicImage::ImageRgb8(opaque.clone())),
            opaque
        );
    }

    #[test]
    fn encode_copy_round_trips_formats_metadata_and_alpha_flattening() {
        let mut rgba = RgbaImage::from_pixel(16, 8, Rgba([0, 0, 0, 0]));
        for y in 0..8 {
            for x in 8..16 {
                rgba.put_pixel(x, y, Rgba([20, 40, 200, 255]));
            }
        }
        let img = DynamicImage::ImageRgba8(rgba);

        for format in [CopyFormat::Png, CopyFormat::WebP, CopyFormat::Jpeg] {
            let encoded = encode_copy(
                &img,
                format,
                ImageMeta {
                    icc: Some(icc_profile(b"RGB ")),
                    exif: Some(exif_with_gps()),
                },
                EncodeOptions {
                    remove_location: true,
                },
            )
            .expect("encode");
            assert_eq!(encoded.size, (16, 8));
            assert!(encoded.meta.icc, "{format:?} icc");
            assert!(encoded.meta.exif, "{format:?} exif");
            assert!(
                !encoded.bytes.windows(8).any(|w| w == [0x5a; 8]),
                "{format:?} GPS bytes stripped"
            );

            let mut decoder = image::ImageReader::new(std::io::Cursor::new(&encoded.bytes))
                .with_guessed_format()
                .expect("sniff")
                .into_decoder()
                .expect("decoder");
            assert_eq!(
                decoder.orientation().expect("orientation"),
                image::metadata::Orientation::NoTransforms,
                "{format:?} upright"
            );
            assert_eq!(
                decoder.icc_profile().expect("icc").as_deref(),
                Some(icc_profile(b"RGB ").as_slice()),
                "{format:?} icc round-trip"
            );
            assert!(
                decoder.exif_metadata().expect("exif").is_some(),
                "{format:?} exif round-trip"
            );
            let decoded = DynamicImage::from_decoder(decoder).expect("decode");
            assert_eq!((decoded.width(), decoded.height()), (16, 8));
            if format == CopyFormat::Jpeg {
                // Transparent left half flattened onto white, not black.
                let left = decoded.to_rgb8();
                let p = left.get_pixel(2, 4).0;
                assert!(
                    p[0] > 240 && p[1] > 240 && p[2] > 240,
                    "expected white matte in JPEG, got {p:?}"
                );
            } else {
                // PNG and lossless WebP preserve full transparency.
                assert_eq!(decoded.to_rgba8().get_pixel(2, 4).0[3], 0, "{format:?}");
            }
        }

        // CMYK profile is filtered out and empty profiles are skipped.
        for bad_icc in [icc_profile(b"CMYK"), Vec::new()] {
            let encoded = encode_copy(
                &img,
                CopyFormat::Png,
                ImageMeta {
                    icc: Some(bad_icc),
                    exif: None,
                },
                EncodeOptions::default(),
            )
            .expect("encode");
            assert!(!encoded.meta.icc);
            assert!(!encoded.meta.exif);
        }
    }
}
