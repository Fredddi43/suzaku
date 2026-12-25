//! Scheduled and manual point-in-time copies. Keep the pinned read local
//! so a slow portable disk does not hold back the writer's WAL checkpoint.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use tempfile::NamedTempFile;

use super::migrate::{Held, check_space, lock_exclusive, reject_journals};
use super::{Layout, LayoutError, parent_dir, require_plain, same_path, sync_directory};

pub const SNAPSHOT_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);

fn min_age(bytes: u64) -> Duration {
    const MIB: u64 = 1024 * 1024;
    if bytes > 1024 * MIB {
        Duration::from_secs(6 * 3600)
    } else if bytes > 256 * MIB {
        Duration::from_secs(2 * 3600)
    } else {
        SNAPSHOT_CHECK_INTERVAL
    }
}

/// The server holds this for its lifetime. A desktop window can fill in
/// for a library without a server by acquiring it just for a due check.
pub struct SnapshotSchedule {
    layout: Layout,
    _owner: Held,
}

impl SnapshotSchedule {
    pub fn claim(layout: &Layout) -> Result<Option<Self>, LayoutError> {
        if !layout.portable || layout.db_in_library {
            return Ok(None);
        }
        let mut path = layout.db_path.as_os_str().to_owned();
        path.push(".snapshot-schedule.lock");
        match lock_exclusive(Path::new(&path), "Another window maintains this snapshot.") {
            Ok(owner) => Ok(Some(Self {
                layout: layout.clone(),
                _owner: owner,
            })),
            Err(LayoutError::Busy(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn run_if_due(&self) -> Result<bool, LayoutError> {
        let db = &self.layout.db_path;
        let snapshot = self.layout.snapshot_path();
        let age = min_age(
            db.metadata()?
                .len()
                .max(snapshot.metadata().map_or(0, |m| m.len())),
        );
        publish(db, &snapshot, Some(age), || {})
    }
}

/// A manual copy always runs, including within the scheduled cooldown.
pub fn write_snapshot(db: &Path, snapshot: &Path) -> Result<(), LayoutError> {
    publish(db, snapshot, None, || {}).map(|_| ())
}

fn sql_error(e: rusqlite::Error) -> LayoutError {
    LayoutError::Verify(format!("Cannot snapshot the library: {e}"))
}

fn probe(c: &Connection) -> Result<(i64, i64), LayoutError> {
    let version = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_error)?;
    let count = c
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .map_err(sql_error)?;
    Ok((version, count))
}

// Never sweep a shared temporary directory or another catalog's files.
// The caller owns snapshot.lock for this target, including after a crash.
fn scratch(dir: &Path, snapshot: &Path) -> Result<NamedTempFile, LayoutError> {
    let key = blake3::hash(super::storage_key(&parent_dir(snapshot)).as_bytes()).to_hex();
    let prefix = format!(".suzaku-snapshot-{}-", &key[..16]);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tail) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        let token = tail
            .strip_suffix("-journal")
            .or_else(|| tail.strip_suffix("-wal"))
            .or_else(|| tail.strip_suffix("-shm"))
            .unwrap_or(tail);
        if token.len() == 16
            && token.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry.file_type()?.is_file()
            && require_plain(&entry.path()).is_ok()
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(tempfile::Builder::new()
        .prefix(&prefix)
        .rand_bytes(16)
        .tempfile_in(dir)?)
}

fn publish(
    db: &Path,
    snapshot: &Path,
    age: Option<Duration>,
    after_backup: impl FnOnce(),
) -> Result<bool, LayoutError> {
    let dir = parent_dir(snapshot);
    let local = parent_dir(db);
    require_plain(&dir)?;
    require_plain(&local)?;
    require_plain(snapshot)?;
    if same_path(db, snapshot) {
        return Err(LayoutError::Verify(
            "The snapshot cannot replace the live database.".into(),
        ));
    }
    let _lease = crate::writer::shared_lease(db)?;
    // A portable copy must stay bound to the same library throughout
    // publication. A legacy database can still make an adjacent copy.
    let managed = if same_path(&dir, &local) {
        None
    } else {
        let root = super::checked_library_root(db)?
            .ok_or_else(|| LayoutError::Verify("Missing snapshot source library.".into()))?;
        let manifest = super::checked_manifest(&root)?.ok_or_else(|| {
            LayoutError::Unreachable("Reconnect the library drive before saving a snapshot.".into())
        })?;
        if !same_path(&super::library_data_dir(&root), &dir)
            || snapshot
                .file_name()
                .is_none_or(|n| !super::managed_name(n, super::SNAPSHOT_FILE))
        {
            return Err(LayoutError::Verify(
                "The snapshot destination belongs to another library.".into(),
            ));
        }
        Some((root, manifest))
    };
    let _lock = lock_exclusive(
        &dir.join("snapshot.lock"),
        "A library snapshot is already in progress.",
    )?;
    reject_journals(snapshot)?;
    if age.is_some_and(|age| !snapshot_is_stale(db, snapshot, age)) {
        // Restoring a portable copy changes its identity. Once the new
        // owner goes local the old snapshot cannot be used for recovery.
        let epoch = managed
            .as_ref()
            .and_then(|(_, m)| m.catalog_epoch.as_deref());
        if epoch.is_none()
            || super::catalog_info(snapshot)?
                .and_then(|s| s.epoch)
                .as_deref()
                == epoch
        {
            return Ok(false);
        }
    }
    let mut tmp = scratch(&dir, snapshot)?;
    let stage = if same_path(&local, &dir) {
        None
    } else {
        Some(scratch(&local, snapshot)?)
    };
    let dest_path = stage.as_ref().unwrap_or(&tmp).path();
    let started = SystemTime::now();
    let expected;
    {
        let mut src =
            Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql_error)?;
        src.busy_timeout(Duration::from_secs(10))
            .map_err(sql_error)?;
        let tx = src.transaction().map_err(sql_error)?;
        expected = probe(&tx)?;
        let pages: u64 = tx
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(sql_error)?;
        let size: u64 = tx
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(sql_error)?;
        let bytes = pages.saturating_mul(size);
        check_space(&dir, bytes)?;
        if stage.is_some() {
            check_space(&local, bytes)?;
        }
        let mut dest = Connection::open(dest_path).map_err(sql_error)?;
        {
            let backup = Backup::new(&tx, &mut dest).map_err(sql_error)?;
            loop {
                match backup.step(1024).map_err(sql_error)? {
                    StepResult::Done => break,
                    StepResult::More => std::thread::yield_now(),
                    _ => {
                        return Err(LayoutError::Busy(
                            "The library was busy during the snapshot. Retry later.".into(),
                        ));
                    }
                }
            }
        }
        tx.commit().map_err(sql_error)?;
        dest.pragma_update(None, "journal_mode", "DELETE")
            .map_err(sql_error)?;
    }
    // Nothing below this point pins a live SQLite read transaction.
    after_backup();
    if let Some(stage) = stage {
        let mut source = File::open(stage.path())?;
        let len = source.metadata()?.len();
        check_space(&dir, len)?;
        if std::io::copy(&mut source, &mut tmp)? != len {
            return Err(LayoutError::Verify("Incomplete portable snapshot.".into()));
        }
    }
    let copied = Connection::open_with_flags(tmp.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(sql_error)?;
    if probe(&copied)? != expected {
        return Err(LayoutError::Verify(
            "The snapshot did not match its source transaction.".into(),
        ));
    }
    drop(copied);
    tmp.as_file().set_modified(started)?;
    tmp.as_file().sync_all()?;
    if let Some((root, manifest)) = managed
        && super::checked_manifest(&root)?.as_ref() != Some(&manifest)
    {
        return Err(LayoutError::Verify(
            "The library changed during the snapshot. Reopen it before trying again.".into(),
        ));
    }
    reject_journals(snapshot)?;
    tmp.persist(snapshot).map_err(|e| e.error)?;
    sync_directory(&dir)?;
    Ok(true)
}

pub fn snapshot_is_stale(db: &Path, snapshot: &Path, min_age: Duration) -> bool {
    let Some(snap) = snapshot.metadata().and_then(|m| m.modified()).ok() else {
        return true;
    };
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    let live = [
        db.metadata().ok(),
        Path::new(&wal).metadata().ok().filter(|m| m.len() > 32),
    ]
    .into_iter()
    .flatten()
    .filter_map(|m| m.modified().ok())
    .max();
    live.is_some_and(|live| live > snap) && snap.elapsed().is_ok_and(|age| age >= min_age)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhoenixDb;

    fn fixture() -> (tempfile::TempDir, Layout) {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("local.db");
        let db = PhoenixDb::open(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES('library_root', ?1)",
                [root.path().to_string_lossy().as_ref()],
            )
            .unwrap();
        drop(db);
        let (layout, _) =
            crate::layout::prepare_with(&db_path, Some(root.path()), Some(false), &mut |_| {})
                .unwrap();
        (root, layout)
    }

    #[test]
    fn one_schedule_per_catalog_and_a_manual_copy_can_bypass_the_cooldown() {
        assert_eq!(min_age(8 << 20), Duration::from_secs(1800));
        assert_eq!(min_age(500 << 20), Duration::from_secs(7200));
        assert_eq!(min_age(4_211_138_560), Duration::from_secs(21600));
        let (_temp, layout) = fixture();
        let owner = SnapshotSchedule::claim(&layout).unwrap().unwrap();
        assert!(SnapshotSchedule::claim(&layout).unwrap().is_none());
        assert!(owner.run_if_due().unwrap());
        let snapshot = layout.snapshot_path();
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES('updated','yes')",
                [],
            )
            .unwrap();
        assert!(!owner.run_if_due().unwrap());
        write_snapshot(&layout.db_path, &snapshot).unwrap();
        let saved = Connection::open(&snapshot).unwrap();
        assert_eq!(
            saved
                .query_row(
                    "SELECT value FROM schema_meta WHERE key='updated'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "yes"
        );
        drop(owner);
        assert!(SnapshotSchedule::claim(&layout).unwrap().is_some());
    }

    #[test]
    fn the_slow_copy_releases_the_wal_and_retains_the_original_read_version() {
        let (_temp, layout) = fixture();
        let db = PhoenixDb::open(&layout.db_path).unwrap();
        db.conn()
            .execute_batch(
                "CREATE TABLE padding(data BLOB); INSERT INTO padding VALUES(zeroblob(5000000));
            INSERT INTO schema_meta(key,value) VALUES('version_test','first');",
            )
            .unwrap();
        let snapshot = layout.snapshot_path();
        publish(&layout.db_path, &snapshot, None, || {
            assert!(matches!(
                write_snapshot(&layout.db_path, &snapshot),
                Err(LayoutError::Busy(_))
            ));
            db.conn()
                .execute(
                    "UPDATE schema_meta SET value='second' WHERE key='version_test'",
                    [],
                )
                .unwrap();
            let busy: i64 = db
                .conn()
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                .unwrap();
            assert_eq!(busy, 0);
        })
        .unwrap();
        let saved = Connection::open(&snapshot).unwrap();
        let value = |c: &Connection| {
            c.query_row(
                "SELECT value FROM schema_meta WHERE key='version_test'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(value(&saved), "first");
        assert_eq!(value(db.conn()), "second");
        assert_eq!(
            saved
                .query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    }

    #[test]
    fn failed_publication_keeps_the_previous_snapshot_and_cleans_only_our_scratch_files() {
        let (temp, layout) = fixture();
        let target = layout.snapshot_path();
        write_snapshot(&layout.db_path, &target).unwrap();
        let before = std::fs::read(&target).unwrap();
        let left = scratch(temp.path(), &target).unwrap().keep().unwrap().1;
        let right = scratch(&layout.data_dir, &target)
            .unwrap()
            .keep()
            .unwrap()
            .1;
        let other = layout.data_dir.join(".suzaku-snapshot-not-ours");
        std::fs::write(&other, b"other").unwrap();
        let journal = layout.data_dir.join("suzaku.snapshot.db-wal");
        assert!(
            publish(&layout.db_path, &target, None, || std::fs::write(
                &journal, b"stale"
            )
            .unwrap())
            .is_err()
        );
        assert!(!left.exists() && !right.exists());
        assert_eq!(std::fs::read(&other).unwrap(), b"other");
        assert_eq!(std::fs::read(&journal).unwrap(), b"stale");
        assert_eq!(std::fs::read(target).unwrap(), before);
    }

    #[test]
    fn a_missing_or_replaced_manifest_cannot_receive_a_snapshot() {
        let (_temp, layout) = fixture();
        let target = layout.snapshot_path();
        let manifest = layout.data_dir.join(super::super::MANIFEST_FILE);
        write_snapshot(&layout.db_path, &target).unwrap();
        let before = std::fs::read(&target).unwrap();
        assert!(
            publish(&layout.db_path, &target, None, || {
                std::fs::remove_file(&manifest).unwrap();
            })
            .is_err()
        );
        assert!(write_snapshot(&layout.db_path, &target).is_err());
        assert_eq!(std::fs::read(target).unwrap(), before);
    }
}
