//! Import into and export out of the library.
//!
//! Import copies files into `<data_dir>/uploads/<eagle_id>.info/` (the layout `phoenixd` uses,
//! content-addressed by BLAKE3 so the same bytes are never stored twice) and inserts a row. A
//! dropped folder keeps its structure: it becomes a library folder (merged into a same-named
//! sibling) with its subfolders. For an adopted library `<data_dir>` is the library's own
//! `suzaku/` folder, so Import never writes anywhere else in the Eagle `.library`; Eagle gets the
//! files through Sync to Eagle. Export reads the originals and writes new files elsewhere; it
//! never overwrites an existing file.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use phoenix_core::ingest::kind_for;
pub use phoenix_core::sanitize_filename;
use phoenix_core::{ColorSwatch, FolderId, ItemId, MediaKind};
use phoenix_eagle::MAX_IMPORT_EXT_BYTES;
use phoenix_media::ingest::probe_video;
use phoenix_media::video::FfmpegVideoPipeline;
use rusqlite::{OptionalExtension, params};

use super::{LiveLibrary, now_ms, storage_err};
use crate::auto_import::WatchBatch;
use crate::prefs_ext::WatchRules;

/// Largest file decoded for dimensions, palette and thumbnail (bigger files import without them).
const MAX_PROBE_BYTES: u64 = 192 * 1024 * 1024;
/// Items per export query.
const EXPORT_CHUNK: usize = 400;
/// Items per batch-export worker chunk (keeps memory bounded and progress smooth).
const EXPORT_PARALLEL_CHUNK: usize = 64;
/// Cap batch export worker threads so exports scale without starving UI or daemon threads.
const MAX_EXPORT_THREADS: usize = 4;

/// What an import did, file by file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// New items.
    pub imported: Vec<ItemId>,
    /// Each new item with the file it was imported from.
    pub new_files: Vec<(PathBuf, ItemId)>,
    /// Existing items whose content matched (same BLAKE3 hash); nothing was copied.
    pub duplicates: Vec<ItemId>,
    /// Each duplicate with the file that matched it.
    pub duplicate_files: Vec<(PathBuf, ItemId)>,
    /// Files that could not be imported, with the reason.
    pub failed: Vec<(PathBuf, String)>,
    /// Library folders a dropped folder created (`cute/` and its subfolders).
    pub folders_created: Vec<FolderId>,
    /// Library folders that already existed under the same parent with the same name (matched
    /// ignoring case) and received the imported files instead of a duplicate.
    pub folders_merged: Vec<FolderId>,
    /// Direct counts read on the worker for destinations of newly filed watched items.
    pub watch_counts: std::collections::BTreeMap<FolderId, u32>,
    /// True if any enabled Smart Auto-Filing rule added tags during this import.
    pub auto_filed_tags: bool,
    /// Unlocked folders into which enabled Smart Auto-Filing rules filed newly imported items.
    pub auto_filed_folders: Vec<FolderId>,
    /// Moodboards created from imported PureRef `.pur` scene files.
    pub pureref_imports: Vec<PurerefImportReport>,
    /// Funscripts absorbed into `funscript_pool` or copied as video sidecars (never inserted into `items`).
    pub funscripts_ingested: usize,
    /// Source paths handled as funscripts or pure-funscript `.zip` packs (used to advance Auto-Import's seen index).
    pub funscript_paths: Vec<PathBuf>,
}

/// Structured summary of importing one PureRef `.pur` scene file into a Suzaku moodboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurerefImportReport {
    /// Original `.pur` file path.
    pub source: PathBuf,
    /// Stable ID of the created moodboard in `boards.json`.
    pub board_id: String,
    /// Display name of the created moodboard.
    pub board_name: String,
    /// Total image placements added to the created moodboard.
    pub imported_images: usize,
    /// Subset of `imported_images` that reused an existing library item via BLAKE3 deduplication.
    pub deduplicated_images: usize,
    /// Standalone sticky notes added to the created moodboard.
    pub imported_notes: usize,
    /// Linked local image files not found on disk.
    pub missing_linked: usize,
    /// Linked local image paths rejected for safety (traversal, NUL, symlink, non-regular file).
    pub unsafe_linked: usize,
    /// Unsupported freehand drawings skipped cleanly.
    pub unsupported_drawings: usize,
    /// Images with non-rectangular crop masks imported uncropped with a warning.
    pub non_rectangular_crops: usize,
    /// Unknown chunk or record types skipped cleanly.
    pub unknown_elements: usize,
    /// Items omitted because the board reached `MAX_ITEMS_PER_BOARD`.
    pub truncated_items: usize,
    /// Images that failed library ingest or were malformed.
    pub failed_images: usize,
    /// Human-readable warnings recorded during parsing/import.
    pub warnings: Vec<String>,
}

impl PurerefImportReport {
    /// Total elements skipped (not placed on the board).
    pub fn total_skipped(&self) -> usize {
        self.missing_linked
            + self.unsafe_linked
            + self.unsupported_drawings
            + self.unknown_elements
            + self.truncated_items
            + self.failed_images
    }
}

/// Disk identity before metadata hydration. Keep the raw digest distinct from SQL NULL.
#[derive(Debug, PartialEq, Eq)]
struct OriginalIdentity {
    eagle_id: String,
    size: u64,
    hash: Option<[u8; 32]>,
}

struct EagleSelection {
    ids: Vec<ItemId>,
    originals: std::collections::HashMap<ItemId, OriginalIdentity>,
}

/// One item's exportable metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRow {
    pub id: ItemId,
    pub name: String,
    pub ext: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    pub(crate) blake3_hash: Option<[u8; 32]>,
    pub rating: u8,
    pub favourite: bool,
    pub tags: Vec<String>,
    /// Folder paths such as `Cosplay / Mira / Maid Cafe`.
    pub folders: Vec<String>,
    pub url: Option<String>,
    pub annotation: Option<String>,
    /// The original file on disk, when it can be found.
    pub path: Option<PathBuf>,
}

/// What [`LiveLibrary::export_files`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesExportReport {
    pub copied: usize,
    /// Items whose original file could not be found on disk.
    pub missing: usize,
    /// Requested rows that were absent or unreadable, plus failed copies.
    pub failed: usize,
    /// Of `copied`, how many were written from the item's non-destructive edit (crop / rotate /
    /// flip) instead of a byte copy of the original.
    pub edited: usize,
    /// Edited items that were copied **unedited** because their edit could not be rendered
    /// (unsupported format, animated picture, or a decode / encode failure): the original's
    /// bytes were copied instead. Counted in `copied`, never silent.
    pub edit_fallbacks: usize,
}

/// What [`LiveLibrary::export_eagle_library`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EagleExportReport {
    /// The `.library` folder that was written.
    pub library: PathBuf,
    /// Items written (one `images/<id>.info/metadata.json` each).
    pub items: usize,
    /// Folders in the exported tree.
    pub folders: usize,
    /// Original (and thumbnail) files copied.
    pub files_copied: usize,
    /// Missing or invalid catalog rows, plus metadata-only items without a verified original.
    pub missing: usize,
}

/// Whether `path` names a media file Suzaku can show (an image or a video, by extension).
/// Auto-Import uses it so a watched folder never pulls in archives, installers or documents.
pub fn is_supported_media_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| kind_for(&phoenix_core::normalize_ext(ext), false) != MediaKind::Other)
}

/// A fresh item id in Eagle's format (base-36 time + five characters derived from the content
/// hash, the clock and a process counter). A collision is caught by `UNIQUE(eagle_id)` on insert.
fn new_eagle_id(content_hash: &[u8; 32]) -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut seed = content_hash.to_vec();
    seed.extend_from_slice(&u64::try_from(now_ms()).unwrap_or(0).to_le_bytes());
    seed.extend_from_slice(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    seed.extend_from_slice(&u64::from(std::process::id()).to_le_bytes());
    let digest = phoenix_media::hash::blake3_bytes(&seed);
    phoenix_core::eagle_style_id(u64::try_from(now_ms()).unwrap_or(0), &digest)
}

struct ImportFolder {
    path: PathBuf,
    name: String,
    parent: Option<usize>,
}

/// One parent index per entry keeps a deep tree from repeating every folder
/// name for every file. Parents precede children, including empty folders.
#[derive(Default)]
struct ImportPlan {
    folders: Vec<ImportFolder>,
    files: Vec<(PathBuf, Option<usize>)>,
    failed: Vec<(PathBuf, String)>,
}

fn plan_import(paths: &[PathBuf]) -> ImportPlan {
    let mut plan = ImportPlan::default();
    let mut stack: Vec<_> = paths.iter().rev().map(|p| (p.clone(), None)).collect();
    while let Some((path, parent)) = stack.pop() {
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) => {
                plan.failed
                    .push((path, format!("cannot read file information ({e})")));
                continue;
            }
        };
        let linked = meta.is_symlink();
        let hidden = path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."));
        #[cfg(windows)]
        let (linked, hidden) = {
            use std::os::windows::fs::MetadataExt;
            // Reparse points include junctions. The hidden attribute also applies
            // to files and directories whose names do not begin with a dot.
            let flags = meta.file_attributes();
            (linked || flags & 0x400 != 0, hidden || flags & 0x2 != 0)
        };
        if linked || (hidden && (parent.is_some() || !meta.is_dir())) {
            continue;
        }
        if meta.is_dir() {
            // Never turn an invalid name into an empty sibling lookup or
            // import the branch's files under its nearest valid ancestor.
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::trim) else {
                plan.failed.push((
                    path,
                    "Cannot read this folder name. Rename the folder and try again.".into(),
                ));
                continue;
            };
            if name.is_empty() {
                plan.failed.push((
                    path,
                    "The folder name is blank. Rename the folder and try again.".into(),
                ));
                continue;
            }
            let entries = match std::fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(e) => {
                    plan.failed
                        .push((path, format!("cannot read folder ({e})")));
                    continue;
                }
            };
            let mut children = Vec::new();
            for entry in entries {
                match entry {
                    Ok(child) => children.push(child.path()),
                    Err(e) => plan
                        .failed
                        .push((path.clone(), format!("cannot read folder entry ({e})"))),
                }
            }
            children.sort_unstable();
            let index = plan.folders.len();
            plan.folders.push(ImportFolder {
                name: name.to_owned(),
                path,
                parent,
            });
            stack.extend(children.into_iter().rev().map(|p| (p, Some(index))));
        } else if meta.is_file() {
            plan.files.push((path, parent));
        }
    }
    plan
}

// Keep the writer lock short. Probing, copying and progress callbacks all run
// outside the transaction. Large media also bound the amount awaiting commit.
const IMPORT_BATCH: usize = 32;
const IMPORT_BATCH_BYTES: u64 = 128 * 1024 * 1024;

struct ImportCopy {
    info_dir: PathBuf,
    eagle_id: String,
    stem: String,
    ext: String,
    kind: MediaKind,
    size: u64,
    file_mtime_ns: i64,
    probe: Option<phoenix_media::ingest::MediaProbe>,
    exif: Option<phoenix_media::exif_meta::CameraExif>,
    copied_sibling_funscripts: Vec<PathBuf>,
}

struct PreparedImport {
    subfolders: Vec<String>,
    hash: [u8; 32],
    folder: Option<FolderId>,
    copy: Option<ImportCopy>,
}

struct PreparedEaglepackItem<'a> {
    pack_item: &'a phoenix_eagle::eaglepack::ExtractedPackItem,
    hash: [u8; 32],
    mapped_folders: Vec<FolderId>,
    staged_copy: Option<ImportCopy>,
}

fn verify_watched_batch(
    job: &WatchBatch,
    root: &Path,
    batch: &mut [(PathBuf, Result<PreparedImport, String>)],
) {
    for (path, prepared) in batch {
        if let Ok(item) = prepared
            && let Err(reason) = job.verify_content(root, path, item.hash)
        {
            if let Some(copy) = item.copy.take() {
                let _ = std::fs::remove_dir_all(copy.info_dir);
            }
            *prepared = Err(reason);
        }
    }
}

enum ImportOutcome {
    New(ItemId),
    Duplicate(ItemId),
}

impl LiveLibrary {
    /// Imports `paths` (files, or folders that expand to files) into Suzaku's own
    /// `<data_dir>/uploads/` and the database; files whose content is already in the library
    /// (BLAKE3) are not copied again and are reported as duplicates. When `folder` is set every
    /// imported (and duplicate) loose file is also filed there. A dropped folder keeps its
    /// structure: it becomes a library folder of the same name under `folder` (or the root),
    /// its nested folders are recreated, and every file is filed in the matching folder. A
    /// folder that already exists under the same parent with the same name (ignoring ASCII case) is
    /// merged into instead of creating a second one. `progress(done, total)` is called after
    /// each file once its batch has committed or failed. Nothing outside the library's `suzaku/` folder is written.
    pub fn import_files(
        &self,
        paths: &[PathBuf],
        folder: Option<FolderId>,
        progress: impl FnMut(usize, usize),
    ) -> ImportReport {
        self.import_files_with_watch(paths, folder, None, progress)
    }

    pub(crate) fn import_files_with_watch(
        &self,
        paths: &[PathBuf],
        folder: Option<FolderId>,
        watch: Option<&WatchBatch>,
        mut progress: impl FnMut(usize, usize),
    ) -> ImportReport {
        self.import_files_with_watch_dyn(paths, folder, watch, &mut progress)
    }

    fn import_files_with_watch_dyn(
        &self,
        paths: &[PathBuf],
        folder: Option<FolderId>,
        watch: Option<&WatchBatch>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> ImportReport {
        let mut report = ImportReport::default();
        if let Some(reason) = self.import_blocked_reason() {
            report.failed = paths.iter().map(|p| (p.clone(), reason.clone())).collect();
            return report;
        }
        // Handle `.eaglepack` archives and PureRef `.pur` scenes on manual imports
        // (File -> Import, drag-and-drop, paste paths) alongside any loose files or folders.
        if watch.is_none()
            && paths.iter().any(|p| {
                phoenix_eagle::eaglepack::is_eaglepack_path(p)
                    || phoenix_eagle::pureref::is_pureref_path(p)
            })
        {
            let mut special_paths = Vec::new();
            let mut rest = Vec::with_capacity(paths.len());
            for path in paths {
                if phoenix_eagle::eaglepack::is_eaglepack_path(path)
                    || phoenix_eagle::pureref::is_pureref_path(path)
                {
                    special_paths.push(path);
                } else {
                    rest.push(path.clone());
                }
            }
            let total_phases = special_paths.len() + usize::from(!rest.is_empty());
            if total_phases == 1 && rest.is_empty() {
                // Single `.eaglepack` or `.pur` import: forward exact per-item progress.
                let path = special_paths[0];
                let res = if phoenix_eagle::eaglepack::is_eaglepack_path(path) {
                    self.import_eaglepack(path, folder, &mut *progress)
                } else {
                    self.import_pureref_dyn(path, folder, progress)
                };
                match res {
                    Ok(sub) => merge_import_report(&mut report, sub),
                    Err(e) => report.failed.push((path.clone(), e.to_string())),
                }
                return report;
            }

            // Multi-phase drop (e.g. `.pur` + loose files or multiple archives): keep progress
            // strictly monotonic across phases so the banner never resets backwards.
            const PHASE_SCALE: usize = 100;
            let scaled_total = total_phases * PHASE_SCALE;
            let mut max_done = 0usize;
            for (phase_idx, path) in special_paths.into_iter().enumerate() {
                let base = phase_idx * PHASE_SCALE;
                let mut phase_progress = |done: usize, total: usize| {
                    let frac = (done.min(total) * PHASE_SCALE)
                        .checked_div(total)
                        .unwrap_or(PHASE_SCALE);
                    let next = (base + frac).min(scaled_total);
                    if next > max_done {
                        max_done = next;
                        progress(max_done, scaled_total);
                    }
                };
                let res = if phoenix_eagle::eaglepack::is_eaglepack_path(path) {
                    self.import_eaglepack(path, folder, &mut phase_progress)
                } else {
                    self.import_pureref_dyn(path, folder, &mut phase_progress)
                };
                match res {
                    Ok(sub) => merge_import_report(&mut report, sub),
                    Err(e) => report.failed.push((path.clone(), e.to_string())),
                }
                let phase_end = (base + PHASE_SCALE).min(scaled_total);
                if phase_end > max_done {
                    max_done = phase_end;
                    progress(max_done, scaled_total);
                }
            }
            if !rest.is_empty() {
                let base = (total_phases - 1) * PHASE_SCALE;
                let mut phase_progress = |done: usize, total: usize| {
                    let frac = (done.min(total) * PHASE_SCALE)
                        .checked_div(total)
                        .unwrap_or(PHASE_SCALE);
                    let next = (base + frac).min(scaled_total);
                    if next > max_done {
                        max_done = next;
                        progress(max_done, scaled_total);
                    }
                };
                let loose_report =
                    self.import_plain_files_dyn(&rest, folder, None, &mut phase_progress);
                merge_import_report(&mut report, loose_report);
                if scaled_total > max_done {
                    progress(scaled_total, scaled_total);
                }
            }
            return report;
        }
        self.import_plain_files_dyn(paths, folder, watch, progress)
    }

    /// Non-recursive plain-file/folder import pipeline. Never dispatches `.pur` or `.eaglepack`
    /// containers, making it safe to call from container importers like [`Self::import_pureref`].
    fn import_plain_files_dyn(
        &self,
        paths: &[PathBuf],
        folder: Option<FolderId>,
        watch: Option<&WatchBatch>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> ImportReport {
        let mut report = ImportReport::default();
        if let Some(reason) = self.import_blocked_reason() {
            report.failed = paths.iter().map(|p| (p.clone(), reason.clone())).collect();
            return report;
        }
        let mut root = PathBuf::new();
        let plan = if let Some(job) = watch {
            if !job.source.enabled
                || folder.is_some()
                || job
                    .source
                    .rules
                    .as_ref()
                    .is_some_and(|rules| !rules.belongs_to(self))
            {
                report.failed = paths
                    .iter()
                    .map(|p| (p.clone(), "Watch unavailable or library changed".into()))
                    .collect();
                return report;
            }
            match Path::new(&job.source.path).canonicalize() {
                Ok(path) => root = path,
                Err(error) => {
                    report.failed = paths
                        .iter()
                        .map(|p| (p.clone(), error.to_string()))
                        .collect();
                    return report;
                }
            }
            // A file replaced by a directory must not become a recursive manual import.
            ImportPlan {
                files: paths.iter().cloned().map(|p| (p, None)).collect(),
                ..Default::default()
            }
        } else {
            plan_import(paths)
        };
        let total = plan.files.len() + plan.failed.len();
        let mut done = plan.failed.len();
        report.failed.extend(plan.failed);
        if done > 0 {
            progress(done, total);
        }
        // Partition out `.funscript` files and (on manual imports) pure-funscript `.zip` packs so
        // they are never inserted as visible `items` rows.
        let mut media_files: Vec<(PathBuf, Option<usize>)> = Vec::with_capacity(plan.files.len());
        let mut funscript_files: Vec<PathBuf> = Vec::new();
        let mut funscript_zips: Vec<PathBuf> = Vec::new();
        let mut folder_has_media = vec![false; plan.folders.len()];
        let mut folder_has_any_file = vec![false; plan.folders.len()];
        for (path, parent) in plan.files {
            if let Some(mut idx) = parent {
                folder_has_any_file[idx] = true;
                while let Some(p) = plan.folders[idx].parent {
                    folder_has_any_file[p] = true;
                    idx = p;
                }
            }
            if crate::funscript::pool::is_funscript_path(&path) {
                funscript_files.push(path);
                continue;
            }
            if watch.is_none()
                && crate::funscript::pool::is_zip_path(&path)
                && phoenix_media::funscript::zip_pack::inspect_zip_path(&path)
                    .is_ok_and(|insp| insp.is_pure_funscript_pack)
            {
                funscript_zips.push(path);
                continue;
            }
            if let Some(mut idx) = parent {
                folder_has_media[idx] = true;
                while let Some(p) = plan.folders[idx].parent {
                    folder_has_media[p] = true;
                    idx = p;
                }
            }
            media_files.push((path, parent));
        }

        let mut resolved: Vec<Option<FolderId>> = Vec::with_capacity(plan.folders.len());
        let mut reported = std::collections::HashSet::new();
        for (idx, ImportFolder { path, name, parent }) in plan.folders.into_iter().enumerate() {
            // Skip creating library folders that only held funscripts / pure script zips.
            if folder_has_any_file[idx] && !folder_has_media[idx] {
                resolved.push(None);
                continue;
            }
            let base = match parent {
                Some(index) if resolved[index].is_none() => {
                    // A failed parent must never redirect its children to the root.
                    resolved.push(None);
                    continue;
                }
                Some(index) => resolved[index],
                None => folder,
            };
            let target = match self.find_or_create_folder(&name, base) {
                Ok((id, created)) => {
                    if reported.insert(id) {
                        if created {
                            report.folders_created.push(id);
                        } else {
                            report.folders_merged.push(id);
                        }
                    }
                    Some(id)
                }
                Err(e) => {
                    report
                        .failed
                        .push((path, format!("cannot create folder ({e})")));
                    None
                }
            };
            resolved.push(target);
        }
        // Load enabled auto-filing rules once per import outside the SQLite write lock.
        let auto_filing_rules: Vec<phoenix_core::auto_filing::AutoFilingRule> =
            match phoenix_core::auto_filing::load_rules(&self.layout.data_dir) {
                Ok(loaded) => loaded.into_iter().filter(|r| r.enabled).collect(),
                Err(err) => {
                    eprintln!("suzaku: skipping auto-filing rules during import: {err}");
                    Vec::new()
                }
            };
        let remaining_scripts = funscript_files.len() + funscript_zips.len();
        let mut copied_sibling_funscripts: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        let mut files = media_files.into_iter().peekable();
        while files.peek().is_some() {
            // Publish the first file promptly, then amortize subsequent commits.
            let limit = if done == 0 { 1 } else { IMPORT_BATCH };
            let mut batch = Vec::with_capacity(limit);
            let mut staged = std::collections::HashSet::new();
            let mut bytes = 0u64;
            while batch.len() < limit {
                let Some((path, parent)) = files.peek() else {
                    break;
                };
                // Flush before another file would overshoot the staging budget.
                // A larger individual file is always allowed to make progress alone.
                if bytes != 0
                    && std::fs::symlink_metadata(path)
                        .is_ok_and(|m| m.len() > IMPORT_BATCH_BYTES.saturating_sub(bytes))
                {
                    break;
                }
                let parent = *parent;
                let target = match parent {
                    Some(index) => resolved[index]
                        .map(Some)
                        .ok_or_else(|| "the containing folder could not be created".to_string()),
                    None => Ok(folder),
                };
                let prepared = target.and_then(|target| {
                    let Some(job) = watch else {
                        return self.prepare_import(path, target, &staged);
                    };
                    let subfolders = job.check(&root, path)?;
                    let mut item = self.prepare_import_inner(path, None, &staged, false)?;
                    item.subfolders = subfolders;
                    Ok(item)
                });
                // Finish the batch before a second copy of a pending hash.
                // If the first insert fails, the second file can still import.
                if matches!(&prepared, Ok(item) if staged.contains(&item.hash)) {
                    break;
                }
                if let Ok(item) = &prepared
                    && let Some(copy) = &item.copy
                {
                    staged.insert(item.hash);
                    bytes = bytes.saturating_add(copy.size);
                }
                let (path, _) = files.next().expect("peeked file");
                batch.push((path, prepared));
                if bytes >= IMPORT_BATCH_BYTES {
                    break;
                }
            }
            // Do the last content check outside the writer lock, including duplicates.
            // Failed entries take the normal retry path and never advance the seen index.
            if let Some(job) = watch {
                verify_watched_batch(job, &root, &mut batch);
            }
            let results = self
                .commit_import_batch(&batch, watch, &auto_filing_rules, &mut report)
                .unwrap_or_else(|reason| {
                    batch
                        .iter()
                        .map(|(_, prepared)| {
                            Err(match prepared {
                                Err(error) => error.clone(),
                                Ok(_) => reason.to_string(),
                            })
                        })
                        .collect()
                });
            // Clean up every rejected copy before calling user code, including
            // all tentative successes when the outer transaction rolled back.
            for ((path, prepared), result) in batch.into_iter().zip(results) {
                match result {
                    Ok(ImportOutcome::New(id)) => {
                        if let Ok(item) = prepared
                            && let Some(copy) = item.copy
                        {
                            copied_sibling_funscripts.extend(copy.copied_sibling_funscripts);
                        }
                        report.imported.push(id);
                        report.new_files.push((path, id));
                    }
                    Ok(ImportOutcome::Duplicate(id)) => {
                        if let Ok(item) = prepared
                            && let Some(copy) = item.copy
                        {
                            let _ = std::fs::remove_dir_all(copy.info_dir);
                        }
                        report.duplicates.push(id);
                        report.duplicate_files.push((path, id));
                    }
                    Err(reason) => {
                        if let Ok(item) = prepared
                            && let Some(copy) = item.copy
                        {
                            let _ = std::fs::remove_dir_all(copy.info_dir);
                        }
                        report.failed.push((path, reason));
                    }
                }
            }
            while done < total - files.len() - remaining_scripts {
                done += 1;
                progress(done, total);
            }
        }
        // Handle `.funscript` files and pure-funscript `.zip` packs after media files have landed.
        // For manual imports, valid sibling `.funscript` files were already copied into the video's
        // `uploads/<eagle_id>.info/` by `stage_import` and tracked exactly in
        // `copied_sibling_funscripts`. For watched imports, every `.funscript` is verified via
        // `WatchBatch::check` and `WatchBatch::verify_content` before writing sidecars or pool rows.
        if !funscript_files.is_empty() || !funscript_zips.is_empty() {
            let mut newly_imported_videos: std::collections::HashMap<(PathBuf, String), ItemId> =
                std::collections::HashMap::new();
            if watch.is_some() {
                for (src_path, video_id) in &report.new_files {
                    let ext = src_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(phoenix_core::normalize_ext)
                        .unwrap_or_default();
                    if kind_for(&ext, false) == MediaKind::Video
                        && let (Some(parent), Some(stem)) = (
                            src_path.parent(),
                            src_path.file_stem().and_then(|s| s.to_str()),
                        )
                    {
                        newly_imported_videos.insert(
                            (
                                parent.to_path_buf(),
                                phoenix_media::funscript::name_key(stem),
                            ),
                            *video_id,
                        );
                    }
                }
            }
            for fs_path in funscript_files {
                if let Some(job) = watch {
                    let res: Result<(), String> = (|| {
                        job.check(&root, &fs_path)?;
                        let (bytes, digest) =
                            crate::funscript::pool::read_verified_funscript_file(&fs_path)
                                .map_err(|e| e.to_string())?;
                        job.verify_content(&root, &fs_path, digest)?;
                        let (stem, group_key) =
                            crate::funscript::pool::funscript_file_stem_and_group(&fs_path);
                        let (base_stem, axis) =
                            phoenix_media::funscript::split_script_axis_stem(&stem);
                        if let Some(parent) = fs_path.parent()
                            && let Some(&video_id) = newly_imported_videos.get(&(
                                parent.to_path_buf(),
                                phoenix_media::funscript::name_key(&base_stem),
                            ))
                        {
                            crate::funscript::pool::write_sidecar_for_item(
                                self, video_id, &axis, &bytes,
                            )
                            .map_err(|e| e.to_string())?;
                        } else {
                            crate::funscript::pool::ingest_script_bytes(
                                self, &stem, &group_key, &bytes,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        Ok(())
                    })();
                    match res {
                        Ok(()) => {
                            report.funscripts_ingested += 1;
                            report.funscript_paths.push(fs_path);
                        }
                        Err(reason) => report.failed.push((fs_path, reason)),
                    }
                } else if copied_sibling_funscripts.contains(&fs_path) {
                    report.funscripts_ingested += 1;
                    report.funscript_paths.push(fs_path);
                } else {
                    match crate::funscript::pool::ingest_funscript_file(self, &fs_path) {
                        Ok(_) => {
                            report.funscripts_ingested += 1;
                            report.funscript_paths.push(fs_path);
                        }
                        Err(e) => report.failed.push((fs_path, e.to_string())),
                    }
                }
                done += 1;
                progress(done.min(total), total);
            }
            for zip_path in funscript_zips {
                match crate::funscript::pool::ingest_zip_file(self, &zip_path) {
                    Ok((_, sub)) => {
                        report.funscripts_ingested += sub.scripts_added + sub.scripts_existing;
                        report.funscript_paths.push(zip_path);
                    }
                    Err(e) => report.failed.push((zip_path, e.to_string())),
                }
                done += 1;
                progress(done.min(total), total);
            }
        }
        for (folder, count) in &mut report.watch_counts {
            *count = self.folder_direct_count(*folder);
        }
        report
    }

    /// Serialize sibling lookup and creation with other writers. A failed lookup
    /// aborts that branch of the import instead of creating a duplicate folder.
    fn find_or_create_folder(
        &self,
        name: &str,
        parent: Option<FolderId>,
    ) -> phoenix_core::Result<(FolderId, bool)> {
        let mut db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_err)?;
        let existing = Self::existing_sibling(&tx, name, parent)?;
        if let Some(id) = existing {
            return Ok((FolderId(id), false));
        }
        let folder = Self::insert_folder(&tx, name, parent)?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        self.remember_folder(&folder);
        Ok((folder.id, true))
    }

    fn existing_sibling(
        tx: &rusqlite::Connection,
        name: &str,
        parent: Option<FolderId>,
    ) -> phoenix_core::Result<Option<u32>> {
        let existing: Option<u32> = tx
            .query_row(
                "SELECT id FROM folders WHERE parent_id IS ?1 AND name = ?2 COLLATE NOCASE
             ORDER BY sort_order, id LIMIT 1",
                params![parent.map(|p| i64::from(p.0)), name],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_err)?;
        Ok(existing)
    }

    /// Why imports are refused (the data directory lies inside the imported library), if they are.
    fn import_blocked_reason(&self) -> Option<String> {
        let uploads = self.uploads_dir();
        for path in [&self.layout.data_dir, &uploads] {
            if let Err(err) = phoenix_db::layout::require_plain(path) {
                return Some(err.to_string());
            }
        }
        if self.layout.portable && !self.layout.data_dir.is_dir() {
            return Some("Reconnect the drive containing this library before importing.".into());
        }
        self.library_root.as_ref()?;
        (!phoenix_db::layout::uploads_allowed(&uploads, self.library_root.as_deref())).then(|| {
            "the data directory is inside an imported library (outside its suzaku folder); imports are disabled"
                .to_string()
        })
    }

    fn find_by_hash(
        conn: &rusqlite::Connection,
        hash: &[u8; 32],
    ) -> Result<Option<ItemId>, String> {
        conn.query_row(
            "SELECT id FROM items WHERE blake3_hash = ?1 AND trashed_at_ms IS NULL
                 ORDER BY id LIMIT 1",
            [hash.as_slice()],
            |r| r.get::<_, u32>(0),
        )
        .optional()
        .map(|id| id.map(ItemId))
        .map_err(|e| format!("cannot check for duplicates ({e})"))
    }

    fn prepare_import(
        &self,
        path: &Path,
        folder: Option<FolderId>,
        staged: &std::collections::HashSet<[u8; 32]>,
    ) -> Result<PreparedImport, String> {
        self.prepare_import_inner(path, folder, staged, true)
    }

    fn prepare_import_inner(
        &self,
        path: &Path,
        folder: Option<FolderId>,
        staged: &std::collections::HashSet<[u8; 32]>,
        copy_siblings: bool,
    ) -> Result<PreparedImport, String> {
        phoenix_db::layout::require_plain(path).map_err(|e| e.to_string())?;
        let meta = std::fs::symlink_metadata(path).map_err(|e| format!("cannot read: {e}"))?;
        if !meta.is_file() {
            return Err("not a file".to_string());
        }
        if meta.len() == 0 {
            return Err("the file is empty".to_string());
        }
        let hash =
            phoenix_media::hash::blake3_file(path).map_err(|e| format!("cannot hash: {e}"))?;
        if staged.contains(&hash) || Self::find_by_hash(self.aux().conn(), &hash)?.is_some() {
            return Ok(PreparedImport {
                subfolders: Vec::new(),
                hash,
                folder,
                copy: None,
            });
        }

        let copy = self.stage_import_inner(path, meta.len(), hash, copy_siblings)?;
        Ok(PreparedImport {
            subfolders: Vec::new(),
            hash,
            folder,
            copy: Some(copy),
        })
    }

    fn stage_import(&self, path: &Path, size: u64, hash: [u8; 32]) -> Result<ImportCopy, String> {
        self.stage_import_inner(path, size, hash, true)
    }

    fn stage_import_inner(
        &self,
        path: &Path,
        size: u64,
        hash: [u8; 32],
        copy_siblings: bool,
    ) -> Result<ImportCopy, String> {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(sanitize_filename)
            .ok_or_else(|| "unusable file name".to_string())?;
        let (stem, ext) = match file_name.rsplit_once('.') {
            Some((stem, ext))
                if !stem.is_empty() && !ext.is_empty() && ext.len() <= MAX_IMPORT_EXT_BYTES =>
            {
                (stem.to_string(), phoenix_core::normalize_ext(ext))
            }
            _ => (file_name.clone(), String::new()),
        };
        let stored_name = if ext.is_empty() {
            stem.clone()
        } else {
            format!("{stem}.{ext}")
        };

        let uploads = self.uploads_dir();
        std::fs::create_dir_all(&uploads).map_err(|e| format!("cannot create the copy: {e}"))?;
        // `create_dir` (not `create_dir_all`) fails on an existing directory, so the cleanup
        // below can only ever remove a directory this import created itself. An id that is
        // already taken is retried with a fresh one.
        let (eagle_id, info_dir) = {
            let mut created = None;
            for _ in 0..16 {
                let id = new_eagle_id(&hash);
                let dir = uploads.join(format!("{id}.info"));
                match std::fs::create_dir(&dir) {
                    Ok(()) => {
                        created = Some((id, dir));
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(format!("cannot create the copy: {e}")),
                }
            }
            created.ok_or_else(|| "cannot create the copy: no free item folder".to_string())?
        };
        self.uploads_present.store(true, Ordering::Relaxed);
        let cleanup = |reason: String| {
            let _ = std::fs::remove_dir_all(&info_dir);
            reason
        };
        // The source can change after deduplication, even at the same length and mtime.
        // Verify the actual copy before probing it or inserting its digest.
        publish_copy(path, &info_dir, &stored_name, size, Some(hash))
            .map_err(|e| cleanup(format!("cannot verify the imported copy: {e}")))?;
        let stored = info_dir.join(&stored_name);
        let mut kind = kind_for(&ext, false);
        let mut probe = match kind {
            MediaKind::Image if size <= MAX_PROBE_BYTES => {
                phoenix_media::ingest::probe_image_file(&stored)
            }
            // Runs before any database lock is taken. Missing `ffprobe`/`ffmpeg` only leaves the
            // item without dimensions and thumbnail.
            MediaKind::Video => probe_video(&FfmpegVideoPipeline::new(), &stored),
            MediaKind::Other
                if phoenix_core::ingest::is_font_ext(&ext)
                    && size <= phoenix_media::font::MAX_FONT_FILE_BYTES =>
            {
                phoenix_media::ingest::probe_font_file(&stored)
            }
            MediaKind::Other
                if phoenix_core::ingest::is_3d_model_ext(&ext)
                    && size <= phoenix_media::model3d::MAX_MODEL3D_FILE_BYTES =>
            {
                phoenix_media::ingest::probe_model3d_file(&stored)
            }
            _ => None,
        };
        if ext == "gif" && probe.is_some() {
            kind = MediaKind::AnimatedImage;
        }
        let file_mtime_ns =
            super::exif_backfill::file_mtime_and_size(&stored).map_or(0, |(mtime_ns, _)| mtime_ns);
        let exif = if kind == MediaKind::Image && phoenix_db::exif::is_exif_capable_ext(&ext) {
            phoenix_media::exif_meta::read_camera_exif(&stored)
        } else {
            None
        };

        if let Some(thumb) = probe.as_mut().and_then(|p| p.thumb.take()) {
            std::fs::write(
                info_dir.join(format!("{stem}_thumbnail.{}", thumb.ext)),
                &thumb.bytes,
            )
            .map_err(|e| cleanup(format!("cannot write the thumbnail: {e}")))?;
        }
        let copied_sibling_funscripts = if copy_siblings && kind == MediaKind::Video {
            crate::funscript::pool::copy_sibling_funscripts_on_import(path, &info_dir, &stem)
        } else {
            Vec::new()
        };

        Ok(ImportCopy {
            info_dir,
            eagle_id,
            stem,
            ext,
            kind,
            size,
            file_mtime_ns,
            probe,
            exif,
            copied_sibling_funscripts,
        })
    }

    fn commit_import_batch(
        &self,
        batch: &[(PathBuf, Result<PreparedImport, String>)],
        watch: Option<&WatchBatch>,
        auto_filing_rules: &[phoenix_core::auto_filing::AutoFilingRule],
        report: &mut ImportReport,
    ) -> phoenix_core::Result<Vec<Result<ImportOutcome, String>>> {
        if !batch.iter().any(|(_, item)| item.is_ok()) {
            return Ok(batch
                .iter()
                .filter_map(|(_, item)| item.as_ref().err().cloned().map(Err))
                .collect());
        }
        let check_active = || {
            if watch.is_some_and(|job| job.cancelled.load(Ordering::Acquire)) {
                return Err(storage_err("watch paused"));
            }
            Ok(())
        };
        check_active()?;
        let rules = watch.and_then(|job| job.source.rules.as_ref());

        // Pre-evaluate pure auto-filing rules outside the SQLite write lock so rule matching
        // never extends lock hold time and so we know every tag/folder needed by the batch.
        let pre_plans: Vec<Option<phoenix_core::auto_filing::FilingPlan>> =
            if auto_filing_rules.is_empty() {
                vec![None; batch.len()]
            } else {
                let compiled_rules =
                    phoenix_core::auto_filing::CompiledRuleset::compile(auto_filing_rules);
                if compiled_rules.is_empty() {
                    vec![None; batch.len()]
                } else {
                    let mut scratch = phoenix_core::auto_filing::AutoFilingScratch::default();
                    let inspects_tags = compiled_rules.inspected_fields().tags;
                    let watch_tags = if inspects_tags {
                        rules.map(|r| r.tags.as_slice()).unwrap_or(&[])
                    } else {
                        &[]
                    };
                    batch
                        .iter()
                        .map(|(_, prepared)| {
                            let Ok(item) = prepared else { return None };
                            let copy = item.copy.as_ref()?;
                            let (width, height) =
                                copy.probe.as_ref().map_or((0, 0), |p| (p.width, p.height));
                            let input = phoenix_core::auto_filing::ItemInput {
                                name: copy.stem.clone(),
                                ext: copy.ext.clone(),
                                kind: copy.kind,
                                width,
                                height,
                                url: None,
                                tags: watch_tags.to_vec(),
                                rating: 0,
                                favourite: false,
                            };
                            let plan = compiled_rules.evaluate_with_scratch(&input, &mut scratch);
                            (!plan.is_empty()).then_some(plan)
                        })
                        .collect()
                }
            };

        let mut created = Vec::new();
        let mut db = self.lock_writer_ready()?;
        let (mut tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let (locked_folders, unlocked_folders) = if auto_filing_rules.is_empty() {
            (
                std::collections::HashSet::new(),
                std::collections::HashMap::new(),
            )
        } else {
            let locked = super::auto_filing::locked_folder_ids_in_conn(&tx)?;
            let unlocked = super::auto_filing::unlocked_folders_map_in_conn(&tx, &locked)?;
            (locked, unlocked)
        };

        // Batch-check watch target folder validity once per transaction instead of per file.
        let watch_target_valid: Option<bool> = match rules.and_then(|r| r.target.as_ref()) {
            Some(target) => Some(
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM folders
                     WHERE id = ?1 AND name = ?2 AND parent_id IS ?3 AND eagle_id IS ?4)",
                    params![target.id, target.name, target.parent, target.eagle_id],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(storage_err)?,
            ),
            None => None,
        };

        // Collect all distinct tag names and target folder IDs across the entire batch so we can
        // resolve them in batched SQL queries instead of repeating per-file lookups.
        let mut needed_tags: Vec<String> = Vec::new();
        let mut needed_tags_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        if let Some(rules) = rules {
            for tag in &rules.tags {
                let key = tag.to_ascii_lowercase();
                if needed_tags_seen.insert(key) {
                    needed_tags.push(tag.clone());
                }
            }
        }
        let mut needed_folder_ids: Vec<u32> = Vec::new();
        let mut needed_folders_seen: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        for (idx, (_, prepared)) in batch.iter().enumerate() {
            let Ok(item) = prepared else { continue };
            if let Some(fid) = item.folder
                && needed_folders_seen.insert(fid.0)
            {
                needed_folder_ids.push(fid.0);
            }
            let watch_target_locked = rules
                .and_then(|r| r.target.as_ref())
                .is_some_and(|t| locked_folders.contains(&FolderId(t.id)));
            let item_folder_locked = item.folder.is_some_and(|fid| locked_folders.contains(&fid));
            if !watch_target_locked
                && !item_folder_locked
                && let Some(plan) = &pre_plans[idx]
            {
                for tag in &plan.add_tags {
                    let key = tag.to_ascii_lowercase();
                    if needed_tags_seen.insert(key) {
                        needed_tags.push(tag.clone());
                    }
                }
                for folder_key in &plan.add_folders {
                    if let Some(&(fid, _)) = unlocked_folders.get(folder_key)
                        && needed_folders_seen.insert(fid.0)
                    {
                        needed_folder_ids.push(fid.0);
                    }
                }
            }
        }
        if let Some(target) = rules.and_then(|r| r.target.as_ref())
            && needed_folders_seen.insert(target.id)
        {
            needed_folder_ids.push(target.id);
        }

        // Batch-query existing tag IDs (ASCII NOCASE matching `find_or_insert_tag_preserving_group`)
        // in one read-only query per batch. Missing tags are inserted lazily inside each item's
        // savepoint so duplicate-only batches and rolled-back savepoints never leak orphan tags.
        let mut batch_tag_ids = Self::preload_batch_tag_ids(&tx, &needed_tags)?;

        // Batch-query folder existence and next item position in one query per batch.
        let mut folder_next_pos = Self::preload_folder_next_positions(&tx, &needed_folder_ids)?;

        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;
        let mut results = Vec::with_capacity(batch.len());
        let mut filed = Vec::new();
        let mut inserted = false;
        let mut any_auto_tags = false;
        let mut any_auto_folders: Vec<FolderId> = Vec::new();
        for (idx, (_, prepared)) in batch.iter().enumerate() {
            let item = match prepared {
                Ok(item) => item,
                Err(reason) => {
                    results.push(Err(reason.clone()));
                    continue;
                }
            };
            // A failed item must not leave palettes or an unfiled row behind.
            // A failed rollback/release aborts the whole batch before more SQL.
            let sp = tx.savepoint().map_err(storage_err)?;
            let keep = created.len();
            let mut pos_delta: Vec<(FolderId, i64)> = Vec::new();
            let mut tag_delta: Vec<String> = Vec::new();
            let auto_plan = pre_plans[idx].as_ref();
            match Self::write_import(
                &sp,
                item,
                stamp,
                rules,
                watch_target_valid,
                auto_plan,
                &locked_folders,
                &unlocked_folders,
                &mut batch_tag_ids,
                &mut tag_delta,
                &mut folder_next_pos,
                &mut pos_delta,
                &mut created,
            ) {
                Ok((outcome, folder, auto_tags, auto_folders)) => {
                    sp.commit().map_err(storage_err)?;
                    let id = match outcome {
                        ImportOutcome::New(id) => {
                            inserted = true;
                            id
                        }
                        ImportOutcome::Duplicate(id) => id,
                    };
                    if let Some(folder) = folder {
                        filed.push((id, folder));
                    }
                    if auto_tags {
                        any_auto_tags = true;
                    }
                    for fid in auto_folders {
                        filed.push((id, fid));
                        if !any_auto_folders.contains(&fid) {
                            any_auto_folders.push(fid);
                        }
                    }
                    results.push(Ok(outcome));
                }
                Err(err) => {
                    sp.finish().map_err(storage_err)?;
                    for (fid, prev) in pos_delta.into_iter().rev() {
                        folder_next_pos.insert(fid, prev);
                    }
                    for folder in &created[keep..] {
                        folder_next_pos.remove(&folder.id);
                    }
                    for tag_key in tag_delta {
                        batch_tag_ids.remove(&tag_key);
                    }
                    created.truncate(keep);
                    results.push(Err(err.to_string()));
                }
            }
        }
        check_active()?;
        tx.commit().map_err(storage_err)?;
        drop(db);
        report.auto_filed_tags |= any_auto_tags;
        for fid in any_auto_folders {
            if !report.auto_filed_folders.contains(&fid) {
                report.auto_filed_folders.push(fid);
            }
        }
        for folder in created {
            report.folders_created.push(folder.id);
            self.remember_folder(&folder);
        }
        if watch.is_some() {
            for &(_, folder) in &filed {
                report.watch_counts.insert(folder, 0);
            }
        }
        if !filed.is_empty() {
            self.invalidate_folder_covers(&filed.iter().map(|&(_, f)| f).collect::<Vec<_>>());
            // A batch containing new rows must leave the old catalog stale.
            if !inserted {
                self.with_catalog_mut(pre_dv, |cat| {
                    for &(id, folder) in &filed {
                        cat.add_to_folder(&[id], folder);
                    }
                    cat.touch_modified(&filed.iter().map(|&(id, _)| id).collect::<Vec<_>>(), stamp);
                });
            }
        }
        Ok(results)
    }

    fn preload_batch_tag_ids(
        tx: &rusqlite::Connection,
        needed_tags: &[String],
    ) -> phoenix_core::Result<std::collections::HashMap<String, phoenix_core::TagId>> {
        let mut batch_tag_ids: std::collections::HashMap<String, phoenix_core::TagId> =
            std::collections::HashMap::with_capacity(needed_tags.len());
        if needed_tags.is_empty() {
            return Ok(batch_tag_ids);
        }
        let tags_json = serde_json::to_string(needed_tags).map_err(storage_err)?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT id, name FROM tags
                 WHERE name COLLATE NOCASE IN (SELECT value FROM json_each(?1))
                 ORDER BY id ASC",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([tags_json], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(storage_err)?;
        for row in rows {
            let (id, name) = row.map_err(storage_err)?;
            batch_tag_ids
                .entry(name.to_ascii_lowercase())
                .or_insert(phoenix_core::TagId(id));
        }
        Ok(batch_tag_ids)
    }

    fn preload_folder_next_positions(
        tx: &rusqlite::Connection,
        needed_folder_ids: &[u32],
    ) -> phoenix_core::Result<std::collections::HashMap<FolderId, i64>> {
        let mut folder_next_pos: std::collections::HashMap<FolderId, i64> =
            std::collections::HashMap::with_capacity(needed_folder_ids.len());
        if needed_folder_ids.is_empty() {
            return Ok(folder_next_pos);
        }
        let folders_json = serde_json::to_string(needed_folder_ids).map_err(storage_err)?;
        let mut stmt = tx
            .prepare_cached(
                "SELECT f.id, COALESCE(MAX(if_.position), -1) + 1
                 FROM folders f
                 LEFT JOIN item_folders if_ ON if_.folder_id = f.id
                 WHERE f.id IN (SELECT value FROM json_each(?1))
                 GROUP BY f.id",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([folders_json], |row| {
                Ok((FolderId(row.get::<_, u32>(0)?), row.get::<_, i64>(1)?))
            })
            .map_err(storage_err)?;
        for row in rows {
            let (fid, next_pos) = row.map_err(storage_err)?;
            folder_next_pos.insert(fid, next_pos);
        }
        Ok(folder_next_pos)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn write_import(
        tx: &rusqlite::Connection,
        item: &PreparedImport,
        stamp: i64,
        rules: Option<&WatchRules>,
        watch_target_valid: Option<bool>,
        auto_plan: Option<&phoenix_core::auto_filing::FilingPlan>,
        locked_folders: &std::collections::HashSet<FolderId>,
        unlocked_folders: &std::collections::HashMap<String, (FolderId, String)>,
        batch_tag_ids: &mut std::collections::HashMap<String, phoenix_core::TagId>,
        tag_delta: &mut Vec<String>,
        folder_next_pos: &mut std::collections::HashMap<FolderId, i64>,
        pos_delta: &mut Vec<(FolderId, i64)>,
        created: &mut Vec<phoenix_core::Folder>,
    ) -> phoenix_core::Result<(ImportOutcome, Option<FolderId>, bool, Vec<FolderId>)> {
        // Recheck under BEGIN IMMEDIATE, including earlier rows in this batch.
        let existing = Self::find_by_hash(tx, &item.hash).map_err(storage_err)?;
        let id = if let Some(existing) = existing {
            existing
        } else {
            let copy = item
                .copy
                .as_ref()
                .ok_or_else(|| storage_err("duplicate disappeared; retry the import"))?;
            Self::insert_import(tx, copy, &item.hash, stamp)?
        };
        // Only file and tag fresh rows, never a content match (including a racing
        // writer). Keep this inside the same savepoint as the item and palette.
        let target = match (existing, rules) {
            (None, Some(rules)) => Self::apply_watch_rules(
                tx,
                rules,
                watch_target_valid,
                &item.subfolders,
                batch_tag_ids,
                tag_delta,
                folder_next_pos,
                created,
                id,
                stamp,
            )?,
            _ => item.folder,
        };
        let mut insert_into_folder = |folder: FolderId,
                                      require_exists: bool|
         -> phoenix_core::Result<()> {
            let position = if let Some(&pos) = folder_next_pos.get(&folder) {
                pos
            } else {
                let found: Option<i64> = tx
                        .query_row(
                            "SELECT (SELECT COALESCE(MAX(position), -1) + 1 FROM item_folders WHERE folder_id = ?1)
                             FROM folders WHERE id = ?1",
                            [folder.0],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_err)?;
                match found {
                    Some(pos) => {
                        folder_next_pos.insert(folder, pos);
                        pos
                    }
                    None if require_exists => {
                        return Err(storage_err("the destination folder no longer exists"));
                    }
                    None => return Ok(()),
                }
            };
            let changed = tx
                .execute(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)
                         ON CONFLICT(item_id,folder_id) DO NOTHING",
                    params![id.0, folder.0, position],
                )
                .map_err(storage_err)?;
            if changed > 0 {
                pos_delta.push((folder, position));
                folder_next_pos.insert(folder, position + 1);
            }
            Ok(())
        };
        if let Some(folder) = target {
            insert_into_folder(folder, true)?;
            if existing.is_some() {
                tx.execute(
                    "UPDATE items SET modified_at_ms = ?1 WHERE id = ?2",
                    params![stamp, id.0],
                )
                .map_err(storage_err)?;
            }
        }
        let mut auto_tags_added = false;
        let mut auto_folders_added = Vec::new();
        if existing.is_none()
            && let (Some(plan), Some(_copy)) = (auto_plan, &item.copy)
            && !target.is_some_and(|fid| locked_folders.contains(&fid))
            && !rules
                .and_then(|r| r.target.as_ref())
                .is_some_and(|t| locked_folders.contains(&FolderId(t.id)))
        {
            if !plan.add_tags.is_empty() {
                let mut tag_stmt = tx
                    .prepare_cached(
                        "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                         VALUES (?1, ?2, 0, ?3, ?4)
                         ON CONFLICT(item_id, tag_id) DO NOTHING",
                    )
                    .map_err(storage_err)?;
                for tag_name in &plan.add_tags {
                    let key = tag_name.to_ascii_lowercase();
                    let tag = match batch_tag_ids.get(&key) {
                        Some(&tid) => tid,
                        None => {
                            let tid = super::find_or_insert_tag_preserving_group(tx, tag_name)?;
                            batch_tag_ids.insert(key.clone(), tid);
                            tag_delta.push(key);
                            tid
                        }
                    };
                    tag_stmt
                        .execute(params![
                            id.0,
                            tag.0,
                            phoenix_core::auto_filing::AUTO_FILING_ACTOR,
                            stamp
                        ])
                        .map_err(storage_err)?;
                }
                phoenix_db::tags::rebuild_tags_text(tx, id)?;
                auto_tags_added = true;
            }
            for folder_key in &plan.add_folders {
                if let Some(&(fid, _)) = unlocked_folders.get(folder_key) {
                    insert_into_folder(fid, false)?;
                    if Some(fid) != target && !auto_folders_added.contains(&fid) {
                        auto_folders_added.push(fid);
                    }
                }
            }
            if let Some(star) = plan.set_star {
                tx.execute(
                    "UPDATE items SET rating = ?1 WHERE id = ?2",
                    params![star, id.0],
                )
                .map_err(storage_err)?;
            }
            if let Some(fav) = plan.set_favourite {
                tx.execute(
                    "UPDATE items SET favourite = ?1 WHERE id = ?2",
                    params![fav, id.0],
                )
                .map_err(storage_err)?;
            }
        }
        Ok((
            if existing.is_some() {
                ImportOutcome::Duplicate(id)
            } else {
                ImportOutcome::New(id)
            },
            target,
            auto_tags_added,
            auto_folders_added,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_watch_rules(
        tx: &rusqlite::Connection,
        rules: &WatchRules,
        watch_target_valid: Option<bool>,
        subfolders: &[String],
        batch_tag_ids: &mut std::collections::HashMap<String, phoenix_core::TagId>,
        tag_delta: &mut Vec<String>,
        folder_next_pos: &mut std::collections::HashMap<FolderId, i64>,
        created: &mut Vec<phoenix_core::Folder>,
        id: ItemId,
        stamp: i64,
    ) -> phoenix_core::Result<Option<FolderId>> {
        let mut parent = None;
        if let Some(target) = &rules.target {
            let valid = match watch_target_valid {
                Some(v) => v,
                None => tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM folders
                         WHERE id = ?1 AND name = ?2 AND parent_id IS ?3 AND eagle_id IS ?4)",
                        params![target.id, target.name, target.parent, target.eagle_id],
                        |row| row.get(0),
                    )
                    .map_err(storage_err)?,
            };
            if !valid {
                return Err(storage_err("watched folder destination changed"));
            }
            parent = Some(FolderId(target.id));
        }
        for name in subfolders {
            parent = Some(
                if let Some(raw) = Self::existing_sibling(tx, name, parent)? {
                    FolderId(raw)
                } else {
                    let folder = Self::insert_folder(tx, name, parent)?;
                    let id = folder.id;
                    folder_next_pos.entry(id).or_insert(0);
                    created.push(folder);
                    id
                },
            );
        }
        if !rules.tags.is_empty() {
            let mut tag_stmt = tx
                .prepare_cached(
                    "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (?1, ?2, 0, 'user', ?3) ON CONFLICT(item_id, tag_id) DO NOTHING",
                )
                .map_err(storage_err)?;
            for name in &rules.tags {
                let key = name.to_ascii_lowercase();
                let tag = match batch_tag_ids.get(&key) {
                    Some(&tid) => tid,
                    None => {
                        let tid = super::find_or_insert_tag_preserving_group(tx, name)?;
                        batch_tag_ids.insert(key.clone(), tid);
                        tag_delta.push(key);
                        tid
                    }
                };
                tag_stmt
                    .execute(params![id.0, tag.0, stamp])
                    .map_err(storage_err)?;
            }
            phoenix_db::tags::rebuild_tags_text(tx, id)?;
        }
        Ok(parent)
    }

    fn insert_import(
        tx: &rusqlite::Connection,
        copy: &ImportCopy,
        hash: &[u8; 32],
        stamp: i64,
    ) -> phoenix_core::Result<ItemId> {
        let ImportCopy {
            eagle_id,
            stem,
            ext,
            kind,
            size,
            probe,
            ..
        } = copy;
        let (width, height) = probe.as_ref().map_or((0, 0), |p| (p.width, p.height));
        let duration_ms = probe
            .as_ref()
            .and_then(|p| p.duration_ms)
            .and_then(|ms| i64::try_from(ms).ok());
        let palettes: &[ColorSwatch] = probe.as_ref().map_or(&[], |p| p.palettes.as_slice());
        // Stored as SQLite's signed INTEGER (bit-for-bit), like `phoenix_db::items`.
        let phash = probe.as_ref().and_then(|p| p.phash).map(|p| p as i64);
        let id = phoenix_db::items::next_free_item_id_in_tx(tx)?;
        tx.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                    created_at_ms, modified_at_ms, blake3_hash, duration_ms,
                                    phash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11, ?12)",
            params![
                id,
                eagle_id,
                stem,
                ext,
                kind.as_str(),
                i64::try_from(*size).unwrap_or(i64::MAX),
                width,
                height,
                stamp,
                hash.as_slice(),
                duration_ms,
                phash
            ],
        )
        .map_err(storage_err)?;
        for (rank, swatch) in palettes.iter().enumerate() {
            tx.execute(
                "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    rank as i64,
                    swatch.r,
                    swatch.g,
                    swatch.b,
                    f64::from(swatch.ratio),
                    swatch.oklab_bin
                ],
            )
            .map_err(storage_err)?;
        }
        if *kind == MediaKind::Image && phoenix_db::exif::is_exif_capable_ext(ext) {
            let row = super::exif_backfill::exif_row_from_camera_exif(
                ItemId(id),
                copy.file_mtime_ns,
                *size,
                copy.exif.clone(),
                stamp,
            );
            phoenix_db::exif::upsert_item_exif(tx, &row)?;
        }
        Ok(ItemId(id))
    }

    // ── Export ───────────────────────────────────────────────────────────────────────────

    /// `A / B / C` for a folder, from the in-memory name cache (cycle-safe, bounded depth).
    pub fn folder_path_label(&self, id: FolderId) -> String {
        let names = self.folder_names.lock().unwrap_or_else(|e| e.into_inner());
        let mut parts = Vec::new();
        let mut cursor = Some(id);
        let mut hops = 0;
        while let Some(current) = cursor {
            let Some((name, parent, _)) = names.get(&current) else {
                break;
            };
            parts.push(name.clone());
            cursor = *parent;
            hops += 1;
            if hops > 64 {
                break;
            }
        }
        parts.reverse();
        parts.join(" / ")
    }

    /// The exportable metadata of `ids` in the order given (missing rows are skipped).
    pub fn export_rows(&self, ids: &[ItemId]) -> Vec<ExportRow> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(EXPORT_CHUNK) {
            out.extend(self.export_chunk(chunk));
        }
        out
    }

    fn export_chunk(&self, ids: &[ItemId]) -> Vec<ExportRow> {
        self.read_export_chunk(ids, None).unwrap_or_default()
    }

    /// Pin edits to the same WAL snapshot as the selected originals. Reusing an
    /// item ID must never attach the replacement's missing crop to the old file.
    pub(crate) fn read_export_chunk(
        &self,
        ids: &[ItemId],
        edits: Option<&mut std::collections::HashMap<ItemId, phoenix_core::ItemEdit>>,
    ) -> phoenix_core::Result<Vec<ExportRow>> {
        self.read_export_chunk_inner(ids, edits, true)
    }

    /// Like [`Self::read_export_chunk`], but skips redundant full-file BLAKE3 hashing while
    /// locating unambiguous originals because batch copy/render exports immediately perform
    /// single-pass size + BLAKE3 verification on the opened file.
    pub(crate) fn read_export_chunk_for_copy(
        &self,
        ids: &[ItemId],
        edits: Option<&mut std::collections::HashMap<ItemId, phoenix_core::ItemEdit>>,
    ) -> phoenix_core::Result<Vec<ExportRow>> {
        self.read_export_chunk_inner(ids, edits, false)
    }

    fn read_export_chunk_inner(
        &self,
        ids: &[ItemId],
        edits: Option<&mut std::collections::HashMap<ItemId, phoenix_core::ItemEdit>>,
        verify_hash_on_locate: bool,
    ) -> phoenix_core::Result<Vec<ExportRow>> {
        use std::collections::HashMap;
        let ph = vec!["?"; ids.len()].join(", ");
        let raw = || rusqlite::params_from_iter(ids.iter().map(|i| i.0));
        let mut rows = HashMap::new();
        {
            let db = self.aux();
            let conn = db.conn().unchecked_transaction().map_err(storage_err)?;
            if let Some(edits) = edits {
                *edits = phoenix_db::edits::get_item_edits(&conn, ids)?;
            }
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT id, eagle_id, name, ext, width, height, size_bytes, rating, favourite,
                        url, annotation, blake3_hash FROM items WHERE id IN ({ph})"
            )) && let Ok(found) = stmt.query_map(raw(), |r| {
                let id = ItemId(r.get::<_, u32>(0)?);
                Ok((
                    ExportRow {
                        id,
                        name: r.get(2)?,
                        ext: r.get(3)?,
                        width: r.get::<_, i64>(4)?.max(0) as u32,
                        height: r.get::<_, i64>(5)?.max(0) as u32,
                        size_bytes: r.get(6)?,
                        blake3_hash: None,
                        rating: r.get::<_, i64>(7)?.clamp(0, 5) as u8,
                        favourite: r.get::<_, i64>(8)? != 0,
                        tags: Vec::new(),
                        folders: Vec::new(),
                        url: r.get(9)?,
                        annotation: r.get(10)?,
                        path: None,
                    },
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<[u8; 32]>>(11),
                ))
            }) {
                for (row, eagle_id, hash) in found.flatten() {
                    rows.insert(row.id, (row, eagle_id, hash));
                }
            }
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT it.item_id, t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
                 WHERE it.suggested = 0 AND it.item_id IN ({ph}) ORDER BY t.name COLLATE NOCASE"
            )) && let Ok(found) =
                stmt.query_map(raw(), |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))
            {
                for (item, name) in found.flatten() {
                    if let Some((row, ..)) = rows.get_mut(&ItemId(item)) {
                        row.tags.push(name);
                    }
                }
            }
            if let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT item_id, folder_id FROM item_folders WHERE item_id IN ({ph})
                 ORDER BY item_id, position"
            )) && let Ok(found) =
                stmt.query_map(raw(), |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)))
            {
                for (item, folder) in found.flatten() {
                    if let Some((row, ..)) = rows.get_mut(&ItemId(item)) {
                        row.folders.push(self.folder_path_label(FolderId(folder)));
                    }
                }
            }
        }
        Ok(ids
            .iter()
            .filter_map(|id| rows.remove(id))
            .map(|(mut row, eagle_id, hash)| {
                // An invalid digest must never be treated like a missing digest.
                let Ok(hash) = hash else { return row };
                row.blake3_hash = hash;
                row.path = if verify_hash_on_locate {
                    super::originals::export_original(
                        &self.layout,
                        &eagle_id,
                        &row.ext,
                        row.size_bytes,
                        hash,
                    )
                } else {
                    super::originals::locate_export_original(
                        &self.layout,
                        &eagle_id,
                        &row.ext,
                        row.size_bytes,
                        hash,
                    )
                };
                row
            })
            .collect())
    }

    /// Copies the original file of every item in `ids` into `dest` (created when missing).
    /// A name that already exists in `dest` gets ` (2)`, ` (3)`, ... — nothing is overwritten.
    pub fn export_files(
        &self,
        ids: &[ItemId],
        dest: &Path,
        progress: impl FnMut(usize, usize),
    ) -> std::io::Result<FilesExportReport> {
        self.export_files_cancellable(ids, dest, None, progress)
    }

    /// Like [`Self::export_files`], running work on a bounded parallel pool (≤ 4 threads) with
    /// single-pass verified I/O (zero double staging or double hashing) and prompt cancellation.
    pub fn export_files_cancellable(
        &self,
        ids: &[ItemId],
        dest: &Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        mut progress: impl FnMut(usize, usize),
    ) -> std::io::Result<FilesExportReport> {
        use rayon::prelude::*;

        // Never export into the read-only adopted library or Suzaku's own uploads.
        let mut forbidden = vec![self.uploads_dir()];
        forbidden.extend(self.library_root.clone());
        if let Some(reason) = crate::edit_render::forbidden_destination(dest, &forbidden) {
            return Err(std::io::Error::other(reason));
        }
        std::fs::create_dir_all(dest)?;

        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, MAX_EXPORT_THREADS);
        let pool = if ids.len() > 1 && threads > 1 {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("suzaku-export-files-{i}"))
                .build()
                .ok()
        } else {
            None
        };

        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        let mut report = FilesExportReport::default();
        let mut done = 0usize;

        for chunk in ids.chunks(EXPORT_PARALLEL_CHUNK) {
            if is_cancelled() {
                break;
            }
            let mut edits = Default::default();
            let rows = self
                .read_export_chunk_for_copy(chunk, Some(&mut edits))
                .map_err(|e| {
                    std::io::Error::other(format!("the saved image edits could not be read: {e}"))
                })?;
            // A missing ID or a row that cannot decode (e.g. a negative size)
            // has no ExportRow. Account for it before processing the rest.
            report.failed += chunk.len() - rows.len();

            let export_one = |row: &ExportRow| -> FilesExportReport {
                let mut item_report = FilesExportReport::default();
                if is_cancelled() {
                    return item_report;
                }
                let Some(source) = row.path.as_deref() else {
                    item_report.missing = 1;
                    return item_report;
                };
                let file_name = export_file_name(row, source);
                let edit = edits.get(&row.id).filter(|e| !e.is_identity());

                if let Some(edit) = edit {
                    if let Some(format) = crate::edit_render::OutFormat::from_ext(&row.ext) {
                        // Single-pass verified read into memory: unedited pixels never touch
                        // `dest`, and if edit rendering falls back to the unedited original we
                        // write the already-verified bytes once directly to `dest` (zero double
                        // temp-file staging and zero double hashing!).
                        match super::originals::read_verified_bytes(
                            source,
                            row.size_bytes,
                            row.blake3_hash,
                            super::originals::MAX_IN_MEMORY_EXPORT_BYTES,
                        ) {
                            Ok(super::originals::VerifiedBytes::Bytes(bytes)) => {
                                if !crate::edit_render::is_animated_webp_bytes(&bytes)
                                    && let Ok(encoded) =
                                        crate::edit_render::encode_edited_bytes_with_meta(
                                            &bytes, edit, format,
                                        )
                                {
                                    let edited_name = crate::edit_render::edited_export_file_name(
                                        &row.name, &row.ext, format,
                                    );
                                    match crate::edit_render::write_unique(
                                        dest,
                                        &edited_name,
                                        &encoded.bytes,
                                    ) {
                                        Ok(_) => {
                                            item_report.copied = 1;
                                            item_report.edited = 1;
                                        }
                                        Err(_) => item_report.failed = 1,
                                    }
                                    return item_report;
                                }
                                // Edit rendering unsupported (e.g. animated WebP) or decode failed:
                                // write the already-verified original bytes directly once.
                                item_report.edit_fallbacks = 1;
                                match crate::edit_render::write_unique(dest, &file_name, &bytes) {
                                    Ok(_) => item_report.copied = 1,
                                    Err(_) => item_report.failed = 1,
                                }
                                return item_report;
                            }
                            Ok(super::originals::VerifiedBytes::TooLarge) => {
                                // Oversized file (>256 MiB): stream single-pass copy into `dest`
                                // on fallback after staging render attempt.
                                let Ok(staging) = tempfile::tempdir() else {
                                    item_report.failed = 1;
                                    return item_report;
                                };
                                let snapshot = match super::originals::verified_snapshot(
                                    source,
                                    staging.path(),
                                    row.size_bytes,
                                    row.blake3_hash,
                                ) {
                                    Ok(file) => file,
                                    Err(e) if unverified(&e) => {
                                        item_report.missing = 1;
                                        return item_report;
                                    }
                                    Err(_) => {
                                        item_report.failed = 1;
                                        return item_report;
                                    }
                                };
                                if !crate::edit_render::is_animated_webp(snapshot.path())
                                    && crate::edit_render::render_into_dir(
                                        snapshot.path(),
                                        edit,
                                        dest,
                                        &row.name,
                                        &row.ext,
                                    )
                                    .is_ok()
                                {
                                    item_report.copied = 1;
                                    item_report.edited = 1;
                                    return item_report;
                                }
                                item_report.edit_fallbacks = 1;
                                match super::originals::verified_snapshot(
                                    snapshot.path(),
                                    dest,
                                    row.size_bytes,
                                    None,
                                )
                                .and_then(|file| publish_unique(file, dest, &file_name))
                                {
                                    Ok(_) => item_report.copied = 1,
                                    Err(_) => item_report.failed = 1,
                                }
                                return item_report;
                            }
                            Err(e) if unverified(&e) => {
                                item_report.missing = 1;
                                return item_report;
                            }
                            Err(_) => {
                                item_report.failed = 1;
                                return item_report;
                            }
                        }
                    }
                    // Non-renderable extension (e.g. GIF, video, document): we already know edit
                    // rendering cannot run, so copy directly to `dest` in one pass with no temp
                    // staging directory!
                    item_report.edit_fallbacks = 1;
                }

                // Single-pass verified copy into `dest` + atomic no-clobber rename.
                match super::originals::verified_snapshot(
                    source,
                    dest,
                    row.size_bytes,
                    row.blake3_hash,
                ) {
                    Ok(snapshot) => match publish_unique(snapshot, dest, &file_name) {
                        Ok(exported_path) => {
                            item_report.copied = 1;
                            if !row.ext.eq_ignore_ascii_case("funscript") {
                                self.copy_exported_funscript_sidecars(
                                    row.id,
                                    &row.name,
                                    source,
                                    &exported_path,
                                );
                            }
                        }
                        Err(_) => item_report.failed = 1,
                    },
                    Err(e) if unverified(&e) => {
                        item_report.missing = 1;
                        item_report.edit_fallbacks = 0;
                    }
                    Err(_) => {
                        item_report.failed = 1;
                        item_report.edit_fallbacks = 0;
                    }
                }
                item_report
            };

            let outcomes: Vec<FilesExportReport> = match (&pool, rows.len() > 1) {
                (Some(pool), true) => pool.install(|| rows.par_iter().map(export_one).collect()),
                _ => rows.iter().map(export_one).collect(),
            };
            for item in outcomes {
                report.copied += item.copied;
                report.missing += item.missing;
                report.failed += item.failed;
                report.edited += item.edited;
                report.edit_fallbacks += item.edit_fallbacks;
            }
            done += chunk.len();
            progress(done.min(ids.len()), ids.len());
        }
        Ok(report)
    }

    /// Copies any resolved companion `<stem>[.<axis>].funscript` sidecars alongside an exported
    /// video, naming them after the exported video's final stem (`<exported_stem>[.<axis>].funscript`).
    fn copy_exported_funscript_sidecars(
        &self,
        item_id: ItemId,
        catalog_name: &str,
        source_video: &Path,
        exported_video: &Path,
    ) {
        let Some(dest_dir) = exported_video.parent() else {
            return;
        };
        let Some(exported_stem) = exported_video.file_stem().and_then(|s| s.to_str()) else {
            return;
        };
        let stems = phoenix_media::funscript::video_stems(
            Some(catalog_name),
            source_video.file_stem().and_then(|s| s.to_str()),
        );
        if stems.is_empty() {
            return;
        }
        let mut dirs = self.info_dirs_for_item(item_id);
        if let Some(parent) = source_video.parent()
            && !dirs.iter().any(|d| d == parent)
        {
            dirs.push(parent.to_path_buf());
        }
        let mut copied_axes = std::collections::HashSet::new();
        for dir in dirs {
            let Ok(names) = phoenix_media::funscript::sidecar_names(&dir) else {
                continue;
            };
            let candidates =
                phoenix_media::funscript::sidecar_candidates(&stems, &names, |name| dir.join(name));
            for cand in candidates {
                if !copied_axes.insert(cand.axis.clone()) {
                    continue;
                }
                if phoenix_db::layout::require_plain(&cand.location).is_err() {
                    continue;
                }
                let out_name = if cand.axis == phoenix_media::funscript::MAIN_AXIS {
                    format!("{exported_stem}.funscript")
                } else {
                    format!("{exported_stem}.{}.funscript", cand.axis)
                };
                let dst = dest_dir.join(out_name);
                if dst.exists() {
                    continue;
                }
                if let Ok(bytes) = std::fs::read(&cand.location) {
                    let _ = phoenix_core::atomic_fs::write(
                        &dst,
                        &bytes,
                        phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED,
                    );
                }
            }
        }
    }

    // The general item reader treats malformed hashes as NULL. Validate raw evidence
    // independently of metadata hydration, before the exporter creates any files.
    fn eagle_export_selection(&self, ids: &[ItemId]) -> phoenix_core::Result<EagleSelection> {
        let mut selected = EagleSelection {
            ids: Vec::with_capacity(ids.len()),
            originals: std::collections::HashMap::with_capacity(ids.len()),
        };
        for chunk in ids.chunks(EXPORT_CHUNK) {
            let db = self.aux();
            let mut stmt = db
                .conn()
                .prepare_cached(
                    "SELECT id, eagle_id, size_bytes, blake3_hash FROM items
                 WHERE id IN (SELECT value FROM json_each(?1))
                   AND typeof(size_bytes) = 'integer' AND size_bytes >= 0",
                )
                .map_err(storage_err)?;
            let json = serde_json::to_string(&chunk.iter().map(|id| id.0).collect::<Vec<_>>())
                .map_err(storage_err)?;
            let mut valid = stmt
                .query_map([json], |row| {
                    Ok((
                        ItemId(row.get(0)?),
                        OriginalIdentity {
                            eagle_id: row.get(1)?,
                            size: row.get(2)?,
                            hash: row.get(3)?,
                        },
                    ))
                })
                .and_then(|rows| {
                    rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()
                })
                .map_err(storage_err)?;
            for &id in chunk {
                if let Some(identity) = valid.remove(&id)
                    && let std::collections::hash_map::Entry::Vacant(slot) =
                        selected.originals.entry(id)
                {
                    slot.insert(identity);
                    selected.ids.push(id);
                }
            }
        }
        Ok(selected)
    }

    /// Exports `ids` as a new Eagle library at `dest` (which must not exist yet or be empty)
    /// using [`phoenix_eagle::DefaultEagleExporter`]: the root `metadata.json` with the whole
    /// folder tree, one `images/<id>.info/metadata.json` per item (tags, folders, rating,
    /// notes, URL, palette), and a copy of each original plus its thumbnail, named
    /// `{name}.{ext}` / `{name}_thumbnail.*` as Eagle expects. Originals come from Suzaku's
    /// uploads or the adopted library; neither is ever written to. No database lock is held
    /// while files are copied.
    pub fn export_eagle_library(
        &self,
        ids: &[ItemId],
        dest: &Path,
        progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<EagleExportReport> {
        self.export_eagle_library_cancellable(ids, dest, None, progress)
    }

    /// Like [`Self::export_eagle_library`], stopping promptly when `cancel` is raised.
    pub fn export_eagle_library_cancellable(
        &self,
        ids: &[ItemId],
        dest: &Path,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        mut progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<EagleExportReport> {
        use phoenix_db::folders::FolderRepository;
        use phoenix_db::tags::TagRepository;
        use phoenix_eagle::{DefaultEagleExporter, ExportMode};
        use rayon::prelude::*;

        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        if is_cancelled() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "Export cancelled".into(),
            ));
        }
        let total = ids.len();
        let selection = self.eagle_export_selection(ids)?;
        let ids = selection.ids.as_slice();

        // Validate Eagle directory names upfront before touching the destination.
        let mut leaves = std::collections::HashSet::with_capacity(selection.originals.len());
        for orig in selection.originals.values() {
            let id = &orig.eagle_id;
            if matches!(id.as_str(), "" | "." | "..")
                || id.contains(['/', '\\', ':', '\0'])
                || !leaves.insert(id.to_ascii_lowercase())
            {
                return Err(phoenix_core::PhoenixError::InvalidInput(
                    "Unsafe or overlapping Eagle item directories".into(),
                ));
            }
        }

        // Never write an exported library inside (or overlapping) the read-only adopted Eagle
        // library or Suzaku's own `<data_dir>/uploads` directory.
        let dest_resolved = resolve_export_path(dest).map_err(storage_err)?;
        let uploads_resolved = resolve_export_path(&self.uploads_dir()).map_err(storage_err)?;
        if paths_overlap(&dest_resolved, &uploads_resolved) {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "cannot export inside Suzaku's uploads directory".into(),
            ));
        }
        if let Some(root) = self.library_root.as_deref() {
            let root_resolved = resolve_export_path(root).map_err(storage_err)?;
            if paths_overlap(&dest_resolved, &root_resolved) {
                return Err(phoenix_core::PhoenixError::InvalidInput(
                    "cannot export inside an imported library".into(),
                ));
            }
        }

        // Stage into a sibling temporary directory so cancelling or failing mid-export never
        // leaves behind a partial or corrupt `.library` folder at `dest`.
        struct StagingDirGuard(Option<PathBuf>);
        impl Drop for StagingDirGuard {
            fn drop(&mut self) {
                if let Some(path) = self.0.take() {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
        }
        let parent_dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent_dir).map_err(storage_err)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let staging_dir = parent_dir.join(format!(
            ".suzaku-library-export-{}-{stamp}.tmp",
            std::process::id()
        ));
        let mut staging_guard = StagingDirGuard(Some(staging_dir.clone()));

        struct CopySpec {
            eagle_id: String,
            name: String,
            ext: String,
            size_bytes: u64,
            blake3_hash: Option<[u8; 32]>,
        }

        // Phase 1: stream metadata in chunks inside one point-in-time snapshot on the dedicated
        // export reader, writing each item's `metadata.json` in parallel and retaining only the
        // lightweight `CopySpec` needed for Phase 2. Release the snapshot before copying files so
        // writers and WAL checkpoints are never blocked during slow disk copies.
        let (folders_len, mut copy_specs) = {
            let db = self.export_reader.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = db.conn().unchecked_transaction().map_err(storage_err)?;
            let folders = db.list_folders()?;
            let tag_names = db
                .list_tags()?
                .into_iter()
                .map(|tag| (tag.id, tag.name))
                .collect();
            let folder_eagle_ids = folders
                .iter()
                .map(|f| {
                    let id = f
                        .eagle_id
                        .as_ref()
                        .map_or_else(|| f.id.0.to_string(), |e| e.0.clone());
                    (f.id, id)
                })
                .collect();
            let exporter = DefaultEagleExporter {
                source_root: None,
                tag_names,
                folder_eagle_ids,
                comments: std::collections::HashMap::new(),
                root_metadata: None,
            };
            let images_dir =
                exporter.prepare_destination(&staging_dir, ExportMode::NewFolderCopy, &folders)?;

            let mut specs = Vec::with_capacity(ids.len());
            for chunk in ids.chunks(EXPORT_CHUNK) {
                if is_cancelled() {
                    return Err(phoenix_core::PhoenixError::InvalidInput(
                        "Export cancelled".into(),
                    ));
                }
                let batch = db.get_items(chunk)?;
                let present: Vec<_> = batch.iter().map(|item| item.id).collect();
                let chunk_comments = phoenix_db::comments::comments_for_items(&snapshot, &present)?;
                for item in &batch {
                    let id = &item.eagle_id.0;
                    if selection.originals.get(&item.id).is_none_or(|old| {
                        old.eagle_id != *id
                            || old.size != item.size_bytes
                            || old.hash != item.blake3_hash
                    }) {
                        return Err(phoenix_core::PhoenixError::InvalidInput(
                            "An original changed during export. Select the items again.".into(),
                        ));
                    }
                    phoenix_eagle::export_payload_name(&item.name, &item.ext)?;
                }
                batch.par_iter().try_for_each(|item| {
                    let comments = chunk_comments.get(&item.id).map(Vec::as_slice);
                    exporter
                        .write_item_metadata(&images_dir, item, comments)
                        .map(|_| ())
                })?;
                specs.extend(batch.into_iter().map(|item| CopySpec {
                    eagle_id: item.eagle_id.0,
                    name: item.name,
                    ext: item.ext,
                    size_bytes: item.size_bytes,
                    blake3_hash: item.blake3_hash,
                }));
            }
            (folders.len(), specs)
        };

        let unmatched = total.saturating_sub(copy_specs.len());
        let mut report = EagleExportReport {
            library: dest.to_path_buf(),
            items: copy_specs.len(),
            folders: folders_len,
            files_copied: 0,
            missing: unmatched,
        };
        let mut done = unmatched;
        if unmatched > 0 {
            progress(unmatched, total);
        }

        let copy_one = |spec: &CopySpec| -> phoenix_core::Result<(usize, usize)> {
            if is_cancelled() {
                return Err(phoenix_core::PhoenixError::InvalidInput(
                    "Export cancelled".into(),
                ));
            }
            let eagle_id = spec.eagle_id.as_str();
            let dest_info = staging_dir.join("images").join(format!("{eagle_id}.info"));
            // Resolve only the true original asset (never falling back to a thumbnail sidecar),
            // while still supporting legitimate originals whose own name ends in `_thumbnail`.
            let original = super::originals::export_original(
                &self.layout,
                eagle_id,
                &spec.ext,
                spec.size_bytes,
                spec.blake3_hash,
            );
            let mut copied = 0usize;
            let mut missing = 0usize;
            match (&original, dest_info.is_dir()) {
                (Some(source), true) => {
                    let ext = spec.ext.as_str();
                    let file_name = phoenix_eagle::export_payload_name(&spec.name, ext)?;
                    match publish_copy(
                        source,
                        &dest_info,
                        &file_name,
                        spec.size_bytes,
                        spec.blake3_hash,
                    ) {
                        Ok(_) => {
                            copied += 1;
                        }
                        Err(err) if unverified(&err) => {
                            missing += 1;
                            return Ok((copied, missing));
                        }
                        Err(err) => {
                            return Err(storage_err(format!(
                                "copy exported file {file_name}: {err}"
                            )));
                        }
                    }
                    if let Some(thumb) = self
                        .resolve_thumb_on_disk(eagle_id, &spec.name, &spec.ext)
                        .filter(|thumb| thumb != source)
                    {
                        let thumb_ext = thumb
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("png")
                            .to_ascii_lowercase();
                        let stem = if ext.is_empty() {
                            file_name.as_str()
                        } else {
                            file_name
                                .strip_suffix(&format!(".{ext}"))
                                .unwrap_or(&file_name)
                        };
                        match publish_copy(
                            &thumb,
                            &dest_info,
                            &format!("{stem}_thumbnail.{thumb_ext}"),
                            0,
                            None,
                        ) {
                            Ok(_) => copied += 1,
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(storage_err(format!(
                                    "copy exported thumbnail {stem}_thumbnail.{thumb_ext}: {err}"
                                )));
                            }
                        }
                    }
                }
                _ => missing += 1,
            }
            Ok((copied, missing))
        };

        // Phase 2: copy originals and thumbnails in chunks aligned to `EXPORT_CHUNK` progress
        // boundaries, using rayon for full chunks while keeping small tails sequential.
        let mut cursor = 0usize;
        while cursor < copy_specs.len() {
            if is_cancelled() {
                return Err(phoenix_core::PhoenixError::InvalidInput(
                    "Export cancelled".into(),
                ));
            }
            let rem_to_boundary = EXPORT_CHUNK - (done % EXPORT_CHUNK);
            let take = rem_to_boundary.min(copy_specs.len() - cursor);
            let slice = &copy_specs[cursor..cursor + take];
            let outcomes: Vec<(usize, usize)> = if slice.len() >= 8 {
                slice
                    .par_iter()
                    .map(copy_one)
                    .collect::<phoenix_core::Result<Vec<_>>>()?
            } else {
                slice
                    .iter()
                    .map(copy_one)
                    .collect::<phoenix_core::Result<Vec<_>>>()?
            };
            for (copied, missing) in outcomes {
                report.files_copied += copied;
                report.missing += missing;
            }
            cursor += take;
            done += take;
            if done.is_multiple_of(EXPORT_CHUNK) || done == total {
                progress(done, total);
            }
        }
        copy_specs.clear();
        if is_cancelled() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "Export cancelled".into(),
            ));
        }
        if dest.exists() {
            // If the caller pre-created an empty directory at `dest`, remove it so atomic rename
            // succeeds; non-empty existing directories fail cleanly without clobbering user data.
            std::fs::remove_dir(dest).map_err(|e| {
                storage_err(format!(
                    "destination {} already exists and is not empty: {e}",
                    dest.display()
                ))
            })?;
        }
        std::fs::rename(&staging_dir, dest).map_err(storage_err)?;
        staging_guard.0 = None;
        Ok(report)
    }

    /// Returns all non-trashed item IDs inside `folder_id` and its non-locked descendants,
    /// excluding any item that belongs to a locked folder. Refuses if `folder_id` itself is locked.
    pub fn folder_subtree_item_ids(
        &self,
        folder_id: FolderId,
        locked_folders: &std::collections::HashSet<FolderId>,
    ) -> phoenix_core::Result<Vec<ItemId>> {
        use phoenix_db::folders::FolderRepository;

        let db = self.export_reader.lock().unwrap_or_else(|e| e.into_inner());
        let folders = db.list_folders()?;
        let blocked = phoenix_eagle::eaglepack::expand_excluded_folders(&folders, locked_folders);
        if blocked.contains(&folder_id) {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "cannot export a locked password-protected folder".into(),
            ));
        }

        let mut subtree: Vec<FolderId> = vec![folder_id];
        let mut cursor = 0usize;
        while cursor < subtree.len() {
            let parent = subtree[cursor];
            cursor += 1;
            for f in &folders {
                if f.parent_id == Some(parent)
                    && !blocked.contains(&f.id)
                    && !subtree.contains(&f.id)
                {
                    subtree.push(f.id);
                }
            }
        }
        let ids_json = serde_json::to_string(&subtree.iter().map(|f| f.0).collect::<Vec<_>>())
            .map_err(storage_err)?;
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT DISTINCT i.id
                 FROM items i
                 JOIN item_folders ifo ON ifo.item_id = i.id
                 WHERE i.trashed_at_ms IS NULL
                   AND ifo.folder_id IN (SELECT value FROM json_each(?1))
                 ORDER BY i.id ASC",
            )
            .map_err(storage_err)?;
        let raw_ids: Vec<ItemId> = stmt
            .query_map([ids_json], |r| Ok(ItemId(r.get(0)?)))
            .and_then(|rows| rows.collect())
            .map_err(storage_err)?;
        drop(stmt);
        drop(db);

        if blocked.is_empty() {
            return Ok(raw_ids);
        }
        let locked_items = self.locked_item_ids_among(&raw_ids, &blocked)?;
        Ok(raw_ids
            .into_iter()
            .filter(|id| !locked_items.contains(id))
            .collect())
    }

    /// Exports `ids` to a `.eaglepack` ZIP archive at `dest`, preserving original files,
    /// thumbnails, item metadata (tags, URL, annotation, rating, palettes, dimensions, duration,
    /// timestamps), item comments, and folder hierarchy.
    ///
    /// Security: never exports items belonging to `locked_folders` (or their descendants) and
    /// never includes locked folders or password metadata in the archive.
    pub fn export_eaglepack(
        &self,
        ids: &[ItemId],
        dest: &Path,
        locked_folders: &std::collections::HashSet<FolderId>,
        progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<phoenix_eagle::eaglepack::EaglepackExportReport> {
        self.export_eaglepack_cancellable(ids, dest, locked_folders, None, progress)
    }

    /// Like [`Self::export_eaglepack`], stopping promptly when `cancel` is raised.
    pub fn export_eaglepack_cancellable(
        &self,
        ids: &[ItemId],
        dest: &Path,
        locked_folders: &std::collections::HashSet<FolderId>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<phoenix_eagle::eaglepack::EaglepackExportReport> {
        use phoenix_db::folders::FolderRepository;
        use phoenix_db::tags::TagRepository;
        use phoenix_eagle::eaglepack::{EaglepackExportItem, write_eaglepack};
        use phoenix_eagle::root_meta::EagleTagGroupNode;

        let is_cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        if is_cancelled() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "Export cancelled".into(),
            ));
        }

        let dest_resolved = resolve_export_path(dest).map_err(storage_err)?;
        let uploads_resolved = resolve_export_path(&self.uploads_dir()).map_err(storage_err)?;
        if paths_overlap(&dest_resolved, &uploads_resolved) {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "cannot export inside Suzaku's uploads directory".into(),
            ));
        }
        if let Some(root) = self.library_root.as_deref() {
            let root_resolved = resolve_export_path(root).map_err(storage_err)?;
            if paths_overlap(&dest_resolved, &root_resolved) {
                return Err(phoenix_core::PhoenixError::InvalidInput(
                    "cannot export inside an imported library".into(),
                ));
            }
        }

        let selection = self.eagle_export_selection(ids)?;
        let valid_ids = selection.ids.as_slice();
        if valid_ids.is_empty() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "no exportable items found".into(),
            ));
        }

        let (folders, blocked, tag_names, tag_group_nodes, pack_items) = {
            let db = self.export_reader.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = db.conn().unchecked_transaction().map_err(storage_err)?;
            let folders = db.list_folders()?;
            let blocked =
                phoenix_eagle::eaglepack::expand_excluded_folders(&folders, locked_folders);

            let tags = db.list_tags()?;
            let tag_groups = db.list_tag_groups()?;
            let tag_names: std::collections::HashMap<phoenix_core::TagId, String> =
                tags.iter().map(|t| (t.id, t.name.clone())).collect();

            let mut used_tags: std::collections::HashSet<phoenix_core::TagId> =
                std::collections::HashSet::new();
            let mut items_out: Vec<EaglepackExportItem> = Vec::with_capacity(valid_ids.len());

            for chunk in valid_ids.chunks(EXPORT_CHUNK) {
                if is_cancelled() {
                    return Err(phoenix_core::PhoenixError::InvalidInput(
                        "Export cancelled".into(),
                    ));
                }
                let batch = db.get_items(chunk)?;
                let present: Vec<_> = batch.iter().map(|i| i.id).collect();
                let chunk_comments = phoenix_db::comments::comments_for_items(&snapshot, &present)?;
                for item in batch {
                    let is_locked = item.folders.iter().any(|f| blocked.contains(f));
                    let original_path = if is_locked {
                        None
                    } else {
                        super::originals::export_original(
                            &self.layout,
                            &item.eagle_id.0,
                            &item.ext,
                            item.size_bytes,
                            item.blake3_hash,
                        )
                    };
                    let thumbnail_path = if is_locked {
                        None
                    } else {
                        self.resolve_thumb_on_disk(&item.eagle_id.0, &item.name, &item.ext)
                    };
                    if !is_locked {
                        for ta in &item.tags {
                            if !ta.suggested {
                                used_tags.insert(ta.tag_id);
                            }
                        }
                    }
                    let comments = chunk_comments.get(&item.id).cloned().unwrap_or_default();
                    items_out.push(EaglepackExportItem {
                        item,
                        comments,
                        original_path,
                        thumbnail_path,
                    });
                }
            }

            let tag_group_nodes: Vec<EagleTagGroupNode> = tag_groups
                .into_iter()
                .filter_map(|g| {
                    let group_tags: Vec<String> = tags
                        .iter()
                        .filter(|t| t.group_id == Some(g.id) && used_tags.contains(&t.id))
                        .map(|t| t.name.clone())
                        .collect();
                    (!group_tags.is_empty()).then_some(EagleTagGroupNode {
                        id: g.id.0.to_string(),
                        name: g.name,
                        tags: group_tags,
                        color: Some(g.color_hex),
                    })
                })
                .collect();

            (folders, blocked, tag_names, tag_group_nodes, items_out)
        };

        if is_cancelled() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "Export cancelled".into(),
            ));
        }
        struct StagingFileGuard(Option<PathBuf>);
        impl Drop for StagingFileGuard {
            fn drop(&mut self) {
                if let Some(path) = self.0.take() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let parent_dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent_dir).map_err(storage_err)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let staging_file = parent_dir.join(format!(
            ".suzaku-eaglepack-export-{}-{stamp}.tmp",
            std::process::id()
        ));
        let mut staging_guard = StagingFileGuard(Some(staging_file.clone()));
        let mut progress = progress;
        let mut report = write_eaglepack(
            &staging_file,
            &folders,
            &tag_names,
            &tag_group_nodes,
            &pack_items,
            &blocked,
            |done, total| {
                if !is_cancelled() {
                    progress(done, total);
                }
            },
        )?;
        if is_cancelled() {
            return Err(phoenix_core::PhoenixError::InvalidInput(
                "Export cancelled".into(),
            ));
        }
        #[cfg(windows)]
        if dest.exists() {
            let _ = std::fs::remove_file(dest);
        }
        std::fs::rename(&staging_file, dest).map_err(storage_err)?;
        staging_guard.0 = None;
        report.archive = dest.to_path_buf();
        Ok(report)
    }

    /// Imports a validated `.eaglepack` archive into this library, restoring original files,
    /// metadata (name, tags, URL, annotation, rating, palettes, dimensions, duration, timestamps),
    /// comments, tag groups, and preserved folder hierarchy under `target_folder` (or root).
    pub fn import_eaglepack(
        &self,
        archive_path: &Path,
        target_folder: Option<FolderId>,
        mut progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<ImportReport> {
        if let Some(reason) = self.import_blocked_reason() {
            return Err(phoenix_core::PhoenixError::InvalidInput(reason));
        }

        let extracted = phoenix_eagle::eaglepack::extract_eaglepack(archive_path)?;
        let mut report = ImportReport::default();

        // 1. Reconstruct the preserved folder hierarchy (including descriptions) and any tag
        // groups in a single batched write transaction instead of per-folder commits.
        let mut folder_map: std::collections::HashMap<String, FolderId> =
            std::collections::HashMap::new();
        let mut tag_to_group_id: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        self.restore_eaglepack_folders_and_tag_groups(
            &extracted.folders,
            &extracted.tags_groups,
            target_folder,
            &mut folder_map,
            &mut tag_to_group_id,
            &mut report,
        )?;

        // 2. Stage and commit extracted items in amortized SQLite batches (up to `IMPORT_BATCH`
        // items / `IMPORT_BATCH_BYTES` staged payload per transaction), matching regular imports.
        let total = extracted.items.len();
        let mut done = 0usize;
        let mut items = extracted.items.iter().peekable();
        let mut cover_folders_dirty: Vec<FolderId> = Vec::new();

        while items.peek().is_some() {
            let mut batch: Vec<(
                &phoenix_eagle::eaglepack::ExtractedPackItem,
                Result<PreparedEaglepackItem<'_>, String>,
            )> = Vec::with_capacity(IMPORT_BATCH);
            let mut staged_hashes: std::collections::HashSet<[u8; 32]> =
                std::collections::HashSet::new();
            let mut staged_bytes = 0u64;

            while batch.len() < IMPORT_BATCH {
                let Some(&pack_item) = items.peek() else {
                    break;
                };
                let src_path = &pack_item.original_path;
                if staged_bytes != 0
                    && std::fs::symlink_metadata(src_path)
                        .is_ok_and(|m| m.len() > IMPORT_BATCH_BYTES.saturating_sub(staged_bytes))
                {
                    break;
                }

                let prepared = self.prepare_eaglepack_item(
                    pack_item,
                    &folder_map,
                    target_folder,
                    &staged_hashes,
                );
                // Flush the batch before a second copy of a pending hash so duplicate detection
                // runs against committed rows (and if the first item fails, the second can import).
                if matches!(&prepared, Ok(item) if staged_hashes.contains(&item.hash)) {
                    break;
                }
                if let Ok(item) = &prepared
                    && let Some(copy) = &item.staged_copy
                {
                    staged_hashes.insert(item.hash);
                    staged_bytes = staged_bytes.saturating_add(copy.size);
                }
                let pack_item = items.next().expect("peeked pack item");
                batch.push((pack_item, prepared));
                if staged_bytes >= IMPORT_BATCH_BYTES {
                    break;
                }
            }

            let results = self
                .commit_eaglepack_batch(&batch, &tag_to_group_id)
                .unwrap_or_else(|err| {
                    batch
                        .iter()
                        .map(|(_, prepared)| match prepared {
                            Err(reason) => Err(reason.clone()),
                            Ok(_) => Err(err.to_string()),
                        })
                        .collect()
                });

            for ((pack_item, prepared), commit_res) in batch.into_iter().zip(results) {
                let (staged_copy, mapped_folders) = match prepared {
                    Ok(item) => (item.staged_copy, item.mapped_folders),
                    Err(_) => (None, Vec::new()),
                };
                match commit_res {
                    Ok((ImportOutcome::New(id), had_tags)) => {
                        report.imported.push(id);
                        report.new_files.push((archive_path.to_path_buf(), id));
                        if had_tags {
                            report.auto_filed_tags = true;
                        }
                        for &fid in &mapped_folders {
                            if !report.auto_filed_folders.contains(&fid) {
                                report.auto_filed_folders.push(fid);
                            }
                            if !cover_folders_dirty.contains(&fid) {
                                cover_folders_dirty.push(fid);
                            }
                        }
                    }
                    Ok((ImportOutcome::Duplicate(id), _)) => {
                        if let Some(copy) = staged_copy {
                            let _ = std::fs::remove_dir_all(copy.info_dir);
                        }
                        report.duplicates.push(id);
                        report
                            .duplicate_files
                            .push((archive_path.to_path_buf(), id));
                        for &fid in &mapped_folders {
                            if !cover_folders_dirty.contains(&fid) {
                                cover_folders_dirty.push(fid);
                            }
                        }
                    }
                    Err(reason) => {
                        if let Some(copy) = staged_copy {
                            let _ = std::fs::remove_dir_all(copy.info_dir);
                        }
                        report
                            .failed
                            .push((pack_item.original_path.clone(), reason));
                    }
                }
            }

            while done < total - items.len() {
                done += 1;
                progress(done, total);
            }
        }

        if !cover_folders_dirty.is_empty() {
            self.invalidate_folder_covers(&cover_folders_dirty);
        }
        Ok(report)
    }

    /// Parses a PureRef `.pur` scene file, ingests embedded and valid linked images through
    /// Suzaku's deduplicating ingest pipeline, and atomically creates a new [`Moodboard`] in
    /// `boards.json` preserving canvas transforms, background color, and standalone sticky notes.
    pub fn import_pureref(
        &self,
        pur_path: &Path,
        target_folder: Option<FolderId>,
        mut progress: impl FnMut(usize, usize),
    ) -> phoenix_core::Result<ImportReport> {
        self.import_pureref_dyn(pur_path, target_folder, &mut progress)
    }

    fn import_pureref_dyn(
        &self,
        pur_path: &Path,
        target_folder: Option<FolderId>,
        progress: &mut dyn FnMut(usize, usize),
    ) -> phoenix_core::Result<ImportReport> {
        use phoenix_core::board::{
            BOARD_NOTE_ITEM_ID, BoardItem, MAX_BOARD_NAME_CHARS, MAX_BOARDS, MAX_COORD_ABS,
            MAX_ITEM_EXTENT, MAX_ITEMS_PER_BOARD, MIN_ITEM_EXTENT, Moodboard, is_valid_hex_color,
            load_boards, mutate_boards, sanitize_board_note,
        };

        if let Some(reason) = self.import_blocked_reason() {
            return Err(phoenix_core::PhoenixError::InvalidInput(reason));
        }

        // Pre-check `boards.json` readability and `MAX_BOARDS` capacity BEFORE ingesting any
        // images into SQLite or `uploads/`, so a full/unreadable boards store never leaves
        // orphaned ingested files behind.
        let existing_boards = load_boards(self.data_dir())?;
        if existing_boards.len() >= MAX_BOARDS {
            return Err(phoenix_core::PhoenixError::InvalidInput(format!(
                "moodboard limit ({MAX_BOARDS}) reached"
            )));
        }

        let extracted = phoenix_eagle::pureref::extract_pureref(pur_path)?;

        // Collect unique source image paths in scene order so shared PureRef assets are
        // hashed and ingested once while every placement keeps its own canvas transform.
        let mut unique_paths: Vec<PathBuf> = Vec::with_capacity(extracted.images.len());
        let mut seen_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for img in &extracted.images {
            let p = img.source.path().to_path_buf();
            if seen_paths.insert(p.clone()) {
                unique_paths.push(p);
            }
        }

        // Use the non-recursive plain-file import helper so extracted/linked paths can NEVER
        // re-enter `.pur` or `.eaglepack` dispatch.
        let mut report = if unique_paths.is_empty() {
            ImportReport::default()
        } else {
            self.import_plain_files_dyn(&unique_paths, target_folder, None, progress)
        };

        // Map each ingested source path -> (ItemId, reused_from_existing_library).
        let mut ingested_by_path: std::collections::HashMap<PathBuf, (ItemId, bool)> =
            std::collections::HashMap::with_capacity(
                report.new_files.len() + report.duplicate_files.len(),
            );
        for (path, id) in &report.new_files {
            ingested_by_path.insert(path.clone(), (*id, false));
        }
        for (path, id) in &report.duplicate_files {
            ingested_by_path.entry(path.clone()).or_insert((*id, true));
        }

        // Replace temporary extraction paths in the top-level report with the `.pur` source path
        // so callers never observe paths inside the soon-to-be-dropped private TempDir.
        let pur_buf = pur_path.to_path_buf();
        for (path, _) in &mut report.new_files {
            *path = pur_buf.clone();
        }
        for (path, _) in &mut report.duplicate_files {
            *path = pur_buf.clone();
        }

        // Resolve external item references (`eagle_id`, or numeric id fallback) once per ItemId.
        let mut item_ref_cache: std::collections::HashMap<ItemId, String> =
            std::collections::HashMap::new();
        let mut resolve_item_ref = |id: ItemId| -> String {
            item_ref_cache
                .entry(id)
                .or_insert_with(|| self.item_eagle_id(id).unwrap_or_else(|| id.0.to_string()))
                .clone()
        };

        // Combine images and notes in stable `(z_index, scene_order)` stacking order.
        enum Placement<'a> {
            Image(&'a phoenix_eagle::pureref::PurerefImageItem),
            Note(&'a phoenix_eagle::pureref::PurerefNoteItem),
        }
        let mut ordered: Vec<(i32, usize, Placement<'_>)> =
            Vec::with_capacity(extracted.images.len() + extracted.notes.len());
        for (idx, img) in extracted.images.iter().enumerate() {
            ordered.push((img.z_index, idx, Placement::Image(img)));
        }
        let note_offset = extracted.images.len();
        for (idx, note) in extracted.notes.iter().enumerate() {
            ordered.push((note.z_index, note_offset + idx, Placement::Note(note)));
        }
        ordered.sort_by_key(|&(z, ord, _)| (z, ord));

        let mut board_items: Vec<BoardItem> =
            Vec::with_capacity(ordered.len().min(MAX_ITEMS_PER_BOARD));
        let mut imported_images = 0usize;
        let mut deduplicated_images = 0usize;
        let mut imported_notes = 0usize;
        let mut failed_images = extracted.skipped.invalid_images;
        let mut truncated_items = extracted.skipped.truncated_over_limit;
        let mut next_item_seq = 1usize;

        for (_, _, entry) in ordered {
            if board_items.len() >= MAX_ITEMS_PER_BOARD {
                truncated_items += 1;
                continue;
            }
            match entry {
                Placement::Image(img) => {
                    let Some(&(item_id, was_duplicate)) = ingested_by_path.get(img.source.path())
                    else {
                        failed_images += 1;
                        continue;
                    };
                    let item_ref = resolve_item_ref(item_id);
                    let z = next_item_seq as i32;
                    let id = format!("bi-pur-{next_item_seq}");
                    next_item_seq += 1;
                    board_items.push(BoardItem {
                        id,
                        item_id: item_ref,
                        x: img.x.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                        y: img.y.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                        width: img.width.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT),
                        height: img.height.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT),
                        z_index: z,
                        flip_h: img.flip_h,
                        grayscale: img.grayscale,
                        rotation_deg: if img.rotation_deg.is_finite() {
                            img.rotation_deg.rem_euclid(360.0)
                        } else {
                            0.0
                        },
                        opacity: img.opacity.clamp(0.05, 1.0),
                        crop: None,
                        note: None,
                    });
                    imported_images += 1;
                    if was_duplicate {
                        deduplicated_images += 1;
                    }
                }
                Placement::Note(note) => {
                    let Some(clean_text) = sanitize_board_note(&note.text) else {
                        continue;
                    };
                    let z = next_item_seq as i32;
                    let id = format!("bi-pur-{next_item_seq}");
                    next_item_seq += 1;
                    board_items.push(BoardItem {
                        id,
                        item_id: BOARD_NOTE_ITEM_ID.to_string(),
                        x: note.x.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                        y: note.y.clamp(-MAX_COORD_ABS, MAX_COORD_ABS),
                        width: note.width.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT),
                        height: note.height.clamp(MIN_ITEM_EXTENT, MAX_ITEM_EXTENT),
                        z_index: z,
                        flip_h: false,
                        grayscale: false,
                        rotation_deg: if note.rotation_deg.is_finite() {
                            note.rotation_deg.rem_euclid(360.0)
                        } else {
                            0.0
                        },
                        opacity: note.opacity.clamp(0.05, 1.0),
                        crop: None,
                        note: Some(clean_text),
                    });
                    imported_notes += 1;
                }
            }
        }

        let (viewport_x, viewport_y, viewport_zoom) = match extracted.viewport {
            Some(vp) => vp,
            None if !board_items.is_empty() => {
                crate::board::fit_all_viewport(&board_items, 1200.0, 800.0, 48.0)
            }
            None => (0.0, 0.0, 1.0),
        };

        let base_name = pur_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| {
                s.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_BOARD_NAME_CHARS)
                    .collect::<String>()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "PureRef Board".to_string());

        let background_hex = extracted
            .background_hex
            .filter(|hex| is_valid_hex_color(hex));
        let now = now_ms();

        let (board_id, board_name) = mutate_boards(self.data_dir(), |boards| {
            if boards.len() >= MAX_BOARDS {
                return Err(phoenix_core::PhoenixError::InvalidInput(format!(
                    "moodboard limit ({MAX_BOARDS}) reached"
                )));
            }
            let board_name = unique_board_name(&base_name, boards);
            let mut seq = 1u64;
            let board_id = loop {
                let candidate = format!("board-pur-{now}-{seq}");
                if !boards.iter().any(|b| b.id == candidate) {
                    break candidate;
                }
                seq += 1;
            };
            let mut board = Moodboard::new(board_id.clone(), board_name.clone(), now);
            board.viewport_x = viewport_x;
            board.viewport_y = viewport_y;
            board.viewport_zoom = viewport_zoom;
            board.background_hex = background_hex;
            board.items = board_items;
            board.validate()?;
            boards.push(board);
            Ok((board_id, board_name))
        })?;

        report.pureref_imports.push(PurerefImportReport {
            source: pur_buf,
            board_id,
            board_name,
            imported_images,
            deduplicated_images,
            imported_notes,
            missing_linked: extracted.skipped.missing_linked,
            unsafe_linked: extracted.skipped.unsafe_linked,
            unsupported_drawings: extracted.skipped.unsupported_drawings,
            non_rectangular_crops: extracted.skipped.non_rectangular_crops,
            unknown_elements: extracted.skipped.unknown_elements,
            truncated_items,
            failed_images,
            warnings: extracted.warnings,
        });

        Ok(report)
    }

    fn restore_eaglepack_folders_and_tag_groups(
        &self,
        nodes: &[phoenix_eagle::root_meta::EagleFolderNode],
        tags_groups: &[phoenix_eagle::root_meta::EagleTagGroupNode],
        target_folder: Option<FolderId>,
        folder_map: &mut std::collections::HashMap<String, FolderId>,
        tag_to_group_id: &mut std::collections::HashMap<String, u32>,
        report: &mut ImportReport,
    ) -> phoenix_core::Result<()> {
        if nodes.is_empty() && tags_groups.is_empty() {
            return Ok(());
        }
        let mut reported: std::collections::HashSet<FolderId> = std::collections::HashSet::new();
        let mut created_folders: Vec<phoenix_core::Folder> = Vec::new();
        let mut db = self.lock_writer_ready()?;
        let (tx, _pre_dv) = self.begin_write(db.conn_mut())?;
        Self::restore_eaglepack_folders_in_tx(
            &tx,
            nodes,
            target_folder,
            folder_map,
            &mut reported,
            &mut created_folders,
            report,
        )?;
        if !tags_groups.is_empty() {
            let mut lookup_group = tx
                .prepare_cached("SELECT id FROM tag_groups WHERE name = ?1 COLLATE NOCASE")
                .map_err(storage_err)?;
            let mut insert_group = tx
                .prepare_cached(
                    "INSERT INTO tag_groups (name, color_hex, collapsed_by_default) VALUES (?1, ?2, 0)",
                )
                .map_err(storage_err)?;
            for group in tags_groups {
                let gname = group.name.trim();
                if gname.is_empty() {
                    continue;
                }
                let gid: i64 = match lookup_group
                    .query_row([gname], |r| r.get(0))
                    .optional()
                    .map_err(storage_err)?
                {
                    Some(id) => id,
                    None => {
                        let color = group
                            .color
                            .as_deref()
                            .and_then(phoenix_db::manage::normalize_hex)
                            .unwrap_or_else(|| {
                                phoenix_db::manage::DEFAULT_TAG_GROUP_COLOR.to_string()
                            });
                        insert_group
                            .execute(params![gname, color])
                            .map_err(storage_err)?;
                        tx.last_insert_rowid()
                    }
                };
                if let Ok(gid_u32) = u32::try_from(gid) {
                    for tag_name in &group.tags {
                        tag_to_group_id.insert(tag_group_key(tag_name), gid_u32);
                    }
                }
            }
            drop(lookup_group);
            drop(insert_group);
            report.auto_filed_tags = true;
        }
        tx.commit().map_err(storage_err)?;
        drop(db);
        for folder in &created_folders {
            self.remember_folder(folder);
        }
        Ok(())
    }

    fn restore_eaglepack_folders_in_tx(
        tx: &rusqlite::Connection,
        nodes: &[phoenix_eagle::root_meta::EagleFolderNode],
        parent: Option<FolderId>,
        folder_map: &mut std::collections::HashMap<String, FolderId>,
        reported: &mut std::collections::HashSet<FolderId>,
        created_folders: &mut Vec<phoenix_core::Folder>,
        report: &mut ImportReport,
    ) -> phoenix_core::Result<()> {
        for node in nodes {
            let name = node.name.trim();
            if name.is_empty() {
                continue;
            }
            let (fid, created) =
                if let Some(existing_id) = Self::existing_sibling(tx, name, parent)? {
                    (FolderId(existing_id), false)
                } else {
                    let folder = Self::insert_folder(tx, name, parent)?;
                    let id = folder.id;
                    created_folders.push(folder);
                    (id, true)
                };
            if !node.id.is_empty() {
                folder_map.insert(node.id.clone(), fid);
            }
            if reported.insert(fid) {
                if created {
                    report.folders_created.push(fid);
                } else {
                    report.folders_merged.push(fid);
                }
            }
            if !node.description.trim().is_empty() {
                let mut desc_stmt = tx
                    .prepare_cached(
                        "UPDATE folders SET description = COALESCE(description, ?1) WHERE id = ?2",
                    )
                    .map_err(storage_err)?;
                let _ = desc_stmt.execute(params![node.description.trim(), fid.0]);
            }
            if !node.children.is_empty() {
                Self::restore_eaglepack_folders_in_tx(
                    tx,
                    &node.children,
                    Some(fid),
                    folder_map,
                    reported,
                    created_folders,
                    report,
                )?;
            }
        }
        Ok(())
    }

    fn prepare_eaglepack_item<'a>(
        &self,
        pack_item: &'a phoenix_eagle::eaglepack::ExtractedPackItem,
        folder_map: &std::collections::HashMap<String, FolderId>,
        target_folder: Option<FolderId>,
        staged_hashes: &std::collections::HashSet<[u8; 32]>,
    ) -> Result<PreparedEaglepackItem<'a>, String> {
        let src_path = &pack_item.original_path;
        let meta = match std::fs::symlink_metadata(src_path) {
            Ok(m) if m.is_file() && m.len() > 0 => m,
            Ok(_) => return Err("archive item payload is empty".into()),
            Err(e) => return Err(format!("cannot read payload: {e}")),
        };
        let hash = phoenix_media::hash::blake3_file(src_path)
            .map_err(|e| format!("cannot hash payload: {e}"))?;

        let mut mapped_folders: Vec<FolderId> = pack_item
            .metadata
            .folders
            .iter()
            .filter_map(|eid| folder_map.get(eid).copied())
            .collect();
        mapped_folders.sort_by_key(|f| f.0);
        mapped_folders.dedup();
        if mapped_folders.is_empty()
            && let Some(tf) = target_folder
        {
            mapped_folders.push(tf);
        }

        let staged_copy = if staged_hashes.contains(&hash)
            || Self::find_by_hash(self.aux().conn(), &hash)?.is_some()
        {
            None
        } else {
            let copy = self.stage_import(src_path, meta.len(), hash)?;
            // Preserve archived thumbnail sidecar when staging didn't generate one.
            if let Some(thumb_src) = &pack_item.thumbnail_path
                && let Some(thumb_ext) = archive_thumbnail_ext(thumb_src)
            {
                let dest_thumb = copy
                    .info_dir
                    .join(format!("{}_thumbnail.{thumb_ext}", copy.stem));
                if !dest_thumb.exists() {
                    let _ = std::fs::copy(thumb_src, &dest_thumb);
                }
            }
            Some(copy)
        };

        Ok(PreparedEaglepackItem {
            pack_item,
            hash,
            mapped_folders,
            staged_copy,
        })
    }

    #[allow(clippy::type_complexity)]
    fn commit_eaglepack_batch(
        &self,
        batch: &[(
            &phoenix_eagle::eaglepack::ExtractedPackItem,
            Result<PreparedEaglepackItem<'_>, String>,
        )],
        tag_to_group_id: &std::collections::HashMap<String, u32>,
    ) -> phoenix_core::Result<Vec<Result<(ImportOutcome, bool), String>>> {
        if !batch.iter().any(|(_, item)| item.is_ok()) {
            return Ok(batch
                .iter()
                .map(|(_, item)| Err(item.as_ref().err().cloned().unwrap_or_default()))
                .collect());
        }

        let mut needed_tags: Vec<String> = Vec::new();
        let mut needed_tags_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut needed_folder_ids: Vec<u32> = Vec::new();
        let mut needed_folders_seen: std::collections::HashSet<u32> =
            std::collections::HashSet::new();

        for (_, prepared) in batch {
            let Ok(item) = prepared else { continue };
            for &fid in &item.mapped_folders {
                if needed_folders_seen.insert(fid.0) {
                    needed_folder_ids.push(fid.0);
                }
            }
            for raw_tag in &item.pack_item.metadata.tags {
                let tname = raw_tag.trim();
                if tname.is_empty() {
                    continue;
                }
                let key = tname.to_ascii_lowercase();
                if needed_tags_seen.insert(key) {
                    needed_tags.push(tname.to_string());
                }
            }
        }

        let mut db = self.lock_writer_ready()?;
        let (mut tx, pre_dv) = self.begin_write(db.conn_mut())?;
        let mut batch_tag_ids = Self::preload_batch_tag_ids(&tx, &needed_tags)?;
        let mut folder_next_pos = Self::preload_folder_next_positions(&tx, &needed_folder_ids)?;
        let mut tag_group_applied: std::collections::HashSet<phoenix_core::TagId> =
            std::collections::HashSet::new();
        let stamp = phoenix_db::items::next_item_stamp(&tx, now_ms())?;

        let mut results = Vec::with_capacity(batch.len());
        let mut filed: Vec<(ItemId, FolderId)> = Vec::new();
        let mut inserted = false;

        for (_, prepared) in batch {
            let item = match prepared {
                Ok(item) => item,
                Err(reason) => {
                    results.push(Err(reason.clone()));
                    continue;
                }
            };
            let sp = tx.savepoint().map_err(storage_err)?;
            let mut pos_delta: Vec<(FolderId, i64)> = Vec::new();
            let mut tag_delta: Vec<String> = Vec::new();
            let mut group_delta: Vec<phoenix_core::TagId> = Vec::new();
            match Self::write_eaglepack_item(
                &sp,
                item,
                stamp,
                tag_to_group_id,
                &mut batch_tag_ids,
                &mut tag_delta,
                &mut tag_group_applied,
                &mut group_delta,
                &mut folder_next_pos,
                &mut pos_delta,
            ) {
                Ok((outcome, had_tags)) => {
                    sp.commit().map_err(storage_err)?;
                    let id = match outcome {
                        ImportOutcome::New(id) => {
                            inserted = true;
                            id
                        }
                        ImportOutcome::Duplicate(id) => id,
                    };
                    for &fid in &item.mapped_folders {
                        filed.push((id, fid));
                    }
                    results.push(Ok((outcome, had_tags)));
                }
                Err(err) => {
                    sp.finish().map_err(storage_err)?;
                    for (fid, prev) in pos_delta.into_iter().rev() {
                        folder_next_pos.insert(fid, prev);
                    }
                    for tag_key in tag_delta {
                        batch_tag_ids.remove(&tag_key);
                    }
                    for tid in group_delta {
                        tag_group_applied.remove(&tid);
                    }
                    results.push(Err(err.to_string()));
                }
            }
        }

        tx.commit().map_err(storage_err)?;
        drop(db);
        if !filed.is_empty() && !inserted {
            self.with_catalog_mut(pre_dv, |cat| {
                for &(id, folder) in &filed {
                    cat.add_to_folder(&[id], folder);
                }
                cat.touch_modified(&filed.iter().map(|&(id, _)| id).collect::<Vec<_>>(), stamp);
            });
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    fn write_eaglepack_item(
        tx: &rusqlite::Connection,
        item: &PreparedEaglepackItem<'_>,
        stamp: i64,
        tag_to_group_id: &std::collections::HashMap<String, u32>,
        batch_tag_ids: &mut std::collections::HashMap<String, phoenix_core::TagId>,
        tag_delta: &mut Vec<String>,
        tag_group_applied: &mut std::collections::HashSet<phoenix_core::TagId>,
        group_delta: &mut Vec<phoenix_core::TagId>,
        folder_next_pos: &mut std::collections::HashMap<FolderId, i64>,
        pos_delta: &mut Vec<(FolderId, i64)>,
    ) -> phoenix_core::Result<(ImportOutcome, bool)> {
        let mut insert_item_folder = |item_id: u32, folder: FolderId| -> phoenix_core::Result<()> {
            let pos = if let Some(&next) = folder_next_pos.get(&folder) {
                next
            } else {
                let next: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(position), -1) + 1 FROM item_folders WHERE folder_id = ?1",
                        [folder.0],
                        |r| r.get(0),
                    )
                    .map_err(storage_err)?;
                folder_next_pos.insert(folder, next);
                next
            };
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, ?2, ?3)
                     ON CONFLICT(item_id, folder_id) DO NOTHING",
                )
                .map_err(storage_err)?;
            let changed = stmt
                .execute(params![item_id, folder.0, pos])
                .map_err(storage_err)?;
            if changed > 0 {
                pos_delta.push((folder, pos));
                folder_next_pos.insert(folder, pos + 1);
            }
            Ok(())
        };

        if let Some(existing) = Self::find_by_hash(tx, &item.hash).map_err(storage_err)? {
            for &folder in &item.mapped_folders {
                insert_item_folder(existing.0, folder)?;
            }
            if !item.mapped_folders.is_empty() {
                let mut stmt = tx
                    .prepare_cached("UPDATE items SET modified_at_ms = ?1 WHERE id = ?2")
                    .map_err(storage_err)?;
                stmt.execute(params![stamp, existing.0])
                    .map_err(storage_err)?;
            }
            return Ok((ImportOutcome::Duplicate(existing), false));
        }

        let copy = item
            .staged_copy
            .as_ref()
            .ok_or_else(|| storage_err("duplicate disappeared; retry the import"))?;
        let meta = &item.pack_item.metadata;
        let id = phoenix_db::items::next_free_item_id_in_tx(tx)?;

        let display_name = if meta.name.trim().is_empty() {
            copy.stem.as_str()
        } else {
            meta.name.trim()
        };
        let (probed_w, probed_h) = copy.probe.as_ref().map_or((0, 0), |p| (p.width, p.height));
        let width = if probed_w > 0 { probed_w } else { meta.width };
        let height = if probed_h > 0 { probed_h } else { meta.height };
        let duration_ms = copy
            .probe
            .as_ref()
            .and_then(|p| p.duration_ms)
            .or_else(|| meta.duration_ms())
            .and_then(|ms| i64::try_from(ms).ok());
        let phash = copy.probe.as_ref().and_then(|p| p.phash).map(|p| p as i64);
        // `modified_at_ms` is the sync cursor, so the archive's own `mtime` never sets it.
        let created_at_ms = if (1..=now_ms()).contains(&meta.btime) {
            meta.btime
        } else {
            stamp
        };
        let rating = phoenix_core::clamp_rating(meta.star.unwrap_or(0));
        let url = (!meta.url.trim().is_empty()).then(|| meta.url.trim().to_string());
        let annotation = (!meta.annotation.is_empty()).then(|| meta.annotation.clone());

        // Split Eagle comments from extra JSON so they land cleanly in `item_comments`.
        // `lastModified` marks an item as Eagle's own (`EAGLE_ORIGIN_SQL`): the next Eagle sync
        // would trash the import as missing.
        let mut extra = meta.extra.clone();
        extra.remove("lastModified");
        let raw_extra_json = (!extra.is_empty())
            .then(|| serde_json::to_string(&extra).ok())
            .flatten();
        let (clean_extra_json, comments) = match raw_extra_json.as_deref() {
            Some(raw) => match phoenix_db::comments::split_eagle_comments(raw, ItemId(id), stamp) {
                Some((rest, list)) => (rest, list),
                None => (raw_extra_json, Vec::new()),
            },
            None => (None, Vec::new()),
        };

        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                        created_at_ms, modified_at_ms, rating, url, annotation,
                                        blake3_hash, duration_ms, phash, eagle_extra_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                )
                .map_err(storage_err)?;
            stmt.execute(params![
                id,
                &copy.eagle_id,
                display_name,
                &copy.ext,
                copy.kind.as_str(),
                i64::try_from(copy.size).unwrap_or(i64::MAX),
                width,
                height,
                created_at_ms,
                stamp,
                rating,
                url,
                annotation,
                item.hash.as_slice(),
                duration_ms,
                phash,
                clean_extra_json,
            ])
            .map_err(storage_err)?;
        }

        // Palettes: prefer probed swatches; fall back to archived metadata palettes.
        let probed_palettes: &[ColorSwatch] =
            copy.probe.as_ref().map_or(&[], |p| p.palettes.as_slice());
        let fallback_palettes: Vec<ColorSwatch> = if probed_palettes.is_empty() {
            let percentage = meta
                .palettes
                .iter()
                .any(|p| p.ratio.is_finite() && p.ratio > 1.0);
            let divisor = if percentage { 100.0 } else { 1.0 };
            meta.palettes
                .iter()
                .map(|p| ColorSwatch {
                    r: p.color[0],
                    g: p.color[1],
                    b: p.color[2],
                    ratio: if p.ratio.is_finite() {
                        (p.ratio / divisor).clamp(0.0, 1.0)
                    } else {
                        0.0
                    },
                    oklab_bin: phoenix_core::srgb_to_oklab_bin(p.color[0], p.color[1], p.color[2]),
                })
                .collect()
        } else {
            Vec::new()
        };
        let palettes = if probed_palettes.is_empty() {
            fallback_palettes.as_slice()
        } else {
            probed_palettes
        };
        if !palettes.is_empty() {
            let mut pal_stmt = tx
                .prepare_cached(
                    "INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(storage_err)?;
            for (rank, swatch) in palettes.iter().enumerate() {
                pal_stmt
                    .execute(params![
                        id,
                        rank as i64,
                        swatch.r,
                        swatch.g,
                        swatch.b,
                        f64::from(swatch.ratio),
                        swatch.oklab_bin
                    ])
                    .map_err(storage_err)?;
            }
        }

        // Folders
        for &folder in &item.mapped_folders {
            insert_item_folder(id, folder)?;
        }

        // Tags
        let mut had_tags = false;
        if !meta.tags.is_empty() {
            let mut item_tag_stmt = tx
                .prepare_cached(
                    "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (?1, ?2, 0, 'eaglepack-import', ?3)
                     ON CONFLICT(item_id, tag_id) DO NOTHING",
                )
                .map_err(storage_err)?;
            let mut group_stmt = tx
                .prepare_cached("UPDATE tags SET group_id = COALESCE(group_id, ?1) WHERE id = ?2")
                .map_err(storage_err)?;
            for raw_tag in &meta.tags {
                let tname = raw_tag.trim();
                if tname.is_empty() {
                    continue;
                }
                let key = tname.to_ascii_lowercase();
                let tag_id = match batch_tag_ids.get(&key) {
                    Some(&tid) => tid,
                    None => {
                        let tid = super::find_or_insert_tag_preserving_group(tx, tname)?;
                        batch_tag_ids.insert(key.clone(), tid);
                        tag_delta.push(key);
                        tid
                    }
                };
                if let Some(&gid) = tag_to_group_id.get(&tag_group_key(tname))
                    && tag_group_applied.insert(tag_id)
                {
                    let _ = group_stmt.execute(params![gid, tag_id.0]);
                    group_delta.push(tag_id);
                }
                item_tag_stmt
                    .execute(params![id, tag_id.0, stamp])
                    .map_err(storage_err)?;
                had_tags = true;
            }
            drop(item_tag_stmt);
            drop(group_stmt);
        }
        if had_tags {
            phoenix_db::tags::rebuild_tags_text(tx, ItemId(id))?;
        }

        // Comments
        if !comments.is_empty() {
            phoenix_db::comments::replace_from_eagle(tx, ItemId(id), &comments)?;
        }

        Ok((ImportOutcome::New(ItemId(id)), had_tags))
    }

    /// Writes the metadata of `ids` as RFC 4180 CSV (CRLF rows) to `path`, streamed in chunks.
    pub fn export_csv(&self, ids: &[ItemId], path: &Path) -> std::io::Result<usize> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        out.write_all(CSV_HEADER.as_bytes())?;
        out.write_all(b"\r\n")?;
        let mut count = 0;
        for chunk in ids.chunks(EXPORT_CHUNK) {
            for row in self.export_chunk(chunk) {
                out.write_all(csv_line(&row).as_bytes())?;
                out.write_all(b"\r\n")?;
                count += 1;
            }
        }
        out.flush()?;
        Ok(count)
    }

    /// Writes `ids` as a Markdown catalog to `path`, streamed in chunks.
    pub fn export_markdown(&self, ids: &[ItemId], path: &Path) -> std::io::Result<usize> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        out.write_all(markdown_header(None).as_bytes())?;
        let mut count = 0;
        for chunk in ids.chunks(EXPORT_CHUNK) {
            for row in self.export_chunk(chunk) {
                out.write_all(markdown_entry(&row).as_bytes())?;
                count += 1;
            }
        }
        out.flush()?;
        Ok(count)
    }
}

/// `name.ext` for an exported copy: the item name with its extension (not doubled when the name
/// already ends with it), falling back to the source file's own name.
fn export_file_name(row: &ExportRow, source: &Path) -> String {
    let ext = row.ext.trim_start_matches('.');
    let full = if ext.is_empty()
        || row
            .name
            .to_lowercase()
            .ends_with(&format!(".{}", ext.to_lowercase()))
    {
        row.name.clone()
    } else {
        format!("{}.{ext}", row.name)
    };
    sanitize_filename(&full)
        .or_else(|| {
            source
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(sanitize_filename)
        })
        .unwrap_or_else(|| "item".to_string())
}

fn unverified(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotFound
    )
}

fn publish_copy(
    source: &Path,
    dir: &Path,
    name: &str,
    size: u64,
    hash: Option<[u8; 32]>,
) -> std::io::Result<()> {
    let file = super::originals::verified_snapshot(source, dir, size, hash)?;
    file.persist_noclobber(dir.join(name))
        .map_err(|e| e.error)?;
    Ok(())
}

/// Publish only the verified copy, retrying collisions without reopening the source.
fn publish_unique(
    file: tempfile::NamedTempFile,
    dir: &Path,
    file_name: &str,
) -> std::io::Result<PathBuf> {
    let mut pending = Some(file);
    crate::unique_file::try_unique_path(dir, file_name, |candidate| {
        let current = pending
            .take()
            .ok_or_else(|| std::io::Error::other("temporary file handle already consumed"))?;
        match current.persist_noclobber(candidate) {
            Ok(_) => Ok(candidate.to_path_buf()),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                pending = Some(e.file);
                Err(e.error)
            }
            Err(e) => Err(e.error),
        }
    })
}

/// The CSV header row.
pub const CSV_HEADER: &str =
    "id,name,ext,width,height,size_bytes,rating,favourite,tags,folders,url,annotation,path";

/// RFC 4180 field escaping: fields holding a comma, quote, CR or LF are quoted and quotes doubled.
///
/// A field that starts with `=`, `+`, `-`, `@`, a tab or a CR would be run as a formula by a
/// spreadsheet, so it is prefixed with `'` (spreadsheets show it as plain text).
pub fn csv_field(raw: &str) -> String {
    let guarded;
    let raw = if raw.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        guarded = format!("'{raw}");
        guarded.as_str()
    } else {
        raw
    };
    if raw.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_string()
    }
}

/// One CSV record (without the line terminator).
pub fn csv_line(row: &ExportRow) -> String {
    let fields = [
        row.id.0.to_string(),
        csv_field(&row.name),
        csv_field(&row.ext),
        row.width.to_string(),
        row.height.to_string(),
        row.size_bytes.to_string(),
        row.rating.to_string(),
        i32::from(row.favourite).to_string(),
        csv_field(&row.tags.join("; ")),
        csv_field(&row.folders.join("; ")),
        csv_field(row.url.as_deref().unwrap_or("")),
        csv_field(row.annotation.as_deref().unwrap_or("")),
        csv_field(
            &row.path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        ),
    ];
    fields.join(",")
}

/// Raster formats an archived thumbnail sidecar may use; anything else is left out of the library.
const ARCHIVE_THUMBNAIL_EXTS: [&str; 7] = ["png", "jpg", "jpeg", "webp", "gif", "avif", "bmp"];

/// The lowercase extension of an archived thumbnail when it is an allowed raster format.
fn archive_thumbnail_ext(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    ARCHIVE_THUMBNAIL_EXTS
        .into_iter()
        .find(|allowed| ext.eq_ignore_ascii_case(allowed))
}

/// Tag-to-group lookup key: trimmed, with ASCII case folded exactly like SQLite's `NOCASE`.
fn tag_group_key(tag_name: &str) -> String {
    tag_name.trim().to_ascii_lowercase()
}

fn merge_import_report(into: &mut ImportReport, other: ImportReport) {
    into.imported.extend(other.imported);
    into.new_files.extend(other.new_files);
    into.duplicates.extend(other.duplicates);
    into.duplicate_files.extend(other.duplicate_files);
    into.failed.extend(other.failed);
    for id in other.folders_created {
        if !into.folders_created.contains(&id) {
            into.folders_created.push(id);
        }
    }
    for id in other.folders_merged {
        if !into.folders_merged.contains(&id) {
            into.folders_merged.push(id);
        }
    }
    into.watch_counts.extend(other.watch_counts);
    into.auto_filed_tags |= other.auto_filed_tags;
    for id in other.auto_filed_folders {
        if !into.auto_filed_folders.contains(&id) {
            into.auto_filed_folders.push(id);
        }
    }
    into.pureref_imports.extend(other.pureref_imports);
    into.funscripts_ingested += other.funscripts_ingested;
    into.funscript_paths.extend(other.funscript_paths);
}

fn unique_board_name(base: &str, existing: &[phoenix_core::board::Moodboard]) -> String {
    let max_chars = phoenix_core::board::MAX_BOARD_NAME_CHARS;
    let trimmed = base.trim();
    let base_clean: String = if trimmed.is_empty() {
        "PureRef Board".to_string()
    } else {
        trimmed.chars().take(max_chars).collect()
    };
    let taken = |cand: &str| existing.iter().any(|b| b.name.eq_ignore_ascii_case(cand));
    if !taken(&base_clean) {
        return base_clean;
    }
    let mut suffix = 2u32;
    loop {
        let tag = format!(" ({suffix})");
        let prefix_budget = max_chars.saturating_sub(tag.chars().count());
        let prefix: String = base_clean.chars().take(prefix_budget).collect();
        let candidate = format!("{}{tag}", prefix.trim_end());
        if !taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// A whole CSV document (header + records, CRLF).
#[cfg(test)]
pub fn rows_to_csv(rows: &[ExportRow]) -> String {
    let mut out = String::from(CSV_HEADER);
    out.push_str("\r\n");
    for row in rows {
        out.push_str(&csv_line(row));
        out.push_str("\r\n");
    }
    out
}

/// The catalog title; the count is only known up front for in-memory rows.
fn markdown_header(count: Option<usize>) -> String {
    match count {
        Some(count) => format!(
            "# Suzaku export\n\n{count} item{}.\n\n",
            if count == 1 { "" } else { "s" }
        ),
        None => "# Suzaku export\n\n".to_string(),
    }
}

/// Escapes Markdown punctuation so a name or tag cannot restyle the catalog.
fn md_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|'
        ) {
            out.push('\\');
        }
        out.push(if matches!(ch, '\r' | '\n') { ' ' } else { ch });
    }
    out
}

/// `file:///` URL of a local path (spaces and non-ASCII percent-encoded).
pub fn file_url(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One Markdown catalog entry: title, metadata bullets, notes and a local file link.
pub fn markdown_entry(row: &ExportRow) -> String {
    let title = if row.ext.is_empty() {
        row.name.clone()
    } else {
        format!("{}.{}", row.name, row.ext)
    };
    let mut out = format!("## {}\n\n", md_escape(&title));
    if row.width > 0 && row.height > 0 {
        out.push_str(&format!("- Size: {}×{} px\n", row.width, row.height));
    }
    out.push_str(&format!("- File size: {} bytes\n", row.size_bytes));
    if row.rating > 0 {
        out.push_str(&format!("- Rating: {}/5\n", row.rating));
    }
    if row.favourite {
        out.push_str("- Favorite\n");
    }
    if !row.tags.is_empty() {
        let tags: Vec<String> = row
            .tags
            .iter()
            .map(|t| format!("`{}`", t.replace('`', "'")))
            .collect();
        out.push_str(&format!("- Tags: {}\n", tags.join(", ")));
    }
    if !row.folders.is_empty() {
        let folders: Vec<String> = row.folders.iter().map(|f| md_escape(f)).collect();
        out.push_str(&format!("- Folders: {}\n", folders.join("; ")));
    }
    if let Some(url) = row.url.as_deref().filter(|u| !u.trim().is_empty()) {
        out.push_str(&format!("- Source: <{}>\n", url.trim().replace('>', "%3E")));
    }
    if let Some(path) = &row.path {
        out.push_str(&format!(
            "- File: [{}]({})\n",
            md_escape(&path.display().to_string()),
            file_url(path)
        ));
    }
    if let Some(note) = row.annotation.as_deref().filter(|n| !n.trim().is_empty()) {
        out.push('\n');
        for line in note.lines() {
            out.push_str(&format!("> {}\n", md_escape(line)));
        }
    }
    out.push('\n');
    out
}

/// A whole Markdown catalog.
#[cfg(test)]
pub fn rows_to_markdown(rows: &[ExportRow]) -> String {
    let mut out = markdown_header(Some(rows.len()));
    for row in rows {
        out.push_str(&markdown_entry(row));
    }
    out
}

/// Resolves a destination path that may not exist yet by canonicalizing its nearest existing
/// ancestor and appending the remaining normalized relative segments.
pub(crate) fn resolve_export_path(path: &Path) -> std::io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut tail = Vec::new();
    let mut cur = normalized.as_path();
    // Fails closed: only "not found" means the path is still to be created. `Path::exists`
    // answers `false` for an access-denied directory too, which would let a destination inside
    // an unreadable (possibly library-internal) directory resolve by its text alone.
    loop {
        match std::fs::metadata(cur) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut resolved = match cur.canonicalize() {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => cur.to_path_buf(),
        Err(e) => return Err(e),
    };
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::seeded_library;

    fn write_png(path: &Path, w: u32, h: u32, shade: u8) {
        let mut img = image::RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgb([shade, (x * 20) as u8, (y * 20) as u8]);
        }
        img.save(path).expect("png");
    }

    #[test]
    #[cfg(unix)]
    fn the_export_resolver_refuses_a_path_it_cannot_inspect_instead_of_calling_it_missing() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("suzaku-resolve-{}", std::process::id()));
        let locked = base.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        // A plain missing path still resolves (it is yet to be created).
        let fresh = resolve_export_path(&base.join("new/deep/file.png")).expect("missing is fine");
        assert!(fresh.ends_with("new/deep/file.png"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let probe = std::fs::metadata(locked.join("inside"));
        if probe
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        {
            let err = resolve_export_path(&locked.join("inside/out.png"))
                .expect_err("access denied is not 'missing'");
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        } // else: running as root, where the directory stays readable
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// S1: SQLite's `data_version` never moves for a commit through the *same* connection, so
    /// an import on another thread that lands while a chunked rename has released the writer
    /// mutex between two chunks used to be stamped into the patched catalog's version without
    /// its rows ever reaching the catalog.
    #[test]
    fn an_import_on_another_thread_between_text_chunks_drops_the_catalog() {
        use crate::fast_catalog::TextField;
        let (lib, dir) = seeded_library("import-between-chunks");
        let lib = std::sync::Arc::new(lib);
        crate::library::tests::install_catalog(&lib);
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("late.png"), 4, 4, 7);
        let pairs: Vec<(ItemId, Option<String>)> = (1..=6u32)
            .map(|n| (ItemId(n), Some(format!("renamed{n}"))))
            .collect();
        let importer = std::sync::Arc::clone(&lib);
        let late = src.join("late.png");
        lib.set_text_batch_chunked(
            TextField::Name,
            "UPDATE items SET name = ?1, modified_at_ms = ?3 WHERE id = ?2",
            &pairs,
            2,
            &mut |n| {
                if n == 0 {
                    let importer = std::sync::Arc::clone(&importer);
                    let late = late.clone();
                    let report =
                        std::thread::spawn(move || importer.import_files(&[late], None, |_, _| {}))
                            .join()
                            .unwrap();
                    assert_eq!(report.imported.len(), 1, "{report:?}");
                }
            },
        )
        .unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "the patch cannot prove it saw the import, so the catalog must be dropped"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// S1: the same for the commit that lands right after our own (before the catalog's version
    /// is sealed), on a plain single-transaction patch path.
    #[test]
    fn an_import_on_another_thread_right_after_a_patched_write_drops_the_catalog() {
        let (lib, dir) = seeded_library("import-after-commit");
        let lib = std::sync::Arc::new(lib);
        crate::library::tests::install_catalog(&lib);
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("late.png"), 4, 4, 9);
        let importer = std::sync::Arc::clone(&lib);
        let late = src.join("late.png");
        crate::library::tests::set_commit_hook(move || {
            let importer = std::sync::Arc::clone(&importer);
            let late = late.clone();
            std::thread::spawn(move || importer.import_files(&[late], None, |_, _| {}))
                .join()
                .unwrap();
        });
        lib.batch_set_rating(&[ItemId(1)], 3).expect("rate");
        crate::library::tests::clear_commit_hook();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "a patch must not be sealed over a commit of another thread on the same connection"
        );
        // And a plain own write still patches in place.
        crate::library::tests::install_catalog(&lib);
        lib.batch_set_rating(&[ItemId(2)], 4).expect("rate");
        assert!(lib.with_fresh_catalog(|_| ()).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn listing(dir: &Path) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                out.push(path.display().to_string());
                if path.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn import_copies_into_uploads_probes_dedupes_and_never_touches_the_eagle_library() {
        let (lib, dir) = seeded_library("import");
        let library_before = listing(&dir.join("Seed.library"));
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("Mira Maid.PNG"), 8, 6, 10);
        write_png(&src.join("other.png"), 5, 5, 99);
        std::fs::copy(src.join("other.png"), src.join("other copy.png")).unwrap();
        std::fs::write(src.join("clip.mp4"), b"not really a video").unwrap();
        std::fs::write(src.join("empty.bin"), b"").unwrap();

        let mut steps = Vec::new();
        let report = lib.import_files(
            &[
                src.join("Mira Maid.PNG"),
                src.join("other.png"),
                src.join("other copy.png"),
                src.join("clip.mp4"),
                src.join("empty.bin"),
                src.join("missing.png"),
            ],
            Some(FolderId(8)),
            |done, total| steps.push((done, total)),
        );
        assert_eq!(report.imported.len(), 3, "png, other png, mp4: {report:?}");
        assert_eq!(
            report.duplicates.len(),
            1,
            "the byte-identical copy is not stored twice"
        );
        assert_eq!(
            report.failed.len(),
            2,
            "empty and missing files fail with a reason"
        );
        assert_eq!(steps.last(), Some(&(6, 6)));

        let first = report.imported[0];
        let (item, _) = lib.get_item_detail(first).unwrap().expect("row");
        assert_eq!(
            (item.name.as_str(), item.ext.as_str()),
            ("Mira Maid", "png")
        );
        assert_eq!((item.width, item.height), (8, 6), "dimensions are probed");
        assert!(
            item.size_bytes > 0 && item.blake3_hash.is_none(),
            "size stored; hash column is write-only here"
        );
        assert_eq!(
            item.folders,
            vec![FolderId(8)],
            "filed into the open folder"
        );
        assert!(!item.palettes.is_empty(), "palette extracted");
        assert_eq!(item.kind, MediaKind::Image);

        let video = lib
            .get_item_detail(report.imported[2])
            .unwrap()
            .expect("video")
            .0;
        assert_eq!(
            (video.kind, video.width, video.height),
            (MediaKind::Video, 0, 0)
        );

        // The copy lives under uploads/ and resolves for thumbnails and originals.
        let original = lib
            .resolve_original_for_item(first)
            .expect("original resolves");
        assert!(original.starts_with(lib.uploads_dir()), "{original:?}");
        let thumb = lib
            .resolve_thumb_for_item(first)
            .expect("thumbnail resolves");
        assert!(thumb.starts_with(lib.uploads_dir()));
        assert_eq!(
            std::fs::read(&original).unwrap(),
            std::fs::read(src.join("Mira Maid.PNG")).unwrap()
        );
        assert_eq!(
            std::fs::read_dir(lib.uploads_dir()).unwrap().count(),
            3,
            "three info dirs, none for the duplicate"
        );

        // Importing the same content again adds nothing and still files it into the folder.
        let again = lib.import_files(&[src.join("Mira Maid.PNG")], Some(FolderId(9)), |_, _| {});
        assert!(again.imported.is_empty());
        assert_eq!(again.duplicates, vec![first]);
        assert!(lib.items_in_folder(&[first], FolderId(9)).contains(&first));
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 3);

        assert_eq!(
            listing(&dir.join("Seed.library")),
            library_before,
            "the Eagle library is untouched"
        );
        assert_eq!(lib.library_counts().total_items, 7 + 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Renders a 1 s 64×48 test clip with the system `ffmpeg`, or `None` without one.
    pub(crate) fn make_test_clip(path: &Path) -> Option<()> {
        if !phoenix_media::video::ffmpeg_available() {
            return None;
        }
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg("testsrc=size=64x48:rate=10")
            .args(["-t", "1", "-c:v", "mpeg4", "-pix_fmt", "yuv420p"])
            .arg(path)
            .status()
            .ok()?;
        status.success().then_some(())
    }

    #[test]
    fn imported_videos_get_dimensions_duration_and_a_jpeg_thumbnail() {
        let (lib, dir) = seeded_library("import-video");
        let clip = dir.join("clip.mp4");
        let ffprobe = std::process::Command::new("ffprobe")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ffprobe || make_test_clip(&clip).is_none() {
            eprintln!("skipping: ffmpeg/ffprobe not available");
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        let report = lib.import_files(std::slice::from_ref(&clip), None, |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        let (item, _) = lib
            .get_item_detail(report.imported[0])
            .unwrap()
            .expect("row");
        assert_eq!(item.kind, MediaKind::Video);
        assert_eq!((item.width, item.height), (64, 48));
        let duration = item.duration_ms.expect("duration probed");
        assert!((900..=1_100).contains(&duration), "{duration}");
        assert!(!item.palettes.is_empty(), "palette from the poster frame");
        let thumb = lib
            .resolve_thumb_for_item(report.imported[0])
            .expect("thumbnail resolves");
        assert!(
            thumb.file_name().unwrap().to_string_lossy() == "clip_thumbnail.jpg",
            "{thumb:?}"
        );
        let decoded = image::open(&thumb).expect("thumbnail is a real JPEG");
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Run explicitly with --ignored --nocapture. No wall-clock thresholds in CI.
    #[test]
    #[ignore = "writes 10k synthetic originals and exports them three times"]
    fn eagle_export_edit_latency() {
        use std::sync::{Barrier, atomic::AtomicBool};
        use std::time::{Duration, Instant};

        let (lib, dir) = seeded_library("eagle-export-latency");
        let ids: Vec<_> = (10..10_010).map(ItemId).collect();
        {
            let mut db = lib.db.lock().unwrap();
            let tx = db.conn_mut().transaction().unwrap();
            tx.execute_batch(
                "INSERT INTO tags (id, name) VALUES (1, 'red');
                 WITH RECURSIVE seq(i) AS (VALUES (10) UNION ALL SELECT i+1 FROM seq WHERE i<10009)
                 INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                    created_at_ms, modified_at_ms)
                 SELECT i, printf('EAGLE%08d',i), 'photo', 'jpg', 'image', 4096, 64, 64, i, i FROM seq;
                 INSERT INTO item_folders (item_id, folder_id, position)
                 SELECT id, 1, 0 FROM items WHERE id>=10;
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT id, 1, 0, 'test', 0 FROM items WHERE id>=10;
                 INSERT INTO item_comments (item_id, comment_id, kind, body, created_at_ms, modified_at_ms)
                 SELECT id, 'a', 'item', 'example', 1, 1 FROM items WHERE id>=10 AND id%10=0;",
            ).unwrap();
            tx.commit().unwrap();
        }
        let images = lib.library_root.as_ref().unwrap().join("images");
        for id in &ids {
            let info = images.join(format!("EAGLE{:08}.info", id.0));
            std::fs::create_dir(&info).unwrap();
            std::fs::write(info.join("photo.jpg"), [42; 4096]).unwrap();
        }
        for _ in 0..3 {
            let dest = dir.join("out.library");
            let start = Barrier::new(2);
            let done = AtomicBool::new(false);
            std::thread::scope(|s| {
                let export = s.spawn(|| {
                    start.wait();
                    let now = Instant::now();
                    let result = lib.export_eagle_library(&ids, &dest, |_, _| {});
                    let elapsed = now.elapsed();
                    done.store(true, Ordering::Release);
                    assert_eq!(result.unwrap().files_copied, ids.len());
                    elapsed
                });
                let mut edits = Vec::new();
                start.wait();
                loop {
                    std::thread::sleep(Duration::from_millis(2));
                    if done.load(Ordering::Acquire) || export.is_finished() {
                        break;
                    }
                    let now = Instant::now();
                    lib.batch_set_rating(&[ItemId(1)], 1 + (edits.len() % 5) as u8)
                        .unwrap();
                    edits.push(now.elapsed());
                }
                let elapsed = export.join().unwrap();
                edits.sort_unstable();
                let n = edits.len();
                eprintln!(
                    "export {elapsed:?}, {n} edits: median {:?}, p95 {:?}, max {:?}",
                    edits[n / 2],
                    edits[(95 * n).div_ceil(100) - 1],
                    edits[n - 1]
                );
            });
            std::fs::remove_dir_all(dest).unwrap();
        }
        drop(lib);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eagle_export_reads_committed_metadata_while_an_edit_is_open() {
        let (lib, dir) = seeded_library("eagle-export-writer");
        let dest = dir.join("out.library");
        std::thread::scope(|s| {
            let mut writer = lib.db.lock().unwrap();
            writer.conn().execute_batch(
                "UPDATE items SET rating = 2 WHERE id = 1;
                 INSERT INTO item_comments (item_id, comment_id, kind, body, created_at_ms, modified_at_ms)
                 VALUES (1, 'note', 'item', 'before', 1, 1);",
            ).unwrap();
            let edit = writer.conn_mut().transaction().unwrap();
            edit.execute_batch(
                "UPDATE items SET rating = 5 WHERE id = 1;
                 UPDATE item_comments SET body = 'after' WHERE item_id = 1;",
            )
            .unwrap();
            let (send, recv) = std::sync::mpsc::channel();
            let library = &lib;
            let out = &dest;
            s.spawn(move || {
                let result = library.export_eagle_library(&[ItemId(1)], out, |_, _| {});
                let _ = send.send(result);
            });
            // Release the writer even on timeout so a regression cannot hang the test.
            let result = recv.recv_timeout(std::time::Duration::from_secs(10));
            edit.commit().unwrap();
            drop(writer);
            let report = result.expect("export waited for the writer").unwrap();
            assert_eq!(report.missing, 1);
        });
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dest.join("images/EAGLE00000001.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["star"], 2);
        assert_eq!(meta["comments"][0]["annotation"], "before");
        assert_eq!(lib.get_item_detail(ItemId(1)).unwrap().unwrap().0.rating, 5);
        drop(lib);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn eagle_export_keeps_the_open_catalog_when_the_path_changes() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for id in ["SELECTED", "OTHER"] {
            let catalog = dir.join(id);
            std::fs::create_dir(&catalog).unwrap();
            let db = phoenix_db::PhoenixDb::open(catalog.join("phoenix.db")).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                     VALUES (1, ?1, 'photo', 'jpg', 'image', 1, 1)",
                    [id],
                )
                .unwrap();
        }

        // Both catalogs have item 1. Redirect the directory without moving open SQLite files.
        let active = dir.join("active");
        symlink(dir.join("SELECTED"), &active).unwrap();
        let lib = LiveLibrary::open(&active.join("phoenix.db")).unwrap();
        symlink(dir.join("OTHER"), dir.join("next")).unwrap();
        std::fs::rename(dir.join("next"), &active).unwrap();

        let dest = dir.join("out.library");
        let report = lib
            .export_eagle_library(&[ItemId(1)], &dest, |_, _| {})
            .unwrap();
        assert_eq!(report.missing, 1);
        assert!(dest.join("images/SELECTED.info/metadata.json").is_file());
        assert!(!dest.join("images/OTHER.info").exists());
    }

    /// Adds `count` distinct catalog rows that have no original on disk.
    fn metadata_only_items(lib: &LiveLibrary, count: usize) -> Vec<ItemId> {
        let ids: Vec<_> = (1_000..1_000 + count as u32).map(ItemId).collect();
        let db = lib.db.lock().unwrap();
        let mut stmt = db
            .conn()
            .prepare(
                "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                                    created_at_ms, modified_at_ms)
                 VALUES (?1, printf('META%08d', ?1), 'meta', 'jpg', 'image', 4, 1, 1, ?1, ?1)",
            )
            .unwrap();
        for id in &ids {
            stmt.execute([id.0]).unwrap();
        }
        ids
    }

    /// Writes an adopted original for `id` and records its true size and digest.
    fn adopted_original(lib: &LiveLibrary, id: u32, bytes: &[u8]) -> PathBuf {
        let info = lib
            .library_root
            .as_ref()
            .unwrap()
            .join(format!("images/EAGLE{id:08}.info"));
        std::fs::create_dir_all(&info).unwrap();
        let source = info.join(format!("item{id}.jpg"));
        std::fs::write(&source, bytes).unwrap();
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute(
                "UPDATE items SET size_bytes = ?1, blake3_hash = ?2 WHERE id = ?3",
                params![
                    bytes.len(),
                    phoenix_media::hash::blake3_bytes(bytes).as_slice(),
                    id
                ],
            )
            .unwrap();
        source
    }

    #[test]
    fn eagle_export_releases_the_snapshot_during_copy_and_refreshes_on_next_export() {
        let (lib, dir) = seeded_library("eagle-export-refresh");
        let source = adopted_original(&lib, 1, b"original");
        let mut ids = metadata_only_items(&lib, EXPORT_CHUNK);
        ids.extend([ItemId(404), ItemId(1)]);
        let first = dir.join("first.library");
        let second = dir.join("second.library");
        let mut steps = Vec::new();
        let report = lib
            .export_eagle_library(&ids, &first, |done, total| {
                steps.push((done, total));
                if done == EXPORT_CHUNK {
                    // Pause before copying the last original. A writer must be able to
                    // commit and reclaim the WAL while this export is still in flight.
                    let writer = lib.db.try_lock().expect("copy holds the editor lock");
                    writer
                        .conn()
                        .execute("UPDATE items SET rating = 5 WHERE id = 1", [])
                        .unwrap();
                    let busy: i32 = writer
                        .conn()
                        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
                        .unwrap();
                    assert_eq!(busy, 0);
                }
            })
            .unwrap();
        // The unknown id is reported first, then whole chunks, then the end.
        let total = EXPORT_CHUNK + 2;
        assert_eq!(steps, [(1, total), (EXPORT_CHUNK, total), (total, total)]);
        assert_eq!((report.missing, report.files_copied), (EXPORT_CHUNK + 1, 1));
        lib.export_eagle_library(&[ItemId(1)], &second, |_, _| {})
            .unwrap();
        for (dest, rating) in [(first, None), (second, Some(5))] {
            let info = dest.join("images/EAGLE00000001.info");
            let meta: serde_json::Value =
                serde_json::from_slice(&std::fs::read(info.join("metadata.json")).unwrap())
                    .unwrap();
            assert_eq!(meta["star"].as_u64(), rating);
            assert_eq!(std::fs::read(info.join("item1.jpg")).unwrap(), b"original");
        }
        assert_eq!(std::fs::read(source).unwrap(), b"original");
        drop(lib);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eagle_export_stops_on_copy_failure_after_a_chunk() {
        let (lib, dir) = seeded_library("eagle-export-partial");
        let sources = [1, 2].map(|id| adopted_original(&lib, id, b"original"));
        let dest = dir.join("out.library");
        let mut ids = metadata_only_items(&lib, EXPORT_CHUNK);
        ids.extend([ItemId(404), ItemId(2), ItemId(1)]);
        let mut steps = Vec::new();
        let mut staging_seen: Option<PathBuf> = None;
        let err = lib
            .export_eagle_library(&ids, &dest, |done, total| {
                steps.push((done, total));
                if done == EXPORT_CHUNK {
                    // Locate the sibling staging directory and place a directory in the way
                    // so copying item2.jpg fails even as a privileged user.
                    let staging = std::fs::read_dir(&dir)
                        .unwrap()
                        .filter_map(|e| e.ok().map(|e| e.path()))
                        .find(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.starts_with(".suzaku-library-export-"))
                        })
                        .expect("sibling staging dir present mid-export");
                    let blocked = staging.join("images/EAGLE00000002.info/item2.jpg");
                    std::fs::create_dir(&blocked).unwrap();
                    staging_seen = Some(staging);
                }
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("copy exported file item2.jpg"),
            "{err}"
        );
        let total = EXPORT_CHUNK + 3;
        assert_eq!(steps, [(1, total), (EXPORT_CHUNK, total)]);
        assert!(
            !dest.exists(),
            "failed staged export must not leave partial dest behind"
        );
        assert!(
            !staging_seen.expect("staging dir").exists(),
            "failed staged export must clean up its staging directory"
        );
        for source in sources {
            assert_eq!(std::fs::read(source).unwrap(), b"original");
        }
        drop(lib);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eagle_export_writes_metadata_folders_tags_and_asset_copies() {
        let (lib, dir) = seeded_library("eagle-export");
        let root = lib.library_root.clone().unwrap();
        // Item 3 has only a thumbnail left: it must not be exported as the original.
        let info3 = root.join("images/EAGLE00000003.info");
        std::fs::create_dir_all(&info3).unwrap();
        std::fs::write(info3.join("item3_thumbnail.png"), b"thumb only").unwrap();
        // Item 1 lives in the adopted Eagle library with a thumbnail; item 2 has no file.
        let info1 = root.join("images/EAGLE00000001.info");
        std::fs::create_dir_all(&info1).unwrap();
        let original = b"jpeg bytes";
        std::fs::write(info1.join("item1.jpg"), original).unwrap();
        std::fs::write(info1.join("item1_thumbnail.png"), b"thumb bytes").unwrap();
        {
            let db = lib.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "INSERT INTO tags (id, name) VALUES (1, 'vermilion'), (2, 'pending');
                     INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 1, 0, 't', 0), (1, 2, 1, 'ai', 0);",
                )
                .unwrap();
            // The shared fixture starts with a synthetic duplicate hash for items 1 and 2.
            db.conn()
                .execute(
                    "UPDATE items SET rating = 4, annotation = 'note', size_bytes = ?1,
                     blake3_hash = ?2 WHERE id = 1",
                    params![original.len(), phoenix_media::hash::blake3_bytes(original)],
                )
                .unwrap();
        }
        // Plus an imported upload.
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("upload.png"), 6, 4, 50);
        let imported = lib
            .import_files(&[src.join("upload.png")], Some(FolderId(8)), |_, _| {})
            .imported[0];
        let library_before = listing(&root);

        let dest = dir.join("out/Export.library");
        let mut steps = Vec::new();
        let report = lib
            .export_eagle_library(
                &[ItemId(1), ItemId(2), ItemId(3), imported],
                &dest,
                |d, t| steps.push((d, t)),
            )
            .unwrap();
        assert_eq!(report.items, 4);
        assert_eq!(report.folders, 9);
        assert_eq!(
            report.missing, 2,
            "item 2 has no file, item 3 only a thumbnail"
        );
        assert_eq!(report.files_copied, 4, "two originals + two thumbnails");
        assert_eq!(steps.last(), Some(&(4, 4)));
        assert!(!dest.join("images/EAGLE00000003.info/item3.png").exists());

        let root_meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dest.join("metadata.json")).unwrap()).unwrap();
        assert_eq!(root_meta["folders"][0]["name"], "Root");
        let meta1: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dest.join("images/EAGLE00000001.info/metadata.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            meta1["tags"],
            serde_json::json!(["vermilion"]),
            "no AI suggestions"
        );
        assert_eq!(meta1["folders"], serde_json::json!(["1"]));
        assert_eq!(meta1["star"], 4);
        assert_eq!(meta1["annotation"], "note");
        assert_eq!(
            std::fs::read(dest.join("images/EAGLE00000001.info/item1.jpg")).unwrap(),
            b"jpeg bytes"
        );
        assert!(
            dest.join("images/EAGLE00000001.info/item1_thumbnail.png")
                .is_file()
        );
        assert!(
            dest.join("images/EAGLE00000002.info/metadata.json")
                .is_file()
        );
        let (up, _) = lib.get_item_detail(imported).unwrap().unwrap();
        let up_info = dest.join(format!("images/{}.info", up.eagle_id.0));
        assert!(up_info.join("upload.png").is_file());
        assert!(up_info.join("upload_thumbnail.jpg").is_file());

        assert_eq!(
            listing(&root),
            library_before,
            "the source library is untouched"
        );
        assert!(
            lib.export_eagle_library(&[ItemId(1)], &dest, |_, _| {})
                .is_err(),
            "never overwrites an existing library"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn folder_named(lib: &LiveLibrary, name: &str, parent: Option<FolderId>) -> Option<FolderId> {
        let db = lib.aux();
        db.conn()
            .query_row(
                "SELECT id FROM folders WHERE parent_id IS ?1 AND name = ?2",
                params![parent.map(|p| i64::from(p.0)), name],
                |r| r.get::<_, u32>(0),
            )
            .ok()
            .map(FolderId)
    }

    fn folder_of(lib: &LiveLibrary, item: ItemId) -> Vec<FolderId> {
        let db = lib.aux();
        let mut stmt = db
            .conn()
            .prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1")
            .unwrap();
        stmt.query_map([item.0], |r| r.get::<_, u32>(0))
            .unwrap()
            .flatten()
            .map(FolderId)
            .collect()
    }

    fn watch_fixture(lib: &LiveLibrary, root: &Path, files: &[PathBuf]) -> WatchBatch {
        let target = lib.create_folder("Photos", None).unwrap();
        let source = crate::prefs_ext::WatchedFolder {
            path: root.to_str().unwrap().into(),
            enabled: true,
            rules: Some(WatchRules {
                database: lib.db_path.clone(),
                adopted: lib.library_root.clone(),
                target: Some((&target).into()),
                mirror: true,
                tags: vec!["Trip".into(), "東京".into()],
            }),
        };
        WatchBatch::fixture(source, files)
    }

    fn watch_import(lib: &LiveLibrary, watch: &WatchBatch, files: &[PathBuf]) -> ImportReport {
        lib.import_files_with_watch(files, None, Some(watch), |_, _| {})
    }

    fn watch_tags(lib: &LiveLibrary, id: ItemId) -> String {
        lib.aux()
            .conn()
            .query_row(
                "SELECT coalesce(tags_text,'') FROM items WHERE id=?1",
                [id.0],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn staged_import_rejects_replacement_before_copy_and_probes_the_retry() {
        let (lib, dir) = seeded_library("staged-replacement");
        let path = dir.join("photo.jpg");
        let a = crate::edit_render::exif_jpeg_bytes(8, 4, 1);
        let b = crate::edit_render::exif_jpeg_bytes(8, 4, 6);
        assert_eq!(a.len(), b.len());
        std::fs::write(&path, &a).unwrap();
        let size = path.metadata().unwrap().len();
        let hash = phoenix_media::hash::blake3_file(&path).unwrap();
        // Replace A between the duplicate lookup and the copy, with and without
        // changing its length. Neither attempt may leave a file or a hash row.
        for replacement in [b.as_slice(), &b[..4]] {
            std::fs::write(&path, replacement).unwrap();
            assert!(lib.stage_import(&path, size, hash).is_err());
            assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 0);
            assert_eq!(
                LiveLibrary::find_by_hash(lib.aux().conn(), &hash).unwrap(),
                None
            );
        }
        std::fs::write(&path, &b).unwrap();
        let retry = lib.import_files(std::slice::from_ref(&path), None, |_, _| {});
        assert_eq!(retry.imported.len(), 1);
        let row = lib.export_rows(&retry.imported).pop().unwrap();
        assert_eq!((row.width, row.height), (4, 8));
        assert_eq!(row.blake3_hash, Some(phoenix_media::hash::blake3_bytes(&b)));
        assert_eq!(std::fs::read(row.path.unwrap()).unwrap(), b);
        std::fs::write(&path, a).unwrap();
        assert_eq!(lib.import_files(&[path], None, |_, _| {}).imported.len(), 1);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn watched_replacement_with_preserved_stamp_retries_new_and_duplicate_files() {
        let (lib, dir) = seeded_library("watch-same-stamp");
        let root = dir.canonicalize().unwrap().join("Incoming");
        std::fs::create_dir_all(&root).unwrap();
        let files = [root.join("photo.png")];
        let path = &files[0];
        std::fs::write(path, b"first").unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let watch = watch_fixture(&lib, &root, &files);
        let write = |bytes: &[u8]| {
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(bytes).unwrap();
            file.set_modified(mtime).unwrap();
        };
        for duplicate in [false, true] {
            let prepared = lib.prepare_import(path, None, &Default::default()).unwrap();
            assert_eq!(prepared.copy.is_none(), duplicate);
            let mut batch = [(path.clone(), Ok(prepared))];
            write(b"other");
            assert!(watch.check(&root, path).is_ok());
            verify_watched_batch(&watch, &root, &mut batch);
            assert!(batch[0].1.is_err());
            let mut report = ImportReport::default();
            let results = lib
                .commit_import_batch(&batch, Some(&watch), &[], &mut report)
                .unwrap();
            assert!(results[0].is_err());
            assert_eq!(
                std::fs::read_dir(lib.uploads_dir()).unwrap().count(),
                usize::from(duplicate)
            );
            write(b"first");
            let retry = watch_import(&lib, &watch, &files);
            assert!(retry.failed.is_empty());
            assert_eq!(retry.imported.len(), usize::from(!duplicate));
            assert_eq!(retry.duplicates.len(), usize::from(duplicate));
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn watch_only_routes_new_content_and_merges_siblings() {
        let (lib, dir) = seeded_library("watch-route");
        let root = dir.canonicalize().unwrap().join("Incoming");
        std::fs::create_dir_all(root.join("travel/Day")).unwrap();
        std::fs::create_dir_all(root.join("Duplicates")).unwrap();
        let files = [
            root.join("top.png"),
            root.join("travel/Day/a.png"),
            root.join("Duplicates/b.png"),
        ];
        for (index, path) in files.iter().enumerate() {
            std::fs::write(path, format!("watch-{index}")).unwrap();
        }
        let original = lib.create_folder("Original", None).unwrap();
        let existing = lib
            .import_files(&files[2..], Some(original.id), |_, _| {})
            .imported[0];
        let watch = watch_fixture(&lib, &root, &files);
        let photos = folder_named(&lib, "Photos", None).unwrap();
        let travel = lib.create_folder("Travel", Some(photos)).unwrap();
        let report = watch_import(&lib, &watch, &files);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.duplicates, [existing]);
        assert_eq!(folder_of(&lib, existing), [original.id]);
        assert!(watch_tags(&lib, existing).is_empty());
        assert_eq!(folder_named(&lib, "Duplicates", Some(photos)), None);
        let day = folder_named(&lib, "Day", Some(travel.id)).unwrap();
        assert_eq!(report.folders_created, [day]);
        assert_eq!(report.watch_counts[&photos], 1);
        assert_eq!(report.watch_counts[&day], 1);
        assert_eq!(folder_of(&lib, report.imported[0]), [photos]);
        assert_eq!(folder_of(&lib, report.imported[1]), [day]);
        for id in &report.imported {
            assert_eq!(watch_tags(&lib, *id), "Trip 東京");
        }
        let again = watch_import(&lib, &watch, &files);
        assert_eq!(again.duplicates.len(), 3);
        assert!(again.folders_created.is_empty());
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn watch_rejects_changed_destinations_and_rolls_back_tag_failures_before_retry() {
        let (lib, dir) = seeded_library("watch-retry");
        let root = dir.canonicalize().unwrap().join("Incoming");
        std::fs::create_dir_all(root.join("Travel")).unwrap();
        let files = [root.join("Travel/a.png")];
        std::fs::write(&files[0], b"watch-failed").unwrap();
        let watch = watch_fixture(&lib, &root, &files);
        let mut stale = watch.clone();
        stale
            .source
            .rules
            .as_mut()
            .unwrap()
            .target
            .as_mut()
            .unwrap()
            .name = "Deleted".into();
        assert_eq!(watch_import(&lib, &stale, &files).failed.len(), 1);
        let mut other = watch.clone();
        other.source.rules.as_mut().unwrap().database = dir.join("other.db");
        assert_eq!(watch_import(&lib, &other, &files).failed.len(), 1);
        lib.db.lock().unwrap().conn().execute_batch(
            "CREATE TRIGGER fail_watch_tags BEFORE INSERT ON item_tags BEGIN SELECT RAISE(ABORT,'tag failure'); END;"
        ).unwrap();
        let report = watch_import(&lib, &watch, &files);
        assert_eq!(report.failed.len(), 1);
        assert!(report.folders_created.is_empty());
        let photos = folder_named(&lib, "Photos", None).unwrap();
        assert_eq!(folder_named(&lib, "Travel", Some(photos)), None);
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute_batch("DROP TRIGGER fail_watch_tags")
            .unwrap();
        let retry = watch_import(&lib, &watch, &files);
        assert_eq!(retry.imported.len(), 1);
        assert_eq!(watch_tags(&lib, retry.imported[0]), "Trip 東京");
        assert_eq!(retry.folders_created.len(), 1);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn watch_cancellation_stops_later_batches_and_changed_files_are_not_expanded() {
        let (lib, dir) = seeded_library("watch-stop");
        let root = dir.canonicalize().unwrap().join("Incoming");
        std::fs::create_dir_all(root.join("Sub")).unwrap();
        let files = [
            root.join("Sub/one.png"),
            root.join("Sub/two.png"),
            root.join("Sub/three.png"),
        ];
        for (index, path) in files.iter().enumerate() {
            std::fs::write(path, format!("watch-stop-{index}")).unwrap();
        }
        let mut watch = watch_fixture(&lib, &root, &files);
        let rules = watch.source.rules.as_mut().unwrap();
        rules.mirror = false;
        rules.target = None;
        std::fs::remove_file(&files[2]).unwrap();
        std::fs::create_dir(&files[2]).unwrap();
        std::fs::write(files[2].join("hidden.png"), b"not settled").unwrap();
        assert_eq!(watch_import(&lib, &watch, &files[2..]).failed.len(), 1);
        let result = lib.import_files_with_watch(&files[..2], None, Some(&watch), |_, _| {
            watch.cancelled.store(true, Ordering::Release)
        });
        assert_eq!(result.imported.len(), 1);
        assert_eq!(result.failed.len(), 1);
        assert!(result.folders_created.is_empty());
        assert!(folder_of(&lib, result.imported[0]).is_empty());
        assert_eq!(watch_tags(&lib, result.imported[0]), "Trip 東京");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_import_keeps_the_folder_chain_of_dropped_folders_only() {
        let dir = std::env::temp_dir().join(format!("suzaku-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("cute/pose/deep")).unwrap();
        std::fs::create_dir_all(dir.join("cute/.thumbs")).unwrap();
        std::fs::write(dir.join("cute/a.png"), b"a").unwrap();
        std::fs::write(dir.join("cute/pose/b.png"), b"b").unwrap();
        std::fs::write(dir.join("cute/pose/deep/c.png"), b"c").unwrap();
        std::fs::write(dir.join("cute/.thumbs/t.png"), b"t").unwrap();
        std::fs::write(dir.join("loose.png"), b"l").unwrap();
        let plan = plan_import(&[dir.join("cute"), dir.join("loose.png")]);
        let chains: Vec<(String, Vec<String>)> = plan
            .files
            .iter()
            .map(|(file, parent)| {
                let mut current = *parent;
                let mut dirs = Vec::new();
                while let Some(i) = current {
                    dirs.push(plan.folders[i].name.clone());
                    current = plan.folders[i].parent;
                }
                dirs.reverse();
                (
                    file.file_name().unwrap().to_string_lossy().to_string(),
                    dirs,
                )
            })
            .collect();
        assert_eq!(
            chains,
            vec![
                ("a.png".to_string(), vec!["cute".to_string()]),
                (
                    "b.png".to_string(),
                    vec!["cute".to_string(), "pose".to_string()]
                ),
                (
                    "c.png".to_string(),
                    vec!["cute".to_string(), "pose".to_string(), "deep".to_string()]
                ),
                ("loose.png".to_string(), vec![]),
            ],
            "hidden subfolders are skipped, loose files stay loose"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn importing_a_folder_creates_it_under_the_target_with_its_subfolders() {
        let (lib, dir) = seeded_library("import-struct");
        let src = dir.join("incoming");
        std::fs::create_dir_all(src.join("cute/pose")).unwrap();
        write_png(&src.join("cute/a.png"), 4, 4, 11);
        write_png(&src.join("cute/pose/b.png"), 4, 4, 12);
        write_png(&src.join("loose.png"), 4, 4, 13);

        // Into the root: `cute` is a new top-level folder.
        let report = lib.import_files(&[src.join("cute"), src.join("loose.png")], None, |_, _| {});
        assert_eq!(report.imported.len(), 3, "{report:?}");
        assert_eq!(report.folders_created.len(), 2);
        assert!(report.folders_merged.is_empty());
        let cute = folder_named(&lib, "cute", None).expect("cute at the root");
        let pose = folder_named(&lib, "pose", Some(cute)).expect("pose under cute");
        let by_name = |n: &str| {
            report
                .imported
                .iter()
                .copied()
                .find(|id| lib.get_item_detail(*id).unwrap().unwrap().0.name == n)
                .unwrap()
        };
        assert_eq!(folder_of(&lib, by_name("a")), vec![cute]);
        assert_eq!(folder_of(&lib, by_name("b")), vec![pose]);
        assert!(
            folder_of(&lib, by_name("loose")).is_empty(),
            "loose files stay loose"
        );

        // Into an open folder: the loose file goes there, the dropped folder below it.
        std::fs::create_dir_all(src.join("more")).unwrap();
        write_png(&src.join("more/c.png"), 4, 4, 14);
        let report = lib.import_files(&[src.join("more")], Some(FolderId(3)), |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        let more = folder_named(&lib, "more", Some(FolderId(3))).expect("more under B");
        assert_eq!(folder_of(&lib, report.imported[0]), vec![more]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn importing_empty_and_deep_branches_keeps_every_level_and_merges_on_retry() {
        let (lib, dir) = seeded_library("empty-and-deep");
        let root = dir.join("cute");
        let deep = (0..35).fold(root.clone(), |p, _| p.join("a"));
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(root.join("empty/leaf")).unwrap();
        std::fs::create_dir_all(root.join(".hidden/skip")).unwrap();
        write_png(&deep.join("test.png"), 6, 4, 93);
        let report = lib.import_files(std::slice::from_ref(&root), Some(FolderId(1)), |_, _| {});
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.folders_created.len(), 38);
        let cute = folder_named(&lib, "cute", Some(FolderId(1))).unwrap();
        let empty = folder_named(&lib, "empty", Some(cute)).unwrap();
        assert!(folder_named(&lib, "leaf", Some(empty)).is_some());
        let last = (0..35).fold(cute, |p, _| folder_named(&lib, "a", Some(p)).unwrap());
        assert_eq!(folder_of(&lib, report.imported[0]), vec![last]);
        let second = lib.import_files(&[root], Some(FolderId(1)), |_, _| {});
        assert_eq!(second.duplicates, report.imported);
        assert_eq!(second.folders_merged.len(), 38);
        assert!(second.folders_created.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_under_a_deleted_parent_does_not_leak_anything_to_root() {
        let (lib, dir) = seeded_library("import-gone-parent");
        let src = dir.join("cute");
        std::fs::create_dir_all(src.join("child")).unwrap();
        write_png(&src.join("child/a.png"), 4, 4, 39);
        let report = lib.import_files(&[src], Some(FolderId(9999)), |_, _| {});
        assert!(report.imported.is_empty() && report.folders_created.is_empty());
        assert!(!report.failed.is_empty());
        assert!(folder_named(&lib, "child", None).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_import_batches_commits_isolates_bad_rows_and_reports_after_unlock() {
        let (lib, dir) = seeded_library("bulk-import");
        let paths: Vec<_> = (0..67)
            .map(|i| {
                let path = dir.join(format!("new{i}.bin"));
                std::fs::write(&path, [if i == 3 { 2 } else { i }]).unwrap();
                path
            })
            .collect();
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_one BEFORE INSERT ON items WHEN NEW.name='new8'
             BEGIN SELECT RAISE(ABORT,'rejected file'); END;",
            )
            .unwrap();
        let before = lib.writer_commits.load(Ordering::SeqCst);
        let mut steps = Vec::new();
        let report = lib.import_files(&paths, Some(FolderId(8)), |done, total| {
            assert!(lib.db.try_lock().unwrap().conn().is_autocommit());
            assert_eq!(total, paths.len());
            steps.push(done);
        });
        assert_eq!(steps, (1..=paths.len()).collect::<Vec<_>>());
        assert_eq!(report.imported.len(), 65, "{report:?}");
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, paths[8]);
        assert_eq!(
            report.duplicate_files,
            [(paths[3].clone(), report.imported[2])]
        );
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 65);
        let commits = lib.writer_commits.load(Ordering::SeqCst) - before;
        assert!((2..=4).contains(&commits), "{commits} commits for 67 files");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_import_retries_matching_content_when_the_first_insert_failed() {
        let (lib, dir) = seeded_library("bulk-retry");
        let paths = ["first", "reject", "good", "duplicate"].map(|name| dir.join(name));
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(path, [u8::from(i > 0)]).unwrap();
        }
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_one BEFORE INSERT ON items WHEN NEW.name='reject'
             BEGIN SELECT RAISE(ABORT,'rejected file'); END;",
            )
            .unwrap();
        let report = lib.import_files(&paths, None, |_, _| {});
        assert_eq!(report.imported.len(), 2, "{report:?}");
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, paths[1]);
        assert_eq!(report.new_files[1].0, paths[2]);
        assert_eq!(report.duplicates, [report.imported[1]]);
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 2);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_import_duplicate_only_batch_patches_memberships_but_inserts_stay_stale() {
        let (lib, dir) = seeded_library("duplicate-catalog");
        let paths = (0..5)
            .map(|i| {
                let file = dir.join(format!("new{i}.bin"));
                std::fs::write(&file, [i]).unwrap();
                file
            })
            .collect::<Vec<_>>();
        crate::library::tests::install_catalog(&lib);
        let first = lib.import_files(&paths, None, |_, _| {});
        assert_eq!(first.imported.len(), 5);
        assert!(lib.with_fresh_catalog(|_| ()).is_none());
        crate::library::tests::install_catalog(&lib);
        let second = lib.import_files(&paths, Some(FolderId(1)), |_, _| {});
        assert_eq!(first.imported, second.duplicates);
        lib.with_fresh_catalog(|cat| {
            for id in &second.duplicates {
                let slot = cat.slot_of(id.0).unwrap();
                assert!(cat.by_folder_direct[&FolderId(1)].contains(slot));
                assert!(!cat.unsorted.contains(slot));
            }
        })
        .expect("filing existing items should keep the catalog current");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_import_cleans_tentative_successes_if_commit_itself_fails() {
        let (lib, dir) = seeded_library("bulk-commit-error");
        let paths = ["first", "other", "orphan"].map(|name| dir.join(name));
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(path, [i as u8]).unwrap();
        }
        // This error occurs at COMMIT, after both savepoints succeeded.
        lib.db.lock().unwrap().conn().execute_batch(
            "CREATE TEMP TABLE parents(id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE children(pid INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TEMP TRIGGER orphan AFTER INSERT ON items WHEN NEW.name='orphan'
             BEGIN INSERT INTO children VALUES (1); END;"
        ).unwrap();
        let report = lib.import_files(&paths, None, |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        assert_eq!(report.failed.len(), 2);
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 1);
        assert!(lib.db.lock().unwrap().conn().is_autocommit());
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bulk_import_rolls_back_and_cleans_every_copy_in_a_failed_transaction() {
        let (lib, dir) = seeded_library("bulk-rollback");
        let paths: Vec<_> = (0..4)
            .map(|i| {
                let path = dir.join(format!("file{i}.bin"));
                std::fs::write(&path, [i]).unwrap();
                path
            })
            .collect();
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER abort_batch BEFORE INSERT ON items WHEN NEW.name='file2'
             BEGIN SELECT RAISE(ROLLBACK,'batch aborted'); END;",
            )
            .unwrap();
        let report = lib.import_files(&paths, None, |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        assert_eq!(report.failed.len(), 3);
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 1);
        assert_eq!(
            lib.db
                .lock()
                .unwrap()
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE name LIKE 'file%'",
                    [],
                    |row| row.get::<_, usize>(0)
                )
                .unwrap(),
            1
        );
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn losing_a_folder_mid_import_rolls_back_the_unfiled_item_and_copy() {
        let (lib, dir) = seeded_library("import-folder-race");
        let src = dir.join("cute");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("first.png"), 4, 4, 41);
        write_png(&src.join("second.png"), 4, 4, 42);
        let other = rusqlite::Connection::open(&lib.db_path).unwrap();
        let report = lib.import_files(&[src], None, |done, _| {
            if done == 1 {
                assert_eq!(
                    other
                        .execute("DELETE FROM folders WHERE name = 'cute'", [])
                        .unwrap(),
                    1
                );
            }
        });
        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.failed.len(), 1);
        assert!(
            report.failed[0].1.contains("destination folder"),
            "{report:?}"
        );
        assert_eq!(
            other
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE name = 'second'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(std::fs::read_dir(lib.uploads_dir()).unwrap().count(), 1);
        drop(other);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_import_ignores_nested_directory_and_file_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        let other = temp.path().join("other.png");
        std::fs::write(&other, b"outside").unwrap();
        std::os::unix::fs::symlink(temp.path(), root.join("loop")).unwrap();
        std::os::unix::fs::symlink(other, root.join("other.png")).unwrap();
        let plan = plan_import(&[root]);
        assert!(plan.files.is_empty() && plan.failed.is_empty());
        assert_eq!(plan.folders.len(), 1);
    }

    #[test]
    fn import_uses_the_same_sibling_comparison_in_one_drop_and_across_drops() {
        let (lib, dir) = seeded_library("import-name-case");
        // Separate source parents allow the same test on case-insensitive drives.
        let paths =
            ["one/Photos", "two/PHOTOS", "three/Übung", "four/übung"].map(|name| dir.join(name));
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
        }
        let report = lib.import_files(&paths, None, |_, _| {});
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.folders_created.len(), 3);
        let photos = folder_named(&lib, "Photos", None).unwrap();
        let upper = folder_named(&lib, "Übung", None).unwrap();
        let lower = folder_named(&lib, "übung", None).unwrap();
        assert_ne!(upper, lower);
        for (path, id) in paths.iter().zip([photos, photos, upper, lower]) {
            let again = lib.import_files(std::slice::from_ref(path), None, |_, _| {});
            assert!(
                again.failed.is_empty() && again.folders_created.is_empty(),
                "{again:?}"
            );
            assert_eq!(again.folders_merged, [id]);
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "APFS refuses non-UTF-8 file names (EILSEQ), so the fixture cannot exist"
    )]
    fn invalid_folder_names_stop_only_their_own_branch_before_lookup() {
        use std::os::unix::ffi::OsStringExt;

        let (lib, dir) = seeded_library("import-invalid-folders");
        let parent = lib.create_folder("incoming", None).unwrap();
        // An old, unnamed folder must never become a destination by accident.
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute(
                "INSERT INTO folders (parent_id, name, modified_at_ms) VALUES (?1, '', 1)",
                [parent.id.0],
            )
            .unwrap();
        let src = dir.join("incoming");
        let invalid = src.join(std::ffi::OsString::from_vec(b"bad-\xff".to_vec()));
        let blank = src.join("   ");
        let valid = src.join("good");
        for (index, path) in [&invalid, &blank, &valid].into_iter().enumerate() {
            std::fs::create_dir_all(path.join("nested")).unwrap();
            write_png(&path.join("nested/file.png"), 4, 4, 110 + index as u8);
        }
        let plan = plan_import(std::slice::from_ref(&src));
        assert_eq!(
            plan.folders.len(),
            3,
            "skip both invalid subtrees during the walk"
        );
        assert_eq!(plan.files.len(), 1);
        let mut progress = (0, 0);
        let report = lib.import_files(&[src], None, |done, total| progress = (done, total));
        assert_eq!(progress, (3, 3));
        assert_eq!(report.failed.len(), 2, "{report:?}");
        for path in [&invalid, &blank] {
            assert!(
                report
                    .failed
                    .iter()
                    .any(|(p, e)| p == path && e.contains("folder name"))
            );
        }
        assert_eq!(report.imported.len(), 1);
        let good = folder_named(&lib, "good", Some(parent.id)).unwrap();
        let nested = folder_named(&lib, "nested", Some(good)).unwrap();
        assert_eq!(folder_of(&lib, report.imported[0]), [nested]);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn importing_a_folder_merges_into_a_same_named_sibling() {
        let (lib, dir) = seeded_library("import-merge");
        let src = dir.join("incoming");
        std::fs::create_dir_all(src.join("sib1")).unwrap();
        write_png(&src.join("sib1/x.png"), 4, 4, 21);
        // “Sib1” already exists under folder 2 (matched ignoring case): no “sib1 (2)”.
        let report = lib.import_files(&[src.join("sib1")], Some(FolderId(2)), |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        assert!(report.folders_created.is_empty(), "{report:?}");
        assert_eq!(report.folders_merged, vec![FolderId(8)]);
        assert_eq!(folder_of(&lib, report.imported[0]), vec![FolderId(8)]);
        assert!(folder_named(&lib, "sib1", Some(FolderId(2))).is_none());

        // Two folders at once: one library folder each.
        std::fs::create_dir_all(src.join("two")).unwrap();
        std::fs::create_dir_all(src.join("three")).unwrap();
        write_png(&src.join("two/y.png"), 4, 4, 22);
        write_png(&src.join("three/z.png"), 4, 4, 23);
        let report = lib.import_files(&[src.join("two"), src.join("three")], None, |_, _| {});
        assert_eq!(report.folders_created.len(), 2, "{report:?}");
        assert!(folder_named(&lib, "two", None).is_some());
        assert!(folder_named(&lib, "three", None).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn imports_into_the_librarys_suzaku_folder_and_touch_nothing_else_in_the_library() {
        let base =
            std::env::temp_dir().join(format!("suzaku-import-portable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("Lib.library");
        std::fs::create_dir_all(root.join("images/A1.info")).unwrap();
        std::fs::write(root.join("metadata.json"), b"{}").unwrap();
        std::fs::write(root.join("images/A1.info/metadata.json"), b"{}").unwrap();
        std::fs::create_dir(root.join("suzaku")).unwrap();
        let db_path = root.join("suzaku/suzaku.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [root.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        phoenix_db::layout::write_manifest(&root, "test").unwrap();
        let src = base.join("src/cute");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("a.png"), 4, 4, 31);
        let eagle_files = |dir: &Path| -> Vec<String> {
            let mut out = Vec::new();
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name != "suzaku" {
                    out.push(name);
                }
            }
            out.sort();
            out
        };
        let before = eagle_files(&root);
        let lib = LiveLibrary::open(&db_path).unwrap();
        assert!(lib.layout.portable && lib.layout.db_in_library);
        assert_eq!(lib.uploads_dir(), root.join("suzaku/uploads"));
        let report = lib.import_files(&[base.join("src/cute")], None, |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        let (item, _) = lib.get_item_detail(report.imported[0]).unwrap().unwrap();
        assert!(
            root.join("suzaku/uploads")
                .join(format!("{}.info", item.eagle_id.0))
                .is_dir()
        );
        assert_eq!(
            eagle_files(&root),
            before,
            "nothing outside suzaku/ changed"
        );
        assert_eq!(
            std::fs::read(root.join("images/A1.info/metadata.json")).unwrap(),
            b"{}"
        );
        // The new item's id is in Eagle's format.
        assert_eq!(item.eagle_id.0.len(), 13);
        assert!(
            item.eagle_id
                .0
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn import_expands_folders_and_refuses_a_data_dir_inside_the_eagle_library() {
        let (lib, dir) = seeded_library("import-dir");
        let src = dir.join("pile/nested");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("a.png"), 4, 4, 1);
        write_png(&dir.join("pile/b.png"), 4, 4, 2);
        std::fs::write(dir.join("pile/.hidden.png"), b"x").unwrap();
        let expanded = plan_import(&[dir.join("pile")]).files;
        assert_eq!(expanded.len(), 2, "hidden files are skipped: {expanded:?}");
        let report = lib.import_files(&[dir.join("pile")], None, |_, _| {});
        assert_eq!(report.imported.len(), 2);

        // A data directory placed inside the library: every import is refused.
        let inside =
            std::env::temp_dir().join(format!("suzaku-import-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&inside);
        let root = inside.join("Inside.library");
        std::fs::create_dir_all(root.join("data")).unwrap();
        let db_path = root.join("data/phoenix.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [root.to_string_lossy().as_ref()],
                )
                .unwrap();
        }
        let blocked = LiveLibrary::open(&db_path).unwrap();
        let report = blocked.import_files(&[src.join("a.png")], None, |_, _| {});
        assert!(report.imported.is_empty());
        assert!(
            report.failed[0].1.contains("inside an imported library"),
            "{report:?}"
        );
        assert!(
            !root.join("data/uploads").exists(),
            "nothing was written into the library"
        );
        let _ = std::fs::remove_dir_all(inside);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn sample_row() -> ExportRow {
        ExportRow {
            id: ItemId(7),
            name: "Mira, \"Maid\"".to_string(),
            ext: "png".to_string(),
            width: 8,
            height: 6,
            size_bytes: 1_234,
            blake3_hash: None,
            rating: 4,
            favourite: true,
            tags: vec!["maid".into(), "cat ears".into()],
            folders: vec!["Cosplay / Mira".into()],
            url: Some("https://example.com/a?b=1,2".into()),
            annotation: Some("line one\nline \"two\"".into()),
            path: Some(PathBuf::from("/data/uploads/SZ1.info/Mira.png")),
        }
    }

    #[test]
    fn csv_fields_that_start_like_a_formula_are_neutralised() {
        assert_eq!(csv_field("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_field("+1"), "'+1");
        assert_eq!(csv_field("-2"), "'-2");
        assert_eq!(csv_field("@cmd"), "'@cmd");
        assert_eq!(csv_field("\tx"), "'\tx");
        assert_eq!(csv_field("\rx"), "\"'\rx\"");
        assert_eq!(csv_field("=a,b"), "\"'=a,b\"");
        assert_eq!(csv_field("a=b"), "a=b", "only the first character matters");
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field(""), "");
    }

    #[test]
    fn a_failed_copy_leaves_no_partial_destination_file() {
        let dir = std::env::temp_dir().join(format!("suzaku-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A directory cannot serve as a regular source.
        let source = dir.join("src-dir");
        std::fs::create_dir_all(&source).unwrap();
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let result = publish_copy(&source, &out, "copy.bin", 0, None);
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_is_rfc4180_with_crlf_and_doubled_quotes() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("two\nlines"), "\"two\nlines\"");
        assert_eq!(csv_field("cr\rlf"), "\"cr\rlf\"");
        let csv = rows_to_csv(&[sample_row()]);
        let mut lines = csv.split("\r\n");
        assert_eq!(lines.next(), Some(CSV_HEADER));
        let record = lines.next().expect("record");
        // The embedded newline lives inside a quoted field, so a CRLF-split sees it as a break:
        // re-join the pieces of the quoted annotation.
        let rest: Vec<&str> = lines.collect();
        let whole = format!("{record}\r\n{}", rest.join("\r\n"));
        assert!(whole.starts_with("7,\"Mira, \"\"Maid\"\"\",png,8,6,1234,4,1,maid; cat ears,Cosplay / Mira,\"https://example.com/a?b=1,2\",\"line one\nline \"\"two\"\"\","));
        assert!(whole.trim_end().ends_with("Mira.png"));
        assert!(csv.ends_with("\r\n"));
        assert_eq!(CSV_HEADER.split(',').count(), 13);
    }

    #[test]
    fn markdown_catalog_has_titles_metadata_notes_and_local_links() {
        let md = rows_to_markdown(&[sample_row()]);
        assert!(md.starts_with("# Suzaku export\n\n1 item.\n"));
        assert!(md.contains("## Mira, \"Maid\".png\n"));
        assert!(md.contains("- Size: 8×6 px\n"));
        assert!(md.contains("- Rating: 4/5\n- Favorite\n"));
        assert!(md.contains("- Tags: `maid`, `cat ears`\n"));
        assert!(md.contains("- Folders: Cosplay / Mira\n"));
        assert!(md.contains("- Source: <https://example.com/a?b=1,2>\n"));
        assert!(md.contains("(file:///data/uploads/SZ1.info/Mira.png)"));
        assert!(md.contains("> line one\n> line \"two\"\n"));
        let tricky = ExportRow {
            name: "# [x] *y*".into(),
            ..sample_row()
        };
        assert!(markdown_entry(&tricky).starts_with("## \\# \\[x\\] \\*y\\*.png\n"));
        assert_eq!(
            file_url(Path::new("C:\\My Pics\\a (1).png")),
            "file:///C:/My%20Pics/a%20%281%29.png"
        );
    }

    #[test]
    fn eagle_export_rejects_aliases_before_writing_any_metadata() {
        let (lib, dir) = seeded_library("eagle-alias");
        for second in ["bad:id", "eagle00000001"] {
            lib.db
                .lock()
                .unwrap()
                .conn()
                .execute("UPDATE items SET eagle_id=?1 WHERE id=2", [second])
                .unwrap();
            let out = dir.join("out.library");
            assert!(
                lib.export_eagle_library(&[ItemId(1), ItemId(2)], &out, |_, _| {})
                    .is_err()
            );
            assert!(!out.exists());
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eagle_export_keeps_uploaded_metadata_and_the_catalog_record_separate() {
        let (lib, dir) = seeded_library("export-reserved-name");
        let leaf = "EAGLE00000001.info";
        let info = lib.uploads_dir().join(leaf);
        std::fs::create_dir_all(&info).unwrap();
        let payload = b"uploaded content";
        std::fs::write(info.join("metadata.json"), payload).unwrap();
        for name in ["renamed", ".metadata"] {
            lib.db
                .lock()
                .unwrap()
                .conn()
                .execute(
                    "UPDATE items SET name=?1,ext='json',kind='other',size_bytes=?2,
                     blake3_hash=?3 WHERE id=1",
                    params![
                        name,
                        payload.len(),
                        phoenix_media::hash::blake3_bytes(payload)
                    ],
                )
                .unwrap();
            let dest = dir.join(format!("{name}.library"));
            let report = lib
                .export_eagle_library(&[ItemId(1)], &dest, |_, _| {})
                .unwrap();
            assert_eq!((report.missing, report.files_copied), (0, 1));
            let copy = dest.join("images").join(leaf);
            let record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(copy.join("metadata.json")).unwrap())
                    .unwrap();
            assert_eq!(record["name"], name);
            let bytes = std::fs::read(copy.join(format!("{name}.json"))).unwrap();
            assert_eq!(bytes.as_slice(), payload);
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_and_eagle_export_full_names_and_account_for_every_requested_id() {
        let (lib, dir) = seeded_library("mixed-export");
        let names = ["valid.txt", "invalid.txt", "sample.safetensors"];
        let paths = names.map(|name| {
            let path = dir.join(name);
            std::fs::write(&path, name).unwrap();
            path
        });
        let imported = lib.import_files(&paths, None, |_, _| {}).imported;
        assert_eq!(imported.len(), 3);
        let rows = lib.export_rows(&imported);
        assert_eq!(rows[2].name, names[2]);
        assert!(rows[2].ext.is_empty());
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute(
                "UPDATE items SET size_bytes=-1 WHERE id=?1",
                [imported[1].0],
            )
            .unwrap();
        let ids = [imported[0], imported[1], ItemId(9_999), imported[2]];
        let files = dir.join("files");
        let report = lib.export_files(&ids, &files, |_, _| {}).unwrap();
        assert_eq!((report.copied, report.missing, report.failed), (2, 0, 2));
        assert_eq!(std::fs::read_dir(&files).unwrap().count(), 2);

        let eagle = dir.join("mixed.library");
        let mut last = None;
        let report = lib
            .export_eagle_library(&ids, &eagle, |d, t| last = Some((d, t)))
            .unwrap();
        assert_eq!(last, Some((4, 4)));
        assert_eq!(
            (report.items, report.files_copied, report.missing),
            (2, 2, 2)
        );
        let images = eagle.join("images");
        assert_eq!(std::fs::read_dir(&images).unwrap().count(), 2);
        for i in [0, 2] {
            let path = rows[i].path.as_ref().unwrap();
            let info = images.join(path.parent().unwrap().file_name().unwrap());
            let record = std::fs::read(info.join("metadata.json")).unwrap();
            let metadata: serde_json::Value = serde_json::from_slice(&record).unwrap();
            assert_eq!(metadata["name"], rows[i].name);
            assert_eq!(metadata["ext"], rows[i].ext);
            for dest in [&files, &info] {
                let bytes = std::fs::read(dest.join(names[i])).unwrap();
                assert_eq!(bytes, names[i].as_bytes());
            }
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_and_eagle_reject_wrong_size_and_equal_length_replacements() {
        let (lib, dir) = seeded_library("replaced-original");
        let info = lib.uploads_dir().join("EAGLE00000001.info");
        std::fs::create_dir_all(&info).unwrap();
        let source = info.join("other.jpg");
        std::fs::write(&source, b"fake").unwrap();
        let ids = [ItemId(1)];
        // Exercise size checks independently of the shared fixture's synthetic hash.
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute("UPDATE items SET blake3_hash=NULL WHERE id=1", [])
            .unwrap();
        for case in ["size", "digest"] {
            if case == "digest" {
                lib.db
                    .lock()
                    .unwrap()
                    .conn()
                    .execute(
                        "UPDATE items SET size_bytes=4,blake3_hash=?1 WHERE id=1",
                        [phoenix_media::hash::blake3_bytes(b"real").as_slice()],
                    )
                    .unwrap();
            }
            let files = dir.join("out");
            let report = lib.export_files(&ids, &files, |_, _| {}).unwrap();
            assert_eq!((report.copied, report.missing), (0, 1));
            assert_eq!(std::fs::read_dir(files).unwrap().count(), 0);
            let eagle = dir.join(format!("{case}.library"));
            let report = lib.export_eagle_library(&ids, &eagle, |_, _| {}).unwrap();
            assert_eq!((report.files_copied, report.missing), (0, 1));
            let item = eagle.join("images/EAGLE00000001.info");
            assert!(item.join("metadata.json").is_file());
            assert_eq!(std::fs::read_dir(item).unwrap().count(), 1);
        }
        std::fs::write(&source, b"real").unwrap();
        let row = lib.export_rows(&ids).pop().unwrap();
        assert_eq!(row.path.as_deref(), Some(source.as_path()));
        std::fs::write(&source, b"fake").unwrap();
        let out = dir.join("out");
        assert!(publish_copy(&source, &out, "item.jpg", 4, row.blake3_hash).is_err());
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
        std::fs::write(out.join("item.jpg"), b"existing").unwrap();
        assert!(publish_copy(&source, &out, "item.jpg", 4, None).is_err());
        assert_eq!(std::fs::read(out.join("item.jpg")).unwrap(), b"existing");

        // A malformed hash must not downgrade verification to a size-only check.
        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute("UPDATE items SET blake3_hash=x'01' WHERE id=1", [])
            .unwrap();
        assert!(lib.export_rows(&ids)[0].path.is_none());
        let invalid = dir.join("invalid.library");
        assert!(lib.export_eagle_library(&ids, &invalid, |_, _| {}).is_err());
        assert!(!invalid.exists());
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn file_export_never_substitutes_a_preview_even_after_catalog_rename() {
        let (lib, dir) = seeded_library("missing-export");
        let info = lib
            .library_root
            .as_ref()
            .unwrap()
            .join("images/EAGLE00000001.info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("item1_thumbnail.jpg"), b"preview").unwrap();
        let dest = dir.join("export");
        for name in ["item1", "item1_thumbnail"] {
            lib.db
                .lock()
                .unwrap()
                .conn()
                .execute("UPDATE items SET name=?1, size_bytes=7 WHERE id=1", [name])
                .unwrap();
            let report = lib.export_files(&[ItemId(1)], &dest, |_, _| {}).unwrap();
            assert_eq!((report.copied, report.missing), (0, 1));
            assert!(lib.export_rows(&[ItemId(1)])[0].path.is_none());
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_writes_csv_markdown_and_files_without_overwriting() {
        let (lib, dir) = seeded_library("export");
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("same.png"), 6, 6, 5);
        std::fs::create_dir_all(src.join("two")).unwrap();
        write_png(&src.join("two/same.png"), 6, 6, 200);
        let imported = lib.import_files(
            &[src.join("same.png"), src.join("two/same.png")],
            Some(FolderId(3)),
            |_, _| {},
        );
        assert_eq!(imported.imported.len(), 2);
        let tag = lib
            .batch_add_tag(&imported.imported, "exported, \"tag\"", 1)
            .unwrap();
        let _ = tag;
        lib.set_annotation(imported.imported[0], Some("note,\nwith \"quotes\""))
            .unwrap();
        let wanted = vec![
            imported.imported[1],
            ItemId(3),
            imported.imported[0],
            ItemId(9_999),
        ];

        let rows = lib.export_rows(&wanted);
        assert_eq!(
            rows.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![imported.imported[1], ItemId(3), imported.imported[0]],
            "selection order, missing ids skipped"
        );
        assert_eq!(rows[0].tags, vec!["exported, \"tag\"".to_string()]);
        assert_eq!(rows[0].folders, vec!["Root / A / B".to_string()]);
        assert!(rows[0].path.is_some());
        assert!(
            rows[1].path.is_none(),
            "an item without a file on disk has no path"
        );

        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let csv_path = out.join("items.csv");
        assert_eq!(lib.export_csv(&wanted, &csv_path).unwrap(), 3);
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.starts_with(&format!("{CSV_HEADER}\r\n")));
        assert!(csv.contains("\"exported, \"\"tag\"\"\""));
        assert!(csv.contains("\"note,\nwith \"\"quotes\"\"\""));
        let md_path = out.join("items.md");
        assert_eq!(lib.export_markdown(&wanted, &md_path).unwrap(), 3);
        let md = std::fs::read_to_string(&md_path).unwrap();
        assert!(
            md.starts_with("# Suzaku export\n\n## "),
            "streamed catalogs carry no up-front count"
        );
        assert_eq!(
            md.matches("\n## ").count(),
            3,
            "one section per exported item"
        );
        assert!(md.contains("## same.png"));

        // Files: two items share a name; a file already in the folder is never overwritten.
        let files = out.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("same.png"), b"pre-existing").unwrap();
        let report = lib.export_files(&wanted, &files, |_, _| {}).unwrap();
        assert_eq!((report.copied, report.missing, report.failed), (2, 1, 1));
        assert_eq!(
            std::fs::read(files.join("same.png")).unwrap(),
            b"pre-existing"
        );
        assert!(files.join("same (2).png").is_file());
        assert!(files.join("same (3).png").is_file());
        assert_ne!(
            std::fs::read(files.join("same (2).png")).unwrap(),
            std::fs::read(files.join("same (3).png")).unwrap()
        );
        // The originals are untouched.
        for id in &imported.imported {
            assert!(lib.resolve_original_for_item(*id).unwrap().is_file());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_export_writes_an_edited_item_as_its_edit_and_leaves_the_original_alone() {
        let (lib, dir) = seeded_library("export-edited");
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("wide.png"), 8, 4, 9);
        write_png(&src.join("plain.png"), 8, 4, 77);
        let imported = lib.import_files(
            &[src.join("wide.png"), src.join("plain.png")],
            Some(FolderId(3)),
            |_, _| {},
        );
        assert_eq!(imported.imported.len(), 2);
        let (wide, plain) = (imported.imported[0], imported.imported[1]);
        let original = lib.resolve_original_for_item(wide).unwrap();
        let before = std::fs::read(&original).unwrap();
        lib.set_item_edit(
            wide,
            Some(phoenix_core::ItemEdit {
                turns: 1,
                flip_h: false,
                crop: None,
            }),
        )
        .unwrap();

        let out = dir.join("out");
        let report = lib.export_files(&[wide, plain], &out, |_, _| {}).unwrap();
        assert_eq!((report.copied, report.edited, report.failed), (2, 1, 0));
        let dims = |name: &str| image::image_dimensions(out.join(name)).unwrap();
        assert_eq!(
            dims("wide.png"),
            (4, 8),
            "the edit is baked into the export"
        );
        assert_eq!(
            dims("plain.png"),
            (8, 4),
            "an unedited item is a plain copy"
        );
        assert_eq!(
            std::fs::read(&original).unwrap(),
            before,
            "the stored original is byte-for-byte unchanged"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eagle_library_export_refuses_adopted_library_and_uploads_destinations() {
        let (lib, dir) = seeded_library("eagle-export-guard");
        let root = lib.library_root.clone().expect("adopted library root");
        let uploads = lib.uploads_dir();
        std::fs::create_dir_all(&uploads).unwrap();

        // Direct, nested, and enclosing paths overlapping library_root or uploads are refused.
        for bad in [
            root.clone(),
            root.join("images").join("Suzaku Export.library"),
            uploads.clone(),
            uploads.join("nested").join("Suzaku Export.library"),
        ] {
            let err = lib
                .export_eagle_library(&[ItemId(3)], &bad, |_, _| {})
                .expect_err(&format!("must refuse {}", bad.display()));
            assert!(
                err.to_string().contains("cannot export inside"),
                "unexpected error for {}: {err}",
                bad.display()
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eagle_library_export_keeps_thumbnail_named_originals() {
        let (lib, dir) = seeded_library("eagle-export-thumb-name");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        let orig = src.join("shot_thumbnail.png");
        write_png(&orig, 8, 8, 77);
        let imported = lib.import_files(&[orig], Some(FolderId(3)), |_, _| {});
        assert_eq!(imported.imported.len(), 1);
        let item_id = imported.imported[0];

        let dest = dir.join("Exported.library");
        let report = lib
            .export_eagle_library(&[item_id], &dest, |_, _| {})
            .unwrap();
        assert_eq!(report.items, 1);
        assert_eq!(
            report.missing, 0,
            "original ending in _thumbnail must not be skipped"
        );
        assert!(report.files_copied >= 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A library with one edited item (`wide.png`, 8 × 4, turned a quarter) and its export folder.
    fn edited_export_library(tag: &str) -> (LiveLibrary, PathBuf, ItemId) {
        let (lib, dir) = seeded_library(tag);
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("wide.png"), 8, 4, 9);
        let imported = lib.import_files(&[src.join("wide.png")], Some(FolderId(3)), |_, _| {});
        let wide = imported.imported[0];
        lib.set_item_edit(
            wide,
            Some(phoenix_core::ItemEdit {
                turns: 1,
                flip_h: false,
                crop: None,
            }),
        )
        .unwrap();
        (lib, dir, wide)
    }

    #[test]
    fn files_export_refuses_to_run_when_the_saved_edits_cannot_be_read() {
        let (lib, dir, wide) = edited_export_library("export-unreadable-edits");
        let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
        other
            .execute_batch("ALTER TABLE item_edits RENAME TO item_edits_hidden")
            .unwrap();
        let out = dir.join("out");
        let err = lib
            .export_files(&[wide], &out, |_, _| {})
            .expect_err("must not silently ship the original");
        assert!(err.to_string().contains("could not be read"), "{err}");
        let shipped = std::fs::read_dir(&out).map_or(0, |d| d.count());
        assert_eq!(shipped, 0, "nothing was copied");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_export_says_when_an_edited_item_could_only_be_copied_unedited() {
        let (lib, dir, wide) = edited_export_library("export-fallback");
        // A malformed image may still be the exact cataloged original.
        let original = lib.resolve_original_for_item(wide).unwrap();
        let bytes = b"not a png any more";
        std::fs::write(&original, bytes).unwrap();
        let out = dir.join("out");
        let rejected = lib.export_files(&[wide], &out, |_, _| {}).unwrap();
        assert_eq!((rejected.missing, rejected.edit_fallbacks), (1, 0));
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);

        lib.db
            .lock()
            .unwrap()
            .conn()
            .execute(
                "UPDATE items SET size_bytes=?1, blake3_hash=?2 WHERE id=?3",
                params![
                    bytes.len(),
                    phoenix_media::hash::blake3_bytes(bytes).as_slice(),
                    wide.0
                ],
            )
            .unwrap();
        let report = lib.export_files(&[wide], &out, |_, _| {}).unwrap();
        assert_eq!(
            (
                report.copied,
                report.edited,
                report.edit_fallbacks,
                report.failed
            ),
            (1, 0, 1, 0),
            "copied, but flagged: it is NOT the edited picture"
        );
        assert_eq!(
            std::fs::read(out.join("wide.png")).unwrap(),
            b"not a png any more"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_gif_with_an_edit_is_copied_unedited_and_counted_not_hidden() {
        let (lib, dir) = seeded_library("export-gif");
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        image::RgbaImage::from_pixel(8, 4, image::Rgba([1, 2, 3, 255]))
            .save(src.join("loop.gif"))
            .unwrap();
        let imported = lib.import_files(&[src.join("loop.gif")], Some(FolderId(3)), |_, _| {});
        let gif = imported.imported[0];
        lib.set_item_edit(
            gif,
            Some(phoenix_core::ItemEdit {
                turns: 1,
                flip_h: false,
                crop: None,
            }),
        )
        .unwrap();
        let out = dir.join("out");
        let report = lib.export_files(&[gif], &out, |_, _| {}).unwrap();
        assert_eq!(
            (report.copied, report.edited, report.edit_fallbacks),
            (1, 0, 1)
        );
        assert_eq!(
            image::image_dimensions(out.join("loop.gif")).unwrap(),
            (8, 4)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn files_export_never_writes_into_the_library_or_the_uploads_folder() {
        let (lib, dir, wide) = edited_export_library("export-guard");
        let root = lib.library_root.clone().expect("library root");
        for inside in [
            root.join("exports"),
            lib.uploads_dir(),
            lib.uploads_dir().join("sub"),
        ] {
            let err = lib
                .export_files(&[wide], &inside, |_, _| {})
                .expect_err("must refuse");
            assert!(err.to_string().contains("outside the library"), "{err}");
            assert!(!inside.join("wide.png").exists(), "{}", inside.display());
        }
        // Next to them is fine.
        let report = lib
            .export_files(&[wide], &dir.join("elsewhere"), |_, _| {})
            .unwrap();
        assert_eq!(report.copied, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_sideways_camera_jpeg_is_imported_upright() {
        let (lib, dir) = seeded_library("import-exif");
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        // Stored 8 × 4, EXIF orientation 6 (turn clockwise): it is a portrait picture.
        std::fs::write(
            src.join("sideways.jpg"),
            crate::edit_render::exif_jpeg_bytes(8, 4, 6),
        )
        .unwrap();
        let imported = lib.import_files(&[src.join("sideways.jpg")], Some(FolderId(3)), |_, _| {});
        let id = imported.imported[0];
        let row = lib.export_rows(&[id]).remove(0);
        assert_eq!(
            (row.width, row.height),
            (4, 8),
            "dimensions are the upright ones"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn archived_thumbnails_are_kept_only_as_raster_images() {
        for (file, expected) in [
            ("a_thumbnail.png", Some("png")),
            ("a_thumbnail.JPG", Some("jpg")),
            ("a_thumbnail.webp", Some("webp")),
            ("a_thumbnail.svg", None),
            ("a_thumbnail.html", None),
            ("a_thumbnail.exe", None),
            ("a_thumbnail", None),
        ] {
            assert_eq!(archive_thumbnail_ext(Path::new(file)), expected, "{file}");
        }
    }

    #[test]
    fn archived_tag_groups_match_tags_the_way_sqlite_nocase_does() {
        assert_eq!(
            tag_group_key("  Golden Hour "),
            tag_group_key("golden hour")
        );
        assert_ne!(tag_group_key("Été"), tag_group_key("été"));
    }

    #[test]
    fn eaglepack_items_are_not_eagles_own_and_never_move_the_sync_cursor() {
        let (lib, dir) = seeded_library("eaglepack-origin");
        let png = dir.join("in.png");
        write_png(&png, 8, 6, 10);
        let pack = dir.join("in.eaglepack");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&pack).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("images/A1.info/metadata.json", opts)
            .unwrap();
        zip.write_all(
            format!(
                r#"{{"id":"A1","name":"in","ext":"png","btime":{max},"mtime":{max},
                    "lastModified":5,"custom":"kept"}}"#,
                max = i64::MAX
            )
            .as_bytes(),
        )
        .unwrap();
        zip.start_file("images/A1.info/in.png", opts).unwrap();
        zip.write_all(&std::fs::read(&png).unwrap()).unwrap();
        zip.finish().unwrap();

        let report = lib.import_files(&[pack], None, |_, _| {});
        assert_eq!(report.imported.len(), 1, "{report:?}");
        let (from_eagle, extra, created, modified): (bool, String, i64, i64) = lib
            .aux()
            .conn()
            .query_row(
                &format!(
                    "SELECT {}, eagle_extra_json, created_at_ms, modified_at_ms
                     FROM items WHERE id = ?1",
                    phoenix_db::items::EAGLE_ORIGIN_SQL
                ),
                [report.imported[0].0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert!(!from_eagle, "an Eagle sync must not trash it as missing");
        assert_eq!(extra, r#"{"custom":"kept"}"#);
        let soon = now_ms() + 60_000;
        assert!((1..soon).contains(&created), "{created}");
        assert!((1..soon).contains(&modified), "{modified}");

        // The next write still gets a stamp.
        write_png(&png, 9, 7, 60);
        let next = lib.import_files(&[png], None, |_, _| {});
        assert_eq!(next.imported.len(), 1, "{next:?}");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parallel_files_export_handles_collisions_edit_fallbacks_and_cancellation() {
        let (lib, dir) = seeded_library("parallel-files-export");
        lib.bootstrap().expect("name cache");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();

        let mut paths = Vec::new();
        for i in 0..8u8 {
            let sub = src.join(format!("s{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            let p = sub.join("shared.png");
            write_png(&p, 12, 8, i * 25 + 10);
            paths.push(p);
        }
        // Also add a non-renderable GIF with an edit so edit-fallback runs in parallel too.
        let gif_path = src.join("anim.gif");
        image::RgbaImage::from_pixel(10, 6, image::Rgba([50, 100, 150, 255]))
            .save(&gif_path)
            .unwrap();
        paths.push(gif_path);

        let imported = lib.import_files(&paths, Some(FolderId(3)), |_, _| {});
        assert_eq!(imported.imported.len(), 9);

        // Apply edits to first 2 PNGs (renderable) and to the GIF (non-renderable fallback).
        let edit = phoenix_core::ItemEdit {
            turns: 1,
            flip_h: false,
            crop: None,
        };
        lib.set_item_edit(imported.imported[0], Some(edit)).unwrap();
        lib.set_item_edit(imported.imported[1], Some(edit)).unwrap();
        lib.set_item_edit(imported.imported[8], Some(edit)).unwrap();

        let out = dir.join("out");
        let mut last_progress = None;
        let report = lib
            .export_files(&imported.imported, &out, |d, t| {
                last_progress = Some((d, t))
            })
            .unwrap();
        assert_eq!(last_progress, Some((9, 9)));
        assert_eq!(
            (
                report.copied,
                report.edited,
                report.edit_fallbacks,
                report.missing,
                report.failed
            ),
            (9, 2, 1, 0, 0)
        );
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 9);

        // Cancellation stops before exporting anything.
        let cancelled_dir = dir.join("cancelled");
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let c_report = lib
            .export_files_cancellable(&imported.imported, &cancelled_dir, Some(&cancel), |_, _| {})
            .unwrap();
        assert_eq!(c_report.copied, 0);
        assert_eq!(std::fs::read_dir(&cancelled_dir).unwrap().count(), 0);

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn desktop_batch_import_assigns_sequential_folder_positions_and_batched_auto_filing_tags() {
        let (lib, dir) = seeded_library("batch-import-positions");
        let rules = vec![phoenix_core::auto_filing::AutoFilingRule {
            id: "r-batch".into(),
            name: "Batch PNGs".into(),
            enabled: true,
            priority: 1,
            match_mode: phoenix_core::auto_filing::MatchMode::All,
            conditions: vec![phoenix_core::auto_filing::RuleCondition::ExtensionIn(vec![
                "png".into(),
            ])],
            actions: vec![
                phoenix_core::auto_filing::RuleAction::AddTags {
                    tags: vec!["batch-tag-a".into(), "batch-tag-b".into()],
                },
                phoenix_core::auto_filing::RuleAction::AddToFolder {
                    folder_id: "1".into(),
                },
            ],
            stop_on_match: false,
        }];
        phoenix_core::auto_filing::save_rules(lib.data_dir(), &rules).unwrap();

        let src = dir.join("batch");
        std::fs::create_dir_all(&src).unwrap();
        let mut paths = Vec::new();
        for i in 0..10u8 {
            let p = src.join(format!("img_{i:02}.png"));
            write_png(&p, 8, 8, i * 20 + 5);
            paths.push(p);
        }

        let report = lib.import_files(&paths, Some(FolderId(3)), |_, _| {});
        assert_eq!(report.imported.len(), 10);
        assert!(report.auto_filed_tags);
        assert_eq!(report.auto_filed_folders, vec![FolderId(1)]);

        // Verify distinct strictly increasing positions in both target folder 3 and auto-filed folder 1.
        let aux = lib.aux();
        let conn = aux.conn();
        for fid in [1u32, 3u32] {
            let mut stmt = conn
                .prepare(
                    "SELECT position FROM item_folders WHERE folder_id = ?1 ORDER BY position ASC",
                )
                .unwrap();
            let positions: Vec<i64> = stmt
                .query_map([fid], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(
                positions.len() >= 10,
                "folder {fid} positions: {positions:?}"
            );
            for win in positions.windows(2) {
                assert!(
                    win[1] > win[0],
                    "folder {fid} positions must strictly increase: {positions:?}"
                );
            }
        }
        // Both tags exist once and are attached to all 10 imported items.
        let attached: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_tags it JOIN tags t ON t.id = it.tag_id
                 WHERE t.name IN ('batch-tag-a', 'batch-tag-b')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(attached, 20);
        drop(aux);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn duplicate_only_and_rolled_back_batch_imports_never_leak_orphan_tags() {
        let (lib, dir) = seeded_library("batch-no-orphan-tags");
        let src = dir.join("in");
        std::fs::create_dir_all(&src).unwrap();
        let p1 = src.join("dup.png");
        write_png(&p1, 8, 8, 42);

        // First import without any auto-filing rules so `dup.png` already exists in the library.
        let first = lib.import_files(std::slice::from_ref(&p1), None, |_, _| {});
        assert_eq!(first.imported.len(), 1);

        // Now add an auto-filing rule that would introduce brand-new tags on new PNGs.
        let rules = vec![phoenix_core::auto_filing::AutoFilingRule {
            id: "r-orphan".into(),
            name: "Orphan Check".into(),
            enabled: true,
            priority: 1,
            match_mode: phoenix_core::auto_filing::MatchMode::All,
            conditions: vec![phoenix_core::auto_filing::RuleCondition::ExtensionIn(vec![
                "png".into(),
            ])],
            actions: vec![phoenix_core::auto_filing::RuleAction::AddTags {
                tags: vec!["orphan-tag-1".into(), "orphan-tag-2".into()],
            }],
            stop_on_match: false,
        }];
        phoenix_core::auto_filing::save_rules(lib.data_dir(), &rules).unwrap();

        // 1. Re-importing the duplicate must NOT create orphan tag rows.
        let dup_run = lib.import_files(std::slice::from_ref(&p1), None, |_, _| {});
        assert_eq!(dup_run.duplicates.len(), 1);
        assert!(dup_run.imported.is_empty());

        // 2. Importing a new PNG into a non-existent folder rolls back its savepoint and must NOT
        // leave orphan tag rows behind either.
        let p2 = src.join("rollback.png");
        write_png(&p2, 8, 8, 99);
        let rollback_run =
            lib.import_files(std::slice::from_ref(&p2), Some(FolderId(99_999)), |_, _| {});
        assert!(rollback_run.imported.is_empty());
        assert_eq!(rollback_run.failed.len(), 1);

        {
            let aux = lib.aux();
            let orphan_count: i64 = aux
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM tags WHERE name IN ('orphan-tag-1', 'orphan-tag-2')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                orphan_count, 0,
                "duplicate-only or rolled-back batch imports must not leak orphan tags"
            );
        }

        // 3. Importing `p2` into a valid folder still creates both tags cleanly once.
        let ok_run = lib.import_files(&[p2], Some(FolderId(3)), |_, _| {});
        assert_eq!(ok_run.imported.len(), 1);
        {
            let aux = lib.aux();
            let created_count: i64 = aux
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM tags WHERE name IN ('orphan-tag-1', 'orphan-tag-2')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(created_count, 2);
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn eaglepack_import_batches_folders_and_items_preserving_hierarchy_tags_metadata_and_order() {
        let (lib, dir) = seeded_library("eaglepack-batched");
        let pack = dir.join("multi.eaglepack");

        // Build an archive with nested folders (with descriptions), a tag group, 20 distinct items,
        // and 1 duplicate item (same payload as item 0, filed into a second folder).
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&pack).unwrap());
        let opts = zip::write::SimpleFileOptions::default();

        let pack_json = r##"{
            "folders": [
                {
                    "id": "F_ROOT",
                    "name": "Worldbuilding",
                    "description": "Top-level concept pack",
                    "children": [
                        {
                            "id": "F_CHILD_A",
                            "name": "Environments",
                            "description": "Exterior matte studies",
                            "children": []
                        },
                        {
                            "id": "F_CHILD_B",
                            "name": "Props",
                            "description": "Hero prop sheets",
                            "children": []
                        }
                    ]
                }
            ],
            "tagsGroups": [
                {
                    "id": "TG1",
                    "name": "Atmosphere",
                    "color": "#3E63DD",
                    "tags": ["fog", "golden-hour"]
                }
            ]
        }"##;
        zip.start_file("pack.json", opts).unwrap();
        zip.write_all(pack_json.as_bytes()).unwrap();

        let mut png_bytes_0 = Vec::new();
        for i in 0..20usize {
            let png_path = dir.join(format!("item_{i:02}.png"));
            write_png(
                &png_path,
                8 + (i % 4) as u32,
                6 + (i % 3) as u32,
                (i as u8).wrapping_mul(11).wrapping_add(5),
            );
            let bytes = std::fs::read(&png_path).unwrap();
            if i == 0 {
                png_bytes_0 = bytes.clone();
            }
            let folder_ref = if i % 2 == 0 { "F_CHILD_A" } else { "F_CHILD_B" };
            let eid = format!("EP{i:03}");
            let meta_json = format!(
                r#"{{
                    "id": "{eid}",
                    "name": "Study {i:02}",
                    "ext": "png",
                    "width": 8,
                    "height": 6,
                    "btime": 1700000000000,
                    "star": {star},
                    "url": "https://example.com/study/{i}",
                    "annotation": "Note for study {i}",
                    "folders": ["{folder_ref}"],
                    "tags": ["fog", "shared-tag", "item-{i:02}"]
                }}"#,
                star = (i % 5) + 1
            );
            zip.start_file(format!("images/{eid}.info/metadata.json"), opts)
                .unwrap();
            zip.write_all(meta_json.as_bytes()).unwrap();
            zip.start_file(format!("images/{eid}.info/study_{i:02}.png"), opts)
                .unwrap();
            zip.write_all(&bytes).unwrap();
        }
        // Item 20 duplicates item 0's payload and files it into F_CHILD_B as well.
        zip.start_file("images/EPDUP.info/metadata.json", opts)
            .unwrap();
        zip.write_all(
            br#"{
                "id": "EPDUP",
                "name": "Duplicate of 00",
                "ext": "png",
                "folders": ["F_CHILD_B"],
                "tags": ["golden-hour"]
            }"#,
        )
        .unwrap();
        zip.start_file("images/EPDUP.info/dup.png", opts).unwrap();
        zip.write_all(&png_bytes_0).unwrap();
        zip.finish().unwrap();

        let before_commits = lib.writer_commits.load(Ordering::SeqCst);
        let mut progress_steps = Vec::new();
        let report = lib
            .import_eaglepack(&pack, None, |done, total| {
                assert!(
                    lib.db.try_lock().unwrap().conn().is_autocommit(),
                    "progress callback must run outside SQLite write lock"
                );
                assert_eq!(total, 21);
                progress_steps.push(done);
            })
            .expect("batched eaglepack import");
        let commits = lib.writer_commits.load(Ordering::SeqCst) - before_commits;

        // 1 commit for folders + descriptions + tag groups, plus 1-2 batched commits for the 21
        // items (the duplicate flushes its own batch after the matching hash). Previously this
        // required 3 (folders) + 3 (descriptions) + 1 (tag group) + 21 (items) = 28 commits!
        assert!(
            commits <= 4,
            "expected batched SQLite commits (<= 4), got {commits}"
        );
        assert_eq!(progress_steps, (1..=21).collect::<Vec<_>>());
        assert_eq!(report.imported.len(), 20, "{report:?}");
        assert_eq!(report.duplicates.len(), 1, "{report:?}");
        assert_eq!(report.duplicates[0], report.imported[0]);
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.folders_created.len(), 3, "{report:?}");
        assert!(report.auto_filed_tags);

        // Verify folder hierarchy, descriptions, item ordering, tags, tag group, and metadata.
        let aux = lib.aux();
        let conn = aux.conn();
        let (root_id, root_desc): (u32, Option<String>) = conn
            .query_row(
                "SELECT id, description FROM folders WHERE name = 'Worldbuilding' AND parent_id IS NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("root folder");
        assert_eq!(root_desc.as_deref(), Some("Top-level concept pack"));

        let (child_a, desc_a): (u32, Option<String>) = conn
            .query_row(
                "SELECT id, description FROM folders WHERE name = 'Environments' AND parent_id = ?1",
                [root_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("child A");
        assert_eq!(desc_a.as_deref(), Some("Exterior matte studies"));

        let (child_b, desc_b): (u32, Option<String>) = conn
            .query_row(
                "SELECT id, description FROM folders WHERE name = 'Props' AND parent_id = ?1",
                [root_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("child B");
        assert_eq!(desc_b.as_deref(), Some("Hero prop sheets"));

        // Verify sequential folder positions in both child folders (10 in A, 10 + 1 dup = 11 in B).
        let pos_a: Vec<i64> = conn
            .prepare("SELECT position FROM item_folders WHERE folder_id = ?1 ORDER BY position ASC")
            .unwrap()
            .query_map([child_a], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(pos_a, (0..10).collect::<Vec<i64>>());

        let pos_b: Vec<i64> = conn
            .prepare("SELECT position FROM item_folders WHERE folder_id = ?1 ORDER BY position ASC")
            .unwrap()
            .query_map([child_b], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(pos_b, (0..11).collect::<Vec<i64>>());

        // Verify metadata and tag group linkage on imported items.
        let (name, rating, url, annotation): (String, u8, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT name, rating, url, annotation FROM items WHERE id = ?1",
                [report.imported[3].0],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(name, "Study 03");
        assert_eq!(rating, 4);
        assert_eq!(url.as_deref(), Some("https://example.com/study/3"));
        assert_eq!(annotation.as_deref(), Some("Note for study 3"));

        let fog_group: Option<String> = conn
            .query_row(
                "SELECT tg.name FROM tags t LEFT JOIN tag_groups tg ON tg.id = t.group_id WHERE t.name = 'fog'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fog_group.as_deref(), Some("Atmosphere"));

        let shared_tag_links: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE t.name = 'shared-tag'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shared_tag_links, 20);

        drop(aux);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelled_library_and_eaglepack_exports_clean_up_staging_and_leave_no_partial_dest() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (lib, dir) = seeded_library("export-cancel-cleanup");
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let p1 = src.join("one.png");
        let p2 = src.join("two.png");
        write_png(&p1, 12, 12, 40);
        write_png(&p2, 12, 12, 180);
        let imp = lib.import_files(&[p1, p2], None, |_, _| {});
        assert_eq!(imp.imported.len(), 2);

        let out_dir = dir.join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        let empty_locked = std::collections::HashSet::new();

        // 1. `.library` export cancelled mid-run removes staging dir and creates no `dest`.
        let lib_dest = out_dir.join("cancelled.library");
        let lib_cancel = AtomicBool::new(false);
        let lib_err = lib
            .export_eagle_library_cancellable(
                &imp.imported,
                &lib_dest,
                Some(&lib_cancel),
                |done, _| {
                    if done >= 1 {
                        lib_cancel.store(true, Ordering::Release);
                    }
                },
            )
            .expect_err("cancelled .library export must return Err");
        assert!(
            lib_err.to_string().to_ascii_lowercase().contains("cancel"),
            "{lib_err}"
        );
        assert!(
            !lib_dest.exists(),
            "cancelled .library export must not leave a partial folder at dest"
        );
        let leftover_lib_tmp: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftover_lib_tmp.is_empty(),
            "cancelled .library export must remove staging dir: {leftover_lib_tmp:?}"
        );

        // 2. `.eaglepack` export cancelled during archive writing removes staging file and leaves no `dest`.
        let pack_dest = out_dir.join("cancelled.eaglepack");
        let pack_cancel = AtomicBool::new(false);
        let pack_err = lib
            .export_eaglepack_cancellable(
                &imp.imported,
                &pack_dest,
                &empty_locked,
                Some(&pack_cancel),
                |done, _| {
                    if done >= 1 {
                        pack_cancel.store(true, Ordering::Release);
                    }
                },
            )
            .expect_err("cancelled .eaglepack export must return Err");
        assert!(
            pack_err.to_string().to_ascii_lowercase().contains("cancel"),
            "{pack_err}"
        );
        assert!(
            !pack_dest.exists(),
            "cancelled .eaglepack export must not leave an archive at dest"
        );
        let leftover_pack_tmp: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftover_pack_tmp.is_empty(),
            "cancelled .eaglepack export must remove staging file: {leftover_pack_tmp:?}"
        );

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pureref_import_creates_moodboard_deduplicates_images_and_supports_mixed_drop() {
        use phoenix_core::board::{
            BOARD_NOTE_ITEM_ID, MAX_BOARDS, Moodboard, load_boards, save_boards,
        };
        use phoenix_eagle::pureref::fixture::{FixtureImage, FixtureNote, build_real_v2};

        let (lib, dir) = seeded_library("pureref-import");
        let work = tempfile::tempdir().unwrap();

        let make_png = |rgba: [u8; 4]| {
            let img = image::RgbaImage::from_pixel(16, 12, image::Rgba(rgba));
            let mut out = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            out
        };
        let png_a = make_png([210, 40, 60, 255]);
        let png_b = make_png([40, 180, 90, 255]);
        let linked_path = work.path().join("linked_ref.png");
        std::fs::write(&linked_path, make_png([30, 80, 220, 255])).unwrap();
        let missing_linked = work.path().join("missing_ref.png");
        let loose_path = work.path().join("loose_photo.png");
        std::fs::write(&loose_path, make_png([200, 180, 20, 255])).unwrap();

        let pur_bytes = build_real_v2(
            Some((0x1E, 0x20, 0x24)),
            &[],
            &[
                FixtureImage {
                    name: "pose_main".into(),
                    payload: Some(png_a),
                    shared_asset_id: Some(1),
                    x: 50.0,
                    y: 60.0,
                    width: 200,
                    height: 150,
                    z_index: 1.0,
                    opacity: 0.9,
                    ..Default::default()
                },
                FixtureImage {
                    name: "pose_flipped".into(),
                    shared_asset_id: Some(1),
                    x: 300.0,
                    y: 60.0,
                    width: 200,
                    height: 150,
                    flip_h: true,
                    grayscale: true,
                    rotation_deg: 15.0,
                    z_index: 2.0,
                    non_rect_crop: true,
                    ..Default::default()
                },
                FixtureImage {
                    name: "inline_b".into(),
                    payload: Some(png_b),
                    x: 50.0,
                    y: 260.0,
                    width: 180,
                    height: 120,
                    z_index: 3.0,
                    ..Default::default()
                },
                FixtureImage {
                    name: "linked_ok".into(),
                    linked_path: linked_path.to_string_lossy().into_owned(),
                    x: 280.0,
                    y: 260.0,
                    width: 160,
                    height: 120,
                    z_index: 4.0,
                    ..Default::default()
                },
                FixtureImage {
                    name: "linked_missing".into(),
                    linked_path: missing_linked.to_string_lossy().into_owned(),
                    z_index: 5.0,
                    ..Default::default()
                },
            ],
            &[FixtureNote {
                text: "Key light from upper left".into(),
                x: 540.0,
                y: 60.0,
                width: 240.0,
                height: 140.0,
                z_index: 6.0,
                rotation_deg: 0.0,
                opacity: 1.0,
                parent_group: None,
            }],
            1, // 1 unsupported drawing
            false,
        );

        let pur_path = work.path().join("Character Sheet.pur");
        std::fs::write(&pur_path, &pur_bytes).unwrap();

        // Mixed drop: `.pur` board + loose `.png` in a single `import_files` call.
        // Also verify progress stays strictly monotonic across phases.
        let mut progress_samples: Vec<(usize, usize)> = Vec::new();
        let report = lib.import_files(&[pur_path.clone(), loose_path], None, |done, total| {
            progress_samples.push((done, total));
        });
        assert!(report.failed.is_empty(), "failures: {:?}", report.failed);
        assert!(!progress_samples.is_empty());
        for pair in progress_samples.windows(2) {
            let prev = pair[0].0 as f64 / pair[0].1.max(1) as f64;
            let next = pair[1].0 as f64 / pair[1].1.max(1) as f64;
            assert!(
                next + 1e-9 >= prev,
                "mixed drop progress must never go backwards: {progress_samples:?}"
            );
        }

        // 3 unique images from `.pur` (shared_pose + inline_b + linked_ok) + 1 loose file = 4 new items.
        assert_eq!(report.imported.len(), 4);
        assert_eq!(report.pureref_imports.len(), 1);
        let pur_rep = &report.pureref_imports[0];
        assert_eq!(pur_rep.board_name, "Character Sheet");
        assert_eq!(pur_rep.imported_images, 4); // 4 placements (shared asset placed twice)
        assert_eq!(pur_rep.deduplicated_images, 0);
        assert_eq!(pur_rep.imported_notes, 1);
        assert_eq!(pur_rep.missing_linked, 1);
        assert_eq!(pur_rep.unsupported_drawings, 1);
        assert_eq!(pur_rep.non_rectangular_crops, 1);

        let boards = load_boards(lib.data_dir()).expect("load boards.json");
        assert_eq!(boards.len(), 1);
        let board = &boards[0];
        assert_eq!(board.id, pur_rep.board_id);
        assert_eq!(board.name, "Character Sheet");
        assert_eq!(board.background_hex.as_deref(), Some("#1E2024"));
        assert_eq!(board.items.len(), 5);
        assert_eq!(board.items[0].item_id, board.items[1].item_id);
        assert!(board.items[1].flip_h);
        assert!(board.items[1].grayscale);
        assert!((board.items[1].rotation_deg - 15.0).abs() < 0.05);
        let note_item = &board.items[4];
        assert_eq!(note_item.item_id, BOARD_NOTE_ITEM_ID);
        assert_eq!(note_item.note.as_deref(), Some("Key light from upper left"));

        // Re-importing the same `.pur` deduplicates every image against the library and picks a unique board name.
        let second = lib.import_files(&[pur_path], None, |_, _| {});
        assert!(
            second.imported.is_empty(),
            "all images already exist in library"
        );
        assert_eq!(second.duplicates.len(), 3);
        assert_eq!(second.pureref_imports.len(), 1);
        assert_eq!(second.pureref_imports[0].board_name, "Character Sheet (2)");
        assert_eq!(second.pureref_imports[0].imported_images, 4);
        assert_eq!(second.pureref_imports[0].deduplicated_images, 4);

        let boards_after = load_boards(lib.data_dir()).expect("reload boards.json");
        assert_eq!(boards_after.len(), 2);

        // Pre-check `MAX_BOARDS` BEFORE ingesting any new images: no orphaned items or uploads!
        let mut full_boards = boards_after;
        while full_boards.len() < MAX_BOARDS {
            let idx = full_boards.len();
            full_boards.push(Moodboard::new(
                format!("seed-{idx}"),
                format!("Seed {idx}"),
                1,
            ));
        }
        save_boards(lib.data_dir(), &full_boards).expect("seed MAX_BOARDS");

        let fresh_pur_bytes = build_real_v2(
            None,
            &[],
            &[FixtureImage {
                name: "orphan_guard".into(),
                payload: Some(make_png([99, 11, 222, 255])),
                ..Default::default()
            }],
            &[],
            0,
            false,
        );
        let fresh_pur = work.path().join("Over Limit.pur");
        std::fs::write(&fresh_pur, &fresh_pur_bytes).unwrap();

        let uploads_before = std::fs::read_dir(lib.uploads_dir()).unwrap().count();
        let err = lib
            .import_pureref(&fresh_pur, None, |_, _| {})
            .expect_err("must reject when MAX_BOARDS is already reached");
        assert!(
            err.to_string().contains("moodboard limit"),
            "unexpected error: {err}"
        );
        let uploads_after = std::fs::read_dir(lib.uploads_dir()).unwrap().count();
        assert_eq!(
            uploads_after, uploads_before,
            "MAX_BOARDS pre-check must not leave orphaned uploads behind"
        );

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }
}
