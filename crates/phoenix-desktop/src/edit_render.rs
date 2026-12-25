//! Renders an item's non-destructive edit into a **new** file: "Export edited copy", "Save as new
//! item" and edited items in a Files export. The original is only ever read; every writer here
//! refuses to touch it.

use std::io::Write;
use std::path::{Path, PathBuf};

use phoenix_core::ItemEdit;

use crate::assets;

/// Output formats an edited copy can be written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutFormat {
    Png,
    Jpeg,
    WebP,
}

impl OutFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutFormat::Png => "png",
            OutFormat::Jpeg => "jpg",
            OutFormat::WebP => "webp",
        }
    }

    /// The format for a file extension (`jpg`, `jpeg`, `png`, `webp`), if it is one.
    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "png" => Some(OutFormat::Png),
            "jpg" | "jpeg" => Some(OutFormat::Jpeg),
            "webp" => Some(OutFormat::WebP),
            _ => None,
        }
    }

    /// Keeps the source's format where it can be written (JPEG, PNG, WebP); every other source
    /// (GIF, BMP, TIFF, …) becomes a lossless PNG.
    pub fn for_source(ext: &str) -> Self {
        Self::from_ext(ext).unwrap_or(OutFormat::Png)
    }
}

impl From<OutFormat> for phoenix_media::image_copy::CopyFormat {
    fn from(format: OutFormat) -> Self {
        match format {
            OutFormat::Png => Self::Png,
            OutFormat::Jpeg => Self::Jpeg,
            OutFormat::WebP => Self::WebP,
        }
    }
}

pub use phoenix_media::image_copy::{EncodedCopy as Encoded, MetaCarried};

/// Decodes `src`, applies `edit` and encodes the result, carrying the colour profile and EXIF
/// of the original over where the format can hold them.
pub fn encode_edited_with_meta(
    src: &Path,
    edit: &ItemEdit,
    format: OutFormat,
) -> Result<Encoded, String> {
    let (img, meta) = assets::open_image_for_edit_with_meta(src)
        .ok_or_else(|| "cannot read the image".to_string())?;
    let img = assets::apply_item_edit(img, edit);
    let label = match format {
        OutFormat::Png => "png",
        OutFormat::Jpeg => "jpeg",
        OutFormat::WebP => "webp",
    };
    phoenix_media::image_copy::encode_copy(
        &img,
        format.into(),
        phoenix_media::image_copy::ImageMeta {
            icc: meta.icc,
            exif: meta.exif,
        },
        phoenix_media::image_copy::EncodeOptions::default(),
    )
    .map_err(|e| format!("encode {label}: {e}"))
}

/// [`encode_edited_with_meta`] without the report: the bytes and the output size.
pub fn encode_edited(
    src: &Path,
    edit: &ItemEdit,
    format: OutFormat,
) -> Result<(Vec<u8>, (u32, u32)), String> {
    encode_edited_with_meta(src, edit, format).map(|e| (e.bytes, e.size))
}

/// Decodes `bytes` in memory, applies `edit`, and encodes the result with ICC/EXIF metadata
/// preserved, avoiding redundant disk reads or staging temp files.
pub fn encode_edited_bytes_with_meta(
    bytes: &[u8],
    edit: &ItemEdit,
    format: OutFormat,
) -> Result<Encoded, String> {
    let (img, meta) = assets::open_raster_for_edit_with_meta_bytes(bytes)
        .ok_or_else(|| "cannot read the image".to_string())?;
    let img = assets::apply_item_edit(img, edit);
    let label = match format {
        OutFormat::Png => "png",
        OutFormat::Jpeg => "jpeg",
        OutFormat::WebP => "webp",
    };
    phoenix_media::image_copy::encode_copy(
        &img,
        format.into(),
        phoenix_media::image_copy::ImageMeta {
            icc: meta.icc,
            exif: meta.exif,
        },
        phoenix_media::image_copy::EncodeOptions::default(),
    )
    .map_err(|e| format!("encode {label}: {e}"))
}

/// Whether `bytes` begin with an animated WebP header (rendering it would flatten it to one frame).
pub fn is_animated_webp_bytes(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    head.len() > 12
        && &head[0..4] == b"RIFF"
        && &head[8..12] == b"WEBP"
        && head.windows(4).any(|w| w == b"ANIM")
}

/// Whether `path` is an animated WebP (rendering it would flatten it to one still frame).
pub fn is_animated_webp(path: &Path) -> bool {
    use std::io::Read as _;
    let mut head = [0u8; 4096];
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let n = file.read(&mut head).unwrap_or(0);
    is_animated_webp_bytes(&head[..n])
}

/// A JPEG of `w × h` carrying an EXIF block with `orientation` (test fixture).
#[cfg(test)]
pub(crate) fn exif_jpeg_bytes(w: u32, h: u32, orientation: u16) -> Vec<u8> {
    use image::ImageEncoder as _;
    let mut exif = b"MM\0\x2A\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01".to_vec();
    exif.extend_from_slice(&orientation.to_be_bytes());
    exif.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let mut bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90);
    enc.set_exif_metadata(exif).expect("exif");
    let rgb = image::RgbImage::from_fn(w, h, |x, y| {
        image::Rgb([(x * 30) as u8, (y * 30) as u8, 80])
    });
    enc.write_image(rgb.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .expect("encode");
    bytes
}

/// `name (edited).ext` for an item called `name` (with or without its extension) written as
/// `format`.
pub fn edited_file_name(name: &str, format: OutFormat) -> String {
    let ext = format.extension();
    let stem = name.rsplit_once('.').map_or(name, |(stem, tail)| {
        if tail.len() <= 5 && tail.chars().all(|c| c.is_ascii_alphanumeric()) && !stem.is_empty() {
            stem
        } else {
            name
        }
    });
    let stem = crate::library::sanitize_filename(stem).unwrap_or_else(|| "image".to_string());
    format!("{stem} (edited).{ext}")
}

/// True when `dest` is the same file as `original` (so a write would replace the original).
pub fn is_same_file(original: &Path, dest: &Path) -> bool {
    match (original.canonicalize(), dest.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        // A destination that does not exist yet cannot be the original.
        _ => original == dest,
    }
}

/// Writes `bytes` to `dir/file_name`, or `name (2).ext`, `name (3).ext`, … when taken. Never
/// overwrites (`create_new`).
pub fn write_unique(dir: &Path, file_name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (file_name.to_string(), String::new()),
    };
    for attempt in 1..10_000 {
        let candidate = if attempt == 1 {
            dir.join(file_name)
        } else {
            dir.join(format!("{stem} ({attempt}){ext}"))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut out) => {
                if let Err(e) = out.write_all(bytes) {
                    drop(out);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(e);
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many files with this name"))
}

/// Output file name for an edited copy exported into a folder.
pub fn edited_export_file_name(name: &str, source_ext: &str, format: OutFormat) -> String {
    let stem = name.rsplit_once('.').map_or(name, |(stem, tail)| {
        if tail.eq_ignore_ascii_case(source_ext.trim_start_matches('.')) {
            stem
        } else {
            name
        }
    });
    format!(
        "{}.{}",
        crate::library::sanitize_filename(stem).unwrap_or_else(|| "image".to_string()),
        format.extension()
    )
}

/// Renders `src` with `edit` into a new, uniquely named file in `dir` (an export folder). The
/// file name is `name` with the format of the source kept where possible.
pub fn render_into_dir(
    src: &Path,
    edit: &ItemEdit,
    dir: &Path,
    name: &str,
    source_ext: &str,
) -> Result<PathBuf, String> {
    let format = OutFormat::for_source(source_ext);
    let (bytes, _) = encode_edited(src, edit, format)?;
    let file_name = edited_export_file_name(name, source_ext, format);
    write_unique(dir, &file_name, &bytes).map_err(|e| format!("write {file_name}: {e}"))
}

/// The outcome of [`render_to_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// Output size in pixels.
    pub size: (u32, u32),
    /// Where the file really went (differs from the requested path when that name was taken or
    /// had no extension).
    pub path: PathBuf,
    pub meta: MetaCarried,
}

/// Why `dest` may not be written: it is inside one of `forbidden` (the adopted Eagle library, the
/// uploads folder). Containment only: saving *next to* such a folder is fine. When the
/// destination or one of the folders cannot be resolved (an unreadable ancestor, a flaky share)
/// the answer is "refuse": a path that cannot be checked is not allowed.
pub fn forbidden_destination(dest: &Path, forbidden: &[PathBuf]) -> Option<String> {
    forbidden_destination_with(dest, forbidden, crate::library::resolve_export_path)
}

/// [`forbidden_destination`] with the path resolver injected (so the failure path is testable).
fn forbidden_destination_with(
    dest: &Path,
    forbidden: &[PathBuf],
    resolve: impl Fn(&Path) -> std::io::Result<PathBuf>,
) -> Option<String> {
    let unverifiable = |what: &Path, why: std::io::Error| {
        Some(format!(
            "{} cannot be checked against the library folders ({why}) — choose another folder",
            what.display()
        ))
    };
    let resolved = match resolve(dest) {
        Ok(resolved) => resolved,
        Err(e) => return unverifiable(dest, e),
    };
    for root in forbidden {
        let root_resolved = match resolve(root) {
            Ok(r) => r,
            Err(e) => return unverifiable(root, e),
        };
        if resolved.starts_with(&root_resolved) {
            return Some(format!(
                "{} is inside {} — choose a folder outside the library",
                dest.display(),
                root_resolved.display()
            ));
        }
    }
    None
}

/// Renders `src` with `edit` to `dest`. Never writes over the original, never writes inside
/// `forbidden` (the adopted library, Suzaku's uploads). `dest_confirmed` is true only for a path
/// the person typed in a save dialog (which already asked about replacing it): that exact file
/// may be replaced, atomically. A name chosen any other way (an extension added here, the
/// dialog-error fallback) never replaces anything — it gets ` (2)`, ` (3)`, … instead. The
/// format follows `dest`'s extension and falls back to the source's.
pub fn render_to_path(
    src: &Path,
    edit: &ItemEdit,
    dest: &Path,
    source_ext: &str,
    forbidden: &[PathBuf],
    dest_confirmed: bool,
) -> Result<Written, String> {
    const REPLACE_ORIGINAL: &str = "that would replace the original — choose a different file name";
    if is_same_file(src, dest) {
        return Err(REPLACE_ORIGINAL.to_string());
    }
    let format = dest
        .extension()
        .and_then(|e| e.to_str())
        .and_then(OutFormat::from_ext)
        .unwrap_or_else(|| OutFormat::for_source(source_ext));
    let mut target = dest.to_path_buf();
    let mut exact = dest_confirmed;
    if dest
        .extension()
        .and_then(|e| e.to_str())
        .and_then(OutFormat::from_ext)
        .is_none()
    {
        // The dialog confirmed `foo`, not the `foo.png` written here: that may be anything.
        target.set_extension(format.extension());
        exact = false;
        if is_same_file(src, &target) {
            return Err(REPLACE_ORIGINAL.to_string());
        }
    }
    if let Some(reason) = forbidden_destination(&target, forbidden) {
        return Err(reason);
    }
    let encoded = encode_edited_with_meta(src, edit, format)?;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !dest_confirmed {
        // A fallback location (the default export folder) may not exist yet. Only now, after the
        // destination passed the library check: a refused path must not leave folders behind.
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "the file name is not valid".to_string())?
        .to_string();
    let path = if exact {
        // Write beside the destination first, then move into place, so a failed encode or a full
        // disk never leaves half a file behind a name the person chose. The temporary name is
        // unique (`create_new`), so it cannot replace an unrelated file either.
        let tmp = write_unique(dir, &format!(".{file_name}.part"), &encoded.bytes)
            .map_err(|e| format!("write {}: {e}", target.display()))?;
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("save {}: {e}", target.display()));
        }
        target
    } else {
        write_unique(dir, &file_name, &encoded.bytes)
            .map_err(|e| format!("save {}: {e}", target.display()))?
    };
    Ok(Written {
        size: encoded.size,
        path,
        meta: encoded.meta,
    })
}

/// Renders `src` with `edit` into a temporary file named `name (edited).ext` for a library
/// import (which copies it into Suzaku's own storage). The caller deletes the returned path.
pub fn render_temp_for_import(
    src: &Path,
    edit: &ItemEdit,
    item_name: &str,
    source_ext: &str,
) -> Result<PathBuf, String> {
    let format = OutFormat::for_source(source_ext);
    let (bytes, _) = encode_edited(src, edit, format)?;
    let dir = std::env::temp_dir().join(format!("suzaku-edited-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {e}"))?;
    write_unique(&dir, &edited_file_name(item_name, format), &bytes)
        .map_err(|e| format!("write temp copy: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, Rgba, RgbaImage};

    fn sample(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let mut img = RgbaImage::new(40, 20);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x * 6) as u8, (y * 12) as u8, 90, 255]);
        }
        img.save(&path).expect("save sample");
        path
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("suzaku-render-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[test]
    fn file_names_mark_the_copy_and_keep_it_safe() {
        assert_eq!(
            edited_file_name("holiday.jpg", OutFormat::Jpeg),
            "holiday (edited).jpg"
        );
        assert_eq!(
            edited_file_name("holiday", OutFormat::Png),
            "holiday (edited).png"
        );
        assert_eq!(
            edited_file_name("a/b:c.png", OutFormat::Png),
            "b_c (edited).png"
        );
        assert_eq!(
            edited_file_name("my.photo.v2", OutFormat::Png),
            "my.photo (edited).png"
        );
    }

    #[test]
    fn formats_follow_the_source_and_fall_back_to_png() {
        assert_eq!(OutFormat::for_source("JPG"), OutFormat::Jpeg);
        assert_eq!(OutFormat::for_source(".webp"), OutFormat::WebP);
        assert_eq!(OutFormat::for_source("gif"), OutFormat::Png);
        assert_eq!(OutFormat::for_source("tiff"), OutFormat::Png);
    }

    #[test]
    fn rendered_copy_has_the_edited_size_and_the_original_is_untouched() {
        let dir = scratch("copy");
        let src = sample(&dir, "src.png");
        let before = std::fs::read(&src).expect("read");
        let edit = ItemEdit::default().rotate_cw();
        let dest = dir.join("out.png");
        let done = render_to_path(&src, &edit, &dest, "png", &[], true).expect("render");
        assert_eq!(done.size, (20, 40));
        assert_eq!(done.path, dest);
        let out = image::open(&dest).expect("open copy");
        assert_eq!(out.dimensions(), (20, 40));
        assert_eq!(
            std::fs::read(&src).expect("read"),
            before,
            "original bytes unchanged"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("list")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "no partial file is left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writing_over_the_original_is_refused() {
        let dir = scratch("refuse");
        let src = sample(&dir, "src.png");
        let before = std::fs::read(&src).expect("read");
        let err = render_to_path(
            &src,
            &ItemEdit::default().flip_horizontal(),
            &src,
            "png",
            &[],
            true,
        )
        .expect_err("must refuse");
        assert!(err.contains("original"), "{err}");
        // Also via a different spelling of the same path.
        let alias = dir.join(".").join("src.png");
        assert!(
            render_to_path(
                &src,
                &ItemEdit::default().rotate_cw(),
                &alias,
                "png",
                &[],
                true
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&src).expect("read"), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_extension_takes_the_source_format_and_still_protects_the_original() {
        let dir = scratch("noext");
        let src = sample(&dir, "src.png");
        let dest = dir.join("copy");
        render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &dest,
            "png",
            &[],
            true,
        )
        .expect("render");
        assert!(dir.join("copy.png").exists());
        // `src` without extension resolves to `src.png`, which is the original.
        let dest = dir.join("src");
        assert!(
            render_to_path(
                &src,
                &ItemEdit::default().rotate_cw(),
                &dest,
                "png",
                &[],
                true
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_exports_never_overwrite_and_number_duplicates() {
        let dir = scratch("dir");
        let src = sample(&dir, "src.png");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).expect("out dir");
        let edit = ItemEdit::default().flip_vertical();
        let a = render_into_dir(&src, &edit, &out, "shot.png", "png").expect("first");
        let b = render_into_dir(&src, &edit, &out, "shot.png", "png").expect("second");
        assert_ne!(a, b);
        assert_eq!(a.file_name().and_then(|n| n.to_str()), Some("shot.png"));
        assert_eq!(b.file_name().and_then(|n| n.to_str()), Some("shot (2).png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_and_webp_copies_decode_back() {
        let dir = scratch("fmt");
        let src = sample(&dir, "src.png");
        let edit = ItemEdit::default().rotate_ccw();
        for ext in ["jpg", "webp"] {
            let dest = dir.join(format!("out.{ext}"));
            render_to_path(&src, &edit, &dest, "png", &[], true).expect("render");
            let out = image::open(&dest).expect("decode");
            assert_eq!(out.dimensions(), (20, 40), "{ext}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_copy_for_import_is_named_edited_and_separate_from_the_source() {
        let dir = scratch("tmp");
        let src = sample(&dir, "src.png");
        let tmp = render_temp_for_import(&src, &ItemEdit::default().rotate_cw(), "src.png", "png")
            .expect("temp");
        assert_ne!(tmp, src);
        assert!(tmp.to_string_lossy().contains("(edited)"));
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_confirmed_destination_is_replaced_but_nothing_else_is() {
        let dir = scratch("confirmed");
        let src = sample(&dir, "src.png");
        let dest = dir.join("out.png");
        std::fs::write(&dest, b"old contents").expect("existing");
        let edit = ItemEdit::default().rotate_cw();
        // The dialog already asked about replacing exactly this file.
        let done = render_to_path(&src, &edit, &dest, "png", &[], true).expect("replace");
        assert_eq!(done.path, dest);
        assert_ne!(std::fs::read(&dest).expect("read"), b"old contents");
        // A path nobody confirmed (the dialog-error fallback) is made unique instead.
        std::fs::write(&dest, b"keep me").expect("existing");
        let done = render_to_path(&src, &edit, &dest, "png", &[], false).expect("unique");
        assert_eq!(done.path, dir.join("out (2).png"));
        assert_eq!(std::fs::read(&dest).expect("read"), b"keep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_added_extension_never_replaces_an_existing_file() {
        let dir = scratch("addext");
        let src = sample(&dir, "src.png");
        // The dialog confirmed `shot`, which did not exist; `shot.png` does and is someone's file.
        std::fs::write(dir.join("shot.png"), b"someone else's").expect("existing");
        let done = render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &dir.join("shot"),
            "png",
            &[],
            true,
        )
        .expect("render");
        assert_eq!(done.path, dir.join("shot (2).png"));
        assert_eq!(
            std::fs::read(dir.join("shot.png")).expect("read"),
            b"someone else's"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_temporary_file_never_replaces_a_file_that_happens_to_have_its_name() {
        let dir = scratch("tmpname");
        let src = sample(&dir, "src.png");
        // The old fixed temp name was `out.png.part`; a pre-existing file of that name survives.
        std::fs::write(dir.join("out.png.part"), b"unrelated").expect("existing");
        std::fs::write(dir.join(".out.png.part"), b"unrelated too").expect("existing");
        render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &dir.join("out.png"),
            "png",
            &[],
            true,
        )
        .expect("render");
        assert_eq!(
            std::fs::read(dir.join("out.png.part")).expect("read"),
            b"unrelated"
        );
        assert_eq!(
            std::fs::read(dir.join(".out.png.part")).expect("read"),
            b"unrelated too"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_written_inside_the_library_or_uploads_but_next_to_them_is_fine() {
        let dir = scratch("forbidden");
        let src = sample(&dir, "src.png");
        let library = dir.join("Eagle.library");
        let uploads = dir.join("uploads");
        std::fs::create_dir_all(library.join("images")).expect("library");
        std::fs::create_dir_all(&uploads).expect("uploads");
        let forbidden = vec![library.clone(), uploads.clone()];
        let edit = ItemEdit::default().rotate_cw();
        for inside in [
            library.join("images").join("copy.png"),
            library.join("copy.png"),
            uploads.join("copy.png"),
            uploads.join("new-dir").join("copy.png"),
            library.join("..").join("Eagle.library").join("copy.png"),
        ] {
            let err = render_to_path(&src, &edit, &inside, "png", &forbidden, true)
                .expect_err("must refuse");
            assert!(err.contains("outside the library"), "{err}");
            assert!(!inside.exists(), "{}", inside.display());
        }
        // A sibling that merely shares a prefix, and the library's parent folder, are fine.
        let sibling = dir.join("Eagle.library-copy.png");
        assert!(render_to_path(&src, &edit, &sibling, "png", &forbidden, true).is_ok());
        assert!(
            render_to_path(
                &src,
                &edit,
                &dir.join("beside.png"),
                "png",
                &forbidden,
                true
            )
            .is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A camera-style EXIF block: IFD0 (orientation 6 and Make "Canon"), then IFD1 describing an
    /// embedded 16-byte preview picture stored at the very end.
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

    #[test]
    fn a_camera_jpeg_with_a_preview_keeps_its_exif_in_the_edited_copy() {
        let dir = scratch("exif-ifd1");
        let src = dir.join("camera.jpg");
        {
            use image::ImageEncoder as _;
            let mut bytes = Vec::new();
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90);
            enc.set_exif_metadata(exif_with_ifd1_preview())
                .expect("exif");
            let rgb = image::RgbImage::from_fn(8, 4, |x, y| {
                image::Rgb([(x * 30) as u8, (y * 30) as u8, 80])
            });
            enc.write_image(rgb.as_raw(), 8, 4, image::ExtendedColorType::Rgb8)
                .expect("encode");
            std::fs::write(&src, bytes).expect("write");
        }
        let dest = dir.join("out.jpg");
        let done = render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &dest,
            "jpg",
            &[],
            true,
        )
        .expect("render");
        assert!(
            done.meta.exif,
            "a photo with an embedded preview keeps its EXIF"
        );
        let (_, meta) = assets::open_image_for_edit_with_meta(&dest).expect("reopen");
        let exif = meta.exif.expect("EXIF in the copy");
        assert!(exif.windows(5).any(|w| w == b"Canon"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_of_another_colour_space_is_not_copied_onto_rgb_pixels() {
        let profile = |space: &[u8; 4]| {
            let mut p = vec![0u8; 128];
            p[16..20].copy_from_slice(space);
            p
        };
        let dir = scratch("icc-cmyk");
        for (space, carried) in [(b"CMYK", false), (b"RGB ", true)] {
            let src = dir.join(format!("src-{}.png", String::from_utf8_lossy(space).trim()));
            let img = RgbaImage::from_pixel(8, 4, Rgba([10, 20, 30, 255]));
            let mut bytes = Vec::new();
            {
                use image::ImageEncoder as _;
                let mut enc = image::codecs::png::PngEncoder::new(&mut bytes);
                image::ImageEncoder::set_icc_profile(&mut enc, profile(space)).expect("icc");
                enc.write_image(img.as_raw(), 8, 4, image::ExtendedColorType::Rgba8)
                    .expect("encode");
            }
            std::fs::write(&src, bytes).expect("write");
            let encoded =
                encode_edited_with_meta(&src, &ItemEdit::default().rotate_cw(), OutFormat::Png)
                    .expect("encode");
            assert_eq!(encoded.meta.icc, carried, "{space:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_destination_that_cannot_be_resolved_is_refused_not_allowed() {
        let forbidden = vec![PathBuf::from("/lib/Eagle.library")];
        let broken = |_: &Path| -> std::io::Result<PathBuf> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "access denied",
            ))
        };
        // The destination cannot be resolved.
        let why = forbidden_destination_with(Path::new("/x/out.png"), &forbidden, broken)
            .expect("refused");
        assert!(why.contains("cannot be checked"), "{why}");
        // One of the protected folders cannot be resolved (only it fails).
        let root_fails = |p: &Path| -> std::io::Result<PathBuf> {
            if p.starts_with("/lib") {
                Err(std::io::Error::other("share went away"))
            } else {
                Ok(p.to_path_buf())
            }
        };
        let why = forbidden_destination_with(Path::new("/x/out.png"), &forbidden, root_fails)
            .expect("refused");
        assert!(why.contains("Eagle.library"), "{why}");
        // An unresolvable destination is refused even when no folder is protected.
        assert!(forbidden_destination_with(Path::new("/x/out.png"), &[], broken).is_some());
        let ok = |p: &Path| -> std::io::Result<PathBuf> { Ok(p.to_path_buf()) };
        assert!(forbidden_destination_with(Path::new("/x/out.png"), &forbidden, ok).is_none());
        assert!(
            forbidden_destination_with(Path::new("/lib/Eagle.library/a.png"), &forbidden, ok)
                .is_some()
        );
    }

    #[test]
    fn a_refused_destination_creates_no_folders() {
        let dir = scratch("refused-no-dirs");
        let src = sample(&dir, "src.png");
        let library = dir.join("Eagle.library");
        std::fs::create_dir_all(&library).expect("library");
        let inside = library.join("new").join("deeper").join("copy.png");
        let err = render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &inside,
            "png",
            std::slice::from_ref(&library),
            false,
        )
        .expect_err("refused");
        assert!(err.contains("outside the library"), "{err}");
        assert!(
            !library.join("new").exists(),
            "no folder was created inside the library"
        );
        // An allowed fallback location is created on demand.
        let fallback = dir.join("exports").join("deeper").join("copy.png");
        assert!(
            render_to_path(
                &src,
                &ItemEdit::default().rotate_cw(),
                &fallback,
                "png",
                &[],
                false
            )
            .is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_colour_profile_survives_an_edited_copy() {
        let dir = scratch("icc");
        let src = dir.join("src.png");
        // A PNG carrying a (fake but well-formed enough to round-trip) ICC profile.
        let img = RgbaImage::from_pixel(8, 4, Rgba([10, 20, 30, 255]));
        let profile = vec![7u8; 128];
        {
            use image::ImageEncoder as _;
            let mut bytes = Vec::new();
            let mut enc = image::codecs::png::PngEncoder::new(&mut bytes);
            image::ImageEncoder::set_icc_profile(&mut enc, profile.clone()).expect("icc");
            enc.write_image(img.as_raw(), 8, 4, image::ExtendedColorType::Rgba8)
                .expect("encode");
            std::fs::write(&src, bytes).expect("write");
        }
        let encoded =
            encode_edited_with_meta(&src, &ItemEdit::default().rotate_cw(), OutFormat::Png)
                .expect("encode");
        assert!(encoded.meta.icc, "profile carried over");
        let (_, meta) = assets::open_image_for_edit_with_meta(&src).expect("source");
        assert_eq!(meta.icc.as_deref(), Some(profile.as_slice()));
        let out = dir.join("out.png");
        std::fs::write(&out, &encoded.bytes).expect("write");
        let (img, out_meta) = assets::open_image_for_edit_with_meta(&out).expect("copy");
        assert_eq!(out_meta.icc.as_deref(), Some(profile.as_slice()));
        assert_eq!(img.dimensions(), (4, 8));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animated_webp_is_recognised_by_its_anim_chunk() {
        let dir = scratch("anim");
        let still = dir.join("still.webp");
        let mut bytes = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut bytes)
            .encode(&[0u8; 16], 2, 2, image::ExtendedColorType::Rgba8)
            .expect("encode");
        std::fs::write(&still, &bytes).expect("write");
        assert!(!is_animated_webp(&still));
        let anim = dir.join("anim.webp");
        let mut fake = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02\0\0\0\0\0\0\0\0\0ANIM".to_vec();
        fake.extend_from_slice(&[0; 8]);
        std::fs::write(&anim, fake).expect("write");
        assert!(is_animated_webp(&anim));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_edited_jpeg_keeps_its_exif_but_is_not_turned_a_second_time() {
        let dir = scratch("exif-copy");
        // Stored sideways (8 × 4) with orientation 6: the viewer shows it upright, 4 × 8.
        let src = dir.join("camera.jpg");
        std::fs::write(&src, exif_jpeg_bytes(8, 4, 6)).expect("write");
        assert_eq!(
            assets::open_image_for_edit(&src)
                .expect("decode")
                .dimensions(),
            (4, 8)
        );
        // Turn the upright picture once more: the copy must be 8 × 4 upright pixels.
        let dest = dir.join("out.jpg");
        let done = render_to_path(
            &src,
            &ItemEdit::default().rotate_cw(),
            &dest,
            "jpg",
            &[],
            true,
        )
        .expect("render");
        assert_eq!(done.size, (8, 4));
        assert!(done.meta.exif, "the EXIF block is carried over");
        // Re-opening honours any orientation tag left in the file: it must say "upright", or the
        // copy would be turned a second time by every viewer.
        let (reopened, meta) = assets::open_image_for_edit_with_meta(&dest).expect("reopen");
        assert_eq!(reopened.dimensions(), (8, 4));
        assert!(meta.exif.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
