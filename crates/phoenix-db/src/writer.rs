use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use phoenix_core::{PhoenixError, Result};
use rusqlite::{Connection, TransactionBehavior};

use crate::schema::{configure_connection, run_migrations};

/// Owner of one SQLite connection. Several processes (daemon, desktop, CLI) may open the same
/// file-backed database at once. WAL lets readers run beside one writer, `busy_timeout` makes
/// a writer wait for another, and every `transaction()` starts `IMMEDIATE` so a read-then-write
/// transaction takes the write lock up front instead of failing with `SQLITE_BUSY` when it
/// upgrades. Bulk writers (the daemon, CLI adopt) also hold a [`WriterLock`]. The desktop app
/// does not: its edits, imports (new item ids are allocated inside an `IMMEDIATE`
/// transaction), folder/tag deletes and Empty Trash are short transactions of their own, and
/// the daemon's in-memory index only learns of them after a restart.
pub struct PhoenixDb {
    conn: Connection,
    // Held until after SQLite closes. Unlike the bulk writer lock, this lease is
    // shared by interactive clients. Moving a database needs it exclusively.
    in_use: Option<DatabaseLease>,
}

pub(crate) fn in_use_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".open.lock");
    PathBuf::from(name)
}

/// A local database also pins the handoff point on the library drive.
pub struct DatabaseLease {
    db: File,
    portable: Option<File>,
    exclusive: bool,
}

impl Drop for DatabaseLease {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file description.
        // Unlock before closing so a shared lease cannot block the next exclusive user.
        let _ = self.db.unlock();
        if let Some(portable) = &self.portable {
            let _ = portable.unlock();
        }
    }
}

fn lease_file(db: &Path) -> std::io::Result<File> {
    let path = in_use_path(db);
    crate::layout::require_plain(&path)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

pub(crate) fn pin_path(db: &Path) -> std::io::Result<File> {
    let file = lease_file(db)?;
    file.try_lock_shared().map_err(|e| match e {
        TryLockError::WouldBlock => std::io::Error::other(
            "The database is being moved or imported. Try again when it finishes.",
        ),
        TryLockError::Error(e) => e,
    })?;
    Ok(file)
}

/// Pin the database location while a raw SQLite connection is open.
pub fn shared_lease(db: &Path) -> std::io::Result<DatabaseLease> {
    checked_lease(db, pin_path(db)?, false)
}

fn checked_lease(db: &Path, file: File, exclusive: bool) -> std::io::Result<DatabaseLease> {
    if let Some(moved) = crate::layout::checked_moved_target(db)? {
        return Err(std::io::Error::other(format!(
            "This database moved to {}. Open the active copy instead.",
            moved.display()
        )));
    }
    let portable = crate::layout::pin_catalog(db).map_err(std::io::Error::other)?;
    Ok(DatabaseLease {
        db: file,
        portable,
        exclusive,
    })
}

impl PhoenixDb {
    /// Companion to an already-open writer. No CREATE, migrations or journal mode changes.
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self> {
        let in_use =
            shared_lease(path.as_ref()).map_err(|e| PhoenixError::Storage(e.to_string()))?;
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| PhoenixError::Storage(format!("open library reader: {e}")))?;
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA cache_size=-16384; PRAGMA temp_store=MEMORY;",
        )
        .map_err(|e| PhoenixError::Storage(format!("configure library reader: {e}")))?;
        Ok(Self {
            conn,
            in_use: Some(in_use),
        })
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let in_use = shared_lease(path).map_err(|e| PhoenixError::Storage(e.to_string()))?;
        Self::open_with_lease(path, in_use)
    }

    /// A first import may suspend database-wide triggers only while no
    /// other window can open the catalog. Re-adoption and an existing
    /// window both keep normal shared access with all triggers enabled.
    fn open_for_adoption(path: &Path) -> Result<Self> {
        let storage = |e: std::io::Error| PhoenixError::Storage(e.to_string());
        if path.try_exists().map_err(storage)? {
            let db = Self::open(path)?;
            if !db.empty_catalog()? {
                return Ok(db);
            }
        }
        let file = lease_file(path).map_err(storage)?;
        match file.try_lock() {
            Ok(()) => {
                Self::open_with_lease(path, checked_lease(path, file, true).map_err(storage)?)
            }
            Err(TryLockError::WouldBlock) => Self::open(path),
            Err(TryLockError::Error(e)) => Err(storage(e)),
        }
    }

    fn empty_catalog(&self) -> Result<bool> {
        self.conn
            .query_row("SELECT NOT EXISTS(SELECT 1 FROM items)", [], |r| r.get(0))
            .map_err(|e| PhoenixError::Storage(format!("check adoption target: {e}")))
    }

    /// Check again under the exclusive lease, since a window could have
    /// inserted an item between the initial lookup and acquiring the lock.
    fn can_bulk_adopt(&self) -> Result<bool> {
        if self.in_use.as_ref().is_some_and(|lease| !lease.exclusive) {
            return Ok(false);
        }
        self.empty_catalog()
    }

    /// Keep both the bulk writer lock and the database lease until all
    /// suspended triggers are restored, including on a failed cache read.
    pub fn with_adoption<T>(
        path: &Path,
        from_cache: bool,
        import: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let _writer = WriterLock::acquire(path)?;
        let mut db = Self::open_for_adoption(path)?;
        if !db.can_bulk_adopt()? {
            return import(&mut db);
        }
        db.suspend_for_adoption(from_cache)?;
        let result = import(&mut db);
        let tracking = crate::sync_tracking::ensure(&db.conn);
        if from_cache {
            crate::schema::ensure_items_fts(&mut db.conn)?;
        }
        tracking?;
        result
    }

    fn suspend_for_adoption(&mut self, from_cache: bool) -> Result<()> {
        let storage = |e| PhoenixError::Storage(format!("prepare bulk adoption: {e}"));
        let tx = self.conn.transaction().map_err(storage)?;
        crate::sync_tracking::drop_triggers(&tx)?;
        if from_cache {
            // Retain normal WAL durability. Only this short-lived importer
            // connection needs the larger page cache.
            tx.execute_batch(
                "PRAGMA cache_size = -131072;
                 DROP TRIGGER IF EXISTS items_fts_ai;
                 DROP TRIGGER IF EXISTS items_fts_ad;
                 DROP TRIGGER IF EXISTS items_fts_au;",
            )
            .map_err(storage)?;
        }
        tx.commit().map_err(storage)
    }

    fn open_with_lease(path: &Path, in_use: DatabaseLease) -> Result<Self> {
        let mut conn = Connection::open(path)
            .map_err(|e| PhoenixError::Storage(format!("open sqlite db: {e}")))?;
        configure_connection(&conn)?;
        run_migrations(&mut conn)?;
        crate::sync_tracking::ensure(&conn)?;
        crate::schema::ensure_items_fts(&mut conn)?;
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        Ok(Self {
            conn,
            in_use: Some(in_use),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()
            .map_err(|e| PhoenixError::Storage(format!("open in-memory sqlite db: {e}")))?;
        configure_connection(&conn)?;
        run_migrations(&mut conn)?;
        crate::sync_tracking::ensure(&conn)?;
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        Ok(Self { conn, in_use: None })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Begins a deferred read-only snapshot transaction when the connection is in autocommit
    /// mode, so multi-statement reads observe one consistent WAL snapshot while callers already
    /// inside an explicit transaction participate in it without nesting.
    pub(crate) fn begin_read_snapshot(
        &self,
        ctx: &'static str,
    ) -> Result<Option<rusqlite::Transaction<'_>>> {
        if self.conn.is_autocommit() {
            rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)
                .map(Some)
                .map_err(|e| PhoenixError::Storage(format!("{ctx}: {e}")))
        } else {
            Ok(None)
        }
    }
}

/// Advisory lock on `<db>.writer.lock` marking the one process allowed to run the long bulk
/// writes (adopt, the daemon's in-memory index and its id counter) on a database. Held by
/// `phoenixd` for its lifetime and by CLI `adopt`; the desktop app's own short transactions
/// (edits, imports, deletes) do not take it. Drop releases the lock explicitly. After a
/// crash the OS releases it when the last descriptor closes.
#[derive(Debug)]
pub struct WriterLock {
    file: File,
    path: PathBuf,
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same open file description.
        // Unlock before closing so it cannot delay the next bulk writer.
        let _ = self.file.unlock();
    }
}

impl WriterLock {
    /// Takes the lock without waiting. Fails if another process holds it.
    pub fn acquire(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref();
        let mut name = db_path.as_os_str().to_owned();
        name.push(".writer.lock");
        let path = PathBuf::from(name);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| PhoenixError::Storage(format!("open {}: {e}", path.display())))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file, path }),
            Err(TryLockError::WouldBlock) => Err(PhoenixError::Storage(format!(
                "another Suzaku process (suzakud or a CLI import) is already writing {}; stop it first",
                db_path.display()
            ))),
            Err(TryLockError::Error(e)) => Err(PhoenixError::Storage(format!(
                "lock {}: {e}",
                path.display()
            ))),
        }
    }

    /// Path of the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interrupted_exclusive_adoption_rebuilds_search_and_tracking_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("interrupted.db");
        let mut first = PhoenixDb::open_for_adoption(&path).unwrap();
        first.suspend_for_adoption(true).unwrap();
        first.conn().execute_batch(
            "INSERT INTO items(id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
             VALUES (1, 'MINE', 'existing', 'png', 'image', 1, 1, '');"
        ).unwrap();
        let hits = |db: &PhoenixDb, query: &str| {
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH ?1",
                    [query],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(hits(&first, "existing"), 0);
        drop(first); // No finalizer ran.
        let next = PhoenixDb::open(&path).unwrap();
        assert_eq!(hits(&next, "existing"), 1);
        next.conn()
            .execute_batch("UPDATE items SET name='updated' WHERE id=1;")
            .unwrap();
        assert_eq!(hits(&next, "updated"), 1);
        assert_eq!(hits(&next, "existing"), 0);
        assert_eq!(
            next.conn()
                .query_row("SELECT item_id FROM eagle_dirty", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn bulk_adoption_excludes_other_windows_only_for_an_unshared_empty_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adopt.db");
        let first = PhoenixDb::open_for_adoption(&path).unwrap();
        assert!(first.can_bulk_adopt().unwrap());
        assert!(PhoenixDb::open(&path).is_err());
        assert!(PhoenixDb::open_reader(&path).is_err());
        drop(first);

        let window = PhoenixDb::open(&path).unwrap();
        let shared = PhoenixDb::open_for_adoption(&path).unwrap();
        assert!(!shared.can_bulk_adopt().unwrap());
        drop(shared);
        drop(window);
        let retry = PhoenixDb::open_for_adoption(&path).unwrap();
        assert!(retry.can_bulk_adopt().unwrap());
        retry.conn().execute_batch(
            "INSERT INTO items(id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
             VALUES (1, 'MINE', 'existing', 'png', 'image', 1, 1, '');"
        ).unwrap();
        assert!(!retry.can_bulk_adopt().unwrap());
        drop(retry);
        let repeat = PhoenixDb::open_for_adoption(&path).unwrap();
        assert!(!repeat.can_bulk_adopt().unwrap());
        PhoenixDb::open(&path).unwrap();
    }

    /// The daemon and the desktop app open the same database file at once. Both opens must
    /// succeed and see each other's committed writes (regression: EXCLUSIVE locking made the
    /// second open fail, so the desktop silently fell back to the demo library).
    #[test]
    fn two_connections_open_same_file_and_see_each_others_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        let a = PhoenixDb::open(&path).expect("first open");
        let b = PhoenixDb::open(&path).expect("second open while first is held");

        a.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (1, 'A1', 'from a', 'jpg', 'image', 1, 1, '')",
                [],
            )
            .expect("write via a");
        let name: String = b
            .conn()
            .query_row("SELECT name FROM items WHERE id = 1", [], |r| r.get(0))
            .expect("read via b");
        assert_eq!(name, "from a");

        b.conn()
            .execute("UPDATE items SET name = 'from b' WHERE id = 1", [])
            .expect("write via b");
        let name: String = a
            .conn()
            .query_row("SELECT name FROM items WHERE id = 1", [], |r| r.get(0))
            .expect("read via a");
        assert_eq!(name, "from b");

        let mode: String = b
            .conn()
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    /// A read-then-write transaction must wait for another connection's write, not fail with
    /// `database is locked` (deferred transactions skip the busy handler when upgrading).
    #[test]
    fn read_then_write_transaction_waits_for_concurrent_writer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        let mut a = PhoenixDb::open(&path).expect("open a");
        let mut b = PhoenixDb::open(&path).expect("open b");

        let tx_a = a.conn_mut().transaction().expect("a begins");
        tx_a.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
             VALUES (1, 'A1', 'a', 'jpg', 'image', 1, 1, '')",
            [],
        )
        .expect("a writes");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let writer_b = std::thread::spawn(move || {
            started_tx.send(()).expect("signal");
            let tx = b.conn_mut().transaction()?;
            let n: i64 = tx.query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (2, 'B2', 'b', 'jpg', 'image', 1, 1, '')",
                [],
            )?;
            tx.commit()?;
            Ok::<i64, rusqlite::Error>(n)
        });
        started_rx.recv().expect("b started");
        std::thread::sleep(std::time::Duration::from_millis(300));
        tx_a.commit().expect("a commits");
        let seen = writer_b
            .join()
            .expect("join")
            .expect("b waited and committed");
        assert_eq!(seen, 1, "b's transaction starts after a commits");
    }

    /// While another process holds an EXCLUSIVE lock (an old daemon build), opening must fail
    /// within seconds instead of retrying the WAL switch for minutes.
    #[test]
    fn open_fails_fast_while_another_connection_holds_exclusive_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        drop(PhoenixDb::open(&path).expect("create"));
        let holder = Connection::open(&path).expect("holder");
        holder
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL;")
            .expect("exclusive");
        let _: i64 = holder
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .expect("take lock");

        let start = std::time::Instant::now();
        let Err(err) = PhoenixDb::open(&path) else {
            panic!("open must fail while another connection holds an exclusive lock");
        };
        let waited = start.elapsed();
        assert!(err.to_string().contains("locked"), "{err}");
        assert!(
            waited < std::time::Duration::from_secs(12),
            "waited {waited:?}"
        );
    }

    /// Only one process at a time may hold the bulk-writer lock; it frees on drop.
    #[test]
    fn writer_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        let first = WriterLock::acquire(&path).expect("first lock");
        assert!(first.path().ends_with("phoenix.db.writer.lock"));
        let err = WriterLock::acquire(&path).expect_err("second lock must fail");
        assert!(err.to_string().contains("already writing"), "{err}");
        drop(first);
        WriterLock::acquire(&path).expect("lock again after release");
    }

    #[cfg(unix)]
    #[test]
    fn writer_lock_releases_while_an_inherited_descriptor_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        let first = WriterLock::acquire(&path).expect("first writer");
        let inherited = first.file.try_clone().expect("duplicate descriptor");
        drop(first);
        let second = WriterLock::acquire(&path).expect("restart before exec");
        drop(inherited);
        let err = WriterLock::acquire(&path).expect_err("replacement writer still owns the lock");
        assert!(err.to_string().contains("already writing"), "{err}");
        drop(second);
        WriterLock::acquire(&path).expect("final release");
    }

    #[cfg(unix)]
    #[test]
    fn database_lease_releases_while_an_inherited_descriptor_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("phoenix.db");
        let lease = shared_lease(&path).expect("shared lease");
        let inherited = lease.db.try_clone().expect("duplicate descriptor");
        drop(lease);
        let mover = lease_file(&path).expect("lease file");
        mover.try_lock().expect("exclusive lock before exec");
        drop(inherited);
        assert!(
            shared_lease(&path).is_err(),
            "the exclusive owner still holds the lock"
        );
        drop(mover);
        shared_lease(&path).expect("final release");
    }

    /// A database kept on this computer also pins the library's own copy of the catalog.
    #[cfg(unix)]
    #[test]
    fn portable_pin_releases_while_an_inherited_descriptor_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("Lib.library");
        std::fs::create_dir_all(root.join("images")).expect("library");
        std::fs::write(root.join("metadata.json"), b"{}").expect("metadata");
        let user = dir.path().join("user");
        std::fs::create_dir_all(&user).expect("user dir");
        let path = user.join("suzaku.db");
        PhoenixDb::open(&path)
            .expect("create")
            .conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .expect("adopt");
        let (layout, _) =
            crate::layout::prepare_with(&path, Some(&user), Some(false), &mut |_: &str| {})
                .expect("make portable");
        assert!(layout.portable && !layout.db_in_library);

        let lease = shared_lease(&path).expect("shared lease");
        let pin = lease.portable.as_ref().expect("the library copy is pinned");
        let inherited = pin.try_clone().expect("duplicate descriptor");
        let catalog = crate::layout::library_data_dir(&root).join(crate::layout::DB_FILE);
        let mover = lease_file(&catalog).expect("lease file");
        assert!(mover.try_lock().is_err(), "pinned while the lease is alive");
        drop(lease);
        mover.try_lock().expect("exclusive lock before exec");
        drop(inherited);
    }

    /// Concurrent first opens of a fresh file must migrate it once, not fail on CREATE TABLE.
    #[test]
    fn concurrent_fresh_opens_migrate_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fresh.db");
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || PhoenixDb::open(&p).map(|_| ()))
            })
            .collect();
        for h in handles {
            h.join().expect("join").expect("concurrent open");
        }
        let db = PhoenixDb::open(&path).expect("reopen");
        let version: u32 = db
            .conn()
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, crate::schema::SCHEMA_VERSION);
        let mode: String = db
            .conn()
            .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
            .expect("journal mode");
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn initializes_schema_and_trigram_fts_for_latin_and_cjk() {
        let db = PhoenixDb::open_in_memory().expect("open in-memory db");
        let version: u32 = db
            .conn()
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(version, crate::schema::SCHEMA_VERSION);

        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (1, 'M1A2B3C4D5E6F', '白猫メイド portrait 立ち絵', 'jpg', 'image', 1000, 1000, 'cosplay maid')",
                [],
            )
            .expect("insert item");

        for term in ["portrait", "白猫メ", "メイド", "cosplay"] {
            let hit_id: i64 = db
                .conn()
                .query_row(
                    "SELECT rowid FROM items_fts WHERE items_fts MATCH ?1",
                    [term],
                    |row| row.get(0),
                )
                .unwrap_or_else(|e| panic!("fts query for `{term}` failed: {e}"));
            assert_eq!(hit_id, 1);
        }
    }

    #[test]
    fn hard_deleting_an_item_leaves_a_tombstone_and_old_databases_migrate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("v2.db");
        {
            // A version-2 database (before tombstones): it must gain the table and the trigger.
            let conn = rusqlite::Connection::open(&path).expect("open");
            conn.execute_batch(crate::schema::MIGRATION_0001_INIT)
                .expect("0001");
            conn.execute_batch(crate::schema::MIGRATION_0002_SORT_INDEXES)
                .expect("0002");
            conn.execute_batch("PRAGMA user_version = 2;").expect("v2");
        }
        let db = PhoenixDb::open(&path).expect("open migrates");
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                 VALUES (7, 'GONEITEM0007', 'x', 'png', 'image', 1, 1, '')",
                [],
            )
            .expect("insert");
        db.conn()
            .execute("DELETE FROM items WHERE id = 7", [])
            .expect("delete");
        let (eagle_id, at): (String, i64) = db
            .conn()
            .query_row(
                "SELECT eagle_id, deleted_at_ms FROM deleted_items WHERE item_id = 7",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("tombstone");
        assert_eq!(eagle_id, "GONEITEM0007");
        assert!(at > 1_600_000_000_000, "wall-clock milliseconds, got {at}");
        let floor: i64 = db
            .conn()
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM schema_meta WHERE key = 'tombstones_since_ms'",
                [],
                |r| r.get(0),
            )
            .expect("floor");
        assert!(floor > 1_600_000_000_000);
    }

    #[test]
    fn sort_indexes_exist_and_migrate_a_version_one_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("v1.db");
        {
            // A database as the pre-index build left it: schema 0001 only, user_version 1.
            let conn = rusqlite::Connection::open(&path).expect("open");
            conn.execute_batch(crate::schema::MIGRATION_0001_INIT)
                .expect("0001");
            conn.execute_batch("PRAGMA user_version = 1;").expect("v1");
        }
        let db = PhoenixDb::open(&path).expect("open migrates");
        let version: u32 = db
            .conn()
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, crate::schema::SCHEMA_VERSION);
        for index in [
            "idx_items_active_created_cov",
            "idx_items_active_name_cov",
            "idx_items_active_size_cov",
            "idx_items_active_rating_cov",
            "idx_items_modified_at",
            "idx_item_palettes_bin_ratio",
        ] {
            let found: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [index],
                    |r| r.get(0),
                )
                .expect("sqlite_master");
            assert_eq!(found, 1, "{index} must exist after migration");
        }
        for dropped in [
            "idx_items_created_at",
            "idx_items_name_nocase",
            "idx_items_size_bytes",
            "idx_items_rating",
            "idx_item_palettes_bin",
        ] {
            let found: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [dropped],
                    |r| r.get(0),
                )
                .expect("sqlite_master");
            assert_eq!(found, 0, "redundant {dropped} must be pruned in v14");
        }
        let plan: String = db
            .conn()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id FROM items WHERE trashed_at_ms IS NULL ORDER BY name COLLATE NOCASE ASC, id ASC LIMIT 10",
                [],
                |r| r.get(3),
            )
            .expect("plan");
        assert!(
            plan.contains("COVERING INDEX idx_items_active_name_cov"),
            "plan: {plan}"
        );
    }
}
