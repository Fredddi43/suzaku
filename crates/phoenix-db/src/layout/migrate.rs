//! Moving a library's data into `<library>/suzaku/`, moving the database between disks, and the
//! portable snapshot of a locally kept database.
//!
//! **Safety rules, in order.** Nothing is removed until everything is copied *and verified*
//! (length + BLAKE3 of source and copy). The manifest `library.json` is the commit point: before
//! it exists the old arrangement is still the real one and the whole step can simply run again
//! (copies are skipped when they already verify); after it exists, only the tidy-up is left.
//! The old files are never deleted: they are *renamed* into a `pre-library-migration-<time>/` (or
//! `pre-db-move-<time>/`) folder next to where they were, which is the backup (delete it when
//! satisfied). The SQLite WAL is checkpointed first (`TRUNCATE`; a reader or writer that stops
//! the checkpoint aborts the move), and the daemon's lock is taken so it cannot run meanwhile.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::{
    DB_FILE, Layout, LayoutError, MOVED_FILE, SNAPSHOT_FILE, checked_manifest,
    checked_moved_target, drive_info, library_data_dir, library_storage, now_ms, portable_layout,
    read_library_root, recommends_local_database, require_plain, same_path, sync_directory,
    update_library_storage, write_json_atomic, write_manifest,
};

/// What a migration or database move did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Where the live database is now.
    pub db_path: PathBuf,
    /// Whether the database file itself was copied (false: it stays where it is).
    pub db_moved: bool,
    /// Where the old files were set aside (the backup), if any.
    pub backup_dir: Option<PathBuf>,
    pub files_copied: usize,
    pub bytes_copied: u64,
}

/// Files and folders in the old data directory that belong to the library.
const LIBRARY_FILES: &[&str] = &["folder_covers.idx", "thumb_paths.idx"];
const LIBRARY_DIRS: &[&str] = &["uploads", "exports", "funscripts", "staging"];

/// Resolves `db_path` and brings the library up to the current layout before anything opens the
/// database: follows a "moved" pointer, migrates a legacy layout into `<library>/suzaku/`, applies
/// a pending database move. Restoring a portable snapshot requires an explicit choice.
/// `progress` receives short status lines. Idempotent and safe to call from every process.
pub fn prepare(
    db_path: &Path,
    user_dir: Option<&Path>,
    progress: &mut dyn FnMut(&str),
) -> Result<(Layout, Option<MigrationReport>), LayoutError> {
    prepare_with(db_path, user_dir, None, progress)
}

/// [`prepare`] with the first-migration choice made by the caller: `Some(true)` moves the
/// database into the library, `Some(false)` keeps it where it is (a local disk); `None` decides
/// from the disk the library is on ([`recommends_local_database`]).
pub fn prepare_with(
    db_path: &Path,
    user_dir: Option<&Path>,
    db_in_library: Option<bool>,
    progress: &mut dyn FnMut(&str),
) -> Result<(Layout, Option<MigrationReport>), LayoutError> {
    open_layout(
        db_path,
        user_dir,
        OpenMode::Prepare(db_in_library),
        progress,
    )
}

/// Locate an existing catalog for the CLI without migrating, restoring a
/// snapshot, rebinding a portable copy or applying a pending location change.
/// Reject explicit backups rather than silently writing from or to a different DB.
pub fn inspect(db_path: &Path, user_dir: Option<&Path>) -> Result<Layout, LayoutError> {
    open_layout(db_path, user_dir, OpenMode::Inspect, &mut |_| {}).map(|(layout, _)| layout)
}

#[derive(Clone, Copy)]
enum OpenMode {
    Inspect,
    Prepare(Option<bool>),
}

fn open_layout(
    db_path: &Path,
    user_dir: Option<&Path>,
    mode: OpenMode,
    progress: &mut dyn FnMut(&str),
) -> Result<(Layout, Option<MigrationReport>), LayoutError> {
    let prepare = matches!(mode, OpenMode::Prepare(_));
    let mut db = std::path::absolute(db_path)?;
    let mut seen = Vec::new();
    loop {
        require_plain(&db)?;
        if let Some(root) = portable_root(&db) {
            require_connected_library(root)?;
            // A portable library can arrive from another machine. Never follow
            // its embedded move pointer into that machine's local directories.
            if checked_manifest(root)?.is_some() {
                let selected = locate_library_db(root, user_dir, prepare)?.ok_or_else(|| {
                    LayoutError::Unreachable("The library manifest is no longer available.".into())
                })?;
                if !prepare && db.is_file() && !same_path(&db, &selected) {
                    return Err(LayoutError::Verify(format!(
                        "This is not the active catalog. Use the configured database at {}.",
                        selected.display()
                    )));
                }
                db = selected;
                break;
            }
            if !db.is_file()
                && root.join("images").is_dir()
                && root.join("metadata.json").is_file()
                && checked_moved_target(&db)?.is_some()
            {
                return Err(LayoutError::Verify(
                    "The moved library is missing its manifest.".into(),
                ));
            }
        }
        let Some(moved) = checked_moved_target(&db)? else {
            if db.try_exists()? {
                break;
            }
            let configured = if let Some(user) = user_dir {
                super::read_storage_config(user)?
                    .libraries
                    .values()
                    .filter_map(super::LibraryStorage::local_db)
                    .any(|known| same_path(&known, &db))
            } else {
                false
            };
            if seen.is_empty() && !configured && prepare {
                return Ok((Layout::legacy(&db, None), None));
            }
            return Err(missing_database(&db));
        };
        // Old builds left an outbound pointer behind after moving the
        // database back. Only the configured, linked catalog can supersede it.
        if db.is_file()
            && let Some(user) = user_dir
            && let Some(root) = read_library_root(&db)
            && library_storage(user, &root)?
                .local_db()
                .is_some_and(|p| same_path(&p, &db))
            && checked_manifest(&root)?.is_some()
        {
            break;
        }
        if seen.contains(&moved) || seen.len() >= 16 {
            return Err(LayoutError::Unreachable(
                "Cannot follow this library's move history.".into(),
            ));
        }
        seen.push(db);
        db = moved;
    }
    let Some(info) = super::catalog_info(&db)? else {
        if !seen.is_empty() {
            return Err(LayoutError::Verify(
                "The move record points to an unlinked database.".into(),
            ));
        }
        return Ok((Layout::legacy(&db, None), None));
    };
    let root = info.root;
    if info.epoch.is_some() && checked_manifest(&root)?.is_none() {
        return Err(LayoutError::Unreachable(
            "The restored library is missing its manifest. Reconnect its drive.".into(),
        ));
    }
    if !root.is_dir() {
        return Err(LayoutError::Unreachable(format!(
            "Reconnect the drive for {} before opening this library.",
            root.display()
        )));
    }
    let storage = user_dir
        .map(|u| library_storage(u, &root))
        .transpose()?
        .unwrap_or_default();
    if checked_manifest(&root)?.is_none() {
        if !seen.is_empty() {
            return Err(LayoutError::Verify(
                "The move record points to a library without a manifest.".into(),
            ));
        }
        // An unmounted volume can leave its empty mount directory behind.
        // Do not turn that directory into a replacement library.
        if storage.db_dir.is_some()
            && (!root.join("images").is_dir() || !root.join("metadata.json").is_file())
        {
            return Err(LayoutError::Unreachable(format!(
                "Reconnect the drive containing {} before reopening this library.",
                root.display()
            )));
        }
        return match mode {
            OpenMode::Prepare(choice) => migrate_legacy(&db, &root, user_dir, choice, progress),
            OpenMode::Inspect => Ok((Layout::legacy(&db, Some(root)), None)),
        };
    }
    check_data_dirs(&library_data_dir(&root))?;
    // A stale path, including a leftover pre-migration file, must never become
    // the live copy just because the configured database became unreachable.
    let want = storage
        .local_db()
        .unwrap_or_else(|| library_data_dir(&root).join(DB_FILE));
    if !same_path(&want, &db) {
        if !prepare {
            return Err(LayoutError::Verify(format!(
                "This is not the active catalog. Use the configured database at {}.",
                want.display()
            )));
        }
        require_plain(&super::parent_dir(&want))?;
        require_plain(&want)?;
        if !want.is_file() {
            return Err(missing_database(&want));
        }
        if !read_library_root(&want).is_some_and(|r| same_path(&r, &root)) {
            return Err(LayoutError::Verify(
                "The configured database belongs to a different library.".into(),
            ));
        }
        db = want;
    }
    // A matching unfinished copy can only be reused by the actual move,
    // under exclusive leases and after a byte comparison with the source.
    let resuming_move = prepare
        && storage
            .pending_db_dir
            .as_ref()
            .is_some_and(|p| p.dir.is_none());
    super::handoff::verify_catalog(&db, &root, resuming_move)?;
    if prepare && checked_moved_target(&db)?.is_some() {
        let _active = lock_exclusive(
            &crate::writer::in_use_path(&db),
            "Close the library before reopening its returned database.",
        )?;
        retire_move_record(&db)?;
    }
    let mut report = None;
    if prepare
        && let Some(user_dir) = user_dir
        && let Some(target) = storage.pending_db_dir
    {
        progress("Moving the library database…");
        report = Some(relocate_db(
            &db,
            &root,
            user_dir,
            target.dir.as_deref(),
            progress,
        )?);
        db = report.as_ref().map_or(db, |r| r.db_path.clone());
    }
    Ok((portable_layout(&db, root, user_dir), report))
}

fn missing_database(db: &Path) -> LayoutError {
    LayoutError::Unreachable(format!(
        "The configured database {} is missing. Reconnect its drive or recover the database before reopening this library.",
        db.display()
    ))
}

/// A return move must retire the previous outbound pointer before a raw
/// connection can use this path again. The caller holds the destination lease.
pub(super) fn retire_move_record(db: &Path) -> std::io::Result<()> {
    if checked_moved_target(db)?.is_some() {
        let dir = super::parent_dir(db);
        set_aside(&dir, &[MOVED_FILE.to_string()], "pre-db-return")?;
    }
    Ok(())
}

pub(super) fn portable_root(db: &Path) -> Option<&Path> {
    let dir = db.parent()?;
    if super::managed_name(db.file_name()?, DB_FILE)
        && super::managed_name(dir.file_name()?, super::DATA_DIR_NAME)
    {
        dir.parent()
    } else {
        None
    }
}

/// The per-user database also ends in suzaku/suzaku.db. Only a path
/// inside a library bundle requires the source directories on first open.
pub(super) fn require_connected_library(root: &Path) -> Result<(), LayoutError> {
    if root
        .extension()
        .is_some_and(|n| n.eq_ignore_ascii_case("library"))
        && (!root.join("images").is_dir() || !root.join("metadata.json").is_file())
    {
        return Err(LayoutError::Unreachable(format!(
            "Cannot find the images and metadata for {}. Reconnect the library drive and try again.",
            root.display()
        )));
    }
    Ok(())
}

pub(super) fn check_data_dirs(dir: &Path) -> Result<(), LayoutError> {
    require_plain(dir)?;
    for name in LIBRARY_FILES
        .iter()
        .chain(LIBRARY_DIRS)
        .chain([&DB_FILE, &SNAPSHOT_FILE])
    {
        require_plain(&dir.join(name))?;
    }
    Ok(())
}

/// An explicitly opened portable copy must refer to its current drive, even
/// when the original library still exists on this machine.
fn bind_portable_root(db: &Path, root: &Path) -> Result<(), LayoutError> {
    let previous = read_library_root(db)
        .ok_or_else(|| LayoutError::Verify("The portable database has no library root.".into()))?;
    if same_path(&previous, root) {
        return Ok(());
    }
    if !root.join("metadata.json").is_file() || !root.join("images").is_dir() {
        return Err(LayoutError::Unreachable(
            "This library's metadata or images folder is missing.".into(),
        ));
    }
    let _lease = lock_exclusive(
        &crate::writer::in_use_path(db),
        "Close the previous copy of this library before opening the moved copy.",
    )?;
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| LayoutError::Verify(e.to_string()))?;
    conn.execute(
        "UPDATE schema_meta SET value = ?1 WHERE key = 'library_root'",
        [root.to_string_lossy().as_ref()],
    )
    .map_err(|e| LayoutError::Verify(e.to_string()))?;
    Ok(())
}

/// The database of the library at `root` on this machine, when the library already carries its
/// own data. A missing live database is never restored without confirmation.
/// `Ok(None)` for a library Suzaku has not set up (adopt it).
pub fn existing_library_db(
    root: &Path,
    user_dir: Option<&Path>,
) -> Result<Option<PathBuf>, LayoutError> {
    locate_library_db(root, user_dir, true)
}

fn locate_library_db(
    root: &Path,
    user_dir: Option<&Path>,
    prepare: bool,
) -> Result<Option<PathBuf>, LayoutError> {
    if checked_manifest(root)?.is_none() {
        return Ok(None);
    }
    check_data_dirs(&library_data_dir(root))?;
    let storage = user_dir
        .map(|u| library_storage(u, root))
        .transpose()?
        .unwrap_or_default();
    let db = storage
        .local_db()
        .unwrap_or_else(|| library_data_dir(root).join(DB_FILE));
    require_plain(&super::parent_dir(&db))?;
    require_plain(&db)?;
    if !db.is_file() {
        if let Some(offer) = super::snapshot_offer(&db, user_dir)? {
            return Err(LayoutError::Unreachable(format!(
                "{} Open the library in Suzaku or run storage restore-snapshot to use this copy.",
                offer.description()
            )));
        }
        return Err(missing_database(&db));
    }
    super::handoff::verify_catalog(
        &db,
        root,
        prepare
            && storage
                .pending_db_dir
                .as_ref()
                .is_some_and(|p| p.dir.is_none()),
    )?;
    if prepare && same_path(&db, &library_data_dir(root).join(DB_FILE)) {
        bind_portable_root(&db, root)?;
    } else if !read_library_root(&db).is_some_and(|r| same_path(&r, root)) {
        return Err(LayoutError::Verify(
            "The configured database belongs to a different library.".into(),
        ));
    }
    Ok(Some(db))
}

#[derive(Default)]
struct Stats {
    files: usize,
    bytes: u64,
}

/// A held exclusive lock file; released on drop.
pub(super) struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file description.
        // Unlock before closing so it cannot keep the lock past drop.
        let _ = self.0.unlock();
    }
}

pub(super) fn lock_exclusive(path: &Path, busy: &str) -> Result<Held, LayoutError> {
    require_plain(path)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Held(file)),
        Err(std::fs::TryLockError::WouldBlock) => Err(LayoutError::Busy(busy.to_string())),
        Err(std::fs::TryLockError::Error(e)) => Err(LayoutError::Io(e)),
    }
}

/// Everything that must be stopped while a library's data moves.
fn lock_for_move(dirs: &[&Path], db: &Path) -> Result<Vec<Held>, LayoutError> {
    let mut held = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if seen.iter().any(|s| same_path(s, dir)) || !dir.is_dir() {
            continue;
        }
        seen.push(dir.to_path_buf());
        held.push(lock_exclusive(
            &dir.join("migration.lock"),
            "Another Suzaku window is already moving this library's data.",
        )?);
        held.push(lock_exclusive(
            &dir.join("suzakud.lock"),
            "The Suzaku background server is running. Quit it (tray icon → Quit), then open Suzaku again: the library's data cannot move while it runs.",
        )?);
    }
    let mut name = db.as_os_str().to_owned();
    name.push(".writer.lock");
    held.push(lock_exclusive(
        Path::new(&name),
        "Another Suzaku process is writing this library (a background server or a CLI import). Stop it first.",
    )?);
    held.push(lock_exclusive(
        &crate::writer::in_use_path(db),
        "Close all windows using this database before moving it.",
    )?);
    Ok(held)
}

/// Writes every WAL frame into the main file and empties the WAL. Fails when another connection
/// stops that, which means something still has the database open.
pub(super) fn checkpoint_truncate(db: &Path) -> Result<(), LayoutError> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| LayoutError::Verify(format!("cannot open {}: {e}", db.display())))?;
    conn.busy_timeout(std::time::Duration::from_secs(5)).ok();
    let (busy, _log, _done): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|e| {
            LayoutError::Busy(format!(
                "the database is in use ({e}); close Suzaku everywhere and retry"
            ))
        })?;
    if busy != 0 {
        return Err(LayoutError::Busy(
            "the database is still open in another Suzaku window or process; close it and retry"
                .to_string(),
        ));
    }
    Ok(())
}

fn hash_file(path: &Path) -> std::io::Result<(u64, blake3::Hash)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
    Ok((len, hasher.finalize()))
}

/// Existing copies can be reused after interruption. Only charge new bytes
/// here. The actual copy still verifies content and refuses unrelated files.
fn bytes_to_copy(src: &Path, dst: &Path) -> std::io::Result<u64> {
    require_plain(src)?;
    require_plain(dst)?;
    let src_meta = std::fs::metadata(src)?;
    if src_meta.is_dir() {
        let mut bytes = 0u64;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() || kind.is_dir() {
                bytes = bytes
                    .saturating_add(bytes_to_copy(&entry.path(), &dst.join(entry.file_name()))?);
            }
        }
        return Ok(bytes);
    }
    // Only indexes can be replaced. Different media or database contents
    // stop the move in copy_verified, so no extra pass over those bytes here.
    if dst.is_file()
        && dst.metadata()?.len() == src_meta.len()
        && (!LIBRARY_FILES.iter().any(|name| src.ends_with(name))
            || hash_file(src)? == hash_file(dst)?)
    {
        return Ok(0);
    }
    Ok(src_meta.len())
}

pub(super) fn check_space(dir: &Path, bytes: u64) -> Result<(), LayoutError> {
    let free = fs2::available_space(dir)?;
    if bytes > free {
        return Err(LayoutError::Unreachable(format!(
            "Not enough space in {}. The copy needs {bytes} bytes but only {free} are available.",
            dir.display()
        )));
    }
    Ok(())
}

/// Copies `src` to `dst` through a unique temporary file and renames it into place only after the copy's
/// length and BLAKE3 match the source's. A `dst` that already verifies is left alone.
fn copy_verified(
    src: &Path,
    dst: &Path,
    stats: &mut Stats,
    replace_index: bool,
) -> Result<(), LayoutError> {
    require_plain(src)?;
    require_plain(dst)?;
    let (src_len, src_hash) = hash_file(src)?;
    if dst.is_file()
        && let Ok((len, hash)) = hash_file(dst)
        && len == src_len
        && hash == src_hash
    {
        return Ok(());
    }
    if dst.try_exists()? && !replace_index {
        return Err(LayoutError::Verify(format!(
            "A different file already exists at {}. Choose an empty destination.",
            dst.display()
        )));
    }
    let tmp = verified_temp(src, &super::parent_dir(dst), Some((src_len, src_hash)))?;
    if replace_index {
        tmp.persist(dst).map_err(|e| e.error)?;
    } else {
        tmp.persist_noclobber(dst).map_err(|e| e.error)?;
    }
    stats.files += 1;
    stats.bytes += src_len;
    Ok(())
}

pub(super) fn verified_temp(
    src: &Path,
    dir: &Path,
    expected: Option<(u64, blake3::Hash)>,
) -> Result<tempfile::NamedTempFile, LayoutError> {
    let expected = match expected {
        Some(pair) => pair,
        None => hash_file(src)?,
    };
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut File::open(src)?, &mut tmp)?;
    tmp.as_file().sync_all()?;
    if hash_file(tmp.path())? != expected {
        return Err(LayoutError::Verify(format!(
            "The copy of {} did not match the original.",
            src.display()
        )));
    }
    Ok(tmp)
}

fn copy_tree(src: &Path, dst: &Path, stats: &mut Stats) -> Result<(), LayoutError> {
    require_plain(src)?;
    require_plain(dst)?;
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, stats)?;
        } else if kind.is_file() {
            copy_verified(&entry.path(), &target, stats, false)?;
        }
        // Symlinks are left out: the backup keeps them.
    }
    sync_directory(dst)?;
    Ok(())
}

pub(super) fn reject_journals(dst: &Path) -> Result<(), LayoutError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = dst.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        require_plain(&sidecar)?;
        if sidecar.try_exists()? {
            return Err(LayoutError::Verify(format!(
                "A database journal already exists at {}. Choose an empty destination.",
                sidecar.display()
            )));
        }
    }
    Ok(())
}

fn copy_database(src: &Path, dst: &Path, stats: &mut Stats) -> Result<(), LayoutError> {
    reject_journals(dst)?;
    if !dst.try_exists()? {
        check_space(&super::parent_dir(dst), src.metadata()?.len())?;
    }
    copy_verified(src, dst, stats, false)?;
    sync_directory(&super::parent_dir(dst))?;
    verify_database(src, dst)
}

/// Both files are pinned and checkpointed (or a standalone snapshot). An
/// ordinary read-only SQLite open still creates -shm and -wal for WAL files,
/// which would make this very copy fail the journal check after a crash.
pub(super) fn verify_database(original: &Path, copy: &Path) -> Result<(), LayoutError> {
    let probe = |path: &Path| -> Result<(i64, i64), LayoutError> {
        let err = |e: rusqlite::Error| {
            LayoutError::Verify(format!("Cannot verify {}: {e}", path.display()))
        };
        let conn = super::immutable_db(path)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(err)?;
        let items: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .map_err(err)?;
        Ok((version, items))
    };
    let a = probe(original)?;
    let b = probe(copy)?;
    if a != b {
        return Err(LayoutError::Verify(
            "the copied database differs from the original; nothing was changed".to_string(),
        ));
    }
    Ok(())
}

fn stamp() -> String {
    let ms = now_ms();
    format!("{}-{:03}", ms / 1000, ms % 1000)
}

/// Renames `names` (that exist) from `dir` into a fresh `<prefix>-<time>` folder inside it.
fn set_aside(dir: &Path, names: &[String], prefix: &str) -> std::io::Result<Option<PathBuf>> {
    let present: Vec<&String> = names.iter().filter(|n| dir.join(n).exists()).collect();
    if present.is_empty() {
        return Ok(None);
    }
    let backup = dir.join(format!("{prefix}-{}", stamp()));
    std::fs::create_dir(&backup)?;
    for name in present {
        std::fs::rename(dir.join(name), backup.join(name))?;
    }
    sync_directory(&backup)?;
    sync_directory(dir)?;
    Ok(Some(backup))
}

fn db_file_names(db: &Path) -> Vec<String> {
    let name = db
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    vec![name.clone(), format!("{name}-wal"), format!("{name}-shm")]
}

fn migrate_legacy(
    db: &Path,
    root: &Path,
    user_dir: Option<&Path>,
    db_in_library: Option<bool>,
    progress: &mut dyn FnMut(&str),
) -> Result<(Layout, Option<MigrationReport>), LayoutError> {
    let old_dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let new_dir = library_data_dir(root);
    let db_in_library = db_in_library
        .unwrap_or_else(|| user_dir.is_none() || !recommends_local_database(drive_info(root).kind));
    if !db_in_library && user_dir.is_none() {
        return Err(LayoutError::Unreachable(
            "A per-user settings directory is needed to keep the database local.".into(),
        ));
    }
    check_data_dirs(&new_dir)?;
    if same_path(old_dir, &new_dir) {
        if !db
            .file_name()
            .is_some_and(|n| super::managed_name(n, DB_FILE))
        {
            return Err(LayoutError::Verify(
                "Unexpected database name in the library data folder.".into(),
            ));
        }
        write_manifest(root, "adopt")?;
        return Ok((portable_layout(db, root.to_path_buf(), user_dir), None));
    }
    let mut lock_dirs = vec![old_dir];
    if let Some(u) = user_dir {
        lock_dirs.push(u);
    }
    let _held = lock_for_move(&lock_dirs, db)?;
    // Another process may have finished the move while this one waited for the locks.
    if checked_manifest(root)?.is_some() {
        drop(_held);
        return prepare_with(db, user_dir, Some(db_in_library), progress);
    }
    std::fs::create_dir_all(&new_dir).map_err(|e| {
        LayoutError::Unreachable(format!("cannot create {}: {e}", new_dir.display()))
    })?;
    let _migration = lock_exclusive(
        &new_dir.join("migration.lock"),
        "Another process is preparing this library.",
    )?;
    let _target = lock_exclusive(
        &crate::writer::in_use_path(&new_dir.join(DB_FILE)),
        "The destination database is open.",
    )?;
    let mut stats = Stats::default();

    progress("Preparing the database…");
    checkpoint_truncate(db)?;
    let new_db = new_dir.join(DB_FILE);
    let mut required = 0u64;
    if !db_in_library && new_db.try_exists()? {
        return Err(LayoutError::Verify("A catalog already exists in the library. Preserve both copies and check the database location.".into()));
    }
    if db_in_library {
        reject_journals(&new_db)?;
        required = bytes_to_copy(db, &new_db)?;
    }
    for name in LIBRARY_FILES.iter().chain(LIBRARY_DIRS) {
        let src = old_dir.join(name);
        if src.try_exists()? {
            required = required.saturating_add(bytes_to_copy(&src, &new_dir.join(name))?);
        }
    }
    check_space(&new_dir, required)?;
    for name in LIBRARY_FILES {
        let src = old_dir.join(name);
        if src.is_file() {
            progress(&format!("Copying {name}…"));
            copy_verified(&src, &new_dir.join(name), &mut stats, true)?;
        }
    }
    for name in LIBRARY_DIRS {
        let src = old_dir.join(name);
        if src.is_dir() {
            progress(&format!("Copying {name}/…"));
            copy_tree(&src, &new_dir.join(name), &mut stats)?;
        }
    }
    if db_in_library {
        progress("Copying the database…");
        copy_database(db, &new_db, &mut stats)?;
    } else if let Some(user_dir) = user_dir {
        // The database stays where it is; remember that this machine keeps it local.
        update_library_storage(user_dir, root, |s| {
            s.db_dir = Some(old_dir.to_path_buf());
            s.db_file = db.file_name().and_then(|n| n.to_str()).map(String::from);
        })?;
    }
    // Commit point.
    write_manifest(root, "migration")?;
    progress("Tidying up…");
    let (live_db, backup_dir) = finish_cleanup(old_dir, db, db_in_library, &new_db)?;
    let report = MigrationReport {
        db_path: live_db.clone(),
        db_moved: db_in_library,
        backup_dir,
        files_copied: stats.files,
        bytes_copied: stats.bytes,
    };
    Ok((
        portable_layout(&live_db, root.to_path_buf(), user_dir),
        Some(report),
    ))
}

/// After the manifest exists: set the old copies aside and leave the pointer.
fn finish_cleanup(
    old_dir: &Path,
    old_db: &Path,
    db_in_library: bool,
    new_db: &Path,
) -> Result<(PathBuf, Option<PathBuf>), LayoutError> {
    let mut names: Vec<String> = LIBRARY_FILES.iter().map(|s| (*s).to_string()).collect();
    names.extend(LIBRARY_DIRS.iter().map(|s| (*s).to_string()));
    if db_in_library {
        names.extend(db_file_names(old_db));
    }
    if db_in_library {
        write_json_atomic(
            &old_dir.join(MOVED_FILE),
            &serde_json::json!({ "from": old_db.file_name().and_then(|n| n.to_str()), "db_path": std::path::absolute(new_db)?, "moved_ms": now_ms() }),
        )?;
    }
    let backup = set_aside(old_dir, &names, "pre-library-migration")?;
    Ok((
        if db_in_library {
            new_db.to_path_buf()
        } else {
            old_db.to_path_buf()
        },
        backup,
    ))
}

/// Records a database move to run at the next launch: `Some(dir)` keeps the live database in
/// `dir` (a local disk), `None` puts it back into `<library>/suzaku/`.
pub fn set_pending_db_location(
    user_dir: &Path,
    root: &Path,
    target: Option<PathBuf>,
) -> std::io::Result<()> {
    update_library_storage(user_dir, root, |s| {
        s.pending_db_dir = Some(super::PendingDb { dir: target })
    })
}

/// Moves the live database `db` to `target` (a directory) or into the library, then clears the
/// pending request. The old files are set aside as the backup.
fn relocate_db(
    db: &Path,
    root: &Path,
    user_dir: &Path,
    target: Option<&Path>,
    progress: &mut dyn FnMut(&str),
) -> Result<MigrationReport, LayoutError> {
    let dest_dir = target.map_or_else(|| library_data_dir(root), Path::to_path_buf);
    let dest_db = dest_dir.join(DB_FILE);
    let clear = |s: &mut super::LibraryStorage| s.pending_db_dir = None;
    if same_path(&dest_db, db) {
        update_library_storage(user_dir, root, clear)?;
        return Ok(MigrationReport {
            db_path: db.to_path_buf(),
            ..Default::default()
        });
    }
    let old_dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let _held = lock_for_move(&[old_dir, user_dir], db)?;
    let data = library_data_dir(root);
    let _library = if !same_path(&data, old_dir) && !same_path(&data, user_dir) {
        Some(lock_exclusive(
            &data.join("migration.lock"),
            "Another process is preparing this library.",
        )?)
    } else {
        None
    };
    super::handoff::verify_catalog(db, root, target.is_none())?;
    require_plain(&dest_dir)?;
    std::fs::create_dir_all(&dest_dir)?;
    if target.is_some()
        && dest_dir.canonicalize()?.starts_with(root.canonicalize()?)
        && !same_path(&dest_dir, &library_data_dir(root))
    {
        return Err(LayoutError::Verify(
            "Choose a database directory outside the original library.".into(),
        ));
    }
    let _dest = lock_exclusive(
        &crate::writer::in_use_path(&dest_db),
        "The destination database is open.",
    )?;
    let mut stats = Stats::default();
    checkpoint_truncate(db)?;
    progress("Copying the database…");
    copy_database(db, &dest_db, &mut stats)?;
    retire_move_record(&dest_db)?;
    // Commit: this machine now reads the database from the new place.
    update_library_storage(user_dir, root, |s| {
        s.db_dir = target.map(Path::to_path_buf);
        s.db_file = None;
        s.pending_db_dir = None;
    })?;
    write_json_atomic(
        &old_dir.join(MOVED_FILE),
        &serde_json::json!({ "from": db.file_name().and_then(|n| n.to_str()), "db_path": std::path::absolute(&dest_db)?, "moved_ms": now_ms() }),
    )?;
    let backup = set_aside(old_dir, &db_file_names(db), "pre-db-move")?;
    Ok(MigrationReport {
        db_path: dest_db,
        db_moved: true,
        backup_dir: backup,
        files_copied: stats.files,
        bytes_copied: stats.bytes,
    })
}

/// A second adoption may refresh a linked catalog, but cannot silently
/// replace the library's active database or rebind another managed one.
pub fn check_link_target(db: &Path, root: &Path, user: Option<&Path>) -> Result<(), LayoutError> {
    let db = std::path::absolute(db)?;
    require_plain(&db)?;
    if db.try_exists()?
        && let Some(previous) = super::checked_library_root(&db)?
        && !same_path(&previous, root)
    {
        return Err(LayoutError::Verify(
            "The target database belongs to a different library.".into(),
        ));
    }
    let data = library_data_dir(root);
    let portable = data.join(DB_FILE);
    if checked_manifest(root)?.is_some() {
        let active = locate_library_db(root, user, false)?.ok_or_else(|| missing_database(&db))?;
        if !same_path(&db, &active) {
            return Err(LayoutError::Verify(format!(
                "This library already uses {}. Open that catalog instead.",
                active.display()
            )));
        }
    } else if !same_path(&db, &portable) {
        if user.is_none() {
            return Err(LayoutError::Unreachable(
                "A per-user settings directory is needed for a local catalog.".into(),
            ));
        }
        if portable.try_exists()? {
            return Err(LayoutError::Verify(
                "This library already contains a database. Check the location before adopting."
                    .into(),
            ));
        }
    }
    Ok(())
}

/// Makes the library at `root` a Suzaku-managed one whose database is `db`: creates
/// `<root>/suzaku/`, writes the manifest and, when `db` is not inside that folder, remembers on
/// this machine that the database is kept in `db`'s directory. Used after adopting.
pub fn link_library(db: &Path, root: &Path, user_dir: Option<&Path>) -> std::io::Result<()> {
    let data = library_data_dir(root);
    check_data_dirs(&data).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(&data)?;
    let _lock = lock_exclusive(
        &data.join("migration.lock"),
        "Another process is preparing this library.",
    )
    .map_err(std::io::Error::other)?;
    check_link_target(db, root, user_dir).map_err(std::io::Error::other)?;
    if !read_library_root(db).is_some_and(|r| same_path(&r, root)) {
        return Err(std::io::Error::other(
            "Cannot link a database without its adopted library.",
        ));
    }
    let db_dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !same_path(db_dir, &data)
        && let Some(user_dir) = user_dir
    {
        update_library_storage(user_dir, root, |s| {
            s.db_dir = Some(db_dir.to_path_buf());
            s.db_file = db.file_name().and_then(|n| n.to_str()).map(String::from);
        })?;
    }
    if checked_manifest(root)?.is_none() {
        write_manifest(root, "adopt")?;
    }
    Ok(())
}

/// Where a library adopted for the first time on this machine gets its database: inside
/// `<root>/suzaku/` on an internal solid-state disk, otherwise in `local_dir` (a per-library
/// directory on a local disk) with the library's data still in `<root>/suzaku/`.
pub fn new_library_db(root: &Path, local_dir: &Path) -> PathBuf {
    if recommends_local_database(drive_info(root).kind) {
        local_dir.join(DB_FILE)
    } else {
        library_data_dir(root).join(DB_FILE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn held_lock_releases_while_an_inherited_descriptor_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("suzakud.lock");
        let first = lock_exclusive(&path, "busy").expect("first lock");
        // Like a fork before exec, dup keeps the same open file description alive.
        let inherited = first.0.try_clone().expect("duplicate descriptor");
        drop(first);
        let second = lock_exclusive(&path, "busy").expect("lock again before exec");
        drop(inherited);
        assert!(matches!(
            lock_exclusive(&path, "busy"),
            Err(LayoutError::Busy(_))
        ));
        drop(second);
        lock_exclusive(&path, "busy").expect("final release");
    }

    #[test]
    fn verifying_a_checkpointed_copy_never_leaves_journals_that_block_retry() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("catalog #1 % 日.db");
        let target = dir.path().join("copy #2 % 日.db");
        let db = crate::PhoenixDb::open(&source).unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO items
            (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
            VALUES (1, 'I', 'name', 'jpg', 'image', 1, 1, '')",
            )
            .unwrap();
        drop(db);
        checkpoint_truncate(&source).unwrap();
        let mut stats = Stats::default();
        copy_database(&source, &target, &mut stats).unwrap();
        reject_journals(&target).unwrap();
        assert_eq!(bytes_to_copy(&source, &target).unwrap(), 0);
        copy_database(&source, &target, &mut stats).unwrap();
        assert_eq!(stats.files, 1);
    }

    #[test]
    fn insufficient_space_is_reported_before_copying() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            check_space(dir.path(), u64::MAX)
                .unwrap_err()
                .to_string()
                .contains("Not enough space")
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
