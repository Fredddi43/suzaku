//! Missing originals. The viewer may use a preview; exports and repairs must not.
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use phoenix_core::ItemId;
use phoenix_db::layout::{Layout, require_plain};
use phoenix_eagle::{
    MAX_IMPORT_EXT_BYTES, OriginalProblem as Problem, audit_originals_cancellable,
    inspect_original_dir as inspect_dir, is_preview_stem as preview, same_extension,
};
use phoenix_media::hash::blake3_file;

/// Single-pass copy/read buffer size (64 KiB).
const SNAPSHOT_BUF_BYTES: usize = 64 * 1024;
/// Upper bound for reading an image into memory for single-pass edit/conversion export (256 MiB).
pub(crate) const MAX_IN_MEMORY_EXPORT_BYTES: u64 = 256 * 1024 * 1024;

use super::LiveLibrary;

fn plain_directory(path: &Path) -> io::Result<bool> {
    require_plain(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(io::Error::other("Cannot verify the library directory.")),
    }
}

fn info_dir(root: &Path, id: &str) -> io::Result<PathBuf> {
    if matches!(id, "" | "." | "..") || id.contains(['/', '\\', ':', '\0']) {
        return Err(io::Error::other("Invalid item identifier."));
    }
    Ok(root.join(format!("{id}.info")))
}

pub(super) fn export_original(
    layout: &Layout,
    id: &str,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
) -> Option<PathBuf> {
    require_plain(&layout.data_dir).ok()?;
    let uploads = layout.uploads_dir();
    let own = info_dir(&uploads, id).ok()?;
    if plain_directory(&uploads).ok()?
        && plain_directory(&own).ok()?
        && let Some(found) = inspect_dir(&own, false, ext, size, hash).ok()?
    {
        return Some(found);
    }
    let root = layout.library_root.as_ref()?;
    let images = root.join("images");
    if !plain_directory(root).ok()? || !plain_directory(&images).ok()? {
        return None;
    }
    inspect_dir(&info_dir(&images, id).ok()?, true, ext, size, hash).ok()?
}

/// Fast candidate locator for batch exports that immediately perform single-pass size + BLAKE3
/// verification when copying or reading the file. Avoids hashing every original twice while still
/// enforcing directory/symlink hygiene, extension/size checks, and thumbnail-sidecar disambiguation.
pub(super) fn locate_export_original(
    layout: &Layout,
    id: &str,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
) -> Option<PathBuf> {
    require_plain(&layout.data_dir).ok()?;
    let uploads = layout.uploads_dir();
    let own = info_dir(&uploads, id).ok()?;
    if plain_directory(&uploads).ok()?
        && plain_directory(&own).ok()?
        && let Some(found) = locate_dir_candidate(&own, false, ext, size, hash).ok()?
    {
        return Some(found);
    }
    let root = layout.library_root.as_ref()?;
    let images = root.join("images");
    if !plain_directory(root).ok()? || !plain_directory(&images).ok()? {
        return None;
    }
    locate_dir_candidate(&info_dir(&images, id).ok()?, true, ext, size, hash).ok()?
}

/// Scans an `.info` directory like `inspect_dir`, skipping redundant full-file BLAKE3 hashing for
/// unambiguous non-sidecar originals (which the caller immediately hashes in a single pass during
/// copy/read). Sidecar-named files (`*_thumbnail.*`) that match size & ext are still disambiguated
/// by hash so a thumbnail sidecar can never shadow or collide with a real original.
fn locate_dir_candidate(
    dir: &Path,
    eagle: bool,
    ext: &str,
    size: u64,
    hash: Option<[u8; 32]>,
) -> io::Result<Option<PathBuf>> {
    if !plain_directory(dir)? {
        return Ok(None);
    }
    let mut found = None;
    for entry in fs::read_dir(dir)? {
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
        let suffix = file.extension().unwrap_or_default();
        let full_name = ext.is_empty() && hash.is_some() && suffix.len() > MAX_IMPORT_EXT_BYTES;
        if (!full_name && !same_extension(&file, ext)) || (size > 0 && metadata.len() != size) {
            if sidecar {
                continue;
            }
            return Err(io::Error::other("Original extension or size differs."));
        }
        if sidecar {
            // Only hash here when a `_thumbnail`-named file matches both extension and size,
            // so a same-size thumbnail never falsely triggers ambiguity or shadows an adopted file.
            let Some(expected) = hash else {
                return Err(io::Error::other("Cannot distinguish original and preview."));
            };
            if blake3_file(&file).map_err(io::Error::other)? != expected {
                continue;
            }
        }
        if found.is_some() || metadata.len() == 0 {
            return Err(io::Error::other("Unverified original."));
        }
        found = Some(file);
    }
    Ok(found)
}

/// Copies `source` into a private temp file in `dir` while verifying exact byte count and optional
/// BLAKE3 digest in a **single pass** (no second read of the staged file from disk).
/// No further reads from the mutable library path are needed.
pub(crate) fn verified_snapshot(
    source: &Path,
    dir: &Path,
    size: u64,
    hash: Option<[u8; 32]>,
) -> io::Result<tempfile::NamedTempFile> {
    require_plain(source)?;
    if let Some(parent) = source.parent() {
        require_plain(parent)?;
    }
    require_plain(dir)?;
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(invalid());
    }
    let mut input = fs::File::open(source)?;
    let meta = input.metadata()?;
    let expected_len = meta.len();
    if !meta.is_file() || expected_len == 0 || (size != 0 && expected_len != size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid original.",
        ));
    }
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    let mut hasher = hash.map(|_| phoenix_media::hash::Blake3Hasher::new());
    let mut buf = vec![0u8; SNAPSHOT_BUF_BYTES];
    let mut copied = 0u64;
    let max_read = expected_len.saturating_add(1);
    while copied < max_read {
        let want = (max_read - copied).min(buf.len() as u64) as usize;
        let n = input.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        staged.write_all(chunk)?;
        if let Some(h) = hasher.as_mut() {
            h.update(chunk);
        }
        copied = copied.saturating_add(n as u64);
    }
    let changed = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Original size or content changed.",
        )
    };
    if copied == 0 || copied != expected_len || (size != 0 && copied != size) {
        return Err(changed());
    }
    if let (Some(expected), Some(h)) = (hash, hasher)
        && h.finalize() != expected
    {
        return Err(changed());
    }
    Ok(staged)
}

/// Outcome of reading a verified original into memory in one pass.
pub(crate) enum VerifiedBytes {
    Bytes(Vec<u8>),
    /// File exceeds `max_bytes` and should use temp-file staging instead.
    TooLarge,
}

/// Reads `source` into memory in a **single pass** while verifying symlink hygiene, exact length,
/// and optional BLAKE3 digest. Avoids temp-file staging copies for image conversion and edited
/// exports (including edit-render fallback paths!).
pub(crate) fn read_verified_bytes(
    source: &Path,
    size: u64,
    hash: Option<[u8; 32]>,
    max_bytes: u64,
) -> io::Result<VerifiedBytes> {
    require_plain(source)?;
    if let Some(parent) = source.parent() {
        require_plain(parent)?;
    }
    if !fs::symlink_metadata(source)?.is_file() {
        return Err(invalid());
    }
    let input = fs::File::open(source)?;
    let meta = input.metadata()?;
    let expected_len = meta.len();
    if !meta.is_file() || expected_len == 0 || (size != 0 && expected_len != size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid original.",
        ));
    }
    if expected_len > max_bytes {
        return Ok(VerifiedBytes::TooLarge);
    }
    let cap = usize::try_from(expected_len).map_err(|_| invalid())?;
    let mut bytes = Vec::with_capacity(cap);
    let mut limited = input.take(expected_len.saturating_add(1));
    limited.read_to_end(&mut bytes)?;
    let changed = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Original size or content changed.",
        )
    };
    if bytes.is_empty()
        || bytes.len() as u64 != expected_len
        || (size != 0 && bytes.len() as u64 != size)
    {
        return Err(changed());
    }
    if let Some(expected) = hash
        && phoenix_media::hash::blake3_bytes(&bytes) != expected
    {
        return Err(changed());
    }
    Ok(VerifiedBytes::Bytes(bytes))
}

pub(crate) const MAX_FILES: usize = 50;
pub(crate) const MAX_RESULTS: usize = 5000;

#[derive(Default)]
pub(crate) struct Report {
    storage: Option<Storage>,
    pub checked: usize,
    pub missing: Vec<(i64, String)>,
    pub uncertain: Vec<(i64, String)>,
    pub missing_count: usize,
    pub uncertain_count: usize,
    pub(crate) version: i64,
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    id: ItemId,
    eagle_id: String,
    name: String,
    ext: String,
    size: u64,
    hash: [u8; 32],
}

pub(crate) struct Match {
    target: Target,
    pub source: PathBuf,
}
impl Match {
    pub fn label(&self) -> String {
        format!(
            "#{} {}.{}  ←  {}",
            self.target.id.0,
            self.target.name,
            self.target.ext,
            self.source.display()
        )
    }
}

pub(crate) struct Plan {
    storage: Storage,
    pub matches: Vec<Match>,
    pub rejected: usize,
    pub(crate) version: i64,
}

// A database can be replaced at the same pathname without changing
// data_version on our already-open connection.
#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(not(unix))]
type Identity = std::time::SystemTime;
#[derive(Clone, PartialEq, Eq)]
struct Storage {
    db: Identity,
    data: Identity,
    images: Option<Identity>,
}

fn identity(path: &Path) -> io::Result<Identity> {
    let meta = fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    meta.created()
}

fn storage(layout: &Layout) -> io::Result<Storage> {
    require_plain(&layout.db_path)?;
    Ok(Storage {
        db: identity(&layout.db_path)?,
        data: identity(&layout.data_dir)?,
        images: layout
            .library_root
            .as_ref()
            .map(|root| identity(&root.join("images")))
            .transpose()?,
    })
}

fn invalid() -> io::Error {
    io::Error::other("The library or file changed, or cannot be safely verified. Scan again.")
}

fn plain_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid());
    }
    for component in path.ancestors() {
        require_plain(component)?;
    }
    Ok(())
}

fn check_storage(layout: &Layout) -> io::Result<()> {
    plain_path(&layout.data_dir)?;
    if !plain_directory(&layout.data_dir)? {
        return Err(invalid());
    }
    if let Some(root) = &layout.library_root {
        plain_path(root)?;
        if !plain_directory(root)? || !plain_directory(&root.join("images"))? {
            return Err(invalid());
        }
        fs::canonicalize(root)?;
    }
    let uploads = layout.uploads_dir();
    require_plain(&uploads)?;
    if !phoenix_db::layout::uploads_allowed(&uploads, layout.library_root.as_deref()) {
        return Err(invalid());
    }
    Ok(())
}

fn check_source(layout: &Layout, path: &Path) -> io::Result<u64> {
    if path
        .to_str()
        .is_none_or(|p| p.chars().any(char::is_control))
    {
        return Err(invalid());
    }
    plain_path(path)?;
    let meta = fs::symlink_metadata(path)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(invalid)?;
    if !meta.is_file() || meta.len() == 0 || preview(stem) || stem.starts_with("._") {
        return Err(invalid());
    }
    let canonical = fs::canonicalize(path)?;
    if canonical.starts_with(fs::canonicalize(&layout.data_dir)?) {
        return Err(invalid());
    }
    if let Some(root) = &layout.library_root
        && canonical.starts_with(fs::canonicalize(root)?)
    {
        return Err(invalid());
    }
    Ok(meta.len())
}

// An upload shadows the adopted .info directory. Check both even when the
// scanner reported the higher priority directory empty.
fn destination(layout: &Layout, target: &Target) -> io::Result<PathBuf> {
    check_storage(layout)?;
    if target.name.chars().any(char::is_control)
        || preview(&target.name)
        || target.ext.is_empty()
        || target.ext.len() > 32
        || !target.ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || !target
            .eagle_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid());
    }
    let own = info_dir(&layout.uploads_dir(), &target.eagle_id)?;
    let check = |dir: &Path, eagle| -> io::Result<()> {
        // Refuse same-sized thumbnail collisions. Never hash a potentially
        // large file while the final catalog writer lock is held.
        if inspect_dir(dir, eagle, &target.ext, target.size, None)?.is_some() {
            return Err(invalid());
        }
        Ok(())
    };
    check(&own, false)?;
    if let Some(root) = &layout.library_root {
        check(&info_dir(&root.join("images"), &target.eagle_id)?, true)?;
    }
    Ok(own)
}

fn unique_target(conn: &rusqlite::Connection, hash: [u8; 32]) -> rusqlite::Result<Option<Target>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,eagle_id,name,ext,size_bytes FROM items
                WHERE blake3_hash=?1 AND trashed_at_ms IS NULL LIMIT 2",
    )?;
    let mut rows = stmt.query_map([hash.as_slice()], |r| {
        Ok(Target {
            id: ItemId(r.get(0)?),
            eagle_id: r.get(1)?,
            name: r.get(2)?,
            ext: r.get(3)?,
            size: r.get(4)?,
            hash,
        })
    })?;
    let first = rows.next().transpose()?;
    Ok(if rows.next().transpose()?.is_some() {
        None
    } else {
        first
    })
}

impl LiveLibrary {
    fn still_current(&self, version: i64, cancel: &AtomicBool) -> bool {
        !cancel.load(Ordering::Acquire) && version != 0 && self.current_data_version() == version
    }

    pub(crate) fn audit_files(&self, cancel: &AtomicBool) -> Result<Report, String> {
        let mut report = Report {
            storage: storage(&self.layout).ok(),
            version: self.current_data_version(),
            ..Default::default()
        };
        report.checked = audit_originals_cancellable(&self.layout, cancel, |id, name, problem| {
            let (count, list) = match problem {
                Problem::Missing => (&mut report.missing_count, &mut report.missing),
                Problem::Unverified => (&mut report.uncertain_count, &mut report.uncertain),
            };
            *count += 1;
            if list.len() < MAX_RESULTS {
                list.push((id, name.to_owned()));
            }
        })
        .map_err(|e| e.to_string())?;
        if !self.still_current(report.version, cancel)
            || storage(&self.layout).ok() != report.storage
        {
            return Err(invalid().to_string());
        }
        Ok(report)
    }

    pub(crate) fn plan_relink(
        &self,
        report: &Report,
        files: Vec<PathBuf>,
        cancel: &AtomicBool,
    ) -> Result<Plan, String> {
        if files.len() > MAX_FILES {
            return Err(format!("Select at most {MAX_FILES} files."));
        }
        if !self.still_current(report.version, cancel)
            || storage(&self.layout).ok() != report.storage
        {
            return Err(invalid().to_string());
        }
        check_storage(&self.layout).map_err(|e| e.to_string())?;
        let mut plan = Plan {
            storage: report
                .storage
                .clone()
                .ok_or_else(|| invalid().to_string())?,
            matches: Vec::new(),
            rejected: files.len(),
            version: report.version,
        };
        let mut candidates = HashMap::new();
        for source in files {
            if cancel.load(Ordering::Acquire) {
                return Err(invalid().to_string());
            }
            let Ok(size) = check_source(&self.layout, &source) else {
                continue;
            };
            let Ok(hash) = blake3_file(&source) else {
                continue;
            };
            candidates
                .entry(hash)
                .and_modify(|v| *v = None)
                .or_insert(Some((source, size)));
        }
        for (hash, candidate) in candidates {
            let Some((source, size)) = candidate else {
                continue;
            };
            let Some(target) = unique_target(self.aux().conn(), hash).map_err(|e| e.to_string())?
            else {
                continue;
            };
            if target.size == size
                && same_extension(&source, &target.ext)
                && report
                    .missing
                    .iter()
                    .any(|(id, _)| *id == i64::from(target.id.0))
                && destination(&self.layout, &target).is_ok()
            {
                plan.matches.push(Match { source, target });
                plan.rejected -= 1;
            }
        }
        plan.matches.sort_by_key(|m| m.target.id);
        if !self.still_current(plan.version, cancel)
            || storage(&self.layout).ok().as_ref() != Some(&plan.storage)
        {
            return Err(invalid().to_string());
        }
        Ok(plan)
    }

    fn restore_copy(&self, pair: &Match, plan: &Plan, cancel: &AtomicBool) -> io::Result<()> {
        let target = &pair.target;
        if !self.still_current(plan.version, cancel)
            || storage(&self.layout)? != plan.storage
            || check_source(&self.layout, &pair.source)? != target.size
        {
            return Err(invalid());
        }
        destination(&self.layout, target)?;
        let uploads = self.uploads_dir();
        if !plain_directory(&uploads)? {
            fs::create_dir(&uploads)?;
        }
        check_storage(&self.layout)?;
        let mut temp = tempfile::NamedTempFile::new_in(&uploads)?;
        let mut input = fs::File::open(&pair.source)?.take(target.size.saturating_add(1));
        if io::copy(&mut input, &mut temp)? != target.size
            || blake3_file(temp.path()).map_err(io::Error::other)? != target.hash
        {
            return Err(invalid());
        }
        temp.as_file().sync_all()?;

        // Serialize the final identity check and no-clobber publication with
        // catalog writers. No SQL changes, no moving or replacing source files.
        if check_source(&self.layout, &pair.source)? != target.size {
            return Err(invalid());
        }
        let mut db = self.lock_writer_ready().map_err(io::Error::other)?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        if !self.still_current(plan.version, cancel)
            || storage(&self.layout)? != plan.storage
            || unique_target(&tx, target.hash)
                .map_err(io::Error::other)?
                .as_ref()
                != Some(target)
        {
            return Err(invalid());
        }
        let dir = destination(&self.layout, target)?;
        let path = dir.join(format!("restored.{}", target.ext));
        plain_path(&path)?;
        if cancel.load(Ordering::Acquire) {
            return Err(invalid());
        }
        let created = !plain_directory(&dir)?;
        if created {
            fs::create_dir(&dir)?;
        }
        let publish = || -> io::Result<()> {
            plain_path(&path)?;
            if cancel.load(Ordering::Acquire) {
                return Err(invalid());
            }
            temp.persist_noclobber(&path).map_err(|e| e.error)?;
            Ok(())
        };
        if let Err(e) = publish() {
            // An empty uploads directory would hide Eagle's sidecars.
            if created && plain_path(&dir).is_ok() {
                let _ = fs::remove_dir(&dir);
            }
            return Err(e);
        }
        self.uploads_present.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn apply_relink(&self, plan: &Plan, cancel: &AtomicBool) -> Vec<ItemId> {
        let mut restored = Vec::new();
        for pair in &plan.matches {
            if !self.still_current(plan.version, cancel) {
                break;
            }
            if self.restore_copy(pair, plan, cancel).is_ok() {
                restored.push(pair.target.id);
                self.resolved_thumbs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&pair.target.id);
            }
        }
        if !restored.is_empty() {
            self.invalidate_folder_covers_for_items(&restored);
        }
        restored
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::seeded_library;
    use super::*;
    use phoenix_media::hash::blake3_bytes;

    struct Fixture {
        lib: LiveLibrary,
        dir: PathBuf,
        external: tempfile::TempDir,
        cancel: AtomicBool,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let (mut lib, dir) = seeded_library(tag);
            // A system temporary directory can itself be a link (macOS /var).
            lib.layout = Layout::legacy(
                &lib.db_path.canonicalize().unwrap(),
                lib.library_root.as_ref().map(|r| r.canonicalize().unwrap()),
            );
            Self {
                lib,
                dir,
                external: tempfile::tempdir().unwrap(),
                cancel: AtomicBool::new(false),
            }
        }
        fn sample(&self, id: u32, bytes: &[u8]) -> PathBuf {
            let file = self
                .external
                .path()
                .canonicalize()
                .unwrap()
                .join(format!("{id}.jpg"));
            fs::write(&file, bytes).unwrap();
            self.lib
                .db
                .lock()
                .unwrap()
                .conn()
                .execute(
                    "UPDATE items SET size_bytes=?1,blake3_hash=?2 WHERE id=?3",
                    rusqlite::params![bytes.len(), blake3_bytes(bytes).as_slice(), id],
                )
                .unwrap();
            file
        }
        fn plan(&self, files: Vec<PathBuf>) -> Plan {
            let report = self.lib.audit_files(&self.cancel).unwrap();
            self.lib.plan_relink(&report, files, &self.cancel).unwrap()
        }
        fn own(&self) -> PathBuf {
            self.lib.uploads_dir().join("EAGLE00000001.info")
        }
        fn adopted(&self) -> PathBuf {
            self.lib
                .library_root
                .as_ref()
                .unwrap()
                .join("images/EAGLE00000001.info")
        }
        fn finish(self) {
            drop(self.lib);
            let _ = fs::remove_dir_all(self.dir);
        }
    }

    #[test]
    fn audit_bounds_rows_separates_uncertain_items_and_excludes_trash() {
        let f = Fixture::new("audit-bounds");
        let info = f.adopted();
        fs::create_dir(&info).unwrap();
        fs::write(info.join("one.jpg"), b"a").unwrap();
        fs::write(info.join("two.jpg"), b"b").unwrap();
        f.lib
            .db
            .lock()
            .unwrap()
            .conn()
            .execute_batch(
                "UPDATE items SET trashed_at_ms=20 WHERE id=2;
             WITH RECURSIVE ids(n) AS (SELECT 8 UNION ALL SELECT n+1 FROM ids WHERE n<5010)
             INSERT INTO items(id,eagle_id,name,ext,kind,created_at_ms,modified_at_ms)
             SELECT n,'extra'||n,'title'||n,'jpg','image',n,n FROM ids;",
            )
            .unwrap();
        let report = f.lib.audit_files(&f.cancel).unwrap();
        assert_eq!(report.checked, 5009);
        assert_eq!(report.uncertain, vec![(1, "item1".to_owned())]);
        assert_eq!(report.missing_count, 5008);
        assert_eq!(report.missing.len(), MAX_RESULTS);
        assert_eq!(report.missing[0].0, 3);
        assert!(
            f.lib
                .plan_relink(&report, vec![PathBuf::new(); MAX_FILES + 1], &f.cancel)
                .is_err()
        );
        f.finish();
    }

    #[test]
    fn relink_batch_only_copies_verified_bytes_and_keeps_eagle_untouched() {
        let f = Fixture::new("repair-batch");
        let a = f.sample(1, b"first");
        let b = f.sample(2, b"second");
        let dir = f.adopted();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("metadata.json"), b"original metadata").unwrap();
        fs::write(dir.join("first_thumbnail.jpg"), b"thumb bytes").unwrap();
        let report = f.lib.audit_files(&f.cancel).unwrap();
        assert_eq!((report.checked, report.missing_count), (7, 7));
        let plan = f
            .lib
            .plan_relink(&report, vec![b.clone(), a.clone()], &f.cancel)
            .unwrap();
        assert_eq!(plan.matches.len(), 2);
        assert!(!f.own().exists());
        assert_eq!(f.lib.apply_relink(&plan, &f.cancel), [ItemId(1), ItemId(2)]);
        assert_eq!(fs::read(f.own().join("restored.jpg")).unwrap(), b"first");
        assert_eq!(fs::read(a).unwrap(), b"first");
        assert_eq!(fs::read(b).unwrap(), b"second");
        assert_eq!(
            fs::read(dir.join("metadata.json")).unwrap(),
            b"original metadata"
        );
        assert_eq!(
            fs::read(dir.join("first_thumbnail.jpg")).unwrap(),
            b"thumb bytes"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        assert_eq!(f.lib.audit_files(&f.cancel).unwrap().missing_count, 5);
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        f.finish();
    }

    #[test]
    fn refuses_ambiguous_hashes_previews_internal_files_wrong_extensions_and_unknown_bytes() {
        let f = Fixture::new("repair-ambiguous");
        let a = f.sample(1, b"first");
        let dir = a.parent().unwrap();
        let mut list = vec![];
        for path in [
            dir.join("first_thumbnail.jpg"),
            dir.join("first.png"),
            f.dir.join("inside.jpg"),
        ] {
            fs::copy(&a, &path).unwrap();
            list.push(path);
        }
        fs::write(dir.join("unknown.jpg"), b"other").unwrap();
        list.push(dir.join("unknown.jpg"));
        assert_eq!(f.plan(list).rejected, 4);
        assert_eq!(f.plan(vec![a.clone(), a.clone()]).rejected, 2);
        f.sample(2, b"first");
        assert_eq!(f.plan(vec![a]).rejected, 1);
        assert!(!f.own().exists());
        f.finish();
    }

    #[test]
    fn cancellation_changed_source_and_stale_catalog_never_publish() {
        let f = Fixture::new("repair-stale");
        let a = f.sample(1, b"first");
        let plan = f.plan(vec![a.clone()]);
        assert_eq!(plan.matches.len(), 1);
        f.cancel.store(true, Ordering::Release);
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        f.cancel.store(false, Ordering::Release);
        fs::write(&a, b"other").unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        fs::write(&a, b"first").unwrap();
        f.lib
            .db
            .lock()
            .unwrap()
            .conn()
            .execute("UPDATE items SET name='changed' WHERE id=2", [])
            .unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        assert!(!f.own().exists());
        f.finish();
    }

    #[test]
    fn a_returning_original_in_either_location_wins() {
        let f = Fixture::new("repair-return");
        let a = f.sample(1, b"first");
        let plan = f.plan(vec![a]);
        assert_eq!(plan.matches.len(), 1);
        fs::create_dir(f.adopted()).unwrap();
        fs::write(f.adopted().join("previous.jpg"), b"returned").unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        assert!(!f.own().exists());
        fs::create_dir_all(f.own()).unwrap();
        let path = f.own().join("restored.jpg");
        fs::rename(f.adopted().join("previous.jpg"), &path).unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        assert_eq!(fs::read(path).unwrap(), b"returned");
        f.finish();
    }

    #[test]
    fn replacing_the_adopted_directory_invalidates_confirmation() {
        let f = Fixture::new("repair-storage");
        let plan = f.plan(vec![f.sample(1, b"first")]);
        assert_eq!(plan.matches.len(), 1);
        let images = f.lib.library_root.as_ref().unwrap().join("images");
        fs::rename(&images, images.with_file_name("old-images")).unwrap();
        fs::create_dir(&images).unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        assert!(!f.own().exists());
        f.finish();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_sources_and_swapped_upload_directory() {
        let f = Fixture::new("repair-links");
        let a = f.sample(1, b"first");
        let link = a.with_file_name("linked.jpg");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        assert_eq!(f.plan(vec![link]).rejected, 1);
        let plan = f.plan(vec![a]);
        assert_eq!(plan.matches.len(), 1);
        let uploads = f.lib.uploads_dir();
        fs::create_dir_all(&uploads).unwrap();
        std::os::unix::fs::symlink(f.external.path(), f.own()).unwrap();
        assert!(f.lib.apply_relink(&plan, &f.cancel).is_empty());
        assert!(!f.external.path().join("restored.jpg").exists());
        f.finish();
    }

    #[test]
    fn full_name_imports_require_a_long_suffix_and_verified_bytes_through_staging() {
        let f = Fixture::new("export-long-suffix");
        fs::create_dir_all(f.own()).unwrap();
        let short = f.own().join("asset.12345678");
        let long = f.own().join("asset.123456789");
        let resolve = |hash| export_original(&f.lib.layout, "EAGLE00000001", "", 5, hash);
        let hash = Some(blake3_bytes(b"first"));
        fs::write(&short, b"first").unwrap();
        assert_eq!(resolve(hash), None);
        fs::rename(short, &long).unwrap();
        assert_eq!(resolve(None), None);
        let original = resolve(hash).unwrap();
        assert_eq!(original, long);
        fs::write(&long, b"other").unwrap();
        assert!(verified_snapshot(&original, f.external.path(), 5, hash).is_err());
        assert_eq!(resolve(hash), None);
        f.finish();
    }

    #[test]
    fn exports_handle_real_thumbnail_named_assets_uploaded_metadata_and_ambiguity() {
        let f = Fixture::new("export-ambiguous");
        let path = f.own().join("first_thumbnail.jpg");
        let resolve = |hash| export_original(&f.lib.layout, "EAGLE00000001", "jpg", 5, hash);
        fs::create_dir_all(f.own()).unwrap();
        fs::write(&path, b"first").unwrap();
        assert_eq!(resolve(None), None);
        assert_eq!(resolve(Some(blake3_bytes(b"other"))), None);
        let hash = Some(blake3_bytes(b"first"));
        assert_eq!(resolve(hash), Some(path.clone()));
        fs::write(f.own().join("another.jpg"), b"second").unwrap();
        assert_eq!(resolve(hash), None);
        fs::remove_file(path).unwrap();
        let metadata = f.own().join("metadata.json");
        fs::rename(f.own().join("another.jpg"), &metadata).unwrap();
        assert_eq!(
            export_original(&f.lib.layout, "EAGLE00000001", "json", 6, None),
            Some(metadata)
        );
        f.finish();
    }
}
