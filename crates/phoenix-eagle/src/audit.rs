//! Inspect active originals without hydrating item records or changing library content.
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use phoenix_core::{PhoenixError, Result};
use phoenix_db::{
    PhoenixDb,
    layout::{Layout, require_plain},
};
use rayon::prelude::*;

/// Cap audit hashing parallelism so large library scans never starve the desktop UI or daemon.
const MAX_AUDIT_THREADS: usize = 4;
/// Check the cancellation flag between read chunks on large media files.
const HASH_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    Missing,
    /// Unsafe paths, I/O errors or ambiguous files require a manual check.
    Unverified,
}

/// Read bounded batches so a slow drive never holds a SQLite read transaction
/// for the duration of the filesystem scan. Returns the number checked.
/// A concurrent rename or import may change results between pages.
pub fn audit_originals(layout: &Layout, report: impl FnMut(i64, &str, Problem)) -> Result<usize> {
    let never_cancel = AtomicBool::new(false);
    audit_originals_cancellable(layout, &never_cancel, report)
}

struct AuditRow {
    id: i64,
    eagle_id: String,
    name: String,
    ext: String,
    size: rusqlite::Result<u64>,
    hash: rusqlite::Result<Option<[u8; 32]>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowAudit {
    Ok,
    Problem(Problem),
    Cancelled,
}

/// Like [`audit_originals`], but hashes files in parallel on a private bounded thread pool
/// (≤ 4 threads) and stops promptly between DB pages, between files, and between read chunks
/// on large files whenever `cancel` is raised.
pub fn audit_originals_cancellable(
    layout: &Layout,
    cancel: &AtomicBool,
    mut report: impl FnMut(i64, &str, Problem),
) -> Result<usize> {
    if cancel.load(Ordering::Acquire) {
        return Ok(0);
    }
    require_plain(&layout.data_dir)?;
    if let Some(root) = &layout.library_root {
        require_plain(root)?;
    }
    let db = PhoenixDb::open_reader(&layout.db_path)?;
    let uploads = layout.uploads_dir();
    let images = layout.library_root.as_ref().map(|root| root.join("images"));
    if let Some(root) = &images
        && !plain_dir(root)?
    {
        return Err(PhoenixError::NotFound(
            "library images directory unavailable".into(),
        ));
    }
    let storage = |e: rusqlite::Error| PhoenixError::Storage(format!("audit originals: {e}"));
    let last: Option<i64> = db
        .conn()
        .query_row("SELECT max(id) FROM items", [], |r| r.get(0))
        .map_err(storage)?;
    let Some(last) = last else { return Ok(0) };

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, MAX_AUDIT_THREADS);
    let pool = if threads > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("suzaku-audit-{i}"))
            .build()
            .ok()
    } else {
        None
    };

    let mut start = i64::MIN;
    let mut checked = 0;
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT id, eagle_id, name, ext, size_bytes, blake3_hash FROM items
         WHERE id BETWEEN ?1 AND ?2 AND trashed_at_ms IS NULL ORDER BY id LIMIT 512",
        )
        .map_err(storage)?;

    let inspect_row = |row: &AuditRow| -> RowAudit {
        if cancel.load(Ordering::Acquire) {
            return RowAudit::Cancelled;
        }
        // Invalid evidence is different from a catalog with no stored digest.
        let (Ok(size), Ok(hash)) = (&row.size, &row.hash) else {
            return RowAudit::Problem(Problem::Unverified);
        };
        match inspect_cancellable(
            &uploads,
            images.as_deref(),
            &row.eagle_id,
            &row.ext,
            *size,
            *hash,
            cancel,
        ) {
            Ok(true) => RowAudit::Ok,
            Ok(false) => RowAudit::Problem(Problem::Missing),
            Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Acquire) => {
                RowAudit::Cancelled
            }
            Err(_) => RowAudit::Problem(Problem::Unverified),
        }
    };

    'pages: loop {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let batch = stmt
            .query_map([start, last], |row| {
                Ok(AuditRow {
                    id: row.get(0)?,
                    eagle_id: row.get(1)?,
                    name: row.get(2)?,
                    ext: row.get(3)?,
                    size: row.get(4),
                    hash: row.get(5),
                })
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        let Some(end) = batch.last().map(|r| r.id) else {
            break;
        };

        let outcomes: Vec<RowAudit> = match (&pool, batch.len() > 1) {
            (Some(pool), true) => pool.install(|| batch.par_iter().map(inspect_row).collect()),
            _ => batch.iter().map(inspect_row).collect(),
        };

        for (row, outcome) in batch.iter().zip(outcomes) {
            match outcome {
                RowAudit::Cancelled => break 'pages,
                RowAudit::Ok => checked += 1,
                RowAudit::Problem(problem) => {
                    checked += 1;
                    report(row.id, &row.name, problem);
                }
            }
        }
        if end == last || cancel.load(Ordering::Acquire) {
            break;
        }
        start = end + 1;
    }
    Ok(checked)
}

fn plain_dir(path: &Path) -> io::Result<bool> {
    require_plain(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::other("expected a plain directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn inspect_cancellable(
    uploads: &Path,
    images: Option<&Path>,
    id: &str,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
    cancel: &AtomicBool,
) -> io::Result<bool> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "audit cancelled",
        ));
    }
    if matches!(id, "" | "." | "..") || id.contains(['/', '\\', ':', '\0']) {
        return Err(io::Error::other("invalid item id"));
    }
    let leaf = format!("{id}.info");
    let own = uploads.join(&leaf);
    if plain_dir(uploads)? && plain_dir(&own)? {
        return Ok(inspect_dir_cancellable(&own, false, ext, size, hash, cancel)?.is_some());
    }
    let Some(root) = images else { return Ok(false) };
    Ok(inspect_dir_cancellable(&root.join(leaf), true, ext, size, hash, cancel)?.is_some())
}

/// Return the very same filename validated by DefaultEagleExporter.
/// Applying a second sanitizer can turn ".metadata.json" into the catalog itself.
pub fn export_payload_name(name: &str, ext: &str) -> Result<String> {
    crate::asset_name::payload_name(&crate::asset_name::safe_file_stem(name), ext)
}

pub fn preview(stem: &str) -> bool {
    stem.to_ascii_lowercase().ends_with("_thumbnail")
}

/// Desktop imports keep longer suffixes in the name and store an empty extension.
pub const MAX_IMPORT_EXT_BYTES: usize = 8;

pub fn same_extension(file: &Path, ext: &str) -> bool {
    let ext = ext.trim_start_matches('.');
    let actual = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    actual.eq_ignore_ascii_case(ext)
        || (["jpeg", "jpg"]
            .iter()
            .any(|e| actual.eq_ignore_ascii_case(e))
            && ["jpeg", "jpg"].iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

fn hash_file_cancellable(
    path: &Path,
    expected_len: u64,
    cancel: &AtomicBool,
) -> io::Result<Option<[u8; 32]>> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "audit cancelled",
            ));
        }
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total = total.saturating_add(read as u64);
        hasher.update(&buf[..read]);
    }
    if total != expected_len {
        return Ok(None);
    }
    Ok(Some(*hasher.finalize().as_bytes()))
}

// A catalog rename never renames the disk file. In particular a display name
// ending in "_thumbnail" isn't proof that a sidecar is the original.
pub fn inspect_dir(
    dir: &Path,
    eagle: bool,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
) -> io::Result<Option<PathBuf>> {
    inspect_dir_cancellable(dir, eagle, ext, size, hash, &AtomicBool::new(false))
}

/// Like [`inspect_dir`], but checks `cancel` between directory entries and between read chunks
/// while hashing, returning `io::ErrorKind::Interrupted` immediately if cancelled.
pub fn inspect_dir_cancellable(
    dir: &Path,
    eagle: bool,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
    cancel: &AtomicBool,
) -> io::Result<Option<PathBuf>> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "audit cancelled",
        ));
    }
    if !plain_dir(dir)? {
        return Ok(None);
    }
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        if cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "audit cancelled",
            ));
        }
        let entry = entry?;
        let file = entry.path();
        require_plain(&file)?;
        let metadata = fs::symlink_metadata(&file)?;
        let Some(name) = file.file_name().and_then(|s| s.to_str()) else {
            return Err(io::Error::other("Unrecognized file name."));
        };
        if !metadata.is_file() {
            return Err(io::Error::other("Unexpected item directory entry."));
        }
        if name.eq_ignore_ascii_case(".DS_Store")
            || name.starts_with("._")
            || (eagle && name.eq_ignore_ascii_case("metadata.json"))
            || (!ext.eq_ignore_ascii_case("funscript")
                && file
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("funscript")))
        {
            continue;
        }
        let stem = file.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        let sidecar = preview(stem);
        // A long suffix is part of the imported filename, even after a catalog
        // rename. Only accept that convention if we can verify the bytes below.
        let suffix = file.extension().unwrap_or_default();
        let full_name = ext.is_empty() && hash.is_some() && suffix.len() > MAX_IMPORT_EXT_BYTES;
        if (!full_name && !same_extension(&file, ext)) || (size > 0 && metadata.len() != size) {
            if sidecar {
                continue;
            }
            return Err(io::Error::other("Original extension or size differs."));
        }
        if let Some(expected) = hash {
            let actual = hash_file_cancellable(&file, metadata.len(), cancel)?;
            if actual != Some(expected) {
                if sidecar {
                    continue;
                }
                return Err(io::Error::other("Original content differs."));
            }
        } else if sidecar {
            return Err(io::Error::other("Cannot distinguish original and preview."));
        }
        if found.is_some() || metadata.len() == 0 {
            return Err(io::Error::other("Unverified original."));
        }
        found = Some(file);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_every_page_and_skips_trash() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        db.conn()
            .execute_batch(
                "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<514)
             INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms,trashed_at_ms)
             SELECT i*2, 'E'||i, 'item', 'jpg', 'image', 0, 0, CASE WHEN i=3 THEN 1 END FROM ids;",
            )
            .unwrap();
        let mut ids = Vec::new();
        let checked = audit_originals(&layout, |id, _, issue| {
            assert_eq!(issue, Problem::Missing);
            ids.push(id);
        })
        .unwrap();
        assert_eq!(checked, 513);
        assert_eq!(
            ids,
            (1..=514)
                .filter(|i| *i != 3)
                .map(|i| i * 2)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn audit_checks_disk_identity_after_renames_and_distinguishes_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        let layout = Layout::legacy(&dir.path().join("fixture.db"), Some(root.clone()));
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        db.conn()
            .execute_batch(
                "
        INSERT INTO items(id,eagle_id,name,ext,kind,size_bytes,created_at_ms,modified_at_ms) VALUES
        (1,'A','shot_thumbnail','jpg','image',100,0,0),
        (2,'B','portrait','jpg','image',4,0,0),
        (3,'C','metadata','json','other',4,0,0),
        (4,'D','metadata','json','other',4,0,0),
        (5,'E','shot_thumbnail','jpg','image',4,0,0),
        (6,'F','one','jpg','image',4,0,0);",
            )
            .unwrap();
        let hash = *blake3::hash(b"data").as_bytes();
        db.conn()
            .execute(
                "UPDATE items SET blake3_hash=?1 WHERE id=2",
                [hash.as_slice()],
            )
            .unwrap();
        for (id, file) in [
            ("A", "shot_thumbnail.jpg"),
            ("B", "shot_thumbnail.jpg"),
            ("C", "metadata.json"),
            ("D", "metadata.json"),
            ("E", "shot_THUMBNAIL.jpg"),
            ("F", "one.jpg"),
            ("F", "two.jpg"),
        ] {
            let base = if id == "D" {
                root.join("images")
            } else {
                layout.uploads_dir()
            };
            let info = base.join(format!("{id}.info"));
            fs::create_dir_all(&info).unwrap();
            fs::write(info.join(file), b"data").unwrap();
        }
        let mut issues = Vec::new();
        assert_eq!(
            audit_originals(&layout, |id, _, p| issues.push((id, p))).unwrap(),
            6
        );
        assert_eq!(
            issues,
            [
                (1, Problem::Missing),
                (4, Problem::Missing),
                (5, Problem::Unverified),
                (6, Problem::Unverified)
            ]
        );
        let own = layout.uploads_dir().join("B.info");
        assert!(inspect_dir(&own, false, "jpg", 4, None).is_err());
        assert!(
            inspect_dir(&own, false, "jpg", 4, Some([0; 32]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn audit_accepts_full_names_only_with_matching_evidence_and_counts_invalid_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        let hash = *blake3::hash(b"data").as_bytes();
        for (id, name, ext, size, digest) in [
            (1, "ordinary", "jpg", 4, None),
            (2, "invalid", "jpg", -1, Some(hash)),
            (3, "sample.safetensors", "", 4, Some(hash)),
            (4, "changed.safetensors", "", 4, Some(hash)),
            (5, "unknown.safetensors", "", 4, None),
            (6, "wrong.safetensors", "", 5, Some(hash)),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO items(id,eagle_id,name,ext,kind,size_bytes,blake3_hash,
                        created_at_ms,modified_at_ms) VALUES (?1,?2,?3,?4,'other',?5,?6,0,0)",
                    rusqlite::params![id, format!("E{id}"), name, ext, size, digest],
                )
                .unwrap();
            let info = layout.uploads_dir().join(format!("E{id}.info"));
            fs::create_dir_all(&info).unwrap();
            let file = export_payload_name(name, ext).unwrap();
            fs::write(info.join(file), if id == 4 { b"fake" } else { b"data" }).unwrap();
        }
        let mut issues = Vec::new();
        let checked = audit_originals(&layout, |id, _, p| issues.push((id, p))).unwrap();
        assert_eq!(checked, 6);
        assert_eq!(issues, [2, 4, 5, 6].map(|id| (id, Problem::Unverified)));
    }

    #[test]
    fn ordinary_files_with_contradictory_evidence_are_unverified() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        let hash = *blake3::hash(b"data").as_bytes();
        for (id, size, digest) in [
            (1, 100, None),
            (2, 4, Some(hash.as_slice())),
            (3, 4, Some(&hash[..3])),
            (4, 4, None),
            (5, 100, Some(hash.as_slice())),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO items(id,eagle_id,name,ext,kind,size_bytes,blake3_hash,
                        created_at_ms,modified_at_ms) VALUES (?1,?2,'old','jpg','image',?3,?4,0,0)",
                    rusqlite::params![id, format!("E{id}"), size, digest],
                )
                .unwrap();
            let info = layout.uploads_dir().join(format!("E{id}.info"));
            fs::create_dir_all(&info).unwrap();
            fs::write(
                info.join("other.jpg"),
                if id == 2 { b"fake" } else { b"data" },
            )
            .unwrap();
        }
        let mut issues = Vec::new();
        audit_originals(&layout, |id, _, p| issues.push((id, p))).unwrap();
        assert_eq!(issues, [1, 2, 3, 5].map(|id| (id, Problem::Unverified)));
    }

    #[test]
    fn reader_creates_shared_lease_without_changing_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        drop(PhoenixDb::open(&layout.db_path).unwrap());
        let lock = dir.path().join("fixture.db.open.lock");
        fs::remove_file(&lock).unwrap();
        let before = fs::read(&layout.db_path).unwrap();
        assert_eq!(
            audit_originals(&layout, |_, _, _| unreachable!()).unwrap(),
            0
        );
        assert!(lock.is_file());
        assert_eq!(fs::read(&layout.db_path).unwrap(), before);
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        assert!(audit_originals(&layout, |_, _, _| unreachable!()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_read_only_directory_without_a_lease() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        drop(PhoenixDb::open(&layout.db_path).unwrap());
        fs::remove_file(dir.path().join("fixture.db.open.lock")).unwrap();
        let original = fs::metadata(dir.path()).unwrap().permissions();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        // Root can override mode bits. An unavailable lease is tested separately above.
        let writable = fs::File::create(dir.path().join("probe")).is_ok();
        let result = audit_originals(&layout, |_, _, _| unreachable!());
        fs::set_permissions(dir.path(), original).unwrap();
        if !writable {
            assert!(result.is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_directories_and_escaping_ids() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("sample.png"), b"outside").unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join("A.info")).unwrap();
        for id in ["A", "../escape", "C:\\outside"] {
            assert!(
                inspect_cancellable(
                    dir.path(),
                    None,
                    id,
                    "png",
                    7,
                    None,
                    &AtomicBool::new(false)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn parallel_audit_preserves_order_and_honors_prompt_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::legacy(&dir.path().join("fixture.db"), None);
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        let payload = vec![0x5Au8; 64 * 1024];
        let hash = *blake3::hash(&payload).as_bytes();
        // Seed 24 items: even IDs present with valid hash, odd IDs missing or tampered.
        for id in 1..=24i64 {
            let eid = format!("P{id:03}");
            db.conn()
                .execute(
                    "INSERT INTO items(id,eagle_id,name,ext,kind,size_bytes,blake3_hash,created_at_ms,modified_at_ms)
                     VALUES (?1,?2,?3,'bin','other',?4,?5,0,0)",
                    rusqlite::params![id, eid, format!("item-{id}"), payload.len() as i64, hash.as_slice()],
                )
                .unwrap();
            let info = layout.uploads_dir().join(format!("{eid}.info"));
            if id % 2 == 0 {
                fs::create_dir_all(&info).unwrap();
                fs::write(info.join("data.bin"), &payload).unwrap();
            } else if id % 4 == 3 {
                fs::create_dir_all(&info).unwrap();
                let mut tampered = payload.clone();
                tampered[0] ^= 0xFF;
                fs::write(info.join("data.bin"), &tampered).unwrap();
            }
        }

        // Full parallel audit reports every problem in deterministic ascending ID order.
        let mut issues = Vec::new();
        let checked = audit_originals_cancellable(&layout, &AtomicBool::new(false), |id, _, p| {
            issues.push((id, p));
        })
        .unwrap();
        assert_eq!(checked, 24);
        let expected: Vec<(i64, Problem)> = (1..=24)
            .filter(|id| id % 2 == 1)
            .map(|id| {
                (
                    id,
                    if id % 4 == 3 {
                        Problem::Unverified
                    } else {
                        Problem::Missing
                    },
                )
            })
            .collect();
        assert_eq!(issues, expected);

        // Pre-raised cancel flag stops immediately with 0 items checked.
        let cancelled = AtomicBool::new(true);
        let mut reported = 0usize;
        let checked_cancelled = audit_originals_cancellable(&layout, &cancelled, |_, _, _| {
            reported += 1;
        })
        .unwrap();
        assert_eq!((checked_cancelled, reported), (0, 0));

        // Mid-file chunk hashing stops immediately with ErrorKind::Interrupted when cancelled.
        let large_dir = dir.path().join("large.info");
        fs::create_dir_all(&large_dir).unwrap();
        let large_file = large_dir.join("big.bin");
        fs::write(&large_file, vec![0xABu8; HASH_CHUNK_BYTES * 3]).unwrap();
        let err = inspect_dir_cancellable(
            &large_dir,
            false,
            "bin",
            (HASH_CHUNK_BYTES * 3) as u64,
            Some([0u8; 32]),
            &cancelled,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }
}
