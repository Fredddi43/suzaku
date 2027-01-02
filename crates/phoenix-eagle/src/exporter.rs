//! Eagle library exporter supporting D19 export modes (`InPlaceWithBackup`,
//! `NewFolderHardlink`, `NewFolderCopy`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use phoenix_core::{Folder, FolderId, Item, ItemComment, ItemId, PhoenixError, Result, TagId};
use serde::Serialize;

use crate::asset_name::{payload_name, safe_file_stem};
use crate::parser::{EagleItemMetadata, EaglePaletteEntry};
use crate::root_meta::{EagleLibraryMetadata, unflatten_folders_to_eagle};

/// Export strategy chosen per export (D19).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExportMode {
    #[default]
    InPlaceWithBackup,
    NewFolderHardlink,
    NewFolderCopy,
}

pub trait EagleExporter {
    fn export_library(
        &self,
        dest_root: &Path,
        mode: ExportMode,
        folders: &[Folder],
        items: &[Item],
    ) -> Result<u64>;
}

/// Default `EagleExporter` implementation.
///
/// Regenerates the root `metadata.json` from the flat `Folder` rows via
/// [`unflatten_folders_to_eagle`] and one `images/<eagle_id>.info/metadata.json`
/// per item, both written atomically (temp file + rename). `InPlaceWithBackup`
/// first copies an existing root `metadata.json` to
/// `metadata.json.phoenix-backup-<timestamp>` and never replaces a library
/// without that backup. `NewFolderHardlink` / `NewFolderCopy` replicate the
/// original media and thumbnail files from `source_root` into the destination
/// (hardlink with copy fallback, or pure copy), naming them after the exported
/// item so renamed items stay consistent. When `root_metadata` is provided, the
/// imported smart folders, tag groups, application version, modification time
/// and unknown root keys are preserved alongside the rebuilt folder tree.
#[derive(Debug, Default)]
pub struct DefaultEagleExporter {
    /// Original Eagle library root the items were adopted from; used by
    /// `NewFolderHardlink` / `NewFolderCopy` to replicate the asset files.
    /// When absent, those modes export metadata only.
    pub source_root: Option<PathBuf>,
    /// Dense `TagId` -> Eagle tag name, used to write `tags` back into item metadata.
    pub tag_names: HashMap<TagId, String>,
    /// Dense `FolderId` -> Eagle folder id, used to write `folders` back into item metadata.
    pub folder_eagle_ids: HashMap<FolderId, String>,
    /// Each item's comments (`item_comments`), written back as Eagle's `comments`. Items
    /// without an entry are written without the key.
    pub comments: HashMap<ItemId, Vec<ItemComment>>,
    /// The imported root `metadata.json`. When present, its smart folders, tag
    /// groups, `modificationTime`, `applicationVersion` and unknown keys are
    /// preserved on export with only the folder tree replaced; when absent,
    /// those fields default.
    pub root_metadata: Option<EagleLibraryMetadata>,
}

/// CamelCase core fields of `EagleItemMetadata`; preserved `eagle_extra_json`
/// keys that collide with these are dropped rather than clobbering the typed
/// fields when the item metadata is re-serialized.
const CORE_ITEM_FIELDS: &[&str] = &[
    "id",
    "name",
    "size",
    "btime",
    "mtime",
    "ext",
    "tags",
    "folders",
    "isDeleted",
    "url",
    "annotation",
    "width",
    "height",
    "star",
    "duration",
    "palettes",
    // Comments live in `item_comments` and are written from there.
    "comments",
];

impl EagleExporter for DefaultEagleExporter {
    fn export_library(
        &self,
        dest_root: &Path,
        mode: ExportMode,
        folders: &[Folder],
        items: &[Item],
    ) -> Result<u64> {
        use rayon::prelude::*;

        // Validate every target before writing even the root metadata. The
        // display name stays intact in JSON but cannot specify a file path.
        for item in items {
            payload_name(&safe_file_stem(&item.name), &item.ext)?;
        }
        let images = self.prepare_destination(dest_root, mode, folders)?;

        items.par_iter().try_for_each(|item| -> Result<()> {
            let comments = self.comments.get(&item.id).map(Vec::as_slice);
            let info_dir = self.write_item_metadata(&images, item, comments)?;
            match mode {
                ExportMode::InPlaceWithBackup => reconcile_info_dir_assets(&info_dir, item)?,
                ExportMode::NewFolderHardlink | ExportMode::NewFolderCopy => {
                    self.replicate_assets(item, &info_dir, mode)?;
                }
            }
            Ok(())
        })?;

        Ok(items.len() as u64)
    }
}

impl DefaultEagleExporter {
    /// Validates `dest_root`, creates `images/`, and writes root `metadata.json`.
    pub fn prepare_destination(
        &self,
        dest_root: &Path,
        mode: ExportMode,
        folders: &[Folder],
    ) -> Result<PathBuf> {
        phoenix_db::layout::require_plain(dest_root)?;
        // New-folder modes must never clobber an existing library: the
        // destination has to be a fresh (or empty) directory.
        if mode != ExportMode::InPlaceWithBackup {
            ensure_new_destination(dest_root)?;
            // A configured but unreadable source library is an error, never a
            // silent assetless export.
            if let Some(source_root) = &self.source_root {
                let images = source_root.join("images");
                if !images.is_dir() {
                    return Err(PhoenixError::NotFound(format!(
                        "Eagle asset source library not found: {}",
                        images.display()
                    )));
                }
            }
        }

        // Even an independent destination can contain a link back into the
        // source. Do not follow it to replace an adopted item's metadata.
        let images = dest_root.join("images");
        phoenix_db::layout::require_plain(&images)?;
        phoenix_db::layout::require_plain(&dest_root.join("metadata.json"))?;
        std::fs::create_dir_all(&images)?;
        write_root_metadata(dest_root, folders, mode, self.root_metadata.as_ref())?;
        Ok(images)
    }

    /// Creates `images/<eagle_id>.info` and atomically writes its `metadata.json`.
    pub fn write_item_metadata(
        &self,
        images_dir: &Path,
        item: &Item,
        comments: Option<&[ItemComment]>,
    ) -> Result<PathBuf> {
        let eagle_id = safe_eagle_id(item);
        let info_dir = images_dir.join(format!("{eagle_id}.info"));
        phoenix_db::layout::require_plain(&info_dir)?;
        phoenix_db::layout::require_plain(&info_dir.join("metadata.json"))?;
        std::fs::create_dir_all(&info_dir)?;
        let mut meta = eagle_item_metadata(item, &self.tag_names, &self.folder_eagle_ids);
        if let Some(comments) = comments.filter(|c| !c.is_empty()) {
            meta.extra.insert(
                "comments".into(),
                phoenix_db::comments::to_eagle_array(comments),
            );
        }
        write_json_atomic(&info_dir.join("metadata.json"), &meta)?;
        Ok(info_dir)
    }
}

impl DefaultEagleExporter {
    /// Replicates the original media and thumbnail of `item` from
    /// `source_root/images/<eagle_id>.info/` into `dest_info_dir`, naming the
    /// files after the exported item (`{name}.{ext}` / `{name}_thumbnail.*`)
    /// so renamed items stay consistent with their metadata. `NewFolderCopy`
    /// always copies; `NewFolderHardlink` hardlinks, falling back to a copy
    /// across filesystems. A configured `source_root` whose item directory is
    /// missing is an error, never a silent assetless export.
    fn replicate_assets(&self, item: &Item, dest_info_dir: &Path, mode: ExportMode) -> Result<()> {
        let Some(source_root) = &self.source_root else {
            return Ok(());
        };
        let eagle_id = safe_eagle_id(item);
        let source_info = source_root.join("images").join(format!("{eagle_id}.info"));
        phoenix_db::layout::require_plain(&source_root.join("images"))?;
        phoenix_db::layout::require_plain(&source_info)?;
        if !source_info.is_dir() {
            return Err(PhoenixError::NotFound(format!(
                "Eagle asset source directory not found: {}",
                source_info.display()
            )));
        }
        let files = list_regular_files(&source_info)?;
        let stem = safe_file_stem(&item.name);
        let declared = payload_name(&stem, &item.ext)?;
        // Payloads are every non-metadata file that is not a thumbnail or funscript
        // sidecar of another file; an original whose own name ends in `_thumbnail`
        // (e.g. `shot_thumbnail.png`) is a payload, not a sidecar.
        let payloads: Vec<&PathBuf> = files
            .iter()
            .filter(|p| {
                !is_metadata_name(p)
                    && !is_funscript_sidecar(p, &item.ext)
                    && !is_thumbnail_sidecar(&files, p)
            })
            .collect();
        match payloads
            .iter()
            .find(|p| file_name_str(p).as_deref() == Some(declared.as_str()))
        {
            // The file the metadata already declares: replicate it and its
            // sidecars under the declared names.
            Some(asset) => {
                replicate(asset, &dest_info_dir.join(&declared), mode)?;
                replicate_thumbnail(&files, asset, dest_info_dir, &stem, mode)?;
                replicate_funscripts(&files, asset, &item.ext, dest_info_dir, &stem, mode)?;
            }
            None => match payloads.as_slice() {
                // A single legacy payload (a renamed asset): replicate it under
                // the declared name with its sidecars.
                [asset] => {
                    replicate(asset, &dest_info_dir.join(&declared), mode)?;
                    replicate_thumbnail(&files, asset, dest_info_dir, &stem, mode)?;
                    replicate_funscripts(&files, asset, &item.ext, dest_info_dir, &stem, mode)?;
                }
                [] => {}
                // Ambiguous directories keep every payload under its own name,
                // with each payload's thumbnail and funscript sidecars following it.
                _ => {
                    for asset in &payloads {
                        let Some(name) = file_name_str(asset) else {
                            continue;
                        };
                        replicate(asset, &dest_info_dir.join(name), mode)?;
                        if let Some(stem) = asset.file_stem().and_then(|s| s.to_str()) {
                            replicate_thumbnail(&files, asset, dest_info_dir, stem, mode)?;
                            replicate_funscripts(
                                &files,
                                asset,
                                &item.ext,
                                dest_info_dir,
                                stem,
                                mode,
                            )?;
                        }
                    }
                }
            },
        }
        Ok(())
    }
}

/// Rejects new-folder destinations that already hold a library or any other
/// content, so `NewFolderCopy` / `NewFolderHardlink` never overwrite without
/// the backup `InPlaceWithBackup` provides. An empty (or missing) directory is
/// accepted.
fn ensure_new_destination(dest_root: &Path) -> Result<()> {
    if dest_root.exists() && !dest_root.is_dir() {
        return Err(PhoenixError::Storage(format!(
            "export destination is not a directory: {}",
            dest_root.display()
        )));
    }
    if dest_root.is_dir() {
        let mut entries = std::fs::read_dir(dest_root)?;
        if entries.next().is_some() {
            return Err(PhoenixError::Storage(format!(
                "export destination is not empty, refusing to overwrite it: {}",
                dest_root.display()
            )));
        }
    }
    Ok(())
}

/// Renames the on-disk media (and its thumbnail) of `info_dir` to the exported
/// item's declared `{name}.{ext}` when they differ, e.g. after a rename
/// operation updated only the item name. All moves go through
/// [`rename_guarded`], which refuses to overwrite, and the move order is
/// chosen so the payload and sidecar never collide: when the sidecar must move
/// into the payload's current name (item renamed `a_thumbnail` -> `a`) the
/// payload moves first; otherwise the sidecar moves first (it may vacate the
/// payload's target, item renamed `shot` -> `shot_thumbnail`). Ambiguous
/// directories are left alone.
fn reconcile_info_dir_assets(info_dir: &Path, item: &Item) -> Result<()> {
    let files = list_regular_files(info_dir)?;
    let file_stem = safe_file_stem(&item.name);
    let declared = payload_name(&file_stem, &item.ext)?;
    let declared_exists = files
        .iter()
        .any(|p| file_name_str(p).as_deref() == Some(declared.as_str()));

    // Sidecar source: the valid `{payload}_thumbnail.{ext}` counterpart, or —
    // only when the payload file already carries the declared name (an
    // interrupted earlier rename) — a lone stray suffixed file. A lone
    // `*_thumbnail.*` file next to a *missing* declared payload is the payload
    // itself (Eagle allows `_thumbnail`-suffixed originals) and is handled
    // below, never as a sidecar.
    let valid_sidecars: Vec<&PathBuf> = files
        .iter()
        .filter(|p| !is_funscript_sidecar(p, &item.ext) && is_thumbnail_sidecar(&files, p))
        .collect();
    let sidecar = match valid_sidecars.as_slice() {
        [only] => Some(*only),
        _ if declared_exists => {
            let strays: Vec<&PathBuf> = files
                .iter()
                .filter(|p| {
                    let name = file_name_str(p);
                    !is_funscript_sidecar(p, &item.ext)
                        && name.as_deref().is_some_and(stem_ends_thumbnail)
                        && name.as_deref() != Some(declared.as_str())
                })
                .collect();
            if strays.len() == 1 {
                Some(strays[0])
            } else {
                None
            }
        }
        _ => None,
    };
    let sidecar_target: Option<String> = sidecar
        .and_then(|s| extension_of(s))
        .map(|ext| format!("{file_stem}_thumbnail.{ext}"));

    // Payload candidates: non-metadata files that are not a thumbnail or funscript sidecar
    // of another file. A sidecar already parked at its final
    // `{name}_thumbnail.*` name by an interrupted earlier run is no longer
    // classifiable; when no valid sidecar remains, exactly one parked file
    // next to one other payload counts as such.
    let parked: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            let name = file_name_str(p);
            !is_metadata_name(p)
                && !is_funscript_sidecar(p, &item.ext)
                && !is_thumbnail_sidecar(&files, p)
                && name.as_deref().is_some_and(|n| {
                    n.rsplit_once('.')
                        .is_some_and(|(stem, _)| stem == format!("{file_stem}_thumbnail"))
                })
        })
        .collect();
    let payloads_full: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            !is_metadata_name(p)
                && !is_funscript_sidecar(p, &item.ext)
                && !is_thumbnail_sidecar(&files, p)
        })
        .collect();
    // A file at the declared name only blocks the payload rename when it is
    // neither the payload nor the sidecar (both of which move away here, the
    // sidecar first).
    let declared_held_by_others = files.iter().any(|f| {
        file_name_str(f).as_deref() == Some(declared.as_str())
            && !payloads_full.contains(&f)
            && sidecar != Some(f)
    });
    let payload = if valid_sidecars.is_empty()
        && !declared_exists
        && parked.len() == 1
        && payloads_full.len() == 2
    {
        payloads_full.iter().find(|p| !parked.contains(p)).copied()
    } else {
        match payloads_full.as_slice() {
            [p] if file_name_str(p).as_deref() != Some(declared.as_str())
                && !declared_held_by_others =>
            {
                Some(*p)
            }
            _ => None,
        }
    };

    // Order the moves so no rename ever overwrites a file: when the sidecar
    // must move into the payload's current name the payload moves first,
    // otherwise the sidecar moves first.
    let payload_first = matches!(
        (payload, sidecar_target.as_deref()),
        (Some(p), Some(target)) if file_name_str(p).as_deref() == Some(target)
    );

    let old_payload_stem = payload
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_string);

    if let Some(p) = payload.filter(|_| payload_first) {
        rename_guarded(p, &info_dir.join(&declared))?;
    }
    if let Some(sidecar) = sidecar
        && let Some(target) = sidecar_target
        && file_name_str(sidecar).as_deref() != Some(target.as_str())
    {
        rename_guarded(sidecar, &info_dir.join(target))?;
    }
    if let Some(p) = payload.filter(|_| !payload_first)
        && !info_dir.join(&declared).exists()
    {
        rename_guarded(p, &info_dir.join(&declared))?;
    }
    if let Some(old_stem) = old_payload_stem
        && old_stem != file_stem
        && !item.ext.eq_ignore_ascii_case("funscript")
    {
        for (src, target_name) in matching_funscript_renames(&files, &old_stem, &file_stem) {
            if file_name_str(src).as_deref() != Some(target_name.as_str()) {
                let dst = info_dir.join(&target_name);
                if !dst.exists() {
                    rename_guarded(src, &dst)?;
                }
            }
        }
    }
    Ok(())
}

/// Renames `src` to `dst`, refusing to overwrite an existing `dst` (POSIX
/// `rename` silently replaces). The reconciliation never destroys a file:
/// every target is verified free (or equal to `src`) first.
pub(crate) fn rename_guarded(src: &Path, dst: &Path) -> Result<()> {
    if src == dst {
        return Ok(());
    }
    phoenix_db::layout::require_plain(src)?;
    phoenix_db::layout::require_plain(dst)?;
    if dst.try_exists()? {
        return Err(PhoenixError::Storage(format!(
            "refusing to overwrite {} while reconciling {}",
            dst.display(),
            src.display()
        )));
    }
    rename_no_replace(src, dst)?;
    Ok(())
}

/// A new destination can appear between a preflight check and the move.
/// Ask the OS to enforce the no-clobber guarantee for files and directories.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub(crate) fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, src, CWD, dst, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
pub(crate) fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| -> std::io::Result<Vec<u16>> {
        let mut units = path.as_os_str().encode_wide().collect::<Vec<_>>();
        if units.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid filename",
            ));
        }
        units.push(0);
        Ok(units)
    };
    let (from, to) = (wide(src)?, wide(dst)?);
    // SAFETY: both NUL-terminated buffers live through the synchronous call.
    // MoveFileW refuses an existing destination, including an empty directory.
    if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileW(from.as_ptr(), to.as_ptr()) }
        == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
pub(crate) fn rename_no_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::hard_link(src, dst)?;
    std::fs::remove_file(src)
}

/// Copies/hardlinks `item`'s thumbnail sidecar into `dest_info_dir` under the
/// exported name (`{item_name}_thumbnail.{ext}`), so a renamed asset's
/// thumbnail joins it.
fn replicate_thumbnail(
    files: &[PathBuf],
    asset: &Path,
    dest_info_dir: &Path,
    item_name: &str,
    mode: ExportMode,
) -> Result<()> {
    let Some(thumb) = find_thumbnail(files, asset) else {
        return Ok(());
    };
    let Some(thumb_ext) = extension_of(thumb) else {
        return Ok(());
    };
    let target = format!("{item_name}_thumbnail.{thumb_ext}");
    replicate(thumb, &dest_info_dir.join(target), mode)
}

/// Copies/hardlinks companion `<asset_stem>[.<axis>].funscript` sidecars alongside the exported
/// asset under `{item_name}[.<axis>].funscript`.
fn replicate_funscripts(
    files: &[PathBuf],
    asset: &Path,
    item_ext: &str,
    dest_info_dir: &Path,
    item_name: &str,
    mode: ExportMode,
) -> Result<()> {
    if item_ext.eq_ignore_ascii_case("funscript") {
        return Ok(());
    }
    let Some(asset_stem) = asset.file_stem().and_then(|s| s.to_str()) else {
        return Ok(());
    };
    for (src, target_name) in matching_funscript_renames(files, asset_stem, item_name) {
        replicate(src, &dest_info_dir.join(target_name), mode)?;
    }
    Ok(())
}

fn is_funscript_sidecar(path: &Path, item_ext: &str) -> bool {
    !item_ext.eq_ignore_ascii_case("funscript")
        && extension_of(path).is_some_and(|e| e.eq_ignore_ascii_case("funscript"))
}

fn matching_funscript_renames<'a>(
    files: &'a [PathBuf],
    old_stem: &str,
    new_stem: &str,
) -> Vec<(&'a PathBuf, String)> {
    let mut out = Vec::new();
    for file in files {
        let Some(name) = file_name_str(file) else {
            continue;
        };
        let Some((stem, ext)) = name.rsplit_once('.') else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("funscript") {
            continue;
        }
        if stem == old_stem {
            out.push((file, format!("{new_stem}.{ext}")));
        } else if let Some(axis) = stem
            .strip_prefix(old_stem)
            .and_then(|rest| rest.strip_prefix('.'))
            .filter(|a| !a.is_empty() && !a.contains('.'))
        {
            out.push((file, format!("{new_stem}.{axis}.{ext}")));
        }
    }
    out
}

/// Never replace an unrelated item file, even if a second writer has
/// populated the initially empty destination while export was running.
fn replicate(src: &Path, dst: &Path, mode: ExportMode) -> Result<()> {
    phoenix_db::layout::require_plain(src)?;
    phoenix_db::layout::require_plain(dst)?;
    if mode == ExportMode::NewFolderHardlink {
        match std::fs::hard_link(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
            Err(e) => return Err(e.into()),
        }
    }
    let dir = dst
        .parent()
        .ok_or_else(|| PhoenixError::InvalidInput("Missing export directory".into()))?;
    let mut original = std::fs::File::open(src)?;
    let len = original.metadata()?.len();
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    if std::io::copy(&mut original, &mut tmp)? != len {
        return Err(PhoenixError::Storage(format!(
            "Incomplete copy of {}",
            src.display()
        )));
    }
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dst).map_err(|e| e.error)?;
    Ok(())
}

/// Lists the regular files of `dir`, sorted; individual unreadable entries are
/// skipped (matching the scanner's tolerance).
fn list_regular_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn file_name_str(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
}

fn is_metadata_name(path: &Path) -> bool {
    file_name_str(path).as_deref() == Some("metadata.json")
}

/// Whether a file name's stem (sans final extension) ends with `_thumbnail`.
fn stem_ends_thumbnail(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, _)| stem.ends_with("_thumbnail"))
}

/// A file is a thumbnail sidecar exactly when dropping the `_thumbnail` suffix
/// from its stem yields another listed file's stem, i.e. Eagle's
/// `{payload}_thumbnail.{ext}` convention. An original whose own name ends in
/// `_thumbnail` (e.g. `shot_thumbnail.png`) is therefore a payload, not a
/// sidecar.
fn is_thumbnail_sidecar(files: &[PathBuf], path: &Path) -> bool {
    let Some(name) = file_name_str(path) else {
        return false;
    };
    let Some((stem, _ext)) = name.rsplit_once('.') else {
        return false;
    };
    let Some(payload_stem) = stem.strip_suffix("_thumbnail") else {
        return false;
    };
    files.iter().any(|other| {
        other != path && {
            file_name_str(other)
                .as_deref()
                .is_some_and(|n| n.rsplit_once('.').is_some_and(|(s, _)| s == payload_stem))
        }
    })
}

/// The `{stem}_thumbnail.{ext}` sidecar of `asset`, if present.
fn find_thumbnail<'a>(files: &'a [PathBuf], asset: &Path) -> Option<&'a PathBuf> {
    let stem = asset.file_stem().and_then(|s| s.to_str())?;
    files.iter().find(|p| {
        file_name_str(p).as_deref().is_some_and(|name| {
            name.rsplit_once('.')
                .is_some_and(|(s, _)| s == format!("{stem}_thumbnail"))
        })
    })
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_string)
}

/// Regenerates `dest_root/metadata.json` from flat folder rows, replacing only
/// the folder tree of the preserved `root_metadata` (when given). In
/// `InPlaceWithBackup` an existing `metadata.json` is first backed up to
/// `metadata.json.phoenix-backup-<timestamp>` (never overwritten without it).
fn write_root_metadata(
    dest_root: &Path,
    folders: &[Folder],
    mode: ExportMode,
    root_metadata: Option<&EagleLibraryMetadata>,
) -> Result<()> {
    if mode == ExportMode::InPlaceWithBackup {
        back_up_root_metadata(dest_root)?;
    }
    let folders = unflatten_folders_to_eagle(folders);
    let root = match root_metadata {
        Some(meta) => EagleLibraryMetadata {
            folders,
            ..meta.clone()
        },
        None => EagleLibraryMetadata {
            folders,
            ..EagleLibraryMetadata::default()
        },
    };
    write_json_atomic(&dest_root.join("metadata.json"), &root)
}

fn back_up_root_metadata(root: &Path) -> Result<()> {
    let metadata_path = root.join("metadata.json");
    if !metadata_path.is_file() {
        return Ok(());
    }
    let stamp = unix_millis();
    let mut backup = root.join(format!("metadata.json.phoenix-backup-{stamp}"));
    let mut n = 0u32;
    while backup.try_exists()? || backup.is_symlink() {
        n += 1;
        backup = root.join(format!("metadata.json.phoenix-backup-{stamp}-{n}"));
    }
    replicate(&metadata_path, &backup, ExportMode::NewFolderCopy)
}

/// Converts a `phoenix_core::Item` back into Eagle per-item metadata: `duration_ms`
/// back to seconds `f64`, `star` from `rating`, `isDeleted` from the trash
/// timestamp, tag/folder ids back to names/Eagle ids, and preserved
/// `eagle_extra_json` keys merged in without clobbering the core fields.
pub(crate) fn eagle_item_metadata(
    item: &Item,
    tag_names: &HashMap<TagId, String>,
    folder_eagle_ids: &HashMap<FolderId, String>,
) -> EagleItemMetadata {
    let mut extra = item
        .eagle_extra_json
        .as_deref()
        // Tolerate malformed stored JSON objects by treating them as absent.
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, serde_json::Value>>(raw).ok())
        .unwrap_or_default();
    for core in CORE_ITEM_FIELDS {
        extra.remove(*core);
    }

    EagleItemMetadata {
        id: safe_eagle_id(item),
        name: item.name.clone(),
        size: item.size_bytes,
        btime: item.created_at_ms,
        mtime: item.modified_at_ms,
        ext: item.ext.clone(),
        tags: item
            .tags
            .iter()
            // Confirmed tags only: pending AI suggestions must not become
            // ordinary Eagle tags on export (D12 proposal/acceptance flow).
            .filter(|t| !t.suggested)
            .filter_map(|t| tag_names.get(&t.tag_id).cloned())
            .collect(),
        folders: item
            .folders
            .iter()
            .filter_map(|f| folder_eagle_ids.get(f).cloned())
            .collect(),
        is_deleted: item.trashed_at_ms.is_some(),
        url: item.url.clone().unwrap_or_default(),
        annotation: item.annotation.clone().unwrap_or_default(),
        width: item.width,
        height: item.height,
        star: (item.rating > 0).then_some(item.rating),
        duration: item.duration_ms.map(|ms| ms as f64 / 1000.0),
        palettes: item
            .palettes
            .iter()
            .map(|p| EaglePaletteEntry {
                color: [p.r, p.g, p.b],
                ratio: crate::parser::palette_percent(f64::from(p.ratio)) as f32,
            })
            .collect(),
        extra,
    }
}

/// The Eagle id used for the `<id>.info` directory and item metadata. A missing
/// or path-like id (never produced by the parser, but defensive against
/// malformed rows) falls back to the dense internal id.
pub(crate) fn safe_eagle_id(item: &Item) -> String {
    let id = &item.eagle_id.0;
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\', ':']) {
        item.id.0.to_string()
    } else {
        id.clone()
    }
}

/// Serializes `value` to JSON and writes it atomically: a uniquely named temp file
/// in the destination directory, then a rename over the final path.
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_vec(value)
        .map_err(|e| PhoenixError::InvalidInput(format!("serialize eagle metadata: {e}")))?;
    if path.parent().is_none() {
        return Err(PhoenixError::InvalidInput(
            "metadata path has no parent".into(),
        ));
    }
    // No fsync per metadata file: an export writes thousands of them, and an interrupted
    // export is simply run again.
    phoenix_core::atomic_fs::write(path, &json, phoenix_core::atomic_fs::WriteOptions::CACHE)?;
    Ok(())
}

fn unix_millis() -> u128 {
    unix_nanos() / 1_000_000
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use phoenix_core::{ItemId, Provenance, TagAssignment, TagId};
    use tempfile::tempdir;

    use crate::parser::{parse_item_metadata_json, to_phoenix_item};
    use crate::root_meta::{flatten_root_metadata, parse_root_metadata_file};
    use crate::scanner::EagleScanner;

    const ROOT_META: &str = r##"{
        "folders": [
            {
                "id": "MUE33EP8XXD9C",
                "name": "参照",
                "description": "ルートコレクション",
                "children": [
                    {
                        "id": "MUE33EPA1B2C3",
                        "name": "サブ",
                        "description": "",
                        "modificationTime": 1790166804551,
                        "tags": ["ref", "sub"],
                        "children": [
                            {
                                "id": "MUE33EPC1D2E3",
                                "name": "深い",
                                "description": "Nested",
                                "modificationTime": 1790166804553,
                                "tags": ["deep"],
                                "children": []
                            }
                        ]
                    },
                    {
                        "id": "MUE33EPB2C3D4",
                        "name": "アルファ",
                        "description": "",
                        "modificationTime": 1790166804552,
                        "tags": [],
                        "children": [],
                        "password": "",
                        "passwordTips": "",
                        "orderBy": "NAME",
                        "sortIncrease": false,
                        "coverId": "ITM000000000001"
                    }
                ],
                "modificationTime": 1790166804549,
                "tags": [],
                "orderBy": "NAME"
            },
            {
                "id": "MUE33EPF1G2H3",
                "name": "受信",
                "description": "",
                "children": [],
                "modificationTime": 1790166804556,
                "tags": []
            }
        ],
        "smartFolders": [
            {
                "id": "MUESF000000001",
                "name": "自動: レンダー",
                "children": [],
                "conditions": [{"field": "tags", "op": "contain", "value": ["render"]}]
            }
        ],
        "tagsGroups": [
            {"id": "MUEGWGJ48A7AY", "name": "猫", "tags": ["猫ちゃん", "招き猫"], "color": "blue"},
            {"id": "MUEGWGJ48A7BZ", "name": "動画", "tags": ["映像", "ループ"], "color": "#00BCD4"}
        ],
        "modificationTime": 1796373561240,
        "applicationVersion": "4.0.0"
    }"##;

    const ITEM_IMAGE_META: &str = r#"{
        "id": "ITM000000000001",
        "name": "猫ちゃん",
        "size": 10240,
        "btime": 1700000000000,
        "mtime": 1700000005000,
        "ext": "png",
        "tags": ["猫ちゃん", "招き猫"],
        "folders": ["MUE33EP8XXD9C", "MUE33EPA1B2C3"],
        "isDeleted": false,
        "url": "",
        "annotation": "招き猫の画像",
        "width": 1200,
        "height": 800,
        "star": 5,
        "palettes": [
            {"color": [20, 184, 166], "ratio": 42},
            {"color": [255, 205, 210], "ratio": 11}
        ],
        "customEagleField": "keep-me",
        "customNested": {"nested": {"deep": [1, 2, 3]}, "flag": true}
    }"#;

    const ITEM_VIDEO_META: &str = r#"{
        "id": "ITM000000000002",
        "name": "映像ループ",
        "size": 5242880,
        "btime": 1700000001000,
        "mtime": 1700000009000,
        "ext": "mov",
        "tags": ["映像", "ループ"],
        "folders": ["MUE33EPB2C3D4"],
        "isDeleted": false,
        "url": "https://example.com/loop",
        "annotation": "",
        "width": 1920,
        "height": 1080,
        "star": 3,
        "duration": 12.345,
        "palettes": [],
        "customEagleField": "video-extra"
    }"#;

    const ITEM_DELETED_META: &str = r#"{
        "id": "ITM000000000003",
        "name": "削除済み",
        "size": 2048,
        "btime": 1700000002000,
        "mtime": 1700000003000,
        "ext": "jpg",
        "tags": [],
        "folders": [],
        "isDeleted": true,
        "url": null,
        "annotation": null,
        "width": 640,
        "height": 480,
        "onlyInDeleted": "preserved"
    }"#;

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn build_synthetic_library(root: &Path) {
        write_file(root, "metadata.json", ROOT_META.as_bytes());
        write_file(
            root,
            "images/ITM000000000001.info/metadata.json",
            ITEM_IMAGE_META.as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000001.info/猫ちゃん.png",
            b"png-bytes-01",
        );
        write_file(
            root,
            "images/ITM000000000001.info/猫ちゃん_thumbnail.jpg",
            b"thumb-01",
        );
        write_file(
            root,
            "images/ITM000000000002.info/metadata.json",
            ITEM_VIDEO_META.as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000002.info/映像ループ.mov",
            b"mov-bytes-02",
        );
        write_file(
            root,
            "images/ITM000000000003.info/metadata.json",
            ITEM_DELETED_META.as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000003.info/削除済み.jpg",
            b"jpg-bytes-03",
        );
    }

    /// What adopting a library produces: the flat folder rows, the phoenix
    /// items, the export lookup maps, and the original parsed per-item metadata
    /// keyed by Eagle id.
    struct AdoptedLibrary {
        root_meta: EagleLibraryMetadata,
        folders: Vec<Folder>,
        items: Vec<Item>,
        folder_eagle_ids: HashMap<FolderId, String>,
        tag_names: HashMap<TagId, String>,
        parsed_items: HashMap<String, EagleItemMetadata>,
    }

    /// Scans and parses a library the way W1-09 / W1-10 / W1-11 adopt it:
    /// root metadata via `parse_root_metadata_file` + `flatten_root_metadata`,
    /// items via `EagleScanner::scan_parallel` + `parse_item_metadata_json` +
    /// `to_phoenix_item`.
    fn adopt_library(root: &Path) -> AdoptedLibrary {
        let root_meta = parse_root_metadata_file(&root.join("metadata.json")).unwrap();
        let flat = flatten_root_metadata(&root_meta);

        let mut tag_lookup: HashMap<String, TagId> = HashMap::new();
        let mut tag_names: HashMap<TagId, String> = HashMap::new();
        let mut next_tag = 1u32;
        for group in &root_meta.tags_groups {
            for tag in &group.tags {
                tag_lookup.entry(tag.clone()).or_insert_with(|| {
                    let id = TagId(next_tag);
                    next_tag += 1;
                    tag_names.insert(id, tag.clone());
                    id
                });
            }
        }
        let folder_eagle_ids: HashMap<FolderId, String> = flat
            .eagle_folder_id_to
            .iter()
            .map(|(eagle, dense)| (*dense, eagle.clone()))
            .collect();

        let (scanned, progress) = EagleScanner::new(root).scan_parallel(|_| {}).unwrap();
        assert_eq!(progress.parsed_items, 3);
        assert_eq!(progress.skipped_items, 0);

        let mut items = Vec::new();
        let mut parsed_by_id = HashMap::new();
        for (i, scanned_item) in scanned.iter().enumerate() {
            let raw = fs::read_to_string(&scanned_item.metadata_path).unwrap();
            let meta = parse_item_metadata_json(&raw).unwrap();
            parsed_by_id.insert(meta.id.clone(), meta.clone());
            items.push(to_phoenix_item(
                &meta,
                ItemId(i as u32 + 1),
                &flat.eagle_folder_id_to,
                &tag_lookup,
                1_700_000_000_000,
            ));
        }

        AdoptedLibrary {
            root_meta,
            folders: flat.folders,
            items,
            folder_eagle_ids,
            tag_names,
            parsed_items: parsed_by_id,
        }
    }

    /// Asserts that re-scanning `root` yields the same metadata as the original
    /// library: the root `metadata.json` (full `EagleLibraryMetadata` equality
    /// when `expect_full_root`, otherwise at least the folder tree) and every
    /// item at full `EagleItemMetadata` equality, with the original asset
    /// resolvable when `expect_assets` is set.
    fn check_parity(
        root: &Path,
        expected_root: &EagleLibraryMetadata,
        orig_items: &HashMap<String, EagleItemMetadata>,
        expect_full_root: bool,
        expect_assets: bool,
    ) {
        let exported_root = parse_root_metadata_file(&root.join("metadata.json")).unwrap();
        if expect_full_root {
            assert_eq!(
                &exported_root, expected_root,
                "complete root metadata parity"
            );
        } else {
            assert_eq!(
                exported_root.folders, expected_root.folders,
                "nested folder tree parity"
            );
        }

        let (scanned, progress) = EagleScanner::new(root).scan_parallel(|_| {}).unwrap();
        assert_eq!(progress.parsed_items, orig_items.len() as u64);
        assert_eq!(progress.skipped_items, 0);
        for scanned_item in &scanned {
            let meta =
                parse_item_metadata_json(&fs::read_to_string(&scanned_item.metadata_path).unwrap())
                    .unwrap();
            let expected = orig_items
                .get(&meta.id)
                .unwrap_or_else(|| panic!("unexpected exported item {:?}", meta.id));
            assert_eq!(&meta, expected, "item {} metadata parity", meta.id);

            if expect_assets {
                let asset_name = scanned_item
                    .asset_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str());
                let wanted = format!("{}.{}", expected.name, expected.ext);
                assert_eq!(
                    asset_name,
                    Some(wanted.as_str()),
                    "item {} asset name",
                    meta.id
                );
            }
        }
    }

    fn assert_assets(root: &Path, rels: &[&str], bytes_by_rel: &HashMap<String, Vec<u8>>) {
        for rel in rels {
            let got = fs::read(root.join(rel))
                .unwrap_or_else(|e| panic!("missing exported asset {rel}: {e}"));
            assert_eq!(
                &got,
                bytes_by_rel.get(*rel).unwrap(),
                "asset {rel} content parity"
            );
        }
    }

    fn assert_no_temp_leftovers(root: &Path) {
        for entry in fs::read_dir(root).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !phoenix_core::atomic_fs::is_temp_name(&name),
                "leftover temp file: {name}"
            );
        }
    }

    fn find_backup(root: &Path) -> PathBuf {
        let candidates: Vec<PathBuf> = fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("metadata.json.phoenix-backup-"))
            })
            .collect();
        assert_eq!(candidates.len(), 1, "exactly one backup expected");
        candidates[0].clone()
    }

    #[test]
    fn legacy_fractional_swatches_export_as_percentages_and_reimport_unchanged() {
        let original = parse_item_metadata_json(
            r#"{"id":"MX27WCY67882G","palettes":[{"color":[27,43,65],"ratio":0.46},{"color":[1,2,3],"ratio":0.005}]}"#,
        ).unwrap();
        let adopt = |meta| to_phoenix_item(meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        let item = adopt(&original);
        let exported = eagle_item_metadata(&item, &HashMap::new(), &HashMap::new());
        assert_eq!(exported.palettes[0].ratio, 46.0);
        assert_eq!(exported.palettes[1].ratio, 0.5);
        assert_eq!(adopt(&exported).palettes, item.palettes);
    }

    #[test]
    fn round_trip_export_matches_source_library() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let orig_root_json = fs::read(root.join("metadata.json")).unwrap();

        let adopted = adopt_library(root);
        let asset_bytes: HashMap<String, Vec<u8>> = [
            (
                "images/ITM000000000001.info/猫ちゃん.png".to_string(),
                b"png-bytes-01".to_vec(),
            ),
            (
                "images/ITM000000000001.info/猫ちゃん_thumbnail.jpg".to_string(),
                b"thumb-01".to_vec(),
            ),
            (
                "images/ITM000000000002.info/映像ループ.mov".to_string(),
                b"mov-bytes-02".to_vec(),
            ),
            (
                "images/ITM000000000003.info/削除済み.jpg".to_string(),
                b"jpg-bytes-03".to_vec(),
            ),
        ]
        .into_iter()
        .collect();
        let asset_rels: Vec<&str> = asset_bytes.keys().map(String::as_str).collect();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: Some(adopted.root_meta.clone()),
        };

        // NewFolderCopy: fresh library with copied assets, full parity.
        let copy_root = dir.path().join("copy");
        let count = exporter
            .export_library(
                &copy_root,
                ExportMode::NewFolderCopy,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert_eq!(count, adopted.items.len() as u64);
        check_parity(
            &copy_root,
            &adopted.root_meta,
            &adopted.parsed_items,
            true,
            true,
        );
        assert_assets(&copy_root, &asset_rels, &asset_bytes);
        assert_no_temp_leftovers(&copy_root);

        // NewFolderHardlink: same content, and on Unix the media files share
        // an inode with the source (a real hardlink, not a copy).
        let hard_root = dir.path().join("hardlink");
        exporter
            .export_library(
                &hard_root,
                ExportMode::NewFolderHardlink,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        check_parity(
            &hard_root,
            &adopted.root_meta,
            &adopted.parsed_items,
            true,
            true,
        );
        assert_assets(&hard_root, &asset_rels, &asset_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            for rel in &asset_rels {
                assert_ne!(
                    fs::metadata(root.join(rel)).unwrap().ino(),
                    fs::metadata(copy_root.join(rel)).unwrap().ino(),
                    "NewFolderCopy must create independent files for {rel}"
                );
                assert_eq!(
                    fs::metadata(root.join(rel)).unwrap().ino(),
                    fs::metadata(hard_root.join(rel)).unwrap().ino(),
                    "hardlink inode for {rel}"
                );
            }
        }

        // InPlaceWithBackup: backs up the existing root metadata.json before
        // overwriting, then re-scanning the same root gives full parity again.
        let count = exporter
            .export_library(
                root,
                ExportMode::InPlaceWithBackup,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert_eq!(count, adopted.items.len() as u64);
        let backup = find_backup(root);
        assert_eq!(
            fs::read(&backup).unwrap(),
            orig_root_json,
            "backup preserves the pre-export root metadata.json"
        );
        check_parity(root, &adopted.root_meta, &adopted.parsed_items, true, true);
    }

    #[test]
    fn eagle_comments_round_trip_through_the_catalog_and_export() {
        use phoenix_db::items::ItemRepository;
        let original = serde_json::json!([
            {"id": "LZ2ABCDEFGHIJ", "x": 12, "y": 7.5, "width": 100, "height": 40,
             "annotation": "face", "lastModified": 1_700_000_000_000_i64, "color": "red"},
            {"id": "LZ2ABCDEFGHIK", "duration": 12.25, "annotation": "cut here",
             "lastModified": 1_700_000_000_001_i64}
        ]);
        let raw = serde_json::json!({
            "id": "ITM000000000009", "name": "clip", "ext": "png", "size": 1, "btime": 1,
            "mtime": 1, "width": 400, "height": 300, "tags": [], "folders": [],
            "isDeleted": false, "url": "", "annotation": "", "lastModified": 5,
            "comments": original
        });
        let meta = crate::parser::parse_item_metadata_json(&raw.to_string()).unwrap();
        let item = crate::parser::to_phoenix_item(
            &meta,
            phoenix_core::ItemId(9),
            &HashMap::new(),
            &HashMap::new(),
            0,
        );
        let mut db = phoenix_db::PhoenixDb::open_in_memory().unwrap();
        db.upsert_items_batch(&[item]).unwrap();
        let stored = db.get_item(phoenix_core::ItemId(9)).unwrap().unwrap();
        assert!(
            !stored
                .eagle_extra_json
                .as_deref()
                .unwrap_or("")
                .contains("comments"),
            "comments are kept once, in item_comments"
        );
        let comments = phoenix_db::comments::all_comments(db.conn()).unwrap();

        let dir = tempdir().unwrap();
        let dest = dir.path().join("out");
        let exporter = DefaultEagleExporter {
            source_root: None,
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments,
            root_metadata: None,
        };
        exporter
            .export_library(&dest, ExportMode::NewFolderCopy, &[], &[stored])
            .unwrap();
        let written: serde_json::Value = serde_json::from_slice(
            &fs::read(dest.join("images/ITM000000000009.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["comments"], original);
        assert_eq!(written["lastModified"], 5);
    }

    #[test]
    fn in_place_backup_never_overwrites_without_backup_when_none_exists() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let adopted = adopt_library(root);

        // A second in-place export backs up the *previous* export's root, so
        // every generation of the library is preserved.
        let exporter = DefaultEagleExporter {
            source_root: None,
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: Some(adopted.root_meta.clone()),
        };
        exporter
            .export_library(
                root,
                ExportMode::InPlaceWithBackup,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        let first_backup = find_backup(root);
        exporter
            .export_library(
                root,
                ExportMode::InPlaceWithBackup,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        let backups: Vec<PathBuf> = fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("metadata.json.phoenix-backup-"))
            })
            .collect();
        assert_eq!(backups.len(), 2);
        assert!(backups.contains(&first_backup));
    }

    #[test]
    fn export_without_source_root_writes_metadata_only() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let adopted = adopt_library(root);

        let exporter = DefaultEagleExporter {
            source_root: None,
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: None,
        };
        let dest = dir.path().join("metadata-only");
        let count = exporter
            .export_library(
                &dest,
                ExportMode::NewFolderCopy,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert_eq!(count, adopted.items.len() as u64);

        // Folder-tree parity holds; without `root_metadata` the root's smart
        // folders/tag groups default, and without `source_root` no assets are
        // copied.
        check_parity(
            &dest,
            &adopted.root_meta,
            &adopted.parsed_items,
            false,
            false,
        );
        assert!(
            !dest
                .join("images/ITM000000000001.info/猫ちゃん.png")
                .exists()
        );
    }

    #[test]
    fn suggested_tags_are_not_exported() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let mut adopted = adopt_library(root);

        // Simulate a pending AI suggestion: a `suggested` assignment whose tag
        // was never accepted.
        let suggestion = TagId(99);
        adopted.tag_names.insert(suggestion, "提案タグ".to_string());
        let item = adopted
            .items
            .iter_mut()
            .find(|i| i.eagle_id.0 == "ITM000000000001")
            .unwrap();
        item.tags.push(TagAssignment {
            tag_id: suggestion,
            suggested: true,
            provenance: Provenance {
                source: "ai-suggestion".into(),
                updated_at_ms: 0,
                confidence_bps: None,
            },
        });

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: None,
        };
        let dest = dir.path().join("copy");
        exporter
            .export_library(
                &dest,
                ExportMode::NewFolderCopy,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        let meta = parse_item_metadata_json(
            &fs::read_to_string(dest.join("images/ITM000000000001.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta.tags, vec!["猫ちゃん", "招き猫"]);
        assert!(!meta.tags.iter().any(|t| t == "提案タグ"));
    }

    #[test]
    fn new_folder_modes_refuse_existing_library_destination() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let orig_root_json = fs::read(root.join("metadata.json")).unwrap();
        let adopted = adopt_library(root);

        for mode in [ExportMode::NewFolderCopy, ExportMode::NewFolderHardlink] {
            let exporter = DefaultEagleExporter {
                source_root: Some(root.to_path_buf()),
                tag_names: adopted.tag_names.clone(),
                folder_eagle_ids: adopted.folder_eagle_ids.clone(),
                comments: HashMap::new(),
                root_metadata: Some(adopted.root_meta.clone()),
            };
            assert!(
                matches!(
                    exporter.export_library(root, mode, &adopted.folders, &adopted.items),
                    Err(PhoenixError::Storage(_))
                ),
                "{mode:?} must refuse an existing library destination"
            );
        }
        // The destination library is untouched and unbacked-up.
        assert_eq!(
            fs::read(root.join("metadata.json")).unwrap(),
            orig_root_json
        );
        assert!(!fs::read_dir(root).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("metadata.json.phoenix-backup-")
        }));
    }

    #[test]
    fn missing_source_root_or_item_dir_is_an_error() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let adopted = adopt_library(root);

        // An entirely missing source root fails the export.
        let exporter = DefaultEagleExporter {
            source_root: Some(dir.path().join("gone")),
            tag_names: adopted.tag_names.clone(),
            folder_eagle_ids: adopted.folder_eagle_ids.clone(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        assert!(matches!(
            exporter.export_library(
                &dir.path().join("copy-a"),
                ExportMode::NewFolderCopy,
                &adopted.folders,
                &adopted.items,
            ),
            Err(PhoenixError::NotFound(_))
        ));

        // A source root missing one item's .info dir fails the export too.
        let sparse = dir.path().join("sparse");
        write_file(&sparse, "metadata.json", ROOT_META.as_bytes());
        write_file(
            &sparse,
            "images/ITM000000000002.info/metadata.json",
            ITEM_VIDEO_META.as_bytes(),
        );
        write_file(
            &sparse,
            "images/ITM000000000002.info/映像ループ.mov",
            b"mov",
        );
        let exporter = DefaultEagleExporter {
            source_root: Some(sparse.clone()),
            tag_names: adopted.tag_names.clone(),
            folder_eagle_ids: adopted.folder_eagle_ids.clone(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        assert!(matches!(
            exporter.export_library(
                &dir.path().join("copy-b"),
                ExportMode::NewFolderHardlink,
                &adopted.folders,
                &adopted.items,
            ),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn an_export_copy_never_clobbers_a_file_that_appeared_after_preflight() {
        let dir = tempdir().unwrap();
        let source = write_file(dir.path(), "source.png", b"original");
        let target = write_file(dir.path(), "target.png", b"other");
        for mode in [ExportMode::NewFolderCopy, ExportMode::NewFolderHardlink] {
            assert!(replicate(&source, &target, mode).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"other");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn display_names_stay_in_the_item_directory_in_all_export_modes() {
        let source = tempdir().unwrap();
        build_synthetic_library(source.path());
        let mut library = adopt_library(source.path());
        let item = library.items.iter_mut().find(|i| i.ext == "png").unwrap();
        item.name = "Blue/Green: 12".into();
        let exporter = DefaultEagleExporter {
            source_root: Some(source.path().to_owned()),
            ..DefaultEagleExporter::default()
        };
        for mode in [
            ExportMode::NewFolderCopy,
            ExportMode::NewFolderHardlink,
            ExportMode::InPlaceWithBackup,
        ] {
            let dest = tempdir().unwrap();
            if mode == ExportMode::InPlaceWithBackup {
                build_synthetic_library(dest.path());
            }
            exporter
                .export_library(dest.path(), mode, &[], std::slice::from_ref(item))
                .unwrap();
            let dir = dest.path().join("images/ITM000000000001.info");
            assert_eq!(
                fs::read(dir.join("Blue_Green_ 12.png")).unwrap(),
                b"png-bytes-01"
            );
            assert_eq!(
                fs::read(dir.join("Blue_Green_ 12_thumbnail.jpg")).unwrap(),
                b"thumb-01"
            );
            let raw = fs::read_to_string(dir.join("metadata.json")).unwrap();
            assert_eq!(parse_item_metadata_json(&raw).unwrap().name, item.name);
        }
    }

    #[test]
    fn invalid_original_names_stop_export_before_replacing_any_metadata() {
        let source = tempdir().unwrap();
        build_synthetic_library(source.path());
        let mut library = adopt_library(source.path());
        let exporter = DefaultEagleExporter {
            source_root: Some(source.path().to_owned()),
            ..DefaultEagleExporter::default()
        };
        for (name, ext) in [
            ("Metadata", "JSON"),
            ("image", "part/png"),
            ("clip", "bad\\ext"),
        ] {
            let item = library.items.last_mut().unwrap();
            item.name = name.into();
            item.ext = ext.into();
            for mode in [
                ExportMode::NewFolderCopy,
                ExportMode::NewFolderHardlink,
                ExportMode::InPlaceWithBackup,
            ] {
                let dest = tempdir().unwrap();
                assert!(
                    exporter
                        .export_library(dest.path(), mode, &[], &library.items)
                        .is_err()
                );
                assert_eq!(
                    fs::read_dir(dest.path()).unwrap().count(),
                    0,
                    "{mode:?} {name}.{ext}"
                );
            }
        }
    }

    #[test]
    fn renamed_items_reconcile_asset_filenames() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let mut adopted = adopt_library(root);

        // Simulate ChangeOp::RenameItem: only the item name changed; the
        // on-disk asset still has its original filename (猫ちゃん.png).
        let renamed = adopted
            .items
            .iter_mut()
            .find(|i| i.eagle_id.0 == "ITM000000000001")
            .unwrap();
        renamed.name = "ネコ".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: Some(adopted.root_meta.clone()),
        };

        // NewFolderCopy: media and thumbnail are exported under the declared
        // name, and the old filename is gone.
        let copy_root = dir.path().join("copy");
        exporter
            .export_library(
                &copy_root,
                ExportMode::NewFolderCopy,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert_eq!(
            fs::read(copy_root.join("images/ITM000000000001.info/ネコ.png")).unwrap(),
            b"png-bytes-01"
        );
        assert!(
            copy_root
                .join("images/ITM000000000001.info/ネコ_thumbnail.jpg")
                .is_file()
        );
        assert!(
            !copy_root
                .join("images/ITM000000000001.info/猫ちゃん.png")
                .exists()
        );
        // Re-scanning resolves the renamed asset via the exported metadata.
        let (scanned, _) = EagleScanner::new(&copy_root).scan_parallel(|_| {}).unwrap();
        let item1 = scanned
            .iter()
            .find(|s| s.info_dir.ends_with("ITM000000000001.info"))
            .unwrap();
        let meta =
            parse_item_metadata_json(&fs::read_to_string(&item1.metadata_path).unwrap()).unwrap();
        assert_eq!(meta.name, "ネコ");
        assert_eq!(
            item1
                .asset_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str()),
            Some("ネコ.png")
        );

        // InPlaceWithBackup renames the on-disk files to the new name.
        exporter
            .export_library(
                root,
                ExportMode::InPlaceWithBackup,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert!(root.join("images/ITM000000000001.info/ネコ.png").is_file());
        assert!(
            root.join("images/ITM000000000001.info/ネコ_thumbnail.jpg")
                .is_file()
        );
        assert!(
            !root
                .join("images/ITM000000000001.info/猫ちゃん.png")
                .exists()
        );
    }

    #[test]
    fn renamed_thumbnail_suffixed_payload_reconciles() {
        // Eagle allows originals whose own name ends in `_thumbnail` (with the
        // sidecar then being `<name>_thumbnail_thumbnail.*`). Renaming such an
        // item must still export both files under the declared name.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000004.info/metadata.json",
            r#"{"id":"ITM000000000004","name":"レポート_thumbnail","size":1,"btime":1,"mtime":1,"ext":"png"}"#.as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000004.info/レポート_thumbnail.png",
            b"payload",
        );
        write_file(
            root,
            "images/ITM000000000004.info/レポート_thumbnail_thumbnail.jpg",
            b"thumb",
        );

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000004.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let mut item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        item.name = "旅行".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };

        // NewFolderCopy exports the payload and its sidecar under the new name.
        let dest = dir.path().join("copy");
        exporter
            .export_library(&dest, ExportMode::NewFolderCopy, &[], &[item.clone()])
            .unwrap();
        assert_eq!(
            fs::read(dest.join("images/ITM000000000004.info/旅行.png")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read(dest.join("images/ITM000000000004.info/旅行_thumbnail.jpg")).unwrap(),
            b"thumb"
        );
        assert!(
            !dest
                .join("images/ITM000000000004.info/レポート_thumbnail.png")
                .exists()
        );

        // InPlaceWithBackup renames the payload and its sidecar in place.
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item])
            .unwrap();
        assert!(root.join("images/ITM000000000004.info/旅行.png").is_file());
        assert!(
            root.join("images/ITM000000000004.info/旅行_thumbnail.jpg")
                .is_file()
        );
        assert!(
            !root
                .join("images/ITM000000000004.info/レポート_thumbnail.png")
                .exists()
        );
    }

    #[test]
    fn ambiguous_directory_keeps_payloads_and_thumbnail_sidecars() {
        // Renamed item whose directory holds two payloads plus a sidecar: every
        // payload is exported under its own name and the thumbnail follows.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000005.info/metadata.json",
            r#"{"id":"ITM000000000005","name":"ミックス","size":1,"btime":1,"mtime":1,"ext":"png"}"#.as_bytes(),
        );
        write_file(root, "images/ITM000000000005.info/a.png", b"a");
        write_file(
            root,
            "images/ITM000000000005.info/a_thumbnail.jpg",
            b"a-thumb",
        );
        write_file(root, "images/ITM000000000005.info/b.jpg", b"b");

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000005.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        let dest = dir.path().join("copy");
        exporter
            .export_library(&dest, ExportMode::NewFolderCopy, &[], &[item])
            .unwrap();
        let info = dest.join("images/ITM000000000005.info");
        assert_eq!(fs::read(info.join("a.png")).unwrap(), b"a");
        assert_eq!(fs::read(info.join("a_thumbnail.jpg")).unwrap(), b"a-thumb");
        assert_eq!(fs::read(info.join("b.jpg")).unwrap(), b"b");
    }

    #[test]
    fn interrupted_rename_leaves_no_stale_thumbnail() {
        // State left behind by a partially-failed earlier reconciliation: the
        // payload already carries the new name, the sidecar is still under the
        // old one. A further in-place export must finish the sidecar rename.
        let dir = tempdir().unwrap();
        let root = dir.path();
        build_synthetic_library(root);
        let mut adopted = adopt_library(root);
        fs::rename(
            root.join("images/ITM000000000001.info/猫ちゃん.png"),
            root.join("images/ITM000000000001.info/ネコ.png"),
        )
        .unwrap();
        adopted
            .items
            .iter_mut()
            .find(|i| i.eagle_id.0 == "ITM000000000001")
            .unwrap()
            .name = "ネコ".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: adopted.tag_names,
            folder_eagle_ids: adopted.folder_eagle_ids,
            comments: HashMap::new(),
            root_metadata: Some(adopted.root_meta.clone()),
        };
        exporter
            .export_library(
                root,
                ExportMode::InPlaceWithBackup,
                &adopted.folders,
                &adopted.items,
            )
            .unwrap();
        assert!(root.join("images/ITM000000000001.info/ネコ.png").is_file());
        assert!(
            root.join("images/ITM000000000001.info/ネコ_thumbnail.jpg")
                .is_file()
        );
        assert!(
            !root
                .join("images/ITM000000000001.info/猫ちゃん_thumbnail.jpg")
                .exists()
        );
    }

    #[test]
    fn in_place_rename_of_sidecarless_thumbnail_payload() {
        // A sidecar-less payload whose own name ends in `_thumbnail` must be
        // treated as the payload (renamed to the declared name), never as a
        // stray sidecar.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000004.info/metadata.json",
            r#"{"id":"ITM000000000004","name":"レポート_thumbnail","size":1,"btime":1,"mtime":1,"ext":"png"}"#
                .as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000004.info/レポート_thumbnail.png",
            b"payload",
        );

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000004.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let mut item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        item.name = "旅行".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item])
            .unwrap();

        let info = root.join("images/ITM000000000004.info");
        assert_eq!(fs::read(info.join("旅行.png")).unwrap(), b"payload");
        assert!(!info.join("旅行_thumbnail.png").exists());
        assert!(!info.join("レポート_thumbnail.png").exists());
        let written =
            parse_item_metadata_json(&fs::read_to_string(info.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(written.name, "旅行");
    }

    #[test]
    fn in_place_rename_to_sidecar_name_moves_payload_and_sidecar() {
        // Renaming `shot` to `shot_thumbnail` collides with its sidecar's
        // name: the sidecar is moved to `shot_thumbnail_thumbnail.jpg` first,
        // then the payload takes the declared name. A second run converges.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000006.info/metadata.json",
            r#"{"id":"ITM000000000006","name":"shot","size":1,"btime":1,"mtime":1,"ext":"jpg"}"#
                .as_bytes(),
        );
        write_file(root, "images/ITM000000000006.info/shot.jpg", b"payload");
        write_file(
            root,
            "images/ITM000000000006.info/shot_thumbnail.jpg",
            b"thumb",
        );

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000006.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let mut item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        item.name = "shot_thumbnail".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item.clone()])
            .unwrap();

        let info = root.join("images/ITM000000000006.info");
        assert_eq!(
            fs::read(info.join("shot_thumbnail.jpg")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read(info.join("shot_thumbnail_thumbnail.jpg")).unwrap(),
            b"thumb"
        );
        assert!(!info.join("shot.jpg").exists());

        // Idempotent on retry: no stranded files.
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item])
            .unwrap();
        assert_eq!(
            fs::read(info.join("shot_thumbnail.jpg")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read(info.join("shot_thumbnail_thumbnail.jpg")).unwrap(),
            b"thumb"
        );
    }

    #[test]
    fn in_place_rename_of_thumbnail_payload_with_sidecar_never_overwrites() {
        // `a_thumbnail.jpg` payload with `a_thumbnail_thumbnail.jpg` sidecar,
        // renamed to `a`: the sidecar target (`a_thumbnail.jpg`) is the
        // payload's own name, so the payload must move first — the original
        // payload bytes must never be overwritten by the thumbnail.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000007.info/metadata.json",
            r#"{"id":"ITM000000000007","name":"a_thumbnail","size":1,"btime":1,"mtime":1,"ext":"jpg"}"#
                .as_bytes(),
        );
        write_file(
            root,
            "images/ITM000000000007.info/a_thumbnail.jpg",
            b"payload-bytes",
        );
        write_file(
            root,
            "images/ITM000000000007.info/a_thumbnail_thumbnail.jpg",
            b"thumb-bytes",
        );

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000007.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let mut item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        item.name = "a".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item.clone()])
            .unwrap();

        let info = root.join("images/ITM000000000007.info");
        assert_eq!(fs::read(info.join("a.jpg")).unwrap(), b"payload-bytes");
        assert_eq!(
            fs::read(info.join("a_thumbnail.jpg")).unwrap(),
            b"thumb-bytes"
        );
        assert!(!info.join("a_thumbnail_thumbnail.jpg").exists());

        // Idempotent: nothing moves again and no bytes are lost.
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item])
            .unwrap();
        assert_eq!(fs::read(info.join("a.jpg")).unwrap(), b"payload-bytes");
        assert_eq!(
            fs::read(info.join("a_thumbnail.jpg")).unwrap(),
            b"thumb-bytes"
        );
    }

    #[test]
    fn interrupted_sidecar_move_retry_converges() {
        // Half-finished earlier reconciliation (sidecar already parked at its
        // final name, payload still old): a retry must still move the payload.
        let dir = tempdir().unwrap();
        let root = dir.path();
        write_file(root, "metadata.json", br#"{"folders":[]}"#);
        write_file(
            root,
            "images/ITM000000000008.info/metadata.json",
            r#"{"id":"ITM000000000008","name":"shot","size":1,"btime":1,"mtime":1,"ext":"jpg"}"#
                .as_bytes(),
        );
        write_file(root, "images/ITM000000000008.info/shot.jpg", b"payload");
        // The sidecar already at its post-rename name, payload not yet moved.
        write_file(
            root,
            "images/ITM000000000008.info/shot_thumbnail_thumbnail.jpg",
            b"thumb",
        );

        let meta = parse_item_metadata_json(
            &fs::read_to_string(root.join("images/ITM000000000008.info/metadata.json")).unwrap(),
        )
        .unwrap();
        let mut item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 0);
        item.name = "shot_thumbnail".to_string();

        let exporter = DefaultEagleExporter {
            source_root: Some(root.to_path_buf()),
            tag_names: HashMap::new(),
            folder_eagle_ids: HashMap::new(),
            comments: HashMap::new(),
            root_metadata: None,
        };
        exporter
            .export_library(root, ExportMode::InPlaceWithBackup, &[], &[item])
            .unwrap();

        let info = root.join("images/ITM000000000008.info");
        assert_eq!(
            fs::read(info.join("shot_thumbnail.jpg")).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read(info.join("shot_thumbnail_thumbnail.jpg")).unwrap(),
            b"thumb"
        );
        assert!(!info.join("shot.jpg").exists());
    }
}
