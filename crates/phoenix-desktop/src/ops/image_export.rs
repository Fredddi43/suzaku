//! Explicit image-copy command. Unlike Files export, a conversion failure must never
//! fall back to copying the source with its location data or without the saved edits.
use std::io::{self, BufReader, Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::assets;
use crate::edit_render::{self, OutFormat};
use crate::library::originals::{MAX_IN_MEMORY_EXPORT_BYTES, VerifiedBytes};
use crate::library::{LiveLibrary, sanitize_filename};
use phoenix_core::{ItemEdit, ItemId};
use phoenix_media::image_copy::{self, EncodeOptions, ImageMeta, JPEG_QUALITY};
use rayon::prelude::*;

/// Cap image export worker threads so batch re-encodes scale cleanly without starving UI/daemon.
const MAX_IMAGE_EXPORT_THREADS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub format: Option<OutFormat>,
    pub quality: u8,
    pub max_edge: Option<u32>,
    pub remove_location: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: None,
            quality: JPEG_QUALITY,
            max_edge: None,
            remove_location: false,
        }
    }
}

#[derive(Debug)]
enum ItemOutcome {
    Written,
    Skipped,
    Missing,
    Failed(String),
    Cancelled,
}

#[cfg(test)]
pub(super) fn run(
    lib: &LiveLibrary,
    ids: &[ItemId],
    dest: &Path,
    options: Options,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<String, String> {
    run_cancellable(lib, ids, dest, options, None, progress)
}

pub(super) fn run_cancellable(
    lib: &LiveLibrary,
    ids: &[ItemId],
    dest: &Path,
    options: Options,
    cancel: Option<&AtomicBool>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<String, String> {
    let mut forbidden = vec![lib.uploads_dir()];
    forbidden.extend(lib.library_root.clone());
    if let Some(reason) = edit_render::forbidden_destination(dest, &forbidden) {
        return Err(reason);
    }
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let dest = dest.canonicalize().map_err(|e| e.to_string())?;
    if let Some(reason) = edit_render::forbidden_destination(&dest, &forbidden) {
        return Err(reason);
    }
    let roots: Vec<_> = std::iter::once(lib.uploads_dir())
        .chain(lib.library_root.iter().map(|root| root.join("images")))
        .filter(|root| !root.is_symlink())
        .filter_map(|root| root.canonicalize().ok())
        .collect();

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, MAX_IMAGE_EXPORT_THREADS);
    let pool = if ids.len() > 1 && threads > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("suzaku-export-img-{i}"))
            .build()
            .ok()
    } else {
        None
    };

    let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    let (mut written, mut skipped, mut missing, mut failed) = (0, 0, 0, 0);
    let mut first_error = None;
    let mut done = 0;

    for chunk in ids.chunks(64) {
        if is_cancelled() {
            break;
        }
        let mut edits = Default::default();
        let rows = lib
            .read_export_chunk_for_copy(chunk, Some(&mut edits))
            .map_err(|e| format!("Cannot read saved edits ({e})"))?;
        failed += chunk.len() - rows.len();

        let export_one = |row: &crate::library::ExportRow| -> ItemOutcome {
            if is_cancelled() {
                return ItemOutcome::Cancelled;
            }
            if OutFormat::from_ext(&row.ext).is_none() {
                return ItemOutcome::Skipped;
            }
            // Use the same original as Files export, with an additional size check.
            let Some(source) = row
                .path
                .as_deref()
                .and_then(|path| checked_source(path, &roots, row.size_bytes))
            else {
                return ItemOutcome::Missing;
            };
            let edit = edits.get(&row.id).copied().unwrap_or_default();
            // Single-pass verified read into memory: eliminates temp-file staging copies and
            // redundant full-file reads/hashing while keeping unedited pixels (and GPS EXIF)
            // completely out of `dest`.
            match crate::library::originals::read_verified_bytes(
                &source,
                row.size_bytes,
                row.blake3_hash,
                MAX_IN_MEMORY_EXPORT_BYTES,
            ) {
                Ok(VerifiedBytes::Bytes(bytes)) => {
                    match render_bytes(&bytes, &row.name, &row.ext, edit, &dest, options) {
                        Ok(true) => ItemOutcome::Written,
                        Ok(false) => ItemOutcome::Skipped,
                        Err(error) => ItemOutcome::Failed(error),
                    }
                }
                Ok(VerifiedBytes::TooLarge) => {
                    let Ok(staging) = tempfile::tempdir() else {
                        return ItemOutcome::Failed(
                            "Cannot create temporary staging folder".into(),
                        );
                    };
                    let snapshot = match crate::library::originals::verified_snapshot(
                        &source,
                        staging.path(),
                        row.size_bytes,
                        row.blake3_hash,
                    ) {
                        Ok(file) => file,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                            ) =>
                        {
                            return ItemOutcome::Missing;
                        }
                        Err(error) => return ItemOutcome::Failed(error.to_string()),
                    };
                    match render(snapshot.path(), &row.name, &row.ext, edit, &dest, options) {
                        Ok(true) => ItemOutcome::Written,
                        Ok(false) => ItemOutcome::Skipped,
                        Err(error) => ItemOutcome::Failed(error),
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                    ) =>
                {
                    ItemOutcome::Missing
                }
                Err(error) => ItemOutcome::Failed(error.to_string()),
            }
        };

        let outcomes: Vec<ItemOutcome> = match (&pool, rows.len() > 1) {
            (Some(pool), true) => pool.install(|| rows.par_iter().map(export_one).collect()),
            _ => rows.iter().map(export_one).collect(),
        };

        for outcome in outcomes {
            match outcome {
                ItemOutcome::Written => written += 1,
                ItemOutcome::Skipped => skipped += 1,
                ItemOutcome::Missing => missing += 1,
                ItemOutcome::Failed(error) => {
                    failed += 1;
                    first_error.get_or_insert(error);
                }
                ItemOutcome::Cancelled => {}
            }
        }
        done += chunk.len();
        progress(done, ids.len());
    }
    let mut message = format!(
        "Exported {written} images from {} selected items to {}",
        ids.len(),
        dest.display()
    );
    if skipped > 0 {
        message.push_str(&format!(" · {skipped} unsupported or animated"));
    }
    if missing > 0 {
        message.push_str(&format!(" · {missing} missing or unverified originals"));
    }
    if failed > 0 {
        message.push_str(&format!(" · {failed} failed"));
    }
    if let Some(error) = first_error {
        message.push_str(&format!(" ({error})"));
    }
    Ok(message)
}

/// Accept only a direct file in a library item directory. A symlink to another
/// item (even one of exactly the expected size) is not the requested original.
fn checked_source(
    path: &Path,
    roots: &[std::path::PathBuf],
    size: u64,
) -> Option<std::path::PathBuf> {
    let item = path.parent()?;
    if size == 0 || path.is_symlink() || item.is_symlink() || item.extension()? != "info" {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let root = path.parent()?.parent()?;
    let meta = path.metadata().ok()?;
    (meta.is_file() && meta.len() == size && roots.iter().any(|r| r == root)).then_some(path)
}

/// Identify by content as well as extension without reopening the file on disk.
/// Never collapse an animation into its first frame.
fn still_format_bytes(bytes: &[u8]) -> io::Result<Option<OutFormat>> {
    if bytes.len() < 16 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "file shorter than image header",
        ));
    }
    let cursor = Cursor::new(bytes);
    Ok(
        match image::guess_format(&bytes[..16]).map_err(io::Error::other)? {
            image::ImageFormat::Jpeg => Some(OutFormat::Jpeg),
            image::ImageFormat::Png => {
                let png =
                    image::codecs::png::PngDecoder::with_limits(cursor, image::Limits::default())
                        .map_err(io::Error::other)?;
                (!png.is_apng().map_err(io::Error::other)?).then_some(OutFormat::Png)
            }
            image::ImageFormat::WebP => {
                let webp =
                    image::codecs::webp::WebPDecoder::new(cursor).map_err(io::Error::other)?;
                (!webp.has_animation()).then_some(OutFormat::WebP)
            }
            _ => None,
        },
    )
}

/// Identify by content as well as extension. Never collapse an animation into its first frame.
fn still_format(source: &Path) -> io::Result<Option<OutFormat>> {
    let mut file = BufReader::new(std::fs::File::open(source)?);
    let mut magic = [0; 16];
    file.read_exact(&mut magic)?;
    use std::io::Seek as _;
    file.rewind()?;
    Ok(
        match image::guess_format(&magic).map_err(io::Error::other)? {
            image::ImageFormat::Jpeg => Some(OutFormat::Jpeg),
            image::ImageFormat::Png => {
                let png =
                    image::codecs::png::PngDecoder::with_limits(file, image::Limits::default())
                        .map_err(io::Error::other)?;
                (!png.is_apng().map_err(io::Error::other)?).then_some(OutFormat::Png)
            }
            image::ImageFormat::WebP => {
                let webp = image::codecs::webp::WebPDecoder::new(file).map_err(io::Error::other)?;
                (!webp.has_animation()).then_some(OutFormat::WebP)
            }
            _ => None,
        },
    )
}

fn render_bytes(
    source_bytes: &[u8],
    name: &str,
    ext: &str,
    edit: ItemEdit,
    dest: &Path,
    options: Options,
) -> Result<bool, String> {
    let Some(input) = still_format_bytes(source_bytes).map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let format = options.format.unwrap_or(input);
    let (pixels, meta) =
        assets::open_raster_for_edit_with_meta_bytes(source_bytes).ok_or("Cannot decode image")?;
    let mut pixels = assets::apply_item_edit(pixels, &edit);
    if let Some(edge) = options.max_edge
        && pixels.width().max(pixels.height()) > edge
    {
        pixels = pixels.resize(edge, edge, image::imageops::FilterType::Lanczos3);
    }
    let bytes = encode(
        &pixels,
        format,
        ImageMeta {
            icc: meta.icc,
            exif: meta.exif,
        },
        options,
    )
    .map_err(|e| e.to_string())?;
    let stem = name
        .rsplit_once('.')
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case(ext.trim_start_matches('.')))
        .map_or(name, |(stem, _)| stem);
    let stem = sanitize_filename(stem).unwrap_or_else(|| "image".into());
    edit_render::write_unique(dest, &format!("{stem}.{}", format.extension()), &bytes)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn render(
    source: &Path,
    name: &str,
    ext: &str,
    edit: ItemEdit,
    dest: &Path,
    options: Options,
) -> Result<bool, String> {
    let Some(input) = still_format(source).map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let format = options.format.unwrap_or(input);
    let (pixels, meta) =
        assets::open_image_for_edit_with_meta(source).ok_or("Cannot decode image")?;
    let mut pixels = assets::apply_item_edit(pixels, &edit);
    if let Some(edge) = options.max_edge
        && pixels.width().max(pixels.height()) > edge
    {
        pixels = pixels.resize(edge, edge, image::imageops::FilterType::Lanczos3);
    }
    let bytes = encode(
        &pixels,
        format,
        ImageMeta {
            icc: meta.icc,
            exif: meta.exif,
        },
        options,
    )
    .map_err(|e| e.to_string())?;
    let stem = name
        .rsplit_once('.')
        .filter(|(_, suffix)| suffix.eq_ignore_ascii_case(ext.trim_start_matches('.')))
        .map_or(name, |(stem, _)| stem);
    let stem = sanitize_filename(stem).unwrap_or_else(|| "image".into());
    edit_render::write_unique(dest, &format!("{stem}.{}", format.extension()), &bytes)
        .map_err(|e| e.to_string())?;
    Ok(true)
}

fn encode(
    pixels: &image::DynamicImage,
    format: OutFormat,
    meta: ImageMeta,
    options: Options,
) -> image::ImageResult<Vec<u8>> {
    // Unknown GPS field types and private EXIF blocks can retain location
    // bytes even after the standard GPS directory has been cleared.
    let mut meta = meta;
    let remove_location = options.remove_location;
    if remove_location {
        meta.exif = None;
    }
    if format != OutFormat::Jpeg || options.quality == JPEG_QUALITY {
        return image_copy::encode_copy(
            pixels,
            format.into(),
            meta,
            EncodeOptions { remove_location },
        )
        .map(|copy| copy.bytes);
    }
    // The shared encoder has fixed JPEG quality. Use its same white matte and metadata
    // helpers for the other presets, until EncodeOptions accepts a quality parameter.
    use image::ImageEncoder as _;
    let mut bytes = Vec::new();
    let mut encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, options.quality);
    if let Some(icc) = meta
        .icc
        .filter(|p| !p.is_empty() && image_copy::icc_fits_rgb(p))
    {
        encoder
            .set_icc_profile(icc)
            .map_err(image::ImageError::Unsupported)?;
    }
    if let Some(exif) = meta
        .exif
        .and_then(|e| image_copy::upright_exif(&e, remove_location))
    {
        encoder
            .set_exif_metadata(exif)
            .map_err(image::ImageError::Unsupported)?;
    }
    let rgb = image_copy::flatten_white_rgb(pixels);
    encoder.write_image(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unverified_images_and_links_are_skipped_even_inside_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let item = dir.path().join("one.info");
        std::fs::create_dir(&item).unwrap();
        let original = item.join("one.png");
        std::fs::write(&original, [0; 10]).unwrap();
        assert!(checked_source(&original, &roots, 10).is_some());
        assert!(checked_source(&original, &roots, 0).is_none());
        assert!(checked_source(&original, &roots, 100).is_none());
        assert!(checked_source(&original, &[], 10).is_none());
        #[cfg(unix)]
        {
            let link = item.join("other.png");
            std::os::unix::fs::symlink(&original, &link).unwrap();
            assert!(checked_source(&link, &roots, 10).is_none());
            let alias = dir.path().join("two.info");
            std::os::unix::fs::symlink(&item, &alias).unwrap();
            assert!(checked_source(&alias.join("one.png"), &roots, 10).is_none());
        }
    }

    #[test]
    fn conversion_rejects_a_valid_equal_length_substitute_and_decodes_the_snapshot() {
        let (lib, dir) = crate::library::tests::seeded_library("conversion-digest");
        let src = dir.join("photo.jpg");
        let a = edit_render::exif_jpeg_bytes(8, 4, 1);
        let b = edit_render::exif_jpeg_bytes(8, 4, 6);
        assert_eq!(a.len(), b.len());
        assert_ne!(a, b);
        std::fs::write(&src, &a).unwrap();
        let id = lib.import_files(&[src], None, |_, _| {}).imported[0];
        let row = lib.export_rows(&[id]).pop().unwrap();
        let original = row.path.unwrap();
        assert_eq!(row.blake3_hash, Some(phoenix_media::hash::blake3_bytes(&a)));
        let snapshot = crate::library::originals::verified_snapshot(
            &original,
            &dir,
            row.size_bytes,
            row.blake3_hash,
        )
        .unwrap();
        std::fs::write(&original, b).unwrap();
        let dest = dir.join("out");
        let options = Options {
            format: Some(OutFormat::Png),
            ..Default::default()
        };
        let message = run(&lib, &[id], &dest, options, &mut |_, _| {}).unwrap();
        assert!(message.contains("1 missing or unverified"));
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        let input = snapshot.path();
        assert!(render(input, "photo", "jpg", ItemEdit::default(), &dest, options).unwrap());
        assert_eq!(
            image::image_dimensions(dest.join("photo.png")).unwrap(),
            (8, 4)
        );
        drop(snapshot);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn converts_after_edits_caps_size_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("wide.png");
        image::RgbaImage::new(80, 40).save(&src).unwrap();
        let before = std::fs::read(&src).unwrap();
        let edit = ItemEdit {
            turns: 1,
            ..Default::default()
        };
        for (format, edge, size) in [
            (OutFormat::Jpeg, 32, (16, 32)),
            (OutFormat::WebP, 128, (40, 80)),
            (OutFormat::Png, 128, (40, 80)),
        ] {
            let options = Options {
                format: Some(format),
                max_edge: Some(edge),
                quality: 80,
                remove_location: true,
            };
            assert!(render(&src, "../wide.png", "png", edit, dir.path(), options).unwrap());
            let name = if format == OutFormat::Png {
                "wide (2)"
            } else {
                "wide"
            };
            let path = dir.path().join(format!("{name}.{}", format.extension()));
            assert_eq!(image::image_dimensions(&path).unwrap(), size);
            assert_eq!(still_format(&path).unwrap(), Some(format));
        }
        assert_eq!(std::fs::read(src).unwrap(), before);
    }

    #[test]
    fn gps_values_are_scrubbed_at_both_default_and_custom_quality() {
        // IFD0 points to one GPS entry with an out-of-line 8-byte test value.
        let mut exif = vec![
            73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 37, 136, 4, 0, 1, 0, 0, 0, 26, 0, 0, 0, 0, 0, 0, 0, 1,
            0, 2, 0, 5, 0, 1, 0, 0, 0, 44, 0, 0, 0, 0, 0, 0, 0,
        ];
        exif.extend(b"LOCATION");
        let pixels = image::DynamicImage::new_rgba8(24, 12);
        let mut outputs = Vec::new();
        for quality in [JPEG_QUALITY, 70] {
            let export = |remove_location| {
                encode(
                    &pixels,
                    OutFormat::Jpeg,
                    ImageMeta {
                        icc: None,
                        exif: Some(exif.clone()),
                    },
                    Options {
                        quality,
                        remove_location,
                        ..Default::default()
                    },
                )
                .unwrap()
            };
            assert!(export(false).windows(8).any(|w| w == b"LOCATION"));
            let clean = export(true);
            assert!(!clean.windows(8).any(|w| w == b"LOCATION"));
            assert!(
                image::load_from_memory(&clean)
                    .unwrap()
                    .to_rgb8()
                    .get_pixel(0, 0)[0]
                    > 250
            );
            outputs.push(clean);
        }
        assert_ne!(outputs[0], outputs[1]);
        exif[30..32].copy_from_slice(&99u16.to_le_bytes());
        for format in [OutFormat::Jpeg, OutFormat::Png, OutFormat::WebP] {
            let bytes = encode(
                &pixels,
                format,
                ImageMeta {
                    icc: None,
                    exif: Some(exif.clone()),
                },
                Options {
                    remove_location: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!bytes.windows(8).any(|w| w == b"LOCATION"));
        }
    }

    #[test]
    fn corrupt_or_unsupported_input_never_becomes_an_original_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bad.png");
        let options = Options {
            remove_location: true,
            ..Default::default()
        };
        std::fs::write(&src, b"not an image").unwrap();
        assert!(render(&src, "bad", "png", ItemEdit::default(), dir.path(), options).is_err());
        std::fs::write(&src, b"GIF89a0123456789").unwrap();
        assert!(!render(&src, "bad", "png", ItemEdit::default(), dir.path(), options).unwrap());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn parallel_batch_image_export_avoids_collisions_and_honors_cancellation() {
        let (lib, dir) = crate::library::tests::seeded_library("parallel-img-export");
        let src_dir = dir.join("in");
        std::fs::create_dir_all(&src_dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..8u8 {
            let sub = src_dir.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            // Intentionally give every image the exact same filename to stress atomic collision
            // avoidance across parallel worker threads!
            let p = sub.join("dup.png");
            image::RgbaImage::from_pixel(16, 12, image::Rgba([i * 25, 80, 160, 255]))
                .save(&p)
                .unwrap();
            paths.push(p);
        }
        let ids = lib.import_files(&paths, None, |_, _| {}).imported;
        assert_eq!(ids.len(), 8);

        let dest = dir.join("out");
        let options = Options {
            format: Some(OutFormat::Jpeg),
            quality: 85,
            max_edge: None,
            remove_location: true,
        };
        let mut progress_seen = Vec::new();
        let message = run(&lib, &ids, &dest, options, &mut |d, t| {
            progress_seen.push((d, t));
        })
        .unwrap();
        assert!(
            message.contains("Exported 8 images from 8 selected items"),
            "{message}"
        );
        assert_eq!(progress_seen.last(), Some(&(8, 8)));
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 8);

        // Pre-raised cancellation flag writes 0 files.
        let cancel_dest = dir.join("cancelled");
        let cancelled = AtomicBool::new(true);
        let msg = run_cancellable(
            &lib,
            &ids,
            &cancel_dest,
            options,
            Some(&cancelled),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(msg.contains("Exported 0 images"), "{msg}");
        assert_eq!(std::fs::read_dir(&cancel_dest).unwrap().count(), 0);

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }
}
