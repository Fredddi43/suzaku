//! Clean-room `.eaglepack` ZIP archive exporter and importer.
//!
//! An `.eaglepack` archive is a ZIP container holding curated items together with
//! their metadata (tags, URLs, annotations, ratings, palettes, dimensions,
//! duration, timestamps, comments) and preserved folder hierarchy:
//! - Root `pack.json`: `{ folders, images, tagsGroups, modificationTime, applicationVersion }`
//! - Per-item directory `images/<id>.info/`:
//!   - `metadata.json` (`EagleItemMetadata`, including `comments`)
//!   - `<safe_stem>.<ext>` (original media payload)
//!   - `<safe_stem>_thumbnail.<thumb_ext>` (optional thumbnail sidecar)
//!
//! Security invariants:
//! - **Export** refuses or excludes any item belonging to a currently locked
//!   password-protected folder, excludes locked folders from the hierarchy, and
//!   strips folder password metadata before writing `pack.json`.
//! - **Import** rejects zip-slip / path traversal (`..`, absolute paths, drive
//!   letters, backslashes escaping root), symlink and special-file entries, and
//!   zip bombs (enforcing entry count, per-entry, JSON, and total uncompressed
//!   byte caps via streaming `Read::take` rather than trusting ZIP header sizes).
//! - All extraction runs inside a private `TempDir` so a failed import leaves no
//!   partial artifacts behind.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use phoenix_core::{Folder, FolderId, Item, ItemComment, PhoenixError, Result, TagId, now_ms};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::asset_name::{payload_name, safe_extension, synced_stem};
use crate::exporter::{eagle_item_metadata, safe_eagle_id};
use crate::parser::{EagleItemMetadata, parse_item_metadata_bytes};
use crate::root_meta::{
    EagleFolderNode, EagleTagGroupNode, parse_root_metadata_json, unflatten_folders_to_eagle,
};

/// Safety limits enforced on import, and checked before export so that Suzaku never writes an
/// archive it would refuse to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EaglepackLimits {
    /// Maximum number of entries allowed in a single archive.
    pub max_entries: usize,
    /// Maximum uncompressed bytes allowed for any single non-JSON entry.
    pub max_entry_bytes: u64,
    /// Maximum uncompressed bytes allowed for any JSON metadata entry (`pack.json`, `metadata.json`).
    pub max_json_bytes: u64,
    /// Maximum total uncompressed bytes across the entire archive.
    pub max_total_bytes: u64,
}

impl Default for EaglepackLimits {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_entry_bytes: 512 * 1024 * 1024,      // 512 MiB
            max_json_bytes: 32 * 1024 * 1024,        // 32 MiB
            max_total_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
        }
    }
}

impl EaglepackLimits {
    /// The size cap for the entry at `rel`.
    fn entry_cap(&self, rel: &Path) -> u64 {
        if is_manifest_or_metadata_path(rel) {
            self.max_json_bytes
        } else {
            self.max_entry_bytes
        }
    }
}

/// Counts planned export entries against the import limits.
struct ExportBudget {
    limits: EaglepackLimits,
    entries: usize,
    total_bytes: u64,
}

impl ExportBudget {
    fn add(&mut self, entry_path: &str, bytes: u64) -> Result<()> {
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            return Err(PhoenixError::InvalidInput(format!(
                "too many files for one archive (limit {}); export fewer items at once",
                self.limits.max_entries
            )));
        }
        let cap = self.limits.entry_cap(Path::new(entry_path));
        if bytes > cap {
            return Err(PhoenixError::InvalidInput(format!(
                "{entry_path} is too large for an archive (limit {} per file)",
                size_label(cap)
            )));
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        if self.total_bytes > self.limits.max_total_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "the selection is too large for one archive (limit {} in total); export fewer items at once",
                size_label(self.limits.max_total_bytes)
            )));
        }
        Ok(())
    }
}

fn size_label(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MiB", bytes / (1024 * 1024))
    } else {
        format!("{bytes} bytes")
    }
}

/// Root `pack.json` manifest written to `.eaglepack` archives.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EaglepackManifest {
    #[serde(default)]
    pub folders: Vec<EagleFolderNode>,
    #[serde(default)]
    pub images: Vec<EagleItemMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags_groups: Vec<EagleTagGroupNode>,
    #[serde(default)]
    pub modification_time: i64,
    #[serde(default)]
    pub application_version: String,
}

/// One item to pack into a `.eaglepack` archive.
#[derive(Debug, Clone)]
pub struct EaglepackExportItem {
    pub item: Item,
    pub comments: Vec<ItemComment>,
    pub original_path: Option<PathBuf>,
    pub thumbnail_path: Option<PathBuf>,
}

/// Summary returned by [`write_eaglepack`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EaglepackExportReport {
    pub archive: PathBuf,
    pub items: usize,
    pub folders: usize,
    pub files_written: usize,
    /// Items without an original, and items left out because their extension is unusable.
    pub missing: usize,
    pub excluded_locked: usize,
}

/// One validated, extracted item from a `.eaglepack` archive.
#[derive(Debug, Clone)]
pub struct ExtractedPackItem {
    pub metadata: EagleItemMetadata,
    pub original_path: PathBuf,
    pub thumbnail_path: Option<PathBuf>,
}

/// Safely extracted `.eaglepack` contents inside a private temporary directory.
/// Dropping this value cleans up the temporary directory automatically.
#[derive(Debug)]
pub struct ExtractedEaglepack {
    _temp_dir: tempfile::TempDir,
    pub folders: Vec<EagleFolderNode>,
    pub tags_groups: Vec<EagleTagGroupNode>,
    pub items: Vec<ExtractedPackItem>,
}

/// Returns `true` when `path` has a `.eaglepack` extension (case-insensitive).
pub fn is_eaglepack_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("eaglepack"))
}

/// Writes `items` and their preserved folder subtree into a `.eaglepack` ZIP archive at `dest`.
///
/// Any item belonging to a folder in `excluded_folders` is never exported; if every requested item
/// belongs to a locked folder, returns `PhoenixError::InvalidInput` without creating `dest`.
/// Folder password metadata is always stripped from the exported folder tree. A selection beyond
/// the default [`EaglepackLimits`] is refused before anything is written.
pub fn write_eaglepack(
    dest: &Path,
    folders: &[Folder],
    tag_names: &HashMap<TagId, String>,
    tag_groups: &[EagleTagGroupNode],
    items: &[EaglepackExportItem],
    excluded_folders: &HashSet<FolderId>,
    progress: impl FnMut(usize, usize),
) -> Result<EaglepackExportReport> {
    write_eaglepack_with_limits(
        dest,
        folders,
        tag_names,
        tag_groups,
        items,
        excluded_folders,
        EaglepackLimits::default(),
        progress,
    )
}

/// One archive item, sized and named before the archive is opened.
struct PlannedItem<'a> {
    ext: &'a str,
    meta_entry: (String, Vec<u8>),
    payload: Option<(String, &'a Path)>,
    thumbnail: Option<(String, &'a Path)>,
}

#[allow(clippy::too_many_arguments)]
fn write_eaglepack_with_limits(
    dest: &Path,
    folders: &[Folder],
    tag_names: &HashMap<TagId, String>,
    tag_groups: &[EagleTagGroupNode],
    items: &[EaglepackExportItem],
    excluded_folders: &HashSet<FolderId>,
    limits: EaglepackLimits,
    mut progress: impl FnMut(usize, usize),
) -> Result<EaglepackExportReport> {
    if items.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "no items selected to export".into(),
        ));
    }

    // Expand excluded_folders to cover all descendants as defense in depth.
    let blocked_folders = expand_excluded_folders(folders, excluded_folders);

    let mut exportable: Vec<&EaglepackExportItem> = Vec::with_capacity(items.len());
    let mut excluded_locked = 0usize;
    let mut missing = 0usize;
    for entry in items {
        if entry
            .item
            .folders
            .iter()
            .any(|fid| blocked_folders.contains(fid))
        {
            excluded_locked += 1;
        } else if !safe_extension(&entry.item.ext) {
            missing += 1;
        } else {
            exportable.push(entry);
        }
    }

    if exportable.is_empty() && missing > 0 {
        return Err(PhoenixError::InvalidInput(
            "no selected item has a usable file extension".into(),
        ));
    }
    if exportable.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "cannot export items belonging to locked password-protected folders".into(),
        ));
    }

    // Retain only non-locked folders referenced by exportable items plus their ancestors.
    let kept_folders = prune_folder_hierarchy(folders, &exportable, &blocked_folders);
    let folder_eagle_ids: HashMap<FolderId, String> = kept_folders
        .iter()
        .map(|f| {
            let id = f
                .eagle_id
                .as_ref()
                .map_or_else(|| f.id.0.to_string(), |e| e.0.clone());
            (f.id, id)
        })
        .collect();

    let mut eagle_folders = unflatten_folders_to_eagle(&kept_folders);
    strip_folder_passwords(&mut eagle_folders);

    let total = exportable.len();
    let mut report = EaglepackExportReport {
        archive: dest.to_path_buf(),
        items: 0,
        folders: kept_folders.len(),
        files_written: 0,
        missing,
        excluded_locked,
    };

    let mut manifest = EaglepackManifest {
        folders: eagle_folders,
        images: Vec::with_capacity(exportable.len()),
        tags_groups: tag_groups.to_vec(),
        modification_time: now_ms(),
        application_version: "4.0.0".to_string(),
    };

    // Name and size every entry first, so an archive over the limits is refused up front.
    let mut budget = ExportBudget {
        limits,
        entries: 0,
        total_bytes: 0,
    };
    let mut planned: Vec<PlannedItem<'_>> = Vec::with_capacity(exportable.len());
    let mut used_ids: HashSet<String> = HashSet::with_capacity(exportable.len());
    for entry in exportable {
        let mut item_for_meta = entry.item.clone();
        item_for_meta
            .folders
            .retain(|fid| folder_eagle_ids.contains_key(fid));

        let base_id = safe_eagle_id(&item_for_meta);
        let eagle_id = unique_archive_id(&base_id, &mut used_ids);
        item_for_meta.eagle_id = phoenix_core::EagleId(eagle_id.clone());

        let stem = synced_stem(&item_for_meta.name, &item_for_meta.ext);
        let file_name = payload_name(&stem, &item_for_meta.ext)?;

        let mut meta = eagle_item_metadata(&item_for_meta, tag_names, &folder_eagle_ids);
        if !entry.comments.is_empty() {
            meta.extra.insert(
                "comments".into(),
                phoenix_db::comments::to_eagle_array(&entry.comments),
            );
        }
        let meta_bytes = serde_json::to_vec_pretty(&meta)
            .map_err(|e| PhoenixError::Storage(format!("serialize item metadata: {e}")))?;
        let meta_entry_path = format!("images/{eagle_id}.info/metadata.json");
        budget.add(&meta_entry_path, meta_bytes.len() as u64)?;

        let mut payload = None;
        let mut thumbnail = None;
        if let Some(orig_path) = entry.original_path.as_deref() {
            phoenix_db::layout::require_plain(orig_path)?;
            let payload_entry_path = format!("images/{eagle_id}.info/{file_name}");
            budget.add(&payload_entry_path, std::fs::metadata(orig_path)?.len())?;
            payload = Some((payload_entry_path, orig_path));

            if let Some(thumb_path) = entry.thumbnail_path.as_deref().filter(|t| *t != orig_path)
                && phoenix_db::layout::require_plain(thumb_path).is_ok()
                && let Ok(thumb_meta) = std::fs::metadata(thumb_path)
            {
                // `synced_stem` leaves room for a four-letter thumbnail extension.
                let thumb_ext = thumb_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .filter(|e| e.len() <= 4 && safe_extension(e))
                    .unwrap_or("png")
                    .to_ascii_lowercase();
                let thumb_entry_path =
                    format!("images/{eagle_id}.info/{stem}_thumbnail.{thumb_ext}");
                budget.add(&thumb_entry_path, thumb_meta.len())?;
                thumbnail = Some((thumb_entry_path, thumb_path));
            }
        }

        manifest.images.push(meta);
        planned.push(PlannedItem {
            ext: &entry.item.ext,
            meta_entry: (meta_entry_path, meta_bytes),
            payload,
            thumbnail,
        });
    }
    // Compact: `pack.json` repeats every item's metadata and has to stay under the JSON cap.
    let pack_bytes = serde_json::to_vec(&manifest)
        .map_err(|e| PhoenixError::Storage(format!("serialize pack.json: {e}")))?;
    drop(manifest);
    budget.add("pack.json", pack_bytes.len() as u64)?;

    // Validate destination path and stage into a sibling temp file for atomic publish.
    phoenix_db::layout::require_plain(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    phoenix_db::layout::require_plain(parent)?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;

    let deflate_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let stored_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    {
        let mut zip = ZipWriter::new(tmp.as_file());

        for (idx, item) in planned.iter().enumerate() {
            let (meta_entry_path, meta_bytes) = &item.meta_entry;
            zip.start_file(meta_entry_path, deflate_opts)
                .map_err(zip_write_err)?;
            zip.write_all(meta_bytes)?;

            if let Some((payload_entry_path, orig_path)) = &item.payload {
                phoenix_db::layout::require_plain(orig_path)?;
                let mut src = File::open(orig_path)?;
                let media_opts = if is_precompressed_ext(item.ext) {
                    stored_opts
                } else {
                    deflate_opts
                };
                zip.start_file(payload_entry_path, media_opts)
                    .map_err(zip_write_err)?;
                std::io::copy(&mut src, &mut zip)?;
                report.files_written += 1;

                if let Some((thumb_entry_path, thumb_path)) = &item.thumbnail
                    && phoenix_db::layout::require_plain(thumb_path).is_ok()
                    && let Ok(mut thumb_file) = File::open(thumb_path)
                {
                    zip.start_file(thumb_entry_path, stored_opts)
                        .map_err(zip_write_err)?;
                    std::io::copy(&mut thumb_file, &mut zip)?;
                    report.files_written += 1;
                }
            } else {
                report.missing += 1;
            }

            report.items += 1;
            progress(idx + 1, total);
        }

        zip.start_file("pack.json", deflate_opts)
            .map_err(zip_write_err)?;
        zip.write_all(&pack_bytes)?;

        zip.finish().map_err(zip_write_err)?;
    }

    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(report)
}

/// Validates and extracts a `.eaglepack` archive using default [`EaglepackLimits`].
pub fn extract_eaglepack(archive_path: &Path) -> Result<ExtractedEaglepack> {
    extract_eaglepack_with_limits(archive_path, EaglepackLimits::default())
}

/// Validates and extracts a `.eaglepack` archive enforcing strict security `limits`.
pub fn extract_eaglepack_with_limits(
    archive_path: &Path,
    limits: EaglepackLimits,
) -> Result<ExtractedEaglepack> {
    phoenix_db::layout::require_plain(archive_path)?;
    let meta = std::fs::symlink_metadata(archive_path)?;
    if !meta.is_file() {
        return Err(PhoenixError::InvalidInput(
            "archive path is not a regular file".into(),
        ));
    }

    let file = File::open(archive_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|e| PhoenixError::InvalidInput(format!("invalid .eaglepack archive: {e}")))?;

    if archive.len() > limits.max_entries {
        return Err(PhoenixError::InvalidInput(format!(
            "archive has {} entries, exceeding limit of {}",
            archive.len(),
            limits.max_entries
        )));
    }

    let temp_dir = create_private_tempdir()?;
    let root = temp_dir.path();
    let mut total_bytes: u64 = 0;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| PhoenixError::InvalidInput(format!("corrupt archive entry: {e}")))?;

        let raw_name = entry
            .name()
            .map_err(|e| PhoenixError::InvalidInput(format!("corrupt archive entry name: {e}")))?
            .into_owned();
        let rel_path = validate_zip_entry_path(&raw_name)?;

        // Also cross-check zip crate's own enclosed_name().
        if entry.enclosed_name().is_none() {
            return Err(PhoenixError::InvalidInput(format!(
                "unsafe archive path: {raw_name}"
            )));
        }

        // Reject symlinks and special Unix file types (FIFOs, sockets, devices).
        if entry.is_symlink() {
            return Err(PhoenixError::InvalidInput(format!(
                "archive contains forbidden symlink entry: {raw_name}"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type == 0o120000 {
                return Err(PhoenixError::InvalidInput(format!(
                    "archive contains forbidden symlink entry: {raw_name}"
                )));
            }
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Err(PhoenixError::InvalidInput(format!(
                    "archive contains forbidden special file entry: {raw_name}"
                )));
            }
        }

        let target_path = root.join(&rel_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&target_path)?;
            continue;
        }

        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let entry_cap = limits.entry_cap(&rel_path);
        let remaining = limits.max_total_bytes.saturating_sub(total_bytes);
        let effective_cap = entry_cap.min(remaining);

        // Stream via Read::take(effective_cap + 1) — never trust ZIP header size fields!
        let mut out = File::create(&target_path)?;
        let written = copy_bounded(entry, &mut out, effective_cap)?;
        total_bytes = total_bytes.saturating_add(written);
    }

    parse_extracted_eaglepack(temp_dir)
}

/// Parses the validated, extracted files inside `temp_dir` into folders, tag groups, and items.
fn parse_extracted_eaglepack(temp_dir: tempfile::TempDir) -> Result<ExtractedEaglepack> {
    let root = temp_dir.path();

    let mut folders: Vec<EagleFolderNode> = Vec::new();
    let mut tags_groups: Vec<EagleTagGroupNode> = Vec::new();
    let mut manifest_images: HashMap<String, EagleItemMetadata> = HashMap::new();

    let pack_json_path = root.join("pack.json");
    let root_meta_path = root.join("metadata.json");
    if pack_json_path.is_file() {
        let bytes = std::fs::read(&pack_json_path)?;
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let manifest: EaglepackManifest = serde_json::from_slice(body).map_err(|e| {
            PhoenixError::InvalidInput(format!("invalid pack.json in .eaglepack: {e}"))
        })?;
        folders = manifest.folders;
        tags_groups = manifest.tags_groups;
        for img in manifest.images {
            if !img.id.is_empty() {
                manifest_images.insert(img.id.clone(), img);
            }
        }
    } else if root_meta_path.is_file() {
        let bytes = std::fs::read(&root_meta_path)?;
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let raw = std::str::from_utf8(body).map_err(|e| {
            PhoenixError::InvalidInput(format!("invalid UTF-8 in metadata.json: {e}"))
        })?;
        let root_meta = parse_root_metadata_json(raw)?;
        folders = root_meta.folders;
        tags_groups = root_meta.tags_groups;
    }

    strip_folder_passwords(&mut folders);

    let mut items = Vec::new();
    let images_dir = root.join("images");
    if images_dir.is_dir() {
        let mut info_dirs: Vec<PathBuf> = std::fs::read_dir(&images_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".info"))
            })
            .collect();
        info_dirs.sort();

        for info_dir in info_dirs {
            let dir_id = info_dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".info"))
                .unwrap_or("")
                .to_string();
            let meta_path = info_dir.join("metadata.json");
            let mut metadata = if meta_path.is_file() {
                let bytes = std::fs::read(&meta_path)?;
                parse_item_metadata_bytes(&bytes)?
            } else if let Some(from_manifest) = manifest_images.remove(&dir_id) {
                from_manifest
            } else {
                continue;
            };
            if metadata.id.is_empty() {
                metadata.id = dir_id;
            }
            if metadata.is_deleted {
                continue;
            }

            let files = list_regular_files(&info_dir)?;
            let Some(original_path) = pick_payload_file(&files, &metadata) else {
                continue;
            };
            let thumbnail_path = find_thumbnail_sidecar(&files, &original_path);
            if metadata.ext.is_empty()
                && let Some(ext) = original_path.extension().and_then(|e| e.to_str())
            {
                metadata.ext = phoenix_core::normalize_ext(ext);
            }
            if metadata.name.is_empty()
                && let Some(stem) = original_path.file_stem().and_then(|s| s.to_str())
            {
                metadata.name = stem.to_string();
            }

            items.push(ExtractedPackItem {
                metadata,
                original_path,
                thumbnail_path,
            });
        }
    }

    Ok(ExtractedEaglepack {
        _temp_dir: temp_dir,
        folders,
        tags_groups,
        items,
    })
}

/// Validates a raw ZIP entry path against zip-slip / path traversal.
pub(crate) fn validate_zip_entry_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(PhoenixError::InvalidInput(
            "archive entry has empty or NUL path".into(),
        ));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(PhoenixError::InvalidInput(format!(
            "archive contains absolute path: {raw}"
        )));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PhoenixError::InvalidInput(format!(
            "archive contains drive-prefixed path: {raw}"
        )));
    }

    let mut clean = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(PhoenixError::InvalidInput(format!(
                "archive contains path traversal segment: {raw}"
            )));
        }
        if segment.contains(':') {
            return Err(PhoenixError::InvalidInput(format!(
                "archive contains invalid path segment: {raw}"
            )));
        }
        clean.push(segment);
    }

    if clean.as_os_str().is_empty() {
        return Err(PhoenixError::InvalidInput(format!(
            "archive entry resolves to empty path: {raw}"
        )));
    }
    for comp in clean.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(PhoenixError::InvalidInput(format!(
                "archive contains non-normal path component: {raw}"
            )));
        }
    }
    Ok(clean)
}

fn copy_bounded(reader: impl Read, writer: &mut impl Write, max_bytes: u64) -> Result<u64> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut buf = [0u8; 32 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(PhoenixError::InvalidInput(format!(
                "archive entry exceeds maximum allowed size ({max_bytes} bytes)"
            )));
        }
        writer.write_all(&buf[..n])?;
    }
    Ok(total)
}

fn create_private_tempdir() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("suzaku-eaglepack-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

fn is_manifest_or_metadata_path(rel: &Path) -> bool {
    rel.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.eq_ignore_ascii_case("pack.json") || n.eq_ignore_ascii_case("metadata.json")
    })
}

fn is_precompressed_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "gif"
            | "avif"
            | "heic"
            | "mp4"
            | "webm"
            | "mov"
            | "mkv"
            | "mp3"
            | "aac"
            | "ogg"
            | "flac"
            | "zip"
    )
}

fn unique_archive_id(base: &str, used: &mut HashSet<String>) -> String {
    let sanitized: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    let stem = if sanitized.is_empty() {
        "item".to_string()
    } else {
        sanitized
    };
    let mut candidate = stem.clone();
    let mut suffix = 2u32;
    while !used.insert(candidate.to_ascii_lowercase()) {
        candidate = format!("{stem}_{suffix}");
        suffix += 1;
    }
    candidate
}

/// `excluded` plus every descendant of those folders, so a locked folder also locks its subtree.
pub fn expand_excluded_folders(
    folders: &[Folder],
    excluded: &HashSet<FolderId>,
) -> HashSet<FolderId> {
    if excluded.is_empty() {
        return HashSet::new();
    }
    let mut blocked = excluded.clone();
    loop {
        let before = blocked.len();
        for f in folders {
            if let Some(parent) = f.parent_id
                && blocked.contains(&parent)
            {
                blocked.insert(f.id);
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    blocked
}

fn prune_folder_hierarchy(
    folders: &[Folder],
    items: &[&EaglepackExportItem],
    blocked: &HashSet<FolderId>,
) -> Vec<Folder> {
    let by_id: HashMap<FolderId, &Folder> = folders.iter().map(|f| (f.id, f)).collect();
    let mut needed: HashSet<FolderId> = HashSet::new();

    for entry in items {
        for &fid in &entry.item.folders {
            let mut cursor = Some(fid);
            let mut hops = 0usize;
            while let Some(curr) = cursor {
                if blocked.contains(&curr) || hops > 10_000 {
                    break;
                }
                if !needed.insert(curr) {
                    break;
                }
                cursor = by_id.get(&curr).and_then(|f| f.parent_id);
                hops += 1;
            }
        }
    }

    folders
        .iter()
        .filter(|f| needed.contains(&f.id) && !blocked.contains(&f.id))
        .cloned()
        .collect()
}

fn strip_folder_passwords(nodes: &mut [EagleFolderNode]) {
    let mut stack: Vec<&mut EagleFolderNode> = nodes.iter_mut().collect();
    while let Some(node) = stack.pop() {
        node.password = None;
        node.password_tips = None;
        node.extra.remove("password");
        node.extra.remove("passwordTips");
        stack.extend(node.children.iter_mut());
    }
}

fn list_regular_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn file_name_str(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}

fn is_thumbnail_sidecar(files: &[PathBuf], path: &Path) -> bool {
    let Some(name) = file_name_str(path) else {
        return false;
    };
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Some(payload_stem) = stem.strip_suffix("_thumbnail") else {
        return false;
    };
    files.iter().any(|other| {
        other != path
            && file_name_str(other).is_some_and(|n| {
                n != "metadata.json"
                    && n.rsplit_once('.')
                        .map_or(n, |(s, _)| s)
                        .eq_ignore_ascii_case(payload_stem)
            })
    })
}

fn pick_payload_file(files: &[PathBuf], meta: &EagleItemMetadata) -> Option<PathBuf> {
    let expect_funscript = meta.ext.eq_ignore_ascii_case("funscript");
    let payloads: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            let name = file_name_str(p);
            name != Some("metadata.json")
                && !is_thumbnail_sidecar(files, p)
                && (expect_funscript
                    || !p
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("funscript")))
        })
        .collect();
    if payloads.is_empty() {
        return None;
    }
    let stem = synced_stem(&meta.name, &meta.ext);
    if let Ok(declared) = payload_name(&stem, &meta.ext)
        && let Some(found) = payloads
            .iter()
            .find(|p| file_name_str(p).is_some_and(|n| n.eq_ignore_ascii_case(&declared)))
    {
        return Some((*found).clone());
    }
    Some(payloads[0].clone())
}

fn find_thumbnail_sidecar(files: &[PathBuf], payload: &Path) -> Option<PathBuf> {
    let payload_name = file_name_str(payload)?;
    let payload_stem = payload_name
        .rsplit_once('.')
        .map_or(payload_name, |(s, _)| s);
    let expected = format!("{payload_stem}_thumbnail");
    files.iter().find_map(|p| {
        if p == payload {
            return None;
        }
        let name = file_name_str(p)?;
        let (stem, _) = name.rsplit_once('.')?;
        stem.eq_ignore_ascii_case(&expected).then(|| p.clone())
    })
}

fn zip_write_err(e: zip::result::ZipError) -> PhoenixError {
    PhoenixError::Storage(format!("write .eaglepack archive: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_core::{
        ColorSwatch, CommentAnchor, ContentRating, EagleId, ItemId, MediaKind, Provenance,
        TagAssignment,
    };

    fn sample_folder(id: u32, parent: Option<u32>, name: &str, eagle_id: &str) -> Folder {
        Folder {
            id: FolderId(id),
            eagle_id: Some(EagleId(eagle_id.to_string())),
            parent_id: parent.map(FolderId),
            name: name.to_string(),
            description: Some(format!("Desc for {name}")),
            tags: Vec::new(),
            modified_at_ms: 1_700_000_000_000,
            sort_order: id as i32,
            cover_item_id: None,
            pinned: false,
            item_count: 0,
            unseen_count: 0,
            eagle_extra_json: None,
        }
    }

    #[test]
    fn round_trip_preserves_metadata_comments_and_nested_folder_hierarchy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orig_path = dir.path().join("hero.png");
        let thumb_path = dir.path().join("hero_thumb.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload-1234";
        let thumb_bytes = b"\x89PNG\r\n\x1a\nfake-thumb";
        std::fs::write(&orig_path, png_bytes).expect("write orig");
        std::fs::write(&thumb_path, thumb_bytes).expect("write thumb");

        let folders = vec![
            sample_folder(1, None, "Projects", "F_ROOT"),
            sample_folder(2, Some(1), "Concepts", "F_CHILD"),
            sample_folder(3, None, "Unrelated", "F_OTHER"),
        ];
        let mut tag_names = HashMap::new();
        tag_names.insert(TagId(10), "sci-fi".to_string());
        tag_names.insert(TagId(11), "keyframe".to_string());

        let item = Item {
            id: ItemId(42),
            eagle_id: EagleId("ITEM000000042".into()),
            name: "Hero Concept".into(),
            ext: "png".into(),
            kind: MediaKind::Image,
            size_bytes: png_bytes.len() as u64,
            width: 1920,
            height: 1080,
            duration_ms: Some(12_500),
            created_at_ms: 1_700_000_001_000,
            modified_at_ms: 1_700_000_002_000,
            rating: 5,
            content_rating: ContentRating::Unrated,
            favourite: true,
            seen: true,
            trashed_at_ms: None,
            url: Some("https://example.com/hero".into()),
            annotation: Some("Lighting study".into()),
            blake3_hash: None,
            phash: None,
            thumbhash: None,
            folders: vec![FolderId(2)],
            tags: vec![
                TagAssignment {
                    tag_id: TagId(10),
                    suggested: false,
                    provenance: Provenance {
                        source: "user".into(),
                        updated_at_ms: 1_700_000_001_000,
                        confidence_bps: None,
                    },
                },
                TagAssignment {
                    tag_id: TagId(11),
                    suggested: false,
                    provenance: Provenance {
                        source: "user".into(),
                        updated_at_ms: 1_700_000_001_000,
                        confidence_bps: None,
                    },
                },
            ],
            palettes: vec![ColorSwatch {
                r: 20,
                g: 40,
                b: 200,
                ratio: 0.45,
                oklab_bin: 12,
            }],
            eagle_extra_json: None,
        };
        let comments = vec![ItemComment {
            item_id: ItemId(42),
            id: "CMT0000000001".into(),
            anchor: CommentAnchor::Region {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 50.0,
            },
            text: "Adjust rim light".into(),
            created_at_ms: 1_700_000_003_000,
            modified_at_ms: 1_700_000_003_000,
            eagle_extra_json: None,
        }];

        let pack_path = dir.path().join("bundle.eaglepack");
        let report = write_eaglepack(
            &pack_path,
            &folders,
            &tag_names,
            &[EagleTagGroupNode {
                id: "TG1".into(),
                name: "Genre".into(),
                tags: vec!["sci-fi".into()],
                color: Some("#3E63DD".into()),
            }],
            &[EaglepackExportItem {
                item,
                comments,
                original_path: Some(orig_path),
                thumbnail_path: Some(thumb_path),
            }],
            &HashSet::new(),
            |_, _| {},
        )
        .expect("write eaglepack");

        assert_eq!(report.items, 1);
        assert_eq!(report.folders, 2, "only referenced folder + ancestor");
        assert_eq!(report.files_written, 2, "original + thumbnail");
        assert_eq!(report.excluded_locked, 0);

        let extracted = extract_eaglepack(&pack_path).expect("extract eaglepack");
        assert_eq!(extracted.folders.len(), 1);
        assert_eq!(extracted.folders[0].name, "Projects");
        assert_eq!(extracted.folders[0].children.len(), 1);
        assert_eq!(extracted.folders[0].children[0].name, "Concepts");
        assert_eq!(extracted.tags_groups.len(), 1);
        assert_eq!(extracted.tags_groups[0].name, "Genre");

        assert_eq!(extracted.items.len(), 1);
        let got = &extracted.items[0];
        assert_eq!(got.metadata.name, "Hero Concept");
        assert_eq!(got.metadata.ext, "png");
        assert_eq!(got.metadata.tags, vec!["sci-fi", "keyframe"]);
        assert_eq!(got.metadata.url, "https://example.com/hero");
        assert_eq!(got.metadata.annotation, "Lighting study");
        assert_eq!(got.metadata.star, Some(5));
        assert_eq!(got.metadata.width, 1920);
        assert_eq!(got.metadata.height, 1080);
        assert_eq!(got.metadata.duration_ms(), Some(12_500));
        assert_eq!(got.metadata.folders, vec!["F_CHILD"]);
        assert!(got.metadata.extra.contains_key("comments"));
        assert_eq!(std::fs::read(&got.original_path).unwrap(), png_bytes);
        assert_eq!(
            std::fs::read(got.thumbnail_path.as_ref().expect("thumb")).unwrap(),
            thumb_bytes
        );
    }

    #[test]
    fn export_excludes_locked_folders_and_fails_closed_when_all_locked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orig = dir.path().join("secret.png");
        std::fs::write(&orig, b"\x89PNG\r\n\x1a\nsecret").unwrap();

        let mut locked_folder = sample_folder(1, None, "Vault", "F_VAULT");
        locked_folder.eagle_extra_json =
            Some(r#"{"password":"hash","passwordTips":"hint"}"#.into());
        let child_of_locked = sample_folder(2, Some(1), "SubVault", "F_SUBVAULT");

        let secret_item = EaglepackExportItem {
            item: Item {
                id: ItemId(1),
                eagle_id: EagleId("SECRET1".into()),
                name: "Secret".into(),
                ext: "png".into(),
                kind: MediaKind::Image,
                size_bytes: 14,
                width: 100,
                height: 100,
                duration_ms: None,
                created_at_ms: 1_700_000_000_000,
                modified_at_ms: 1_700_000_000_000,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: false,
                seen: false,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: vec![FolderId(2)],
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            },
            comments: Vec::new(),
            original_path: Some(orig),
            thumbnail_path: None,
        };

        let pack_path = dir.path().join("locked.eaglepack");
        let mut locked_set = HashSet::new();
        locked_set.insert(FolderId(1));

        let err = write_eaglepack(
            &pack_path,
            &[locked_folder, child_of_locked],
            &HashMap::new(),
            &[],
            &[secret_item],
            &locked_set,
            |_, _| {},
        )
        .expect_err("all-locked export must fail closed");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
        assert!(!pack_path.exists(), "no archive file written on refusal");
    }

    #[test]
    fn import_rejects_zip_slip_path_traversal() {
        let dir = tempfile::tempdir().expect("tempdir");
        for bad_path in [
            "../escape.txt",
            "images/../../evil.txt",
            "/etc/passwd",
            "C:\\evil.png",
        ] {
            let zip_path = dir.path().join("slip.eaglepack");
            {
                let f = File::create(&zip_path).unwrap();
                let mut zw = ZipWriter::new(f);
                zw.start_file(bad_path, SimpleFileOptions::default())
                    .unwrap();
                zw.write_all(b"evil").unwrap();
                zw.finish().unwrap();
            }
            let err = extract_eaglepack(&zip_path).expect_err("zip-slip must be rejected");
            assert!(
                matches!(err, PhoenixError::InvalidInput(_)),
                "expected InvalidInput for {bad_path}, got {err:?}"
            );
        }
    }

    #[test]
    fn import_rejects_symlink_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("symlink.eaglepack");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = ZipWriter::new(f);
            zw.add_symlink(
                "images/A.info/link.png",
                "/etc/passwd",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let err = extract_eaglepack(&zip_path).expect_err("symlink entry must be rejected");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
    }

    #[test]
    fn import_rejects_oversized_and_zip_bomb_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_path = dir.path().join("bomb.eaglepack");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("images/B.info/huge.bin", opts).unwrap();
            // 256 KiB of zeros compresses to ~300 bytes (classic zip-bomb ratio).
            zw.write_all(&vec![0u8; 256 * 1024]).unwrap();
            zw.finish().unwrap();
        }
        let tight = EaglepackLimits {
            max_entries: 100,
            max_entry_bytes: 8 * 1024,
            max_json_bytes: 4 * 1024,
            max_total_bytes: 16 * 1024,
        };
        let err = extract_eaglepack_with_limits(&zip_path, tight)
            .expect_err("oversized entry must be rejected");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));

        // Also test entry count limit.
        let count_tight = EaglepackLimits {
            max_entries: 0,
            ..EaglepackLimits::default()
        };
        let err2 = extract_eaglepack_with_limits(&zip_path, count_tight)
            .expect_err("entry count cap must be enforced");
        assert!(matches!(err2, PhoenixError::InvalidInput(_)));
    }

    fn export_item(id: u32, name: &str, ext: &str, original: PathBuf) -> EaglepackExportItem {
        EaglepackExportItem {
            item: Item {
                id: ItemId(id),
                eagle_id: EagleId(format!("ITEM{id}")),
                name: name.into(),
                ext: ext.into(),
                kind: MediaKind::Image,
                size_bytes: 0,
                width: 0,
                height: 0,
                duration_ms: None,
                created_at_ms: 1,
                modified_at_ms: 1,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: false,
                seen: false,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            },
            comments: Vec::new(),
            original_path: Some(original),
            thumbnail_path: None,
        }
    }

    fn write_items(
        dest: &Path,
        items: &[EaglepackExportItem],
        limits: EaglepackLimits,
    ) -> Result<EaglepackExportReport> {
        write_eaglepack_with_limits(
            dest,
            &[],
            &HashMap::new(),
            &[],
            items,
            &HashSet::new(),
            limits,
            |_, _| {},
        )
    }

    #[test]
    fn eaglepack_export_refuses_what_import_would_refuse() {
        let dir = tempfile::tempdir().expect("tempdir");
        let orig = dir.path().join("a.png");
        std::fs::write(&orig, vec![7u8; 5000]).unwrap();
        let items = [
            export_item(1, "a", "png", orig.clone()),
            export_item(2, "b", "png", orig),
        ];
        let dest = dir.path().join("new").join("out.eaglepack");
        // Two items with a metadata file and an original each, plus `pack.json`.
        let fits = EaglepackLimits {
            max_entries: 5,
            max_entry_bytes: 5000,
            max_json_bytes: 4000,
            max_total_bytes: 20_000,
        };
        for (limits, names) in [
            (
                EaglepackLimits {
                    max_entries: 4,
                    ..fits
                },
                "limit 4)",
            ),
            (
                EaglepackLimits {
                    max_entry_bytes: 4999,
                    ..fits
                },
                "limit 4999 bytes per file",
            ),
            (
                EaglepackLimits {
                    max_json_bytes: 10,
                    ..fits
                },
                "limit 10 bytes per file",
            ),
            (
                EaglepackLimits {
                    max_total_bytes: 10_000,
                    ..fits
                },
                "limit 10000 bytes in total",
            ),
        ] {
            let err = write_items(&dest, &items, limits).expect_err(names);
            assert!(matches!(err, PhoenixError::InvalidInput(_)), "{err:?}");
            assert!(err.to_string().contains(names), "{err}");
            assert!(!dest.parent().unwrap().exists(), "refused up front");
        }
        write_items(&dest, &items, fits).expect("fits");
        let extracted = extract_eaglepack_with_limits(&dest, fits).expect("import accepts it");
        assert_eq!(extracted.items.len(), 2);
    }

    #[test]
    fn eaglepack_file_names_are_capped_and_an_unusable_one_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, name).unwrap();
            path
        };
        let long = "n".repeat(300);
        let mut long_item = export_item(1, &long, "png", file("long"));
        long_item.thumbnail_path = Some(file("long_thumb.webp"));
        let items = [
            long_item,
            export_item(2, "metadata", "json", file("json")),
            export_item(3, "bad", "p/ng", file("bad")),
        ];
        let dest = dir.path().join("out.eaglepack");
        let report = write_items(&dest, &items, EaglepackLimits::default()).expect("export");
        assert_eq!((report.items, report.missing), (2, 1));

        let extracted = extract_eaglepack(&dest).expect("import");
        let got: Vec<_> = extracted
            .items
            .iter()
            .map(|i| {
                (
                    i.metadata.name.as_str(),
                    std::fs::read_to_string(&i.original_path).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (long.as_str(), "long".to_string()),
                ("metadata", "json".to_string())
            ]
        );
        assert!(extracted.items[0].thumbnail_path.is_some());

        let err = write_items(&dest, &items[2..], EaglepackLimits::default())
            .expect_err("nothing usable");
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
    }
}
