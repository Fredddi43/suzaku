//! Streaming parallel scanner over `images/<ID>.info/` directories for 1.5M+ Eagle items.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use phoenix_core::{PhoenixError, Result};
use rayon::prelude::*;

use crate::parser::{EagleItemMetadata, parse_item_metadata_bytes};

/// Read buffer for NDJSON cache streaming: 1 MiB keeps syscalls rare while the resident
/// set stays tiny next to a 1.5M-line cache file.
const NDJSON_CACHE_BUFFER_BYTES: usize = 1024 * 1024;

/// Maximum bytes read from a single item `metadata.json` file (16 MiB).
const MAX_METADATA_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum bytes buffered for a single line of an Eagle NDJSON cache file (16 MiB).
const MAX_NDJSON_LINE_BYTES: u64 = 16 * 1024 * 1024;

/// Emit progress callbacks every N scanned directories during parallel scans (plus once at end).
const PROGRESS_CALLBACK_STRIDE: u64 = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdoptProgress {
    pub scanned_dirs: u64,
    pub parsed_items: u64,
    pub skipped_items: u64,
}

/// A single resolvable Eagle item: its `.info` directory plus the paths of its
/// `metadata.json`, original media file (if present), and `*_thumbnail.*` sidecar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedEagleItem {
    pub info_dir: PathBuf,
    pub metadata_path: PathBuf,
    pub asset_path: Option<PathBuf>,
    pub thumbnail_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct EagleScanner {
    pub library_root: PathBuf,
}

impl EagleScanner {
    pub fn new(library_root: impl Into<PathBuf>) -> Self {
        Self {
            library_root: library_root.into(),
        }
    }

    pub fn images_dir(&self) -> PathBuf {
        self.library_root.join("images")
    }

    /// Streams the entries of `images/` and returns every subdirectory whose
    /// name ends in `.info`. Individual unreadable entries are skipped rather
    /// than aborting the scan; only a missing `images/` directory is an error.
    pub fn scan_info_dirs(&self) -> Result<Vec<PathBuf>> {
        let images = self.images_dir();
        if !images.is_dir() {
            return Err(PhoenixError::NotFound(format!(
                "Eagle images directory not found: {}",
                images.display()
            )));
        }
        let mut dirs = Vec::new();
        for entry in std::fs::read_dir(&images)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "info")
                && (ft.is_dir() || (ft.is_symlink() && path.is_dir()))
            {
                dirs.push(path);
            }
        }
        dirs.sort();
        Ok(dirs)
    }

    /// Inspects one `.info` directory: parses its `metadata.json`, then resolves
    /// the original media asset and optional thumbnail using the metadata's
    /// `name`/`ext` as exact-match hints. Corrupt, oversized, or missing
    /// `metadata.json` surfaces as an error here; `scan_parallel` demotes such
    /// failures into `skipped_items`.
    fn inspect_info_dir(info_dir: &Path) -> Result<ScannedEagleItem> {
        let metadata_path = info_dir.join("metadata.json");
        // Stat before opening so a FIFO/named pipe or directory at `metadata.json` cannot block
        // `File::open` indefinitely.
        let pre_meta = match std::fs::metadata(&metadata_path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(PhoenixError::NotFound(format!(
                    "metadata.json missing in {}",
                    info_dir.display()
                )));
            }
            Err(err) => return Err(PhoenixError::Io(err)),
        };
        if !pre_meta.is_file() {
            return Err(PhoenixError::NotFound(format!(
                "metadata.json is not a regular file in {}",
                info_dir.display()
            )));
        }
        if pre_meta.len() > MAX_METADATA_JSON_BYTES {
            return Err(PhoenixError::InvalidInput(format!(
                "metadata.json in {} exceeds {MAX_METADATA_JSON_BYTES} bytes",
                info_dir.display()
            )));
        }
        let file = match File::open(&metadata_path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(PhoenixError::NotFound(format!(
                    "metadata.json missing in {}",
                    info_dir.display()
                )));
            }
            Err(err) => return Err(PhoenixError::Io(err)),
        };
        if let Ok(meta) = file.metadata() {
            if !meta.is_file() {
                return Err(PhoenixError::NotFound(format!(
                    "metadata.json is not a regular file in {}",
                    info_dir.display()
                )));
            }
            if meta.len() > MAX_METADATA_JSON_BYTES {
                return Err(PhoenixError::InvalidInput(format!(
                    "metadata.json in {} exceeds {MAX_METADATA_JSON_BYTES} bytes",
                    info_dir.display()
                )));
            }
        }
        let mut bytes = Vec::new();
        file.take(MAX_METADATA_JSON_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_METADATA_JSON_BYTES {
            return Err(PhoenixError::InvalidInput(format!(
                "metadata.json in {} exceeds {MAX_METADATA_JSON_BYTES} bytes",
                info_dir.display()
            )));
        }
        let parsed = parse_item_metadata_bytes(&bytes)?;
        resolve_info_dir(info_dir, Some(&parsed.name), Some(&parsed.ext))
    }

    /// Scans every `.info` directory in parallel, reporting throttled progress
    /// snapshots (and a guaranteed authoritative final snapshot after all workers finish)
    /// without holding a mutex across worker threads. Directories whose `metadata.json` is
    /// missing, non-regular, oversized, or corrupt are counted in `skipped_items` and never
    /// abort the scan.
    pub fn scan_parallel<F>(&self, on_progress: F) -> Result<(Vec<ScannedEagleItem>, AdoptProgress)>
    where
        F: Fn(&AdoptProgress) + Sync,
    {
        let dirs = self.scan_info_dirs()?;
        if dirs.is_empty() {
            return Ok((Vec::new(), AdoptProgress::default()));
        }
        let total = dirs.len() as u64;
        let scanned_dirs = AtomicU64::new(0);
        let parsed_items = AtomicU64::new(0);
        let skipped_items = AtomicU64::new(0);

        let items: Vec<ScannedEagleItem> = dirs
            .par_iter()
            .filter_map(|dir| {
                let inspected = Self::inspect_info_dir(dir);
                let result = match inspected {
                    Ok(item) => {
                        parsed_items.fetch_add(1, Ordering::Relaxed);
                        Some(item)
                    }
                    Err(_) => {
                        skipped_items.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                };
                let scanned = scanned_dirs.fetch_add(1, Ordering::Relaxed) + 1;
                // Only emit intermediate snapshots from worker threads; the final authoritative
                // snapshot is always emitted once after `collect()` so exact multiples of
                // `PROGRESS_CALLBACK_STRIDE` never race out of order.
                if scanned < total && scanned.is_multiple_of(PROGRESS_CALLBACK_STRIDE) {
                    let snapshot = AdoptProgress {
                        scanned_dirs: scanned,
                        parsed_items: parsed_items.load(Ordering::Relaxed),
                        skipped_items: skipped_items.load(Ordering::Relaxed),
                    };
                    on_progress(&snapshot);
                }
                result
            })
            .collect();

        let final_progress = AdoptProgress {
            scanned_dirs: scanned_dirs.load(Ordering::Relaxed),
            parsed_items: parsed_items.load(Ordering::Relaxed),
            skipped_items: skipped_items.load(Ordering::Relaxed),
        };
        on_progress(&final_progress);
        Ok((items, final_progress))
    }

    pub fn root_metadata_path(&self) -> PathBuf {
        self.library_root.join("metadata.json")
    }

    /// Streams an Eagle NDJSON library cache (one item `metadata.json` object per line, as
    /// written by Eagle to `%APPDATA%/Eagle/library-caches/<hash>.txt`) through `on_item`.
    ///
    /// Strictly read-only: the file is opened with [`std::fs::File::open`] and nothing is ever
    /// written back to it or to the library. A 1 MiB [`BufReader`] and one reused line buffer
    /// (capped at 16 MiB per line) keep memory flat regardless of file size. Blank/whitespace-only
    /// lines are skipped, and malformed or oversized lines are counted in `skipped_items` instead
    /// of aborting the whole stream, so one bad record never costs the other 1.5M items.
    ///
    /// `scanned_dirs` counts the non-blank lines seen (one per candidate item), mirroring the
    /// per-directory counter of [`EagleScanner::scan_parallel`]; `parsed_items` counts the lines
    /// handed to `on_item`, and `skipped_items` the unparseable ones.
    ///
    /// The first `on_item` error aborts the stream and is returned unchanged.
    pub fn stream_ndjson_cache<F>(cache_path: &Path, mut on_item: F) -> Result<AdoptProgress>
    where
        F: FnMut(EagleItemMetadata) -> Result<()>,
    {
        let file = File::open(cache_path)?;
        let mut reader = BufReader::with_capacity(NDJSON_CACHE_BUFFER_BYTES, file);
        let mut progress = AdoptProgress::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_NDJSON_LINE_BYTES + 1)
                .read_until(b'\n', &mut line)?;
            if read == 0 {
                break;
            }
            if line.len() as u64 > MAX_NDJSON_LINE_BYTES && !line.ends_with(b"\n") {
                // Discard the remainder of this oversized line without unbounded buffering.
                discard_until_newline(&mut reader)?;
                progress.scanned_dirs += 1;
                progress.skipped_items += 1;
                continue;
            }
            let trimmed = trim_ascii_whitespace(&line);
            if trimmed.is_empty() {
                continue;
            }
            progress.scanned_dirs += 1;
            match parse_item_metadata_bytes(trimmed) {
                Ok(meta) => {
                    progress.parsed_items += 1;
                    on_item(meta)?;
                }
                Err(_) => progress.skipped_items += 1,
            }
        }
        Ok(progress)
    }

    pub fn is_valid_library(path: &Path) -> bool {
        path.join("metadata.json").is_file() && path.join("images").is_dir()
    }
}

/// Resolves the files inside a single Eagle `<ID>.info` directory.
///
/// - `metadata_path` is `metadata.json`, which must exist (`NotFound` otherwise).
/// - `asset_path` is the original media file: the exact `{name}.{ext}` match
///   among the direct children of `info_dir` (excluding `metadata.json`, but
///   including legitimately `*_thumbnail`-named originals) when
///   `expected_name`/`expected_ext` are given, otherwise the single file that
///   is neither `metadata.json` nor a `*_thumbnail.*` sidecar. Ambiguous or
///   absent candidates yield `None`, never an error.
/// - `thumbnail_path` is the optional Eagle `*_thumbnail.*` sidecar: the sidecar
///   derived from the resolved asset's stem (`<asset stem>_thumbnail.<ext>`),
///   falling back to the first thumbnail-like file when no asset resolved.
pub fn resolve_info_dir(
    info_dir: &Path,
    expected_name: Option<&str>,
    expected_ext: Option<&str>,
) -> Result<ScannedEagleItem> {
    let metadata_path = info_dir.join("metadata.json");
    if !metadata_path.is_file() {
        return Err(PhoenixError::NotFound(format!(
            "metadata.json not found in {}",
            info_dir.display()
        )));
    }

    let files = list_files(info_dir)?;
    // Exact-name matching runs over every direct child except `metadata.json`:
    // an original may legitimately end in `_thumbnail` (e.g. `shot_thumbnail.png`)
    // where Eagle then also stores a `shot_thumbnail_thumbnail.*` sidecar. The
    // thumbnail exclusion applies only to the fallback and to `thumbnail_path`.
    let non_metadata: Vec<&PathBuf> = files
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !is_metadata_file(name)
        })
        .collect();

    // Match hints only against already-enumerated direct children, never
    // against a path constructed from `name`/`ext` (which could traverse out
    // of the directory or select metadata.json itself).
    let mut asset_path = None;
    if let (Some(name), Some(ext)) = (expected_name, expected_ext) {
        let wanted = if ext.is_empty() {
            name.to_owned()
        } else {
            format!("{name}.{ext}")
        };
        if let Some(exact) = non_metadata
            .iter()
            .copied()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(wanted.as_str()))
        {
            asset_path = Some((*exact).clone());
        }
    }
    let expect_funscript = expected_ext.is_some_and(|e| e.eq_ignore_ascii_case("funscript"));
    if asset_path.is_none() {
        let alternatives: Vec<&PathBuf> = non_metadata
            .iter()
            .copied()
            .filter(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                !is_thumbnail_file(name) && (expect_funscript || !is_funscript_file(name))
            })
            .collect();
        if alternatives.len() == 1 {
            asset_path = Some(alternatives[0].clone());
        }
    }

    let thumbnail_path = match &asset_path {
        Some(asset) => asset
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|stem| format!("{stem}_thumbnail"))
            .and_then(|sidecar_stem| {
                files.iter().find(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.rsplit_once('.')
                            .is_some_and(|(stem, _ext)| stem == sidecar_stem)
                    })
                })
            })
            .cloned(),
        // Only when no asset resolved is any thumbnail-like file a candidate;
        // otherwise the resolved asset itself could satisfy the predicate.
        None => files
            .iter()
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(is_thumbnail_file)
            })
            .cloned(),
    };

    Ok(ScannedEagleItem {
        info_dir: info_dir.to_path_buf(),
        metadata_path,
        asset_path,
        thumbnail_path,
    })
}

fn discard_until_newline<R: BufRead>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = buf.len();
        reader.consume(len);
    }
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

/// Lists the regular files of `dir`, sorted for deterministic resolution.
/// Individual unreadable entries are skipped.
fn list_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_file() || (ft.is_symlink() && path.is_file()) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn is_metadata_file(name: &str) -> bool {
    name == "metadata.json"
}

fn is_thumbnail_file(name: &str) -> bool {
    !is_funscript_file(name)
        && name
            .rsplit_once('.')
            .is_some_and(|(stem, _ext)| stem.ends_with("_thumbnail"))
}

fn is_funscript_file(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("funscript"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::tempdir;

    const VALID_META: &str =
        r#"{"id":"L9ABC","name":"猫ちゃん","size":1024,"btime":1,"mtime":2,"ext":"png"}"#;

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn info_dir_names(dirs: &[PathBuf]) -> Vec<String> {
        dirs.iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn scan_info_dirs_lists_only_info_subdirs_and_skips_strays() {
        let root = tempdir().unwrap();
        write_file(
            root.path(),
            "images/item1.info/metadata.json",
            VALID_META.as_bytes(),
        );
        write_file(
            root.path(),
            "images/アイテム.info/metadata.json",
            VALID_META.as_bytes(),
        );
        fs::create_dir_all(root.path().join("images/not_info_folder")).unwrap();
        write_file(root.path(), "images/stray.txt", b"stray");
        write_file(root.path(), "images/plain.info", b"file-not-a-dir");

        let scanner = EagleScanner::new(root.path());
        let dirs = scanner.scan_info_dirs().unwrap();
        assert_eq!(info_dir_names(&dirs), vec!["item1.info", "アイテム.info"]);
    }

    #[test]
    fn scan_info_dirs_errors_when_images_missing() {
        let root = tempdir().unwrap();
        let scanner = EagleScanner::new(root.path());
        assert!(matches!(
            scanner.scan_info_dirs(),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn resolve_info_dir_finds_asset_and_thumbnail() {
        let root = tempdir().unwrap();
        let info = root.path().join("L9ABC.info");
        write_file(
            root.path(),
            "L9ABC.info/metadata.json",
            VALID_META.as_bytes(),
        );
        let asset = write_file(root.path(), "L9ABC.info/猫ちゃん.png", b"png");
        let thumb = write_file(root.path(), "L9ABC.info/猫ちゃん_thumbnail.jpg", b"thumb");

        let resolved = resolve_info_dir(&info, Some("猫ちゃん"), Some("png")).unwrap();
        assert_eq!(resolved.metadata_path, info.join("metadata.json"));
        assert_eq!(resolved.asset_path, Some(asset));
        assert_eq!(resolved.thumbnail_path, Some(thumb));
    }

    #[test]
    fn resolve_info_dir_falls_back_to_single_media_file() {
        let root = tempdir().unwrap();
        let info = root.path().join("A1.info");
        write_file(root.path(), "A1.info/metadata.json", VALID_META.as_bytes());
        let asset = write_file(root.path(), "A1.info/作品 2019.png", b"png");

        let resolved = resolve_info_dir(&info, None, None).unwrap();
        assert_eq!(resolved.asset_path, Some(asset));
        assert_eq!(resolved.thumbnail_path, None);
    }

    #[test]
    fn resolve_info_dir_excludes_metadata_and_thumbs_from_asset() {
        let root = tempdir().unwrap();
        let info = root.path().join("B2.info");
        write_file(root.path(), "B2.info/metadata.json", VALID_META.as_bytes());
        let thumb = write_file(root.path(), "B2.info/猫ちゃん_thumbnail.png", b"t");

        // Wrong expected ext -> no exact match, and the only remaining file is
        // the thumbnail, so the ambiguous/absent asset resolves to None.
        let resolved = resolve_info_dir(&info, Some("猫ちゃん"), Some("jpg")).unwrap();
        assert_eq!(resolved.asset_path, None);
        assert_eq!(resolved.thumbnail_path, Some(thumb));
    }

    #[test]
    fn resolve_info_dir_errors_when_metadata_missing() {
        let root = tempdir().unwrap();
        let info = root.path().join("C3.info");
        fs::create_dir_all(&info).unwrap();
        write_file(root.path(), "C3.info/only-asset.png", b"png");

        assert!(matches!(
            resolve_info_dir(&info, None, None),
            Err(PhoenixError::NotFound(_))
        ));
    }

    #[test]
    fn resolve_info_dir_rejects_escaping_and_reserved_hints() {
        let root = tempdir().unwrap();
        let info = root.path().join("A.info");
        write_file(root.path(), "A.info/metadata.json", VALID_META.as_bytes());
        let real = write_file(root.path(), "A.info/real.png", b"png");
        // A sibling asset that a traversal-style hint must never reach.
        write_file(root.path(), "B.info/cover.png", b"sneaky");

        // `../` hint: resolved only among A.info's own eligible files.
        let resolved = resolve_info_dir(&info, Some("../B.info/cover"), Some("png")).unwrap();
        assert_eq!(resolved.asset_path, Some(real.clone()));

        // Reserved hint: metadata.json itself must never become the asset.
        let resolved = resolve_info_dir(&info, Some("metadata"), Some("json")).unwrap();
        assert_eq!(resolved.asset_path, Some(real));
    }

    #[test]
    fn resolve_info_dir_exact_hint_keeps_thumbnail_named_original() {
        let root = tempdir().unwrap();
        let info = root.path().join("D4.info");
        write_file(root.path(), "D4.info/metadata.json", VALID_META.as_bytes());
        let original = write_file(root.path(), "D4.info/x_thumbnail.png", b"png");
        let sidecar = write_file(root.path(), "D4.info/x_thumbnail_thumbnail.jpg", b"t");

        // The original's stem ends in `_thumbnail`; the exact hint must still
        // select it, while `thumbnail_path` picks the Eagle sidecar.
        let resolved = resolve_info_dir(&info, Some("x_thumbnail"), Some("png")).unwrap();
        assert_eq!(resolved.asset_path, Some(original));
        assert_eq!(resolved.thumbnail_path, Some(sidecar));
    }

    #[test]
    fn resolve_info_dir_never_uses_asset_as_its_own_thumbnail() {
        let root = tempdir().unwrap();
        let info = root.path().join("E5.info");
        write_file(root.path(), "E5.info/metadata.json", VALID_META.as_bytes());
        let original = write_file(root.path(), "E5.info/x_thumbnail.png", b"png");

        // Exact hint resolves the original; with no sidecar present the
        // thumbnail must stay None rather than echoing the asset.
        let resolved = resolve_info_dir(&info, Some("x_thumbnail"), Some("png")).unwrap();
        assert_eq!(resolved.asset_path, Some(original));
        assert_eq!(resolved.thumbnail_path, None);
    }

    #[test]
    fn scan_parallel_counts_parsed_and_skipped() {
        let root = tempdir().unwrap();
        // Two healthy items: one with asset + thumbnail, one metadata-only.
        write_file(
            root.path(),
            "images/ok1.info/metadata.json",
            VALID_META.as_bytes(),
        );
        write_file(root.path(), "images/ok1.info/猫ちゃん.png", b"png");
        write_file(root.path(), "images/ok1.info/猫ちゃん_thumbnail.jpg", b"t");
        write_file(
            root.path(),
            "images/ok2.info/metadata.json",
            VALID_META.as_bytes(),
        );
        // Skipped: missing metadata.json and corrupt JSON.
        fs::create_dir_all(root.path().join("images/bad1.info")).unwrap();
        write_file(root.path(), "images/bad2.info/metadata.json", b"corrupt{");
        // Stray entries in images/ that the scanner must ignore.
        write_file(root.path(), "images/metadata.json", b"root");
        fs::create_dir_all(root.path().join("images/other_folder")).unwrap();

        let scanner = EagleScanner::new(root.path());
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let (items, progress) = scanner
            .scan_parallel(|_p| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })
            .expect("scan should succeed");

        assert_eq!(progress.scanned_dirs, 4);
        assert_eq!(progress.parsed_items, 2);
        assert_eq!(progress.skipped_items, 2);
        assert_eq!(items.len(), 2);
        assert!(
            calls.load(std::sync::atomic::Ordering::Relaxed) >= 1,
            "throttled progress must emit at least the final snapshot"
        );

        let ok1 = items
            .iter()
            .find(|i| i.info_dir.file_name().unwrap() == "ok1.info")
            .unwrap();
        assert_eq!(ok1.asset_path, Some(ok1.info_dir.join("猫ちゃん.png")));
        assert_eq!(
            ok1.thumbnail_path,
            Some(ok1.info_dir.join("猫ちゃん_thumbnail.jpg"))
        );
        assert!(ok1.metadata_path.is_file());

        let ok2 = items
            .iter()
            .find(|i| i.info_dir.file_name().unwrap() == "ok2.info")
            .unwrap();
        assert_eq!(ok2.asset_path, None);
    }

    #[test]
    fn scan_parallel_empty_images_is_empty() {
        let root = tempdir().unwrap();
        fs::create_dir_all(root.path().join("images")).unwrap();

        let scanner = EagleScanner::new(root.path());
        let (items, progress) = scanner.scan_parallel(|_p| {}).unwrap();
        assert!(items.is_empty());
        assert_eq!(progress, AdoptProgress::default());
    }

    // ---- NDJSON cache streaming ----

    #[test]
    fn stream_ndjson_cache_parses_every_valid_line() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("12b77f2f.txt");
        let body = format!(
            "{VALID_META}\n{}\n",
            r#"{"id":"L9DEF","name":"second","size":2048,"btime":3,"mtime":4,"ext":"jpg","tags":["cat"]}"#
        );
        fs::write(&cache, body).unwrap();

        let mut seen = Vec::new();
        let progress = EagleScanner::stream_ndjson_cache(&cache, |meta| {
            seen.push(meta);
            Ok(())
        })
        .unwrap();

        assert_eq!(progress.scanned_dirs, 2);
        assert_eq!(progress.parsed_items, 2);
        assert_eq!(progress.skipped_items, 0);
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].id, "L9ABC");
        assert_eq!(seen[0].name, "猫ちゃん");
        assert_eq!(seen[0].ext, "png");
        assert_eq!(seen[1].id, "L9DEF");
        assert_eq!(seen[1].size, 2048);
        assert_eq!(seen[1].tags, vec!["cat"]);
    }

    #[test]
    fn stream_ndjson_cache_skips_blank_lines() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("blank.txt");
        let body = format!("\n   \n{VALID_META}\n\t\n\n");
        fs::write(&cache, body).unwrap();

        let mut seen = Vec::new();
        let progress = EagleScanner::stream_ndjson_cache(&cache, |meta| {
            seen.push(meta);
            Ok(())
        })
        .unwrap();

        // Blank lines are not items: they count neither as scanned nor as skipped.
        assert_eq!(progress.scanned_dirs, 1);
        assert_eq!(progress.parsed_items, 1);
        assert_eq!(progress.skipped_items, 0);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].id, "L9ABC");
    }

    #[test]
    fn stream_ndjson_cache_skips_malformed_lines_without_aborting() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("malformed.txt");
        let body = format!(
            "{VALID_META}\n{{ this is not json\n{}\n{{\"id\": \"trunc\"\n",
            r#"{"id":"L9GHI","name":"last","ext":"mp4"}"#
        );
        fs::write(&cache, body).unwrap();

        let mut seen = Vec::new();
        let progress = EagleScanner::stream_ndjson_cache(&cache, |meta| {
            seen.push(meta);
            Ok(())
        })
        .unwrap();

        // Both good records survive; the two broken lines are only counted.
        assert_eq!(progress.scanned_dirs, 4);
        assert_eq!(progress.parsed_items, 2);
        assert_eq!(progress.skipped_items, 2);
        let ids: Vec<&str> = seen.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["L9ABC", "L9GHI"]);
    }

    #[test]
    fn stream_ndjson_cache_propagates_callback_errors_and_missing_files() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("abort.txt");
        fs::write(&cache, format!("{VALID_META}\n")).unwrap();

        let err = EagleScanner::stream_ndjson_cache(&cache, |_meta| {
            Err(PhoenixError::InvalidInput("stop".into()))
        })
        .unwrap_err();
        assert!(matches!(err, PhoenixError::InvalidInput(msg) if msg == "stop"));

        assert!(matches!(
            EagleScanner::stream_ndjson_cache(&dir.path().join("absent.txt"), |_meta| Ok(())),
            Err(PhoenixError::Io(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn scan_parallel_skips_fifo_metadata_without_blocking() {
        let root = tempdir().unwrap();
        let fifo_dir = root.path().join("images/fifo.info");
        fs::create_dir_all(&fifo_dir).unwrap();
        let fifo_path = fifo_dir.join("metadata.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed");
        write_file(
            root.path(),
            "images/good.info/metadata.json",
            VALID_META.as_bytes(),
        );

        let scanner = EagleScanner::new(root.path());
        let (items, progress) = scanner.scan_parallel(|_| {}).expect("scan should not hang");
        assert_eq!(items.len(), 1);
        assert_eq!(progress.scanned_dirs, 2);
        assert_eq!(progress.parsed_items, 1);
        assert_eq!(progress.skipped_items, 1);
    }

    #[test]
    fn scan_parallel_exact_stride_multiple_emits_final_progress_last() {
        let root = tempdir().unwrap();
        let count = PROGRESS_CALLBACK_STRIDE as usize;
        for i in 0..count {
            write_file(
                root.path(),
                &format!("images/item_{i:04}.info/metadata.json"),
                VALID_META.as_bytes(),
            );
        }

        let scanner = EagleScanner::new(root.path());
        let snapshots = std::sync::Mutex::new(Vec::new());
        let (items, final_progress) = scanner
            .scan_parallel(|p| {
                snapshots.lock().unwrap().push(p.clone());
            })
            .expect("scan");

        assert_eq!(items.len(), count);
        assert_eq!(
            final_progress,
            AdoptProgress {
                scanned_dirs: count as u64,
                parsed_items: count as u64,
                skipped_items: 0,
            }
        );
        let recorded = snapshots.into_inner().unwrap();
        assert_eq!(
            recorded.last(),
            Some(&final_progress),
            "last progress callback must always be the authoritative final snapshot"
        );
    }
}
