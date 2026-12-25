//! A portable snapshot is a recovery point, never an additional live writer.
//! Existing libraries start with no epoch. Promotion assigns a new one to
//! both the copied database and the manifest. Ordinary database moves carry
//! it unchanged, including when the new owner also chooses local storage.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::migrate::{
    check_data_dirs, check_space, lock_exclusive, portable_root, reject_journals,
    retire_move_record, verified_temp, verify_database,
};
use super::{
    DB_FILE, LayoutError, MANIFEST_FILE, Manifest, SNAPSHOT_FILE, catalog_info, checked_manifest,
    library_data_dir, library_storage, require_plain, same_path, sync_directory, write_json_atomic,
};

const DIVERGED: &str = "Another copy of this catalog is active. Keep both databases and their journals. Open the latest copy on the computer that restored it before making further changes.";

fn verify_epoch(manifest: &Manifest, epoch: Option<&str>) -> Result<(), LayoutError> {
    if manifest.catalog_epoch.as_deref() != epoch {
        return Err(LayoutError::Verify(DIVERGED.into()));
    }
    Ok(())
}

pub(super) fn verify_catalog(
    db: &Path,
    root: &Path,
    resuming_move: bool,
) -> Result<(), LayoutError> {
    let manifest = checked_manifest(root)?.ok_or_else(|| {
        LayoutError::Unreachable("The library manifest is no longer available.".into())
    })?;
    let info = catalog_info(db)?
        .ok_or_else(|| LayoutError::Verify("The catalog has no library root.".into()))?;
    verify_epoch(&manifest, info.epoch.as_deref())?;
    let portable = library_data_dir(root).join(DB_FILE);
    if !resuming_move && !same_path(db, &portable) && portable.try_exists()? {
        return Err(LayoutError::Verify(DIVERGED.into()));
    }
    Ok(())
}

/// Called after locking the database path, including for CLI sync, raw
/// readers and snapshots. The lock order is nonblocking on both sides.
pub(crate) fn pin_catalog(db: &Path) -> Result<Option<File>, LayoutError> {
    if db
        .file_name()
        .is_some_and(|n| super::managed_name(n, SNAPSHOT_FILE))
    {
        return Err(LayoutError::Verify(
            "A snapshot cannot be opened as a live database. Open the library folder to restore it.".into(),
        ));
    }
    if let Some(root) = portable_root(db) {
        super::migrate::require_connected_library(root)?;
    }
    if !db.try_exists()? {
        if let Some(root) = portable_root(db)
            && checked_manifest(root)?.is_some()
        {
            return Err(LayoutError::Unreachable(
                "This library already has a storage location. Open the library folder to find or restore its database.".into(),
            ));
        }
        return Ok(None);
    }
    let Some(info) = catalog_info(db)? else {
        return Ok(None);
    };
    let root = &info.root;
    if checked_manifest(root)?.is_none() {
        return if info.epoch.is_none() {
            Ok(None)
        } else {
            Err(LayoutError::Unreachable(DIVERGED.into()))
        };
    }
    let portable = library_data_dir(root).join(DB_FILE);
    let lease = if same_path(db, &portable) {
        None
    } else {
        Some(crate::writer::pin_path(&portable)?)
    };
    let manifest = checked_manifest(root)?.ok_or_else(|| {
        LayoutError::Unreachable(
            "The library drive became unavailable while opening the catalog.".into(),
        )
    })?;
    verify_epoch(&manifest, info.epoch.as_deref())?;
    if lease.is_some() && portable.try_exists()? {
        return Err(LayoutError::Verify(DIVERGED.into()));
    }
    Ok(lease)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOffer {
    destination: PathBuf,
    modified: SystemTime,
    bytes: u64,
    manifest: Manifest,
}

impl SnapshotOffer {
    pub fn description(&self) -> String {
        let age = match self.modified.elapsed() {
            Ok(elapsed) => match elapsed.as_secs() {
                0..60 => "less than a minute old".into(),
                60..120 => "1 minute old".into(),
                s @ 120..3600 => format!("{} minutes old", s / 60),
                3600..7200 => "1 hour old".into(),
                s @ 7200..86400 => format!("{} hours old", s / 3600),
                86400..172800 => "1 day old".into(),
                s => format!("{} days old", s / 86400),
            },
            Err(_) => "dated in the future".into(),
        };
        format!(
            "The portable snapshot is {age}. Quit Suzaku and its server on the previous computer. Restoring makes this copy active. Later edits on the previous computer will stay there."
        )
    }
}

/// Only a portable database with no configured local override is eligible.
/// Inspection does not create a database or change the library.
pub fn snapshot_offer(
    db: &Path,
    user: Option<&Path>,
) -> Result<Option<SnapshotOffer>, LayoutError> {
    let destination = std::path::absolute(db)?;
    let Some(root) = portable_root(&destination) else {
        return Ok(None);
    };
    let Some(manifest) = checked_manifest(root)? else {
        return Ok(None);
    };
    let dir = library_data_dir(root);
    check_data_dirs(&dir)?;
    if destination.try_exists()?
        || user
            .map(|u| library_storage(u, root))
            .transpose()?
            .is_some_and(|storage| storage.db_dir.is_some() || storage.pending_db_dir.is_some())
    {
        return Ok(None);
    }
    let snapshot = dir.join(SNAPSHOT_FILE);
    if !snapshot.try_exists()? {
        return Ok(None);
    }
    if !root.join("metadata.json").is_file() || !root.join("images").is_dir() {
        return Err(LayoutError::Unreachable(
            "The library's metadata or images folder is missing.".into(),
        ));
    }
    reject_journals(&destination)?;
    reject_journals(&snapshot)?;
    let info = catalog_info(&snapshot)?
        .ok_or_else(|| LayoutError::Verify("The snapshot has no library root.".into()))?;
    verify_epoch(&manifest, info.epoch.as_deref())?;
    let meta = snapshot.metadata()?;
    Ok(Some(SnapshotOffer {
        destination,
        modified: meta.modified()?,
        bytes: meta.len(),
        manifest,
    }))
}

/// Promote the confirmed snapshot only while the previous catalog, the
/// destination and the snapshot writer are all idle. Never replace a DB.
pub fn restore_snapshot(offer: &SnapshotOffer, user: Option<&Path>) -> Result<(), LayoutError> {
    let db = &offer.destination;
    let root = portable_root(db)
        .ok_or_else(|| LayoutError::Verify("Invalid snapshot destination.".into()))?;
    let dir = library_data_dir(root);
    require_plain(&dir)?;
    let _migration = lock_exclusive(
        &dir.join("migration.lock"),
        "Another process is preparing this library.",
    )?;
    let _restore = lock_exclusive(
        &crate::writer::in_use_path(db),
        "Close the previous library and server before restoring.",
    )?;
    let _snapshot = lock_exclusive(
        &dir.join("snapshot.lock"),
        "A snapshot is still being written.",
    )?;
    let recheck = || -> Result<(), LayoutError> {
        if snapshot_offer(db, user)?.as_ref() != Some(offer) {
            return Err(LayoutError::Verify(
                "The snapshot or location changed. Reopen the library to check again.".into(),
            ));
        }
        Ok(())
    };
    recheck()?;
    check_space(&dir, offer.bytes)?;
    let snapshot = dir.join(SNAPSHOT_FILE);
    let tmp = verified_temp(&snapshot, &dir, None)?;
    verify_database(&snapshot, tmp.path())?;
    let mut manifest = offer.manifest.clone();
    let failed = |e: rusqlite::Error| {
        LayoutError::Verify(format!("Cannot prepare the restored database: {e}"))
    };
    {
        let mut conn = rusqlite::Connection::open_with_flags(
            tmp.path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(failed)?;
        conn.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
        )
        .map_err(failed)?;
        let tx = conn.transaction().map_err(failed)?;
        let epoch: String = tx
            .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
            .map_err(failed)?;
        tx.execute("INSERT OR REPLACE INTO schema_meta(key,value) VALUES ('suzaku_catalog_epoch',?1),('library_root',?2)",
            rusqlite::params![epoch, root.to_string_lossy()]).map_err(failed)?;
        tx.commit().map_err(failed)?;
        manifest.catalog_epoch = Some(epoch);
    }
    tmp.as_file().sync_all()?;
    recheck()?;
    retire_move_record(db)?;
    tmp.persist_noclobber(db).map_err(|e| e.error)?;
    sync_directory(&dir)?;
    // A crash between publications leaves two different epochs. Both
    // clients refuse to proceed, with the snapshot and source still intact.
    write_json_atomic(&dir.join(MANIFEST_FILE), &manifest)?;
    Ok(())
}
