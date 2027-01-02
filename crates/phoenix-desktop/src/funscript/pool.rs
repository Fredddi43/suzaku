//! Invisible funscript pool ingestion, atomic co-located sidecar writing (with read-only
//! fallback into `<data_dir>/uploads/<EAGLE_ID>.info/`), sibling video sidecar copying, and
//! one-time legacy `ext = 'funscript'` item absorption.

use std::io;
use std::path::{Path, PathBuf};

use phoenix_core::{ItemId, PhoenixError, Result, now_ms};
use phoenix_db::funscript::{PoolScriptRow, pool_path};
use phoenix_db::layout::require_plain;
use phoenix_media::funscript::{
    self, Funscript, MAIN_AXIS, MAX_FUNSCRIPT_BYTES, normalize, zip_pack,
};

use crate::library::LiveLibrary;

/// Summary of ingesting one or more `.funscript`, folder, or `.zip` paths into `funscript_pool`.
#[derive(Debug, Clone, Default)]
pub struct IngestReport {
    pub scripts_added: usize,
    pub scripts_existing: usize,
    pub skipped: usize,
    pub hashes: Vec<String>,
    pub errors: Vec<String>,
}

/// Returns true when `path` has a `.funscript` extension (case-insensitive).
pub fn is_funscript_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("funscript"))
}

/// Returns true when `path` has a `.zip` extension (case-insensitive).
pub fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

/// Validates, hashes, atomically writes to `<data_dir>/funscripts/pool/<hash>.funscript`,
/// and upserts metadata + 10 Hz speed envelope into `funscript_pool`.
/// Returns `(hash, is_new)`.
pub fn ingest_script_bytes(
    lib: &LiveLibrary,
    file_stem: &str,
    group_key: &str,
    raw_bytes: &[u8],
) -> Result<(String, bool)> {
    let parsed = funscript::parse(raw_bytes)
        .map_err(|e| PhoenixError::InvalidInput(format!("{file_stem}: {e}")))?;
    let digest = phoenix_media::hash::blake3_bytes(raw_bytes);
    let mut hash = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hash, "{b:02x}");
    }
    let dst = pool_path(lib.data_dir(), &hash)
        .ok_or_else(|| PhoenixError::Storage("unsafe funscript pool path".into()))?;
    let existed = dst.is_file();
    if !existed {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
            require_plain(parent)?;
        }
        require_plain(&dst)?;
        phoenix_core::atomic_fs::write(
            &dst,
            raw_bytes,
            phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED,
        )?;
    }

    let (base_stem, axis) = funscript::split_script_axis_stem(file_stem);
    let norm = normalize::parse_name(
        &base_stem,
        parsed.metadata.creator.as_deref(),
        parsed.metadata.title.as_deref(),
    );
    let group_key = if group_key.is_empty() {
        funscript::name_key(&base_stem)
    } else {
        group_key.to_string()
    };
    let duration_ms = parsed.duration_ms();
    let metadata_duration_ms = parsed
        .metadata
        .duration_s
        .map(|s| (s * 1000.0).round().max(0.0) as u64)
        .filter(|&d| d > 0);
    let chapters_json =
        serde_json::to_string(&parsed.metadata.chapters).unwrap_or_else(|_| "[]".into());
    let pauses_json = serde_json::to_string(&parsed.pauses(1_200)).unwrap_or_else(|_| "[]".into());
    let speed_env = parsed.speed_envelope_10hz();
    let now = now_ms();

    let row = PoolScriptRow {
        hash: hash.clone(),
        original_name: base_stem,
        axis,
        group_key,
        creator_norm: norm.creator_norm,
        series_norm: norm.series_norm,
        title_norm: norm.title_norm,
        date_ymd: norm.date_ymd,
        variant_flags: normalize::format_variant_flags(&norm.variant_flags),
        duration_ms,
        metadata_duration_ms,
        action_count: parsed.actions.len() as u64,
        chapters_json,
        pauses_json,
        speed_env,
        matched_item_id: None,
        match_kind: None,
        created_at_ms: now,
        updated_at_ms: now,
    };
    lib.upsert_funscript_pool_row(&row)?;
    Ok((hash, !existed))
}

/// Reads and parses a raw pool script by its 64-char BLAKE3 hex hash.
pub fn read_pool_script(data_dir: &Path, hash: &str) -> Option<(Vec<u8>, Funscript)> {
    let path = pool_path(data_dir, hash)?;
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FUNSCRIPT_BYTES as u64 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let script = funscript::parse(&bytes).ok()?;
    Some((bytes, script))
}

/// Ingests one standalone `.funscript` file from disk into `funscript_pool`.
pub fn ingest_funscript_file(lib: &LiveLibrary, path: &Path) -> Result<(String, bool)> {
    require_plain(path)?;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(PhoenixError::InvalidInput("not a regular file".into()));
    }
    if meta.len() > MAX_FUNSCRIPT_BYTES as u64 {
        return Err(PhoenixError::InvalidInput(
            funscript::FunscriptError::TooLarge.to_string(),
        ));
    }
    let bytes = std::fs::read(path)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("funscript");
    let (base_stem, _) = funscript::split_script_axis_stem(stem);
    let parent_key = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let group_key = format!(
        "{}/{}",
        funscript::name_key(&parent_key),
        funscript::name_key(&base_stem)
    );
    ingest_script_bytes(lib, stem, &group_key, &bytes)
}

/// Ingests all `.funscript` entries from a `.zip` archive into `funscript_pool`.
/// Returns `(ZipInspection, IngestReport)`.
pub fn ingest_zip_file(
    lib: &LiveLibrary,
    path: &Path,
) -> Result<(zip_pack::ZipInspection, IngestReport)> {
    require_plain(path)?;
    let (inspection, extracted) = zip_pack::extract_zip_funscripts(path)?;
    let mut report = IngestReport::default();
    for entry in extracted {
        match ingest_script_bytes(lib, &entry.file_stem, &entry.folder_key, &entry.bytes) {
            Ok((hash, is_new)) => {
                if is_new {
                    report.scripts_added += 1;
                } else {
                    report.scripts_existing += 1;
                }
                report.hashes.push(hash);
            }
            Err(e) => report.errors.push(format!("{}: {e}", entry.relative_path)),
        }
    }
    Ok((inspection, report))
}

/// Walks arbitrary user-supplied files or directories and ingests every `.funscript` and `.zip`
/// script pack into `funscript_pool`.
pub fn ingest_paths(lib: &LiveLibrary, paths: &[PathBuf]) -> IngestReport {
    let mut report = IngestReport::default();
    let mut stack: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    while let Some(path) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            report.skipped += 1;
            continue;
        };
        if meta.is_symlink() {
            report.skipped += 1;
            continue;
        }
        if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.')
                || name.to_ascii_lowercase().ends_with(".library")
                || name.to_ascii_lowercase().ends_with(".info")
            {
                continue;
            }
            if let Ok(rd) = std::fs::read_dir(&path) {
                let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                children.sort_unstable();
                stack.extend(children.into_iter().rev());
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if is_funscript_path(&path) {
            match ingest_funscript_file(lib, &path) {
                Ok((hash, is_new)) => {
                    if is_new {
                        report.scripts_added += 1;
                    } else {
                        report.scripts_existing += 1;
                    }
                    report.hashes.push(hash);
                }
                Err(e) => report.errors.push(format!("{}: {e}", path.display())),
            }
        } else if is_zip_path(&path) {
            match ingest_zip_file(lib, &path) {
                Ok((_insp, sub)) => {
                    report.scripts_added += sub.scripts_added;
                    report.scripts_existing += sub.scripts_existing;
                    report.skipped += sub.skipped;
                    report.hashes.extend(sub.hashes);
                    report.errors.extend(sub.errors);
                }
                Err(e) => report.errors.push(format!("{}: {e}", path.display())),
            }
        } else {
            report.skipped += 1;
        }
    }
    report
}

/// Atomically writes `<video_stem>[.<axis>].funscript` directly inside the video's `.info`
/// directory next to the video file (`images/<EAGLE_ID>.info/` or `uploads/<EAGLE_ID>.info/`).
///
/// If writing into `images/<EAGLE_ID>.info/` fails with `PermissionDenied` or a read-only
/// filesystem while `data_dir` is writable, transparently falls back to
/// `<data_dir>/uploads/<EAGLE_ID>.info/<video_stem>[.<axis>].funscript` and marks uploads present.
pub fn write_sidecar_for_item(
    lib: &LiveLibrary,
    item_id: ItemId,
    axis: &str,
    script_bytes: &[u8],
) -> Result<PathBuf> {
    let (eagle_id, catalog_name): (String, String) = {
        let db = lib.aux();
        db.conn()
            .query_row(
                "SELECT eagle_id, name FROM items WHERE id = ?1",
                [item_id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| PhoenixError::NotFound(format!("item {} not found", item_id.0)))?
    };
    let original = lib.resolve_original_for_item(item_id);
    let video_stem = original
        .as_deref()
        .and_then(Path::file_stem)
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(catalog_name);
    let file_name = if axis == MAIN_AXIS || axis.is_empty() {
        format!("{video_stem}.funscript")
    } else {
        format!("{video_stem}.{axis}.funscript")
    };

    let primary_dir = original
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| lib.uploads_dir().join(format!("{eagle_id}.info")));

    let write_to = |dir: &Path| -> io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        require_plain(dir)?;
        let dst = dir.join(&file_name);
        require_plain(&dst)?;
        phoenix_core::atomic_fs::write(
            &dst,
            script_bytes,
            phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED,
        )?;
        Ok(dst)
    };

    match write_to(&primary_dir) {
        Ok(dst) => {
            if primary_dir.starts_with(lib.uploads_dir()) {
                lib.mark_uploads_present();
            }
            Ok(dst)
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            let fallback_dir = lib.uploads_dir().join(format!("{eagle_id}.info"));
            if fallback_dir == primary_dir {
                return Err(PhoenixError::Io(err));
            }
            let dst = write_to(&fallback_dir)?;
            lib.mark_uploads_present();
            Ok(dst)
        }
        Err(err) => Err(PhoenixError::Io(err)),
    }
}

/// Copies any sibling `<src_stem>[.<axis>].funscript` files sitting next to `source_video` into
/// the newly imported item's `info_dir` under `<stored_stem>[.<axis>].funscript`.
/// Returns the paths of the source `.funscript` files that were consumed as direct sidecars.
pub fn copy_sibling_funscripts_on_import(
    source_video: &Path,
    info_dir: &Path,
    stored_stem: &str,
) -> Vec<PathBuf> {
    let mut consumed = Vec::new();
    let Some(src_dir) = source_video.parent() else {
        return consumed;
    };
    let Some(src_stem) = source_video.file_stem().and_then(|s| s.to_str()) else {
        return consumed;
    };
    let Ok(names) = funscript::sidecar_names(src_dir) else {
        return consumed;
    };
    let stems = vec![src_stem.to_string()];
    let candidates = funscript::sidecar_candidates(&stems, &names, |name| src_dir.join(name));
    for cand in candidates {
        if require_plain(&cand.location).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&cand.location) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FUNSCRIPT_BYTES as u64 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&cand.location) else {
            continue;
        };
        if funscript::parse(&bytes).is_err() {
            continue;
        }
        let dst_name = if cand.axis == MAIN_AXIS {
            format!("{stored_stem}.funscript")
        } else {
            format!("{stored_stem}.{}.funscript", cand.axis)
        };
        let dst = info_dir.join(dst_name);
        if require_plain(&dst).is_ok()
            && phoenix_core::atomic_fs::write(
                &dst,
                &bytes,
                phoenix_core::atomic_fs::WriteOptions::FILE_SYNCED,
            )
            .is_ok()
        {
            consumed.push(cand.location);
        }
    }
    consumed
}

/// One-time safe absorption helper: moves any existing non-trashed visible `items WHERE ext = 'funscript'`
/// rows into `funscript_pool`, rewires any `funscript_links` pointing at them to `LinkTarget::Pool`,
/// and removes the clutter rows from `items`. Returns the number of legacy rows absorbed.
pub fn absorb_legacy_funscript_items(lib: &LiveLibrary) -> usize {
    let legacy_rows: Vec<(ItemId, String)> = {
        let db = lib.aux();
        let Ok(mut stmt) = db.conn().prepare(
            "SELECT id, name FROM items WHERE ext = 'funscript' AND trashed_at_ms IS NULL ORDER BY id ASC",
        ) else {
            return 0;
        };
        stmt.query_map([], |r| Ok((ItemId(r.get(0)?), r.get(1)?)))
            .ok()
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    };
    let mut absorbed = 0usize;
    for (item_id, name) in legacy_rows {
        let Some(path) = lib.resolve_original_for_item(item_id) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&name);
        let Ok((hash, _)) = ingest_script_bytes(lib, stem, "", &bytes) else {
            continue;
        };
        let display = format!("{name}.funscript");
        if lib
            .retire_legacy_funscript_item(item_id, &hash, &display)
            .is_ok()
        {
            absorbed += 1;
        }
    }
    absorbed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    use crate::library::tests::seeded_library;

    const SCRIPT_A: &[u8] =
        br#"{"version":"1.0","actions":[{"at":0,"pos":10},{"at":1000,"pos":90}]}"#;
    const SCRIPT_B: &[u8] =
        br#"{"version":"1.0","actions":[{"at":0,"pos":20},{"at":2000,"pos":80}]}"#;

    #[test]
    fn import_absorbs_funscripts_and_pure_zips_without_creating_items_and_exports_sidecars() {
        let (lib, lib_dir) = seeded_library("fs-import-export");
        let drop_dir = tempfile::tempdir().unwrap();
        let pack_dir = drop_dir.path().join("drop");
        std::fs::create_dir_all(&pack_dir).unwrap();

        // 1. Video + sibling funscript + multi-axis sibling
        std::fs::write(pack_dir.join("scene.mp4"), b"fake-mp4-video-payload").unwrap();
        std::fs::write(pack_dir.join("scene.funscript"), SCRIPT_A).unwrap();
        std::fs::write(pack_dir.join("scene.roll.funscript"), SCRIPT_B).unwrap();

        // 2. Standalone funscript (no sibling video)
        std::fs::write(pack_dir.join("lonely.funscript"), SCRIPT_B).unwrap();

        // 3. Pure funscript .zip pack
        let pure_zip = pack_dir.join("pure_pack.zip");
        {
            let f = std::fs::File::create(&pure_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("zipped.funscript", SimpleFileOptions::default())
                .unwrap();
            w.write_all(SCRIPT_A).unwrap();
            w.start_file("README.md", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"readme").unwrap();
            w.finish().unwrap();
        }

        // 4. Mixed .zip archive (contains a non-doc image -> stays normal import)
        let mixed_zip = pack_dir.join("mixed_archive.zip");
        {
            let f = std::fs::File::create(&mixed_zip).unwrap();
            let mut w = zip::ZipWriter::new(f);
            w.start_file("in_mixed.funscript", SimpleFileOptions::default())
                .unwrap();
            w.write_all(SCRIPT_A).unwrap();
            w.start_file("photo.png", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"pngbytes").unwrap();
            w.finish().unwrap();
        }

        let report = lib.import_files(&[pack_dir], None, |_, _| {});
        assert!(report.failed.is_empty(), "failures: {:?}", report.failed);
        // Only `scene.mp4` and `mixed_archive.zip` become visible library items!
        assert_eq!(report.imported.len(), 2, "imported: {:?}", report.new_files);
        assert!(report.funscripts_ingested >= 4);

        let video_id = report
            .new_files
            .iter()
            .find(|(p, _)| p.file_name().and_then(|n| n.to_str()) == Some("scene.mp4"))
            .map(|(_, id)| *id)
            .expect("scene.mp4 imported");

        // Verify zero `ext = 'funscript'` items were inserted.
        {
            let db = lib.aux();
            let fs_rows: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM items WHERE ext = 'funscript'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fs_rows, 0, ".funscript files must never enter items");
        }

        // Verify sibling funscripts were copied directly into the video's .info dir!
        let video_path = lib.resolve_original_for_item(video_id).unwrap();
        let video_dir = video_path.parent().unwrap();
        assert!(video_dir.join("scene.funscript").is_file());
        assert!(video_dir.join("scene.roll.funscript").is_file());

        // Verify exporting the video also exports companion sidecars under exported stem!
        let export_dir = tempfile::tempdir().unwrap();
        let exp = lib
            .export_files(&[video_id], export_dir.path(), |_, _| {})
            .unwrap();
        assert_eq!(exp.copied, 1);
        assert!(export_dir.path().join("scene.mp4").is_file());
        assert!(export_dir.path().join("scene.funscript").is_file());
        assert!(export_dir.path().join("scene.roll.funscript").is_file());

        let _ = std::fs::remove_dir_all(lib_dir);
    }

    #[test]
    fn legacy_funscript_absorption_migrates_links_and_removes_clutter_row() {
        let (lib, lib_dir) = seeded_library("fs-legacy-absorb");
        let fs_info = lib.uploads_dir().join("LEGFS00000001.info");
        std::fs::create_dir_all(&fs_info).unwrap();
        std::fs::write(fs_info.join("old_script.funscript"), SCRIPT_A).unwrap();
        lib.mark_uploads_present();

        lib.exec_sql_for_test(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
               VALUES (700, 'LEGVID0000001', 'clip', 'mp4', 'video', 1, 1);
             INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
               VALUES (701, 'LEGFS00000001', 'old_script', 'funscript', 'other', 1, 1);",
        );
        lib.set_funscript_target(
            ItemId(700),
            &phoenix_db::funscript::LinkTarget::Library(ItemId(701)),
            "old_script.funscript",
        )
        .unwrap();

        let absorbed = absorb_legacy_funscript_items(&lib);
        assert_eq!(absorbed, 1);

        let link = lib.funscript_link(ItemId(700)).unwrap().unwrap();
        assert!(matches!(
            link.target,
            Some(phoenix_db::funscript::LinkTarget::Pool(_))
        ));

        let remaining: i64 = lib
            .aux()
            .conn()
            .query_row("SELECT COUNT(*) FROM items WHERE id = 701", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);

        let _ = std::fs::remove_dir_all(lib_dir);
    }

    #[cfg(unix)]
    #[test]
    fn read_only_images_info_dir_falls_back_to_uploads_sidecar_and_resolves() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let eagle_root = root.path().join("lib.library");
        let images_info = eagle_root.join("images").join("ROVID00000001.info");
        std::fs::create_dir_all(&images_info).unwrap();
        std::fs::write(eagle_root.join("metadata.json"), br#"{"folders":[]}"#).unwrap();
        std::fs::write(images_info.join("clip.mp4"), b"video").unwrap();

        let db_path = root.path().join("suzaku").join("index.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [eagle_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms)
                     VALUES (1, 'ROVID00000001', 'clip', 'mp4', 'video', 1, 1)",
                    [],
                )
                .unwrap();
        }

        let lib = crate::library::LiveLibrary::open(&db_path).unwrap();
        // Make images/<EAGLE_ID>.info read-only.
        std::fs::set_permissions(&images_info, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Privileged runners (root) bypass 0o555; only assert fallback when write actually fails.
        let can_write_ro = std::fs::write(images_info.join(".probe"), b"x").is_ok();
        let _ = std::fs::remove_file(images_info.join(".probe"));

        let written = write_sidecar_for_item(&lib, ItemId(1), MAIN_AXIS, SCRIPT_A).unwrap();
        if !can_write_ro {
            assert!(
                written.starts_with(lib.uploads_dir()),
                "expected fallback into uploads/, got {}",
                written.display()
            );
            assert!(written.is_file());
            // Verify sidecar discovery finds uploads/<id>.info even though clip.mp4 is in images/<id>.info!
            let dirs = lib.info_dirs_for_item(ItemId(1));
            assert!(dirs.iter().any(|d| d.starts_with(lib.uploads_dir())));
        }

        std::fs::set_permissions(&images_info, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
