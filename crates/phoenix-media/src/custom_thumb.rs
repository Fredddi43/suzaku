//! Shared custom-thumbnail write, snapshot, and reset filesystem pipeline used by both
//! `phoenix-desktop` and `phoenixd`.
//!
//! Enforces every safety invariant in one place:
//! - Plain single-component `eagle_id` (no traversal, separators, or Windows drive prefixes).
//! - Rejects symlinks/junctions at `data_dir`, `uploads`, `<eagle_id>.info`, and target files.
//! - Refuses writing or removing inside an adopted Eagle library root (outside `<root>/suzaku/`).
//! - Canonical containment of `<eagle_id>.info` inside `<data_dir>/uploads`.
//! - Never overwrites or deletes the item's original file, even when the original is named
//!   `*_thumbnail.*` (e.g. `foo_thumbnail.png`), falling back to `{eagle_id}_thumbnail.{ext}`
//!   or `{eagle_id}_custom_thumbnail.{ext}` as needed.
//! - Atomic replacement via exclusive temporary files (`phoenix_core::atomic_fs`).

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use phoenix_core::atomic_fs::{WriteOptions, is_plain_file_name, require_plain, uploads_allowed};

use crate::ingest::Thumb;

/// Sidecar thumbnail extensions recognized for stale cleanup, snapshot reads, and reset removal.
pub const SIDECAR_EXTS: [&str; 6] = ["png", "webp", "jpg", "jpeg", "gif", "avif"];

/// Item and storage paths describing where Suzaku's own uploads thumbnail sidecar lives.
#[derive(Debug, Clone, Copy)]
pub struct CustomThumbTarget<'a> {
    /// Library data directory (`<data_dir>`), whose child `uploads/` stores Suzaku-owned files.
    pub data_dir: &'a Path,
    /// Optional adopted Eagle library root; `uploads` must never point inside it (outside `suzaku/`).
    pub library_root: Option<&'a Path>,
    /// Require `data_dir` to already exist (portable libraries on removable drives must not
    /// recreate their directory on an unmounted mount point).
    pub require_existing_data_dir: bool,
    /// Item's Eagle ID (forms `<data_dir>/uploads/<eagle_id>.info`).
    pub eagle_id: &'a str,
    /// Item's current display/base name.
    pub item_name: &'a str,
    /// Item's extension without a leading dot (may be empty).
    pub item_ext: &'a str,
}

/// Errors returned by the shared custom-thumbnail filesystem operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomThumbError {
    /// Unsafe item id/extension, symlink/junction violation, or uploads inside an adopted Eagle root.
    Forbidden(String),
    /// Portable library drive is disconnected (`data_dir` missing when `require_existing_data_dir`).
    Unreachable(String),
    /// Unexpected filesystem I/O error.
    Io(String),
}

impl fmt::Display for CustomThumbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden(msg) | Self::Unreachable(msg) | Self::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CustomThumbError {}

/// Summary returned by [`remove_custom_thumbnails`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoveThumbReport {
    /// Canonical paths of sidecar files removed from `<data_dir>/uploads/<eagle_id>.info/`.
    pub removed_paths: Vec<PathBuf>,
    /// `true` when `<eagle_id>.info/` became empty and was removed.
    pub info_dir_removed: bool,
}

/// Snapshot of an existing uploads thumbnail sidecar returned by [`read_uploads_thumbnail_sidecar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadsThumbSidecar {
    pub path: PathBuf,
    pub ext: String,
    pub bytes: Vec<u8>,
}

/// Tri-state result of [`read_uploads_thumbnail_sidecar`] so callers never confuse an oversized
/// existing sidecar (`TooLarge`) with an absent sidecar (`Missing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidecarRead {
    /// No thumbnail sidecar exists under `<data_dir>/uploads/<eagle_id>.info/`.
    Missing,
    /// An existing thumbnail sidecar was read within the caller's byte budget.
    Present(UploadsThumbSidecar),
    /// A thumbnail sidecar exists on disk, but exceeds the caller's byte budget.
    TooLarge,
}

fn is_sidecar_ext(ext: &str) -> bool {
    SIDECAR_EXTS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(ext))
}

fn split_stem_ext(file_name: &str) -> (&str, Option<&str>) {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (file_name, None),
    }
}

/// Returns `true` when `file_name` looks like a thumbnail sidecar (`*_thumbnail.{ext}` or
/// `_thumbnail.{ext}`) with a recognized image sidecar extension.
fn is_sidecar_thumbnail_name(file_name: &str) -> bool {
    let (stem, Some(ext)) = split_stem_ext(file_name) else {
        return false;
    };
    is_sidecar_ext(ext) && (stem == "_thumbnail" || stem.ends_with("_thumbnail"))
}

/// Validates `eagle_id`, `data_dir`, `uploads`, and `uploads_allowed` without creating directories.
fn validate_uploads_paths(target: &CustomThumbTarget<'_>) -> Result<PathBuf, CustomThumbError> {
    if !is_plain_file_name(target.eagle_id) {
        return Err(CustomThumbError::Forbidden(
            "item id is not a safe directory name".into(),
        ));
    }
    require_plain(target.data_dir)
        .map_err(|_| CustomThumbError::Forbidden("data directory must not be a symlink".into()))?;
    if target.require_existing_data_dir && !target.data_dir.is_dir() {
        return Err(CustomThumbError::Unreachable(
            "Reconnect the drive containing this library before updating its thumbnail.".into(),
        ));
    }
    let uploads = target.data_dir.join("uploads");
    require_plain(&uploads).map_err(|_| {
        CustomThumbError::Forbidden("uploads directory must not be a symlink".into())
    })?;
    if !uploads_allowed(&uploads, target.library_root) {
        return Err(CustomThumbError::Forbidden(
            "uploads directory is inside an adopted Eagle library; refusing to touch thumbnails"
                .into(),
        ));
    }
    Ok(uploads)
}

/// Resolves an existing `<data_dir>/uploads/<eagle_id>.info` directory, verifying symlink safety
/// and canonical containment under `uploads/`. Returns `Ok(None)` if it does not exist.
fn existing_info_dir(target: &CustomThumbTarget<'_>) -> Result<Option<PathBuf>, CustomThumbError> {
    let uploads = validate_uploads_paths(target)?;
    if !uploads.is_dir() {
        return Ok(None);
    }
    let canon_uploads = uploads
        .canonicalize()
        .map_err(|err| CustomThumbError::Io(format!("canonicalize uploads dir: {err}")))?;
    if !uploads_allowed(&canon_uploads, target.library_root) {
        return Err(CustomThumbError::Forbidden(
            "uploads directory resolves inside an adopted Eagle library; refusing to touch thumbnails"
                .into(),
        ));
    }
    let info_dir = canon_uploads.join(format!("{}.info", target.eagle_id));
    require_plain(&info_dir).map_err(|_| {
        CustomThumbError::Forbidden("item uploads directory must not be a symlink".into())
    })?;
    if !info_dir.is_dir() {
        return Ok(None);
    }
    let canon_info_dir = info_dir
        .canonicalize()
        .map_err(|err| CustomThumbError::Io(format!("canonicalize uploads info dir: {err}")))?;
    if !canon_info_dir.starts_with(&canon_uploads) {
        return Err(CustomThumbError::Forbidden(
            "item uploads directory escapes the uploads root".into(),
        ));
    }
    Ok(Some(canon_info_dir))
}

/// Ensures `<data_dir>/uploads/<eagle_id>.info` exists, verifying symlink safety and canonical
/// containment under `uploads/`.
fn ensure_info_dir(target: &CustomThumbTarget<'_>) -> Result<PathBuf, CustomThumbError> {
    let uploads = validate_uploads_paths(target)?;
    fs::create_dir_all(&uploads)
        .map_err(|err| CustomThumbError::Io(format!("create uploads dir: {err}")))?;
    let canon_uploads = uploads
        .canonicalize()
        .map_err(|err| CustomThumbError::Io(format!("canonicalize uploads dir: {err}")))?;
    if !uploads_allowed(&canon_uploads, target.library_root) {
        return Err(CustomThumbError::Forbidden(
            "uploads directory resolves inside an adopted Eagle library; refusing to touch thumbnails"
                .into(),
        ));
    }
    let info_dir = canon_uploads.join(format!("{}.info", target.eagle_id));
    require_plain(&info_dir).map_err(|_| {
        CustomThumbError::Forbidden("item uploads directory must not be a symlink".into())
    })?;
    fs::create_dir_all(&info_dir)
        .map_err(|err| CustomThumbError::Io(format!("create uploads info dir: {err}")))?;
    let canon_info_dir = info_dir
        .canonicalize()
        .map_err(|err| CustomThumbError::Io(format!("canonicalize uploads info dir: {err}")))?;
    if !canon_info_dir.starts_with(&canon_uploads) {
        return Err(CustomThumbError::Forbidden(
            "item uploads directory escapes the uploads root".into(),
        ));
    }
    Ok(canon_info_dir)
}

/// Finds the canonical path of the item's original file inside `canon_info_dir` (if present).
///
/// Checks exact `{item_name}.{item_ext}` first so legitimate originals whose own name ends in
/// `_thumbnail` (e.g. `foo_thumbnail.png`) are always recognized and protected from overwrite
/// or deletion.
pub fn find_uploads_original(
    canon_info_dir: &Path,
    item_name: &str,
    item_ext: &str,
) -> Option<PathBuf> {
    let clean_ext = item_ext.trim_start_matches('.');
    let wanted = if clean_ext.is_empty() {
        item_name.to_string()
    } else {
        format!("{item_name}.{clean_ext}")
    };
    if is_plain_file_name(&wanted) {
        let direct = canon_info_dir.join(&wanted);
        if direct.is_file()
            && require_plain(&direct).is_ok()
            && let Ok(canon) = direct.canonicalize()
            && canon.starts_with(canon_info_dir)
        {
            return Some(canon);
        }
    }

    let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
    let entries = fs::read_dir(canon_info_dir).ok()?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if require_plain(&path).is_err() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') || fname.eq_ignore_ascii_case("metadata.json") {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        files.push((path, fname, size));
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));

    let is_thumb = |f: &str| split_stem_ext(f).0.ends_with("_thumbnail");
    let originals: Vec<&(PathBuf, String, u64)> =
        files.iter().filter(|(_, f, _)| !is_thumb(f)).collect();

    let picked = files
        .iter()
        .find(|(_, f, _)| *f == wanted)
        .or_else(|| {
            files
                .iter()
                .find(|(_, f, _)| f.eq_ignore_ascii_case(&wanted))
        })
        .or_else(|| {
            originals
                .iter()
                .copied()
                .find(|(_, f, _)| split_stem_ext(f).0 == item_name)
        })
        .or_else(|| {
            (!clean_ext.is_empty()).then(|| {
                originals.iter().copied().find(|(_, f, _)| {
                    split_stem_ext(f)
                        .1
                        .is_some_and(|e| e.eq_ignore_ascii_case(clean_ext))
                })
            })?
        })
        .or_else(|| originals.iter().copied().max_by_key(|(_, _, size)| *size))
        .map(|(p, _, _)| p.clone())?;

    let canon = picked.canonicalize().ok()?;
    canon.starts_with(canon_info_dir).then_some(canon)
}

/// Checks whether `file_name` matches one of the sidecar stems Suzaku/Eagle write for `target`.
fn matches_known_sidecar(
    file_name: &str,
    target: &CustomThumbTarget<'_>,
    existing_original: Option<&Path>,
) -> bool {
    let (stem, Some(ext)) = split_stem_ext(file_name) else {
        return false;
    };
    if !is_sidecar_ext(ext) {
        return false;
    }
    if stem == "_thumbnail" {
        return true;
    }
    if is_plain_file_name(target.item_name)
        && !target.item_name.ends_with("_thumbnail")
        && stem == format!("{}_thumbnail", target.item_name)
    {
        return true;
    }
    if stem == format!("{}_thumbnail", target.eagle_id)
        || stem == format!("{}_custom_thumbnail", target.eagle_id)
    {
        return true;
    }
    if let Some(orig_stem) = existing_original
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        && !orig_stem.ends_with("_thumbnail")
        && stem == format!("{orig_stem}_thumbnail")
    {
        return true;
    }
    false
}

/// Whether `file_name` is safe to treat as a removable/readable thumbnail sidecar in
/// `canon_info_dir`. When `existing_original` is located in `canon_info_dir` (or this specific
/// item has an adopted Eagle `<library_root>/images/<eagle_id>.info` directory), any
/// `*_thumbnail.{ext}` file other than `existing_original` is a sidecar. Otherwise, only known
/// sidecar stems are matched so a renamed uploaded original whose own filename ends with
/// `_thumbnail` can never be touched.
fn is_removable_sidecar(
    file_name: &str,
    target: &CustomThumbTarget<'_>,
    existing_original: Option<&Path>,
) -> bool {
    if !is_sidecar_thumbnail_name(file_name) {
        return false;
    }
    let has_adopted_info_dir = target.library_root.is_some_and(|root| {
        root.join("images")
            .join(format!("{}.info", target.eagle_id))
            .is_dir()
    });
    if existing_original.is_some() || has_adopted_info_dir {
        return true;
    }
    matches_known_sidecar(file_name, target, existing_original)
}

/// Lists matching non-original thumbnail sidecar candidates inside `canon_info_dir`.
fn list_uploads_sidecar_candidates(
    canon_info_dir: &Path,
    target: &CustomThumbTarget<'_>,
) -> Result<Vec<(PathBuf, String)>, CustomThumbError> {
    let existing_original =
        find_uploads_original(canon_info_dir, target.item_name, target.item_ext);

    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    let entries = fs::read_dir(canon_info_dir)
        .map_err(|err| CustomThumbError::Io(format!("read uploads info dir: {err}")))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !is_removable_sidecar(&fname, target, existing_original.as_deref()) {
            continue;
        }
        if require_plain(&path).is_err() {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(canon_info_dir) || existing_original.as_ref() == Some(&canon) {
            continue;
        }
        if let Some(ext) = split_stem_ext(&fname).1 {
            candidates.push((canon, ext.to_ascii_lowercase()));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(candidates)
}

/// Lightweight check for whether any uploads thumbnail sidecar currently exists for `target`,
/// without reading file bytes.
pub fn has_uploads_thumbnail_sidecar(
    target: &CustomThumbTarget<'_>,
) -> Result<bool, CustomThumbError> {
    let Some(canon_info_dir) = existing_info_dir(target)? else {
        return Ok(false);
    };
    Ok(!list_uploads_sidecar_candidates(&canon_info_dir, target)?.is_empty())
}

/// Reads the current thumbnail sidecar inside `<data_dir>/uploads/<eagle_id>.info/` (if any),
/// never reading the item's original file. Returns [`SidecarRead::TooLarge`] when a sidecar
/// exists but exceeds `max_bytes` so callers never confuse it with [`SidecarRead::Missing`].
pub fn read_uploads_thumbnail_sidecar(
    target: &CustomThumbTarget<'_>,
    max_bytes: usize,
) -> Result<SidecarRead, CustomThumbError> {
    let Some(canon_info_dir) = existing_info_dir(target)? else {
        return Ok(SidecarRead::Missing);
    };
    let candidates = list_uploads_sidecar_candidates(&canon_info_dir, target)?;

    for (path, ext) in candidates {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() > max_bytes as u64 {
            return Ok(SidecarRead::TooLarge);
        }
        let bytes = fs::read(&path)
            .map_err(|err| CustomThumbError::Io(format!("read thumbnail sidecar: {err}")))?;
        return Ok(SidecarRead::Present(UploadsThumbSidecar {
            path,
            ext,
            bytes,
        }));
    }
    Ok(SidecarRead::Missing)
}

/// Atomically writes `thumb` into `<data_dir>/uploads/<eagle_id>.info/{stem}_thumbnail.{ext}`,
/// enforcing all safety guards and removing stale sidecar thumbnails (never touching the original).
pub fn write_custom_thumb(
    target: &CustomThumbTarget<'_>,
    thumb: &Thumb,
) -> Result<PathBuf, CustomThumbError> {
    write_custom_thumbnail_bytes(target, thumb.ext, &thumb.bytes)
}

/// Atomically writes raw thumbnail `bytes` with extension `thumb_ext` into
/// `<data_dir>/uploads/<eagle_id>.info/{stem}_thumbnail.{thumb_ext}` and removes stale sidecars.
pub fn write_custom_thumbnail_bytes(
    target: &CustomThumbTarget<'_>,
    thumb_ext: &str,
    bytes: &[u8],
) -> Result<PathBuf, CustomThumbError> {
    let ext = thumb_ext.trim_start_matches('.').to_ascii_lowercase();
    if !is_plain_file_name(&ext) || !is_sidecar_ext(&ext) {
        return Err(CustomThumbError::Forbidden(format!(
            "unsupported thumbnail extension: {thumb_ext}"
        )));
    }
    let canon_info_dir = ensure_info_dir(target)?;
    let existing_original =
        find_uploads_original(&canon_info_dir, target.item_name, target.item_ext);

    let mut stem =
        if is_plain_file_name(target.item_name) && !target.item_name.ends_with("_thumbnail") {
            target.item_name.to_string()
        } else {
            target.eagle_id.to_string()
        };
    let mut dest = canon_info_dir.join(format!("{stem}_thumbnail.{ext}"));
    let collides_with_original = |candidate: &Path| {
        existing_original.as_ref().is_some_and(|orig| {
            candidate.canonicalize().ok().as_ref() == Some(orig) || candidate == orig.as_path()
        })
    };
    if collides_with_original(&dest) {
        stem = format!("{}_custom", target.eagle_id);
        dest = canon_info_dir.join(format!("{stem}_thumbnail.{ext}"));
    }
    if collides_with_original(&dest) {
        return Err(CustomThumbError::Forbidden(
            "custom thumbnail path collides with the item's original file".into(),
        ));
    }

    require_plain(&dest)
        .map_err(|_| CustomThumbError::Forbidden("thumbnail path must not be a symlink".into()))?;
    phoenix_core::atomic_fs::write(&dest, bytes, WriteOptions::CACHE)
        .map_err(|err| CustomThumbError::Io(format!("write custom thumbnail: {err}")))?;
    let canon_dest = dest
        .canonicalize()
        .map_err(|err| CustomThumbError::Io(format!("canonicalize custom thumbnail: {err}")))?;
    if !canon_dest.starts_with(&canon_info_dir) {
        return Err(CustomThumbError::Forbidden(
            "custom thumbnail path escapes the uploads item directory".into(),
        ));
    }

    // Remove stale sidecar thumbnails in `canon_info_dir`, never touching `canon_dest` or
    // `existing_original`.
    if let Ok(entries) = fs::read_dir(&canon_info_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().into_owned();
            if !is_removable_sidecar(&fname, target, existing_original.as_deref()) {
                continue;
            }
            if require_plain(&path).is_err() {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(&canon_info_dir)
                || canon == canon_dest
                || existing_original.as_ref() == Some(&canon)
            {
                continue;
            }
            let _ = fs::remove_file(canon);
        }
    }

    Ok(canon_dest)
}

/// Removes any custom thumbnail sidecar(s) inside `<data_dir>/uploads/<eagle_id>.info/`,
/// never touching the adopted Eagle library or any original file (even originals named
/// `*_thumbnail.*`). Removes `<eagle_id>.info/` if it becomes completely empty.
pub fn remove_custom_thumbnails(
    target: &CustomThumbTarget<'_>,
) -> Result<RemoveThumbReport, CustomThumbError> {
    let Some(canon_info_dir) = existing_info_dir(target)? else {
        return Ok(RemoveThumbReport::default());
    };
    let existing_original =
        find_uploads_original(&canon_info_dir, target.item_name, target.item_ext);

    let mut report = RemoveThumbReport::default();
    let entries = fs::read_dir(&canon_info_dir)
        .map_err(|err| CustomThumbError::Io(format!("read uploads info dir: {err}")))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !is_removable_sidecar(&fname, target, existing_original.as_deref()) {
            continue;
        }
        require_plain(&path).map_err(|_| {
            CustomThumbError::Forbidden("thumbnail sidecar path must not be a symlink".into())
        })?;
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let canon = path
            .canonicalize()
            .map_err(|err| CustomThumbError::Io(format!("canonicalize sidecar: {err}")))?;
        if !canon.starts_with(&canon_info_dir) {
            return Err(CustomThumbError::Forbidden(
                "thumbnail sidecar escapes the uploads item directory".into(),
            ));
        }
        if existing_original.as_ref() == Some(&canon) {
            continue;
        }
        fs::remove_file(&canon)
            .map_err(|err| CustomThumbError::Io(format!("remove custom thumbnail: {err}")))?;
        report.removed_paths.push(canon);
    }

    if existing_original.is_none() && fs::remove_dir(&canon_info_dir).is_ok() {
        report.info_dir_removed = true;
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target<'a>(
        data_dir: &'a Path,
        library_root: Option<&'a Path>,
        eagle_id: &'a str,
        item_name: &'a str,
        item_ext: &'a str,
    ) -> CustomThumbTarget<'a> {
        CustomThumbTarget {
            data_dir,
            library_root,
            require_existing_data_dir: false,
            eagle_id,
            item_name,
            item_ext,
        }
    }

    #[test]
    fn write_and_remove_custom_thumb_cleans_stale_and_prunes_empty_dir() {
        let dir = tempfile::tempdir().unwrap();
        let eagle_root = dir.path().join("adopted.library");
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&eagle_root).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        let t = target(&data_dir, Some(&eagle_root), "ITEM0001", "sunset", "jpg");
        let first = write_custom_thumbnail_bytes(&t, "jpg", b"jpg-bytes").unwrap();
        assert!(first.ends_with("sunset_thumbnail.jpg"));
        assert_eq!(fs::read(&first).unwrap(), b"jpg-bytes");

        // Writing a WebP custom thumb replaces and removes the stale JPG sidecar.
        let second = write_custom_thumbnail_bytes(&t, "webp", b"webp-bytes").unwrap();
        assert!(second.ends_with("sunset_thumbnail.webp"));
        assert!(!first.exists(), "stale jpg sidecar removed");
        assert_eq!(fs::read(&second).unwrap(), b"webp-bytes");

        // Snapshot reader returns Present for within-budget sidecar and TooLarge when over cap.
        assert!(has_uploads_thumbnail_sidecar(&t).unwrap());
        let SidecarRead::Present(snap) = read_uploads_thumbnail_sidecar(&t, 1024).unwrap() else {
            panic!("expected Present sidecar snapshot");
        };
        assert_eq!(snap.ext, "webp");
        assert_eq!(snap.bytes, b"webp-bytes");
        assert_eq!(
            read_uploads_thumbnail_sidecar(&t, 4).unwrap(),
            SidecarRead::TooLarge
        );

        // Reset removes the sidecar and prunes the now-empty uploads/<id>.info directory.
        let report = remove_custom_thumbnails(&t).unwrap();
        assert_eq!(report.removed_paths, vec![second]);
        assert!(report.info_dir_removed);
        assert!(!data_dir.join("uploads").join("ITEM0001.info").exists());
        assert!(!has_uploads_thumbnail_sidecar(&t).unwrap());
        assert_eq!(
            read_uploads_thumbnail_sidecar(&t, 1024).unwrap(),
            SidecarRead::Missing
        );
    }

    #[test]
    fn refuses_uploads_inside_adopted_eagle_library() {
        let dir = tempfile::tempdir().unwrap();
        let eagle_root = dir.path().join("adopted.library");
        fs::create_dir_all(&eagle_root).unwrap();

        // data_dir == eagle_root puts uploads at `<eagle_root>/uploads`, which is forbidden.
        let bad = target(&eagle_root, Some(&eagle_root), "ITEM0001", "photo", "png");
        let err = write_custom_thumbnail_bytes(&bad, "jpg", b"x").unwrap_err();
        assert!(matches!(err, CustomThumbError::Forbidden(_)), "{err:?}");

        let err = remove_custom_thumbnails(&bad).unwrap_err();
        assert!(matches!(err, CustomThumbError::Forbidden(_)), "{err:?}");

        // `<eagle_root>/suzaku` IS allowed.
        let suzaku_data = eagle_root.join("suzaku");
        fs::create_dir_all(&suzaku_data).unwrap();
        let good = target(&suzaku_data, Some(&eagle_root), "ITEM0001", "photo", "png");
        let written = write_custom_thumbnail_bytes(&good, "jpg", b"ok").unwrap();
        assert!(written.starts_with(suzaku_data.canonicalize().unwrap().join("uploads")));
    }

    #[test]
    fn refuses_unsafe_eagle_id_and_missing_portable_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        for bad_id in ["", ".", "..", "a/b", "a\\b", "x\0y"] {
            let t = target(dir.path(), None, bad_id, "photo", "png");
            assert!(matches!(
                write_custom_thumbnail_bytes(&t, "jpg", b"x"),
                Err(CustomThumbError::Forbidden(_))
            ));
        }

        let missing = dir.path().join("unmounted");
        let portable = CustomThumbTarget {
            data_dir: &missing,
            library_root: None,
            require_existing_data_dir: true,
            eagle_id: "ITEM0001",
            item_name: "photo",
            item_ext: "png",
        };
        assert!(matches!(
            write_custom_thumbnail_bytes(&portable, "jpg", b"x"),
            Err(CustomThumbError::Unreachable(_))
        ));
    }

    #[test]
    fn never_overwrites_or_deletes_original_named_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let info = dir.path().join("uploads").join("ORIG0001.info");
        fs::create_dir_all(&info).unwrap();
        let orig = info.join("foo_thumbnail.png");
        fs::write(&orig, b"precious-original").unwrap();

        let t = target(dir.path(), None, "ORIG0001", "foo_thumbnail", "png");
        let written = write_custom_thumbnail_bytes(&t, "jpg", b"custom-cover").unwrap();
        assert!(written.ends_with("ORIG0001_thumbnail.jpg"));
        assert_eq!(fs::read(&orig).unwrap(), b"precious-original");

        // Snapshot reader reads the custom sidecar, NOT the original.
        let SidecarRead::Present(snap) = read_uploads_thumbnail_sidecar(&t, 1024).unwrap() else {
            panic!("expected Present sidecar snapshot");
        };
        assert_eq!(snap.bytes, b"custom-cover");

        // Reset removes ONLY the custom sidecar and preserves the original & directory.
        let report = remove_custom_thumbnails(&t).unwrap();
        assert_eq!(report.removed_paths, vec![written]);
        assert!(!report.info_dir_removed);
        assert_eq!(fs::read(&orig).unwrap(), b"precious-original");

        // Even when the original itself is named `{eagle_id}_thumbnail.png`, fallback uses
        // `{eagle_id}_custom_thumbnail.{ext}` and reset protects the original.
        let info2 = dir.path().join("uploads").join("ORIG0002.info");
        fs::create_dir_all(&info2).unwrap();
        let orig2 = info2.join("ORIG0002_thumbnail.jpg");
        fs::write(&orig2, b"original-exact-collision").unwrap();
        let t2 = target(dir.path(), None, "ORIG0002", "ORIG0002_thumbnail", "jpg");
        let written2 = write_custom_thumbnail_bytes(&t2, "jpg", b"custom2").unwrap();
        assert!(written2.ends_with("ORIG0002_custom_thumbnail.jpg"));
        assert_eq!(fs::read(&orig2).unwrap(), b"original-exact-collision");
        let report2 = remove_custom_thumbnails(&t2).unwrap();
        assert_eq!(report2.removed_paths, vec![written2]);
        assert_eq!(fs::read(&orig2).unwrap(), b"original-exact-collision");

        // Even inside an adopted library, a Suzaku-uploaded original named `foo_thumbnail.png`
        // that was later renamed to `sunset` is NEVER deleted during set or reset.
        let eagle_root = dir.path().join("adopted.library");
        fs::create_dir_all(eagle_root.join("images")).unwrap();
        let info3 = dir.path().join("uploads").join("ORIG0003.info");
        fs::create_dir_all(&info3).unwrap();
        let orig3 = info3.join("foo_thumbnail.png");
        fs::write(&orig3, b"renamed-upload-original").unwrap();
        let t3 = target(dir.path(), Some(&eagle_root), "ORIG0003", "sunset", "png");
        let written3 = write_custom_thumbnail_bytes(&t3, "jpg", b"custom3").unwrap();
        assert!(written3.ends_with("sunset_thumbnail.jpg"));
        assert_eq!(fs::read(&orig3).unwrap(), b"renamed-upload-original");
        let report3 = remove_custom_thumbnails(&t3).unwrap();
        assert_eq!(report3.removed_paths, vec![written3]);
        assert_eq!(fs::read(&orig3).unwrap(), b"renamed-upload-original");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_uploads_info_dir_and_sidecar() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();

        // 1. Symlinked uploads directory.
        let data1 = dir.path().join("d1");
        fs::create_dir_all(&data1).unwrap();
        symlink(&outside, data1.join("uploads")).unwrap();
        let t1 = target(&data1, None, "ITEM0001", "a", "png");
        assert!(matches!(
            write_custom_thumbnail_bytes(&t1, "jpg", b"x"),
            Err(CustomThumbError::Forbidden(_))
        ));
        assert!(matches!(
            remove_custom_thumbnails(&t1),
            Err(CustomThumbError::Forbidden(_))
        ));

        // 2. Symlinked `<id>.info` directory.
        let data2 = dir.path().join("d2");
        fs::create_dir_all(data2.join("uploads")).unwrap();
        symlink(&outside, data2.join("uploads").join("ITEM0001.info")).unwrap();
        let t2 = target(&data2, None, "ITEM0001", "a", "png");
        assert!(matches!(
            write_custom_thumbnail_bytes(&t2, "jpg", b"x"),
            Err(CustomThumbError::Forbidden(_))
        ));
        assert!(matches!(
            remove_custom_thumbnails(&t2),
            Err(CustomThumbError::Forbidden(_))
        ));

        // 3. Symlinked sidecar target file.
        let data3 = dir.path().join("d3");
        let info3 = data3.join("uploads").join("ITEM0001.info");
        fs::create_dir_all(&info3).unwrap();
        let victim = outside.join("victim.jpg");
        fs::write(&victim, b"keep").unwrap();
        symlink(&victim, info3.join("a_thumbnail.jpg")).unwrap();
        let t3 = target(&data3, None, "ITEM0001", "a", "png");
        assert!(matches!(
            write_custom_thumbnail_bytes(&t3, "jpg", b"x"),
            Err(CustomThumbError::Forbidden(_))
        ));
        assert!(matches!(
            remove_custom_thumbnails(&t3),
            Err(CustomThumbError::Forbidden(_))
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
    }
}
