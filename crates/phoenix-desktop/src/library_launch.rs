//! Opening the library at launch without holding the window back.
//!
//! Opening a Suzaku database can run a one-time schema migration that takes minutes on a large
//! library (and another process may hold the write lock meanwhile, up to the migration busy
//! timeout). So the window comes up first in a "Preparing library…" state and the open runs on
//! a worker thread; the result is installed by [`DesktopState::drain_library_open`] (from
//! `on_poll`) through the same `install_library` path a library switch uses. A failure keeps
//! the window on an error card with a Retry button: it never falls back to the demo library.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use phoenix_db::layout::SnapshotOffer;
use rune::{col, icon, row, text};

use crate::assets;
use crate::library::{LiveLibrary, LoadedLibraryBootstrap};
use crate::state::{DesktopState, JobSlot};
use crate::theme as ui;
use crate::theme::{PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_SUBHEAD, rgba};

/// Pending versioned SQLite backup restore executed on the library-open worker once the live
/// library handle has been dropped and exclusive locks are available.
#[derive(Debug, Clone)]
pub struct BackupRestoreRequest {
    pub backup_path: PathBuf,
    pub safety_dir: PathBuf,
}

/// What the "Preparing library…" window is waiting for.
#[derive(Debug, Clone)]
pub struct LibraryPreparing {
    /// The database being opened.
    pub path: PathBuf,
    /// What the worker is doing right now (shown under the title).
    pub stage: String,
    /// Why the last attempt failed; the card then offers Retry and the other ways out.
    pub error: Option<String>,
    /// Present only on the recovery card for a missing portable database.
    restore_offer: Option<SnapshotOffer>,
    /// Present when restoring a versioned SQLite backup from Settings → Library → Backup.
    pending_backup_restore: Option<BackupRestoreRequest>,
    /// The launch notice (a settings file that could not be read) that outlives the install.
    /// Any other toast raised while the card is up belongs to the placeholder and is dropped.
    pub notice: Option<String>,
    /// Files dropped on the card, imported once the library is installed.
    pub queued_imports: Vec<PathBuf>,
    /// Start the sibling daemon once the library is open (and migrated): the daemon opens the
    /// same database, so starting it earlier would make one of the two wait behind the other's
    /// migration.
    pub daemon_after_open: bool,
    /// A switch from the library that is open (not the launch open): once installed the toast
    /// says "Switched to …", and a failed open can go back to the library that is still there.
    pub switching: bool,
    /// A library asked for while this one is still opening: it opens as soon as this open
    /// finishes (the finished open is dropped, its migration stays done). Shown on the card.
    pub next_path: Option<PathBuf>,
    /// The open library was asked for while this switch is still running: once it finishes
    /// its result is dropped and the window goes back to the open library.
    pub back_to_current: bool,
}

impl LibraryPreparing {
    /// The card of a switch to the library at `path`.
    pub fn switching_to(path: PathBuf) -> Self {
        Self {
            path,
            stage: STAGE_OPENING.to_string(),
            error: None,
            restore_offer: None,
            pending_backup_restore: None,
            notice: None,
            queued_imports: Vec::new(),
            daemon_after_open: false,
            switching: true,
            next_path: None,
            back_to_current: false,
        }
    }
}

struct OpenFailure {
    message: String,
    offer: Option<Box<SnapshotOffer>>,
    /// Set once `restore_backup` has atomically replaced the live database so a subsequent
    /// open/bootstrap error clears `pending_backup_restore` and Retry only re-opens the DB.
    backup_restore_completed: bool,
}

type OpenResult = Result<(Arc<LiveLibrary>, LoadedLibraryBootstrap), OpenFailure>;

/// A running open: the worker's result slot and its live stage text.
#[derive(Clone)]
pub struct LibraryOpenJob {
    slot: JobSlot<OpenResult>,
    stage: Arc<Mutex<String>>,
}

const STAGE_OPENING: &str = "Opening the library database…";
pub(crate) const STAGE_UPGRADING: &str =
    "Updating the database for this version of Suzaku. Large libraries may take a few minutes.";
const STAGE_READING: &str = "Reading folders and tags…";

/// Whether the database at `path` is older than this build's schema (read-only peek: nothing is
/// migrated or locked).
fn needs_migration(path: &Path) -> bool {
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return false;
    };
    conn.query_row("PRAGMA user_version;", [], |r| r.get::<_, u32>(0))
        .is_ok_and(|v| v < phoenix_db::schema::SCHEMA_VERSION)
}

impl LibraryOpenJob {
    /// A job that never finishes: scenes show the "Preparing" card without opening anything.
    pub(crate) fn idle() -> Self {
        Self {
            slot: Arc::new(Mutex::new(None)),
            stage: Arc::new(Mutex::new(String::new())),
        }
    }
}

/// Starts the sibling daemon once the library is open (and migrated). Not in tests: they record
/// what the library looked like at that moment instead.
fn start_daemon_after_open(lib: Option<&LiveLibrary>) {
    #[cfg(not(test))]
    {
        let db = lib.map(|l| l.db_path.clone());
        std::thread::spawn(move || crate::spawn_daemon_if_needed(db));
    }
    #[cfg(test)]
    DAEMON_STARTS.with(|starts| {
        let version = lib.map(|l| {
            rusqlite::Connection::open(&l.db_path)
                .and_then(|c| c.query_row("PRAGMA user_version;", [], |r| r.get::<_, u32>(0)))
                .unwrap_or(0)
        });
        starts.borrow_mut().push(version);
    });
}

#[cfg(test)]
thread_local! {
    /// One entry per daemon start: the schema version of the open library at that moment.
    static DAEMON_STARTS: std::cell::RefCell<Vec<Option<u32>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl DesktopState {
    /// A window state that is waiting for the library at `path` to open: nothing is read from
    /// the disk here.
    pub fn preparing_library(path: PathBuf) -> DesktopState {
        DesktopState {
            library_preparing: Some(LibraryPreparing {
                path,
                stage: STAGE_OPENING.to_string(),
                error: None,
                restore_offer: None,
                pending_backup_restore: None,
                notice: None,
                queued_imports: Vec::new(),
                daemon_after_open: false,
                switching: false,
                next_path: None,
                back_to_current: false,
            }),
            ..DesktopState::default()
        }
    }

    /// Save the current library before disconnecting it, even if its next
    /// scheduled copy is hours away. The file lock also covers the server.
    pub fn save_library_snapshot(&mut self) {
        if self.snapshot_job.is_some() || self.reject_if_read_only("save a snapshot") {
            return;
        }
        let Some(lib) = self.live_library.as_ref() else {
            return;
        };
        let layout = lib.layout.clone();
        if !layout.portable || layout.db_in_library {
            return;
        }
        let result: JobSlot<Result<PathBuf, String>> = Arc::new(Mutex::new(None));
        self.snapshot_job = Some(result.clone());
        self.status_toast_filter = None;
        self.status_toast = Some("Saving a snapshot. Keep the library connected…".into());
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-save-snapshot".into())
            .spawn(move || {
                let path = layout.snapshot_path();
                let saved = std::panic::catch_unwind(|| {
                    phoenix_db::layout::write_snapshot(&layout.db_path, &path)
                })
                .map_err(|_| "Snapshot worker stopped unexpectedly.".to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
                .map(|()| path);
                if let Ok(mut slot) = result.lock() {
                    *slot = Some(saved);
                }
                if let Some(wake) = waker {
                    wake();
                }
            });
        if let Err(e) = spawned {
            self.snapshot_job = None;
            self.status_toast = Some(format!("Could not start the snapshot ({e})"));
        }
    }

    pub fn drain_library_snapshot(&mut self) -> bool {
        let Some(result) = self
            .snapshot_job
            .as_ref()
            .and_then(|slot| slot.lock().ok()?.take())
        else {
            return false;
        };
        self.snapshot_job = None;
        self.status_toast_filter = None;
        self.status_toast = Some(match result {
            Ok(path) => format!("Snapshot saved to {}", path.display()),
            Err(e) => format!("Could not save the snapshot. {e}"),
        });
        true
    }

    /// Starts opening the library `library_preparing` names, on a worker thread. No-op when
    /// nothing is being prepared or an open is already running.
    pub fn begin_library_open(&mut self) {
        self.open_with_snapshot(None);
    }

    fn restore_library_snapshot(&mut self) {
        if self.library_open_job.is_some() || self.reject_if_read_only("restore a snapshot") {
            return;
        }
        let Some(preparing) = self.library_preparing.as_mut() else {
            return;
        };
        let Some(offer) = preparing.restore_offer.take() else {
            return;
        };
        preparing.error = None;
        self.open_with_snapshot(Some(offer));
    }

    /// Drops the active library handle so exclusive SQLite locks can be acquired, runs the
    /// verified backup restore off the UI thread (saving a `PreRestore` safety copy first), and
    /// reloads the restored database cleanly.
    pub fn begin_backup_restore(&mut self, entry: phoenix_db::layout::BackupEntry) {
        if self.library_open_job.is_some() || self.reject_if_read_only("restore a backup") {
            return;
        }
        if self.backup.create_job.is_some() || self.snapshot_job.is_some() {
            self.status_toast_filter = None;
            self.status_toast = Some(
                "Wait for the active backup or snapshot to finish before restoring.".to_string(),
            );
            return;
        }
        let Some(db_path) = self.live_library.as_ref().map(|lib| lib.db_path.clone()) else {
            return;
        };
        let safety_dir = match self.resolved_backup_dir().or_else(|| {
            entry
                .path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        }) {
            Some(dir) => dir,
            None => {
                self.status_toast_filter = None;
                self.status_toast =
                    Some("Could not determine backup folder for Pre-Restore safety copy.".into());
                return;
            }
        };

        self.flush_dirty_boards_save();
        self.cancel_originals();
        self.export_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.eagle_sync_cancel
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.eagle_sync_handle.take() {
            handle.cancel_and_detach();
        }
        // Stop background watchers/reviews/caches that hold strong Arc<LiveLibrary> clones.
        drop(self.eagle_watcher.take());
        self.tag_review = None;
        crate::bookmark_preview::clear_cache();
        self.cancel_board_export();
        self.auto_import.cancel_batch();
        self.query_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Release every Arc<LiveLibrary> held by this window (including UndoStack's Journal)
        // and signal background backfill loops to exit so `.open.lock` drops promptly before the
        // worker acquires exclusive locks.
        self.undo = crate::undo::UndoStack::default();
        if let Some(old_lib) = self.live_library.take() {
            old_lib.set_read_only_mode(true);
            old_lib.interrupt_running_query();
        }
        self.status_toast = None;
        self.status_toast_filter = None;

        self.library_preparing = Some(LibraryPreparing {
            path: db_path,
            stage: "Verifying backup and saving a Pre-Restore safety copy…".to_string(),
            error: None,
            restore_offer: None,
            pending_backup_restore: Some(BackupRestoreRequest {
                backup_path: entry.path,
                safety_dir,
            }),
            notice: None,
            queued_imports: Vec::new(),
            daemon_after_open: false,
            switching: false,
            next_path: None,
            back_to_current: false,
        });
        self.begin_library_open();
    }

    /// Abandons a failed backup restore and reopens the untouched live library database.
    pub fn keep_current_library_after_restore_error(&mut self) {
        if self.library_open_job.is_some() {
            return;
        }
        if let Some(p) = self.library_preparing.as_mut() {
            p.pending_backup_restore = None;
            p.error = None;
        }
        self.begin_library_open();
    }

    fn open_with_snapshot(&mut self, restore: Option<SnapshotOffer>) {
        let Some(preparing) = self.library_preparing.as_mut() else {
            return;
        };
        // A failed open waits for the user's Retry, whoever asks.
        if self.library_open_job.is_some() || preparing.error.is_some() {
            return;
        }
        let backup_restore = preparing.pending_backup_restore.clone();
        preparing.stage = if backup_restore.is_some() {
            "Verifying backup and saving a Pre-Restore safety copy…".to_string()
        } else {
            STAGE_OPENING.to_string()
        };
        preparing.restore_offer = None;
        let path = preparing.path.clone();
        let slot: JobSlot<OpenResult> = Arc::new(Mutex::new(None));
        let stage = Arc::new(Mutex::new(preparing.stage.clone()));
        self.library_open_job = Some(LibraryOpenJob {
            slot: slot.clone(),
            stage: stage.clone(),
        });
        let waker = self.waker.clone();
        let worker_slot = slot.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-open-library".to_string())
            .spawn(move || {
                let wake = || {
                    if let Some(w) = &waker {
                        w();
                    }
                };
                let set_stage = |s: &str| {
                    if let Ok(mut g) = stage.lock() {
                        *g = s.to_string();
                    }
                    wake();
                };
                // A panic must still end the wait: without a result the card would say
                // "Preparing…" forever.
                let restore_completed =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let restore_completed_flag = Arc::clone(&restore_completed);
                let panic_path = path.display().to_string();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let fail = |message: String, offer: Option<Box<SnapshotOffer>>| OpenFailure {
                        message,
                        offer,
                        backup_restore_completed: restore_completed_flag
                            .load(std::sync::atomic::Ordering::Acquire),
                    };
                    let user = LiveLibrary::user_dir();
                    if let Some(req) = backup_restore {
                        set_stage("Verifying backup and saving a Pre-Restore safety copy…");
                        // Brief retry loop in case a just-interrupted background worker thread in
                        // this process is finishing its Arc<LiveLibrary> drop.
                        let mut attempt = 0u32;
                        loop {
                            match phoenix_db::layout::restore_backup(
                                &path,
                                &req.backup_path,
                                &req.safety_dir,
                                user.as_deref(),
                            ) {
                                Ok(_) => {
                                    restore_completed_flag
                                        .store(true, std::sync::atomic::Ordering::Release);
                                    break;
                                }
                                Err(phoenix_db::layout::LayoutError::Busy(_)) if attempt < 15 => {
                                    attempt += 1;
                                    std::thread::sleep(std::time::Duration::from_millis(100));
                                }
                                Err(e) => {
                                    return Err(fail(
                                        format!("Could not restore backup: {e}"),
                                        None,
                                    ));
                                }
                            }
                        }
                    } else if let Some(offer) = restore {
                        set_stage("Verifying and restoring the portable snapshot…");
                        phoenix_db::layout::restore_snapshot(&offer, user.as_deref())
                            .map_err(|e| fail(e.to_string(), None))?;
                    } else if let Some(offer) =
                        phoenix_db::layout::snapshot_offer(&path, user.as_deref())
                            .map_err(|e| fail(e.to_string(), None))?
                    {
                        return Err(fail(offer.description(), Some(Box::new(offer))));
                    }
                    if needs_migration(&path) {
                        set_stage(STAGE_UPGRADING);
                    }
                    let lib = LiveLibrary::open_prepared(&path, &mut |line| set_stage(line))
                        .map_err(|e| {
                            fail(format!("Could not open {}: {e}", path.display()), None)
                        })?;
                    set_stage(STAGE_READING);
                    let boot = lib.bootstrap().map_err(|e| {
                        fail(format!("Could not read {}: {e}", path.display()), None)
                    })?;
                    Ok((Arc::new(lib), boot))
                }));
                let result = outcome.unwrap_or_else(|_| {
                    Err(OpenFailure {
                        message: format!("Opening {panic_path} stopped unexpectedly"),
                        offer: None,
                        backup_restore_completed: restore_completed
                            .load(std::sync::atomic::Ordering::Acquire),
                    })
                });
                if let Ok(mut g) = worker_slot.lock() {
                    *g = Some(result);
                }
                wake();
            });
        if let Err(e) = spawned {
            self.library_open_job = None;
            if let Some(p) = self.library_preparing.as_mut() {
                p.error = Some(format!("Could not start the worker ({e})"));
            }
        }
    }

    /// Test helper: a library switch, waited for (the open itself still runs on the worker).
    #[cfg(test)]
    pub fn switch_to_library_and_wait(&mut self, path: PathBuf) -> Result<(), String> {
        self.begin_library_switch(path);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while self.library_preparing.is_some() {
            if let Some(e) = self
                .library_preparing
                .as_ref()
                .and_then(|p| p.error.clone())
            {
                return Err(e);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the switch never finished"
            );
            self.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        Ok(())
    }

    /// Retry after a failed open.
    pub fn retry_library_open(&mut self) {
        if self.library_open_job.is_none() {
            if let Some(p) = self.library_preparing.as_mut() {
                p.error = None;
            }
            self.begin_library_open();
        }
    }

    /// Whether the library is still opening (or failed to): there is no library yet, so every
    /// command that needs one must be refused instead of running against the placeholder.
    pub fn library_is_opening(&self) -> bool {
        self.library_preparing.is_some()
    }

    /// The refusal text of commands that arrive while [`Self::library_is_opening`].
    pub const LIBRARY_OPENING_REFUSAL: &'static str =
        "Suzaku: the library is still opening; try again in a moment";

    /// Opens the database at `path` instead of the one the card names: right away after a failed
    /// open (the same worker, so a migration still runs off the UI thread), or as soon as the
    /// open that is running finishes (the card says so; the launch notice is left alone).
    pub fn retarget_library_open(&mut self, path: PathBuf) {
        // Asking for the library that is already open (behind a failed switch card) goes back
        // to it instead of opening a second copy of it.
        let running = self.library_open_job.is_some();
        if self.is_active_library_request(&path) {
            if running {
                // The running switch finishes (a migration it started stays safe), then its
                // result is dropped and the window goes back to the open library.
                if let Some(p) = self.library_preparing.as_mut()
                    && p.switching
                {
                    p.next_path = None;
                    p.back_to_current = true;
                }
            } else {
                self.cancel_library_switch();
            }
            return;
        }
        let Some(p) = self.library_preparing.as_mut() else {
            return;
        };
        if running {
            p.back_to_current = false;
            // The current open is not interrupted (a half-done migration stays safe); the
            // newest request replaces an earlier queued one.
            p.next_path = (p.path != path).then_some(path);
            return;
        }
        p.path = path;
        p.error = None;
        p.next_path = None;
        p.pending_backup_restore = None;
        self.begin_library_open();
    }

    /// After a failed switch: back to the library that is still open.
    pub fn cancel_library_switch(&mut self) {
        let failed_switch = self.library_open_job.is_none()
            && self.live_library.is_some()
            && self
                .library_preparing
                .as_ref()
                .is_some_and(|p| p.switching && p.error.is_some());
        if failed_switch {
            let dropped = self
                .library_preparing
                .take()
                .map(|p| p.queued_imports.len())
                .unwrap_or(0);
            self.status_toast_filter = None;
            self.status_toast = (dropped > 0).then(|| {
                format!(
                    "{dropped} dropped file{} not imported: the library switch was cancelled. Drop {} again to import into this library.",
                    if dropped == 1 { " was" } else { "s were" },
                    if dropped == 1 { "it" } else { "them" }
                )
            });
        }
    }

    /// Whether `path` is the database of the library that is open right now, by its exact
    /// spelling or the open library's canonical path (computed once at open). No disk access:
    /// safe to call while drawing. [`Self::is_active_library_request`] also canonicalizes the
    /// requested path, for a one-off user request.
    pub fn is_active_library_path(&self, path: &std::path::Path) -> bool {
        let Some(lib) = self.live_library.as_ref() else {
            return false;
        };
        lib.db_path == path || lib.canonical_db_path.as_deref() == Some(path)
    }

    /// [`Self::is_active_library_path`] for a library the user asked for (one click, so one
    /// canonicalize of the requested path is fine).
    pub fn is_active_library_request(&self, path: &std::path::Path) -> bool {
        if self.is_active_library_path(path) {
            return true;
        }
        let Some(canonical) = self
            .live_library
            .as_ref()
            .and_then(|l| l.canonical_db_path.clone())
        else {
            return false;
        };
        std::fs::canonicalize(path).is_ok_and(|p| p == canonical)
    }

    /// Files dropped while the library is still opening wait for it.
    pub fn queue_import_until_library_opens(&mut self, files: &[PathBuf]) {
        if let Some(p) = self.library_preparing.as_mut() {
            p.queued_imports.extend(files.iter().cloned());
        }
    }

    /// Applies the worker's progress and result. `true` when something changed.
    pub fn drain_library_open(&mut self) -> bool {
        let Some(job) = self.library_open_job.as_ref() else {
            return false;
        };
        let result = job.slot.lock().ok().and_then(|mut g| g.take());
        let stage = job.stage.lock().map(|g| g.clone()).unwrap_or_default();
        let Some(result) = result else {
            // Still running: show the newest stage.
            if let Some(p) = self.library_preparing.as_mut()
                && !stage.is_empty()
                && p.stage != stage
            {
                p.stage = stage;
                return true;
            }
            return false;
        };
        self.library_open_job = None;
        // The open library was asked for meanwhile: this result is dropped and the window goes
        // back to it (the same way as "Back to the current library" after a failure).
        if self
            .library_preparing
            .as_ref()
            .is_some_and(|p| p.back_to_current)
        {
            if let Err(failure) = &result {
                eprintln!("suzaku: {}", failure.message);
            }
            drop(result);
            // `cancel_library_switch` acts on a failed switch; this one is abandoned on purpose.
            if let Some(p) = self.library_preparing.as_mut() {
                p.pending_backup_restore = None;
                p.error = Some("Switch cancelled".to_string());
            }
            self.cancel_library_switch();
            return true;
        }
        // Another library was asked for meanwhile: this result is dropped (its migration, if
        // any, is done and stays) and the asked-for one opens on the same worker.
        if let Some(p) = self.library_preparing.as_mut()
            && let Some(next) = p.next_path.take()
        {
            if let Err(failure) = &result {
                eprintln!("suzaku: {}", failure.message);
            }
            drop(result);
            p.path = next;
            p.error = None;
            p.pending_backup_restore = None;
            self.begin_library_open();
            return true;
        }
        match result {
            Ok((lib, boot)) => {
                let Some(preparing) = self.library_preparing.take() else {
                    return true;
                };
                // Only the launch notice (a settings file that could not be read) outlives the
                // switch to the opened library; whatever else the placeholder toasted is stale.
                let launch_notice = preparing
                    .notice
                    .clone()
                    .filter(|n| self.status_toast.as_deref() == Some(n.as_str()));
                self.status_toast = None;
                self.status_toast_filter = None;
                self.install_library(lib, boot);
                self.remember_recent_library(&preparing.path);
                if preparing.pending_backup_restore.is_some() {
                    self.status_toast =
                        Some("Restored backup (Pre-Restore safety copy saved)".to_string());
                } else if preparing.switching {
                    let name = crate::state::display_library_name(&self.library_name).to_string();
                    self.status_toast = Some(format!("Switched to {name}"));
                } else if launch_notice.is_some() {
                    self.status_toast = launch_notice;
                }
                if !preparing.queued_imports.is_empty() {
                    self.import_paths(preparing.queued_imports);
                }
                if preparing.daemon_after_open {
                    start_daemon_after_open(self.live_library.as_deref());
                    self.reset_server_status_poll();
                }
            }
            Err(failure) => {
                eprintln!("suzaku: {}", failure.message);
                if let Some(p) = self.library_preparing.as_mut() {
                    if failure.backup_restore_completed {
                        // The DB file swap already succeeded; a subsequent Retry must only reopen
                        // the restored database rather than running restore_backup a second time.
                        p.pending_backup_restore = None;
                    }
                    p.error = Some(failure.message);
                    p.restore_offer = failure.offer.map(|value| *value);
                }
                // Started minimized to the tray, nobody is looking at the window: bring it up
                // so the failure (and the way out) is seen.
                crate::tray_app::show_window();
            }
        }
        true
    }
}

/// The whole window while the library opens (or failed to): a card with what is happening, or
/// the error and a Retry button.
pub fn library_preparing_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    preparing: &LibraryPreparing,
) -> rune::El {
    let failed = preparing.error.is_some();
    let name = preparing
        .path
        .parent()
        .and_then(|dir| {
            if preparing.restore_offer.is_some() {
                dir.parent()
            } else {
                Some(dir)
            }
        })
        .and_then(|p| p.file_name())
        .or_else(|| preparing.path.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let symbol = if failed {
        icon(&assets::WARNING_CIRCLE, 24.0).color(theme.destructive)
    } else {
        icon(&assets::CIRCLE_NOTCH, 24.0)
            .key("library-preparing-spinner")
            .color(theme.accent)
            .looping(rune::LoopSpec::rotation(1.0))
    };
    let mut card = col()
        .key("library-preparing-card")
        .w(444.0)
        .max_h(592.0)
        .padding(24.0)
        .gap(12.0)
        .radius(crate::theme::RADIUS_MODAL)
        .continuous_corners()
        .fill(theme.surface)
        .border_gradient(1.0, theme.border_strong, theme.border)
        .shadow(
            12.0,
            36.0,
            rgba(0, 0, 0, if theme.dark { 0.36 } else { 0.12 }),
        )
        .transition(rune::Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        .scroll(rune::ScrollSpec::default())
        .child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(
                    rune::el()
                        .size(44.0, 44.0)
                        .center()
                        .radius(ui::RADIUS_PANEL)
                        .fill(
                            if failed {
                                theme.destructive
                            } else {
                                theme.accent
                            }
                            .alpha(0.12),
                        )
                        .child(symbol),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(
                            text(if preparing.restore_offer.is_some() {
                                "Restore this library?"
                            } else if failed {
                                "Could not open the library"
                            } else {
                                "Preparing library…"
                            })
                            .key("library-preparing-title")
                            .font(ui::TYPE_DISPLAY_SM)
                            .color(theme.text_primary),
                        )
                        .children((!name.is_empty()).then(|| {
                            text(name.clone())
                                .key("library-preparing-name")
                                .w_full()
                                .truncate()
                                .help(name)
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_secondary)
                        })),
                ),
        )
        .child(
            text(
                preparing
                    .error
                    .as_deref()
                    .unwrap_or(&preparing.stage)
                    .to_owned(),
            )
            .key("library-preparing-stage")
            .role(if failed { "alert" } else { "status" })
            .w_full()
            .font(TYPE_META)
            .color(theme.text_secondary)
            .wrap_anywhere()
            .selectable(true),
        );
    if !preparing.queued_imports.is_empty() {
        card = card.child(
            text(format!(
                "{} {} will import when the library opens.",
                preparing.queued_imports.len(),
                if preparing.queued_imports.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ))
            .key("library-preparing-queued")
            .font(TYPE_META)
            .color(theme.text_secondary)
            .wrap(),
        );
    }
    // A library asked for while this one opens: it follows. (Not a toast: the card is the only
    // thing on screen, and a toast would also clobber the launch notice.)
    let then = if preparing.back_to_current {
        state.live_library.as_ref().map(|lib| {
            format!(
                "Then back to {}",
                crate::state::display_library_name(&lib.library_name)
            )
        })
    } else {
        preparing
            .next_path
            .as_ref()
            .map(|next| format!("Then opening {}", recent_name(&next.to_string_lossy())))
    };
    if let Some(then) = then {
        card = card.child(
            text(then)
                .key("library-preparing-next")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .wrap(),
        );
    }
    // Messages of the ways out below (an Eagle folder that is not a library, an adoption that
    // could not start): there is no toast layer behind this card.
    if let Some(note) = state.status_toast.as_ref().filter(|_| failed) {
        card = card.child(
            text(note.clone())
                .key("library-preparing-note")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .wrap(),
        );
    }
    if failed {
        let button = |key: &'static str, label: &'static str, primary: bool| {
            row()
                .key(key)
                .w_full()
                .h(34.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .role("button")
                .label(label)
                .focusable(true)
                .press_scale(0.97)
                .focus_ring(2.0, 2.0, theme.selection)
                .hover_brightness(1.06)
                .fill(if primary {
                    theme.accent_fill
                } else {
                    theme.surface_elevated
                })
                .border(
                    1.0,
                    if primary {
                        theme.accent_fill
                    } else {
                        theme.border
                    },
                )
                .child(text(label).font(TYPE_SUBHEAD).color(if primary {
                    theme.on_accent
                } else {
                    theme.text_primary
                }))
        };
        let can_restore = preparing.restore_offer.is_some() && !state.is_read_only();
        if can_restore {
            card = card.child(
                button("library-preparing-restore", "Restore Snapshot", true)
                    .on_press(DesktopState::restore_library_snapshot),
            );
        }
        card = card.child(
            button("library-preparing-retry", "Retry", !can_restore)
                .on_press(|s: &mut DesktopState| s.retry_library_open()),
        );
        if preparing.pending_backup_restore.is_some() {
            card = card.child(
                button(
                    "library-preparing-keep-current",
                    "Keep Current Library",
                    false,
                )
                .on_press(DesktopState::keep_current_library_after_restore_error),
            );
        }
        // A failed switch left the previous library open: one click back to it.
        if preparing.switching && state.live_library.is_some() {
            card = card.child(
                button(
                    "library-preparing-back",
                    "Back to the current library",
                    false,
                )
                .on_press(|s: &mut DesktopState| s.cancel_library_switch()),
            );
        }
        card = card
            .child(
                button("library-preparing-open", "Open Library…", false).on_press_tx(
                    |s: &mut DesktopState, tx: &mut rune::Tx| {
                        crate::sidebar::pick_library_file(s, tx)
                    },
                ),
            )
            .child(
                button("library-preparing-adopt", "Import from Another App…", false).on_press(
                    |s: &mut DesktopState| s.open_dialog(crate::dialogs::Dialog::ImportSources),
                ),
            );
        // The libraries opened before, one click each (the failed one excluded).
        for (n, recent) in state
            .prefs
            .recent_libraries
            .iter()
            .filter(|r| {
                let r = std::path::Path::new(r);
                r != preparing.path && !state.is_active_library_path(r)
            })
            .take(4)
            .enumerate()
        {
            let target = recent.clone();
            card = card.child(
                row()
                    .key(format!("library-preparing-recent-{n}"))
                    .w_full()
                    .h(30.0)
                    .px(10.0)
                    .items_center()
                    .radius(ui::RADIUS_CONTROL)
                    .continuous_corners()
                    .role("button")
                    .label(format!("Open {}", recent_name(recent)))
                    .focusable(true)
                    .press_scale(0.98)
                    .on_press(move |s: &mut DesktopState| {
                        s.open_library_path(PathBuf::from(&target))
                    })
                    .child(
                        text(recent_name(recent))
                            .font(TYPE_META)
                            .color(theme.text_secondary)
                            .truncate(),
                    ),
            );
        }
    }
    col()
        .key("library-preparing")
        .w_full()
        .h_full()
        .center()
        .fill(theme.bg)
        .window_drag()
        .child(card)
        // Files dropped now are not lost: they wait for the library.
        .on_drop_files(|s: &mut DesktopState, files, _tx| {
            s.queue_import_until_library_opens(files);
        })
}

/// A recent library's display name (its file stem).
fn recent_name(path: &str) -> String {
    let p = Path::new(path);
    p.parent()
        .and_then(|d| d.file_name())
        .filter(|_| {
            p.file_stem()
                .is_some_and(|s| s == "suzaku" || s == "phoenix")
        })
        .or_else(|| p.file_stem())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A seeded library file rewound to schema v5, so opening it runs migrations.
    fn old_library(tag: &str) -> (PathBuf, PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let path = lib.db_path.clone();
        lib.exec_sql_for_test("PRAGMA user_version = 5;");
        drop(lib);
        (path, dir)
    }

    fn user_version(path: &Path) -> u32 {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap()
    }

    fn drain_until(state: &mut DesktopState, done: impl Fn(&DesktopState) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done(state) {
            assert!(
                std::time::Instant::now() < deadline,
                "the open never finished"
            );
            state.drain_library_open();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_portable_snapshot_needs_a_confirmed_restore_even_after_retry() {
        use phoenix_db::layout;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Photos.library");
        let path = dir.path().join("local.db");
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("metadata.json"), b"{}").unwrap();
        let db = phoenix_db::PhoenixDb::open(&path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta(key,value) VALUES('library_root',?1)",
                [root.to_string_lossy().as_ref()],
            )
            .unwrap();
        drop(db);
        let (local, _) =
            layout::prepare_with(&path, Some(dir.path()), Some(false), &mut |_| {}).unwrap();
        let mut original = DesktopState::preparing_library(path.clone());
        original.begin_library_open();
        drain_until(&mut original, |s| s.library_open_job.is_none());
        original.prefs.read_only_mode = true;
        original.save_library_snapshot();
        assert!(original.snapshot_job.is_none() && !local.snapshot_path().exists());
        original.prefs.read_only_mode = false;
        original.save_library_snapshot();
        let first = original.snapshot_job.as_ref().unwrap().clone();
        original.save_library_snapshot();
        assert!(Arc::ptr_eq(original.snapshot_job.as_ref().unwrap(), &first));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !original.drain_library_snapshot() {
            assert!(
                std::time::Instant::now() < deadline,
                "snapshot never finished"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            local.snapshot_path().is_file(),
            "{:?}",
            original.status_toast
        );
        assert_eq!(original.active_library_path(), Some(path));
        drop(original);
        let dest = local.data_dir.join(layout::DB_FILE);
        let mut state = DesktopState::preparing_library(dest.clone());
        state.begin_library_open();
        drain_until(&mut state, |s| s.library_open_job.is_none());
        assert!(
            state
                .library_preparing
                .as_ref()
                .unwrap()
                .restore_offer
                .is_some()
        );
        state.retry_library_open();
        drain_until(&mut state, |s| s.library_open_job.is_none());
        state.prefs.read_only_mode = true;
        state.restore_library_snapshot();
        assert!(state.library_open_job.is_none() && !dest.exists());
        state.prefs.read_only_mode = false;
        state.restore_library_snapshot();
        drain_until(&mut state, |s| s.library_open_job.is_none());
        assert_eq!(state.live_library.as_ref().unwrap().db_path, dest);
        assert!(state.library_preparing.is_none());
    }

    #[test]
    fn first_desktop_launch_opens_a_writable_catalog_without_restarting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("suzaku.db");
        let launch = |mode| crate::default_launch_db(mode, path.clone());
        assert!(launch(crate::LaunchMode::Offscreen).is_none());
        let mut state = crate::initial_state_for(launch(crate::LaunchMode::Desktop), true);
        crate::on_setup(&mut state, Arc::new(|| {}));
        drain_until(&mut state, |s| s.live_library.is_some());
        assert!(path.is_file());
        assert_eq!(state.total_items, 0);
        assert!(launch(crate::LaunchMode::Demo).is_none());
        assert_eq!(launch(crate::LaunchMode::Offscreen), Some(path));
    }

    #[test]
    fn the_window_state_exists_before_the_library_is_opened_and_the_job_installs_it() {
        let (path, dir) = old_library("launch-job");
        let mut state = crate::initial_state_for(Some(path.clone()), true);
        // The window state is there, naming the library, and nothing was opened or migrated.
        assert!(state.live_library.is_none());
        assert_eq!(
            state.library_preparing.as_ref().map(|p| &p.path),
            Some(&path)
        );
        assert!(
            state.library_open_job.is_none(),
            "no worker before on_setup"
        );
        assert_eq!(
            user_version(&path),
            5,
            "the migration has not run on the UI thread"
        );
        assert!(
            state.library_open_error.is_none(),
            "not the demo's error footer"
        );

        // `on_setup` (waker installed) starts the open on a worker.
        crate::on_setup(&mut state, Arc::new(|| {}));
        assert!(state.library_open_job.is_some() || state.live_library.is_some());
        drain_until(&mut state, |s| s.live_library.is_some());
        assert!(state.library_preparing.is_none());
        assert!(state.library_open_job.is_none());
        assert_eq!(user_version(&path), phoenix_db::schema::SCHEMA_VERSION);
        assert!(
            state
                .prefs
                .recent_libraries
                .iter()
                .any(|p| p == &path.to_string_lossy()),
            "remembered once it opened"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_open_keeps_the_error_and_retries_without_falling_back_to_the_demo() {
        let dir = std::env::temp_dir().join(format!("suzaku-launch-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("suzaku.db");
        std::fs::write(&path, b"this is not a database at all, just text").unwrap();
        let mut state = crate::initial_state_for(Some(path.clone()), true);
        crate::on_setup(&mut state, Arc::new(|| {}));
        drain_until(&mut state, |s| {
            s.library_preparing
                .as_ref()
                .is_some_and(|p| p.error.is_some())
        });
        assert!(state.live_library.is_none(), "never the demo");
        assert!(state.library_open_job.is_none());
        let err = state
            .library_preparing
            .as_ref()
            .unwrap()
            .error
            .clone()
            .unwrap();
        assert!(err.contains("Could not open"), "{err}");

        // Fix the file, press Retry.
        std::fs::remove_file(&path).unwrap();
        let (lib, seed_dir) = crate::library::tests::seeded_library("launch-retry");
        std::fs::copy(&lib.db_path, &path).unwrap();
        drop(lib);
        state.retry_library_open();
        assert!(state.library_preparing.as_ref().unwrap().error.is_none());
        drain_until(&mut state, |s| s.live_library.is_some());
        assert!(state.library_preparing.is_none());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(seed_dir);
    }

    #[test]
    fn a_library_that_opens_behind_the_lock_screen_does_not_unlock_the_window() {
        let (path, dir) = old_library("launch-locked");
        let mut state = DesktopState::preparing_library(path);
        state.waker = Some(Arc::new(|| {}));
        state.lock.locked = true;
        state.show_launch_notice("launch notice".to_string());
        state.begin_library_open();
        drain_until(&mut state, |s| s.live_library.is_some());
        assert!(state.lock.locked, "still locked");
        assert_eq!(
            state.lock.pending_notices.front().map(String::as_str),
            Some("launch notice")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_png(path: &Path, shade: u8) {
        let mut img = image::RgbImage::new(6, 4);
        for px in img.pixels_mut() {
            *px = image::Rgb([shade, 40, 90]);
        }
        img.save(path).unwrap();
    }

    /// S2: while the library opens, MCP / assistant / plugin commands used to run against the
    /// placeholder state: a write answered "ok" without writing, a state query reported an
    /// empty library, a navigation was discarded by the install.
    #[test]
    fn every_command_is_refused_while_the_library_is_still_opening() {
        use crate::app_control::{
            ActionOrigin, AppAction, AppActionResult, apply_app_action_with_origin,
        };
        let (path, dir) = old_library("launch-refuse");
        let mut state = DesktopState::preparing_library(path);
        state.prefs.mcp_enabled = true;
        let mutate = AppAction::MutateItems {
            item_ids: Some(vec![1]),
            rating: Some(5),
            favourite: None,
            seen: None,
            add_tags: vec![],
            remove_tags: vec![],
            rename: None,
            annotation: None,
            url: None,
            add_folder: None,
            trash: None,
            restore: None,
        };
        let actions = [
            mutate,
            AppAction::GetAppState,
            AppAction::Navigate {
                target: "recent".into(),
            },
            AppAction::SetSearch { query: "x".into() },
            AppAction::ClearFilters,
        ];
        for origin in [ActionOrigin::Mcp, ActionOrigin::User] {
            for action in actions.clone() {
                let result: AppActionResult =
                    apply_app_action_with_origin(&mut state, action, origin);
                assert!(!result.ok, "{origin:?} must be refused: {result:?}");
                assert!(
                    result.message.contains("library is still opening"),
                    "{}",
                    result.message
                );
            }
        }
        // The tray's Sync from another app needs a library too.
        assert!(!crate::tray_app::apply_state_command(
            &mut state,
            &crate::tray_app::TrayCommand::SyncFromApp
        ));
        // Once the library is installed the same command is served.
        state.waker = Some(Arc::new(|| {}));
        state.begin_library_open();
        drain_until(&mut state, |s| s.live_library.is_some());
        let result =
            apply_app_action_with_origin(&mut state, AppAction::GetAppState, ActionOrigin::Mcp);
        assert!(result.ok, "{result:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// S5: a failed open used to offer only Retry and, started minimized, only an `eprintln`.
    #[test]
    fn a_failed_open_brings_up_the_window_and_can_open_another_library() {
        let dir =
            std::env::temp_dir().join(format!("suzaku-launch-dead-end-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("suzaku.db");
        std::fs::write(&bad, b"not a database, just text").unwrap();
        let (good_lib, seed_dir) = crate::library::tests::seeded_library("launch-other");
        let good = good_lib.db_path.clone();
        drop(good_lib);

        let shows = crate::tray_app::window_shows_for_test();
        let mut state = DesktopState::preparing_library(bad.clone());
        state.waker = Some(Arc::new(|| {}));
        state.begin_library_open();
        drain_until(&mut state, |s| {
            s.library_preparing
                .as_ref()
                .is_some_and(|p| p.error.is_some())
        });
        assert_eq!(
            crate::tray_app::window_shows_for_test(),
            shows + 1,
            "a failed open must surface the window (it may be hidden in the tray)"
        );
        // "Open Library…" / a recent library: the same off-thread open, aimed elsewhere.
        state.open_library_path(good.clone());
        assert!(state.library_preparing.as_ref().unwrap().error.is_none());
        assert!(
            state.library_open_job.is_some(),
            "opened on the worker, not the UI thread"
        );
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(state.active_library_path().as_deref(), Some(good.as_path()));
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(seed_dir);
    }

    /// Nits: files dropped during Preparing are queued, a toast raised then does not outlive the
    /// install (the launch notice does), and the daemon starts after the library is opened and
    /// migrated, not before (S6).
    #[test]
    fn preparing_queues_drops_clears_stale_toasts_and_starts_the_daemon_after_the_migration() {
        let (path, dir) = old_library("launch-drops");
        let src = dir.join("incoming");
        std::fs::create_dir_all(&src).unwrap();
        write_png(&src.join("dropped.png"), 33);
        let mut state = DesktopState::preparing_library(path.clone());
        state.library_preparing.as_mut().unwrap().daemon_after_open = true;
        state.show_launch_notice("launch notice".to_string());
        state.queue_import_until_library_opens(&[src.join("dropped.png")]);
        state.status_toast = Some("Open a Suzaku library to import files".to_string());
        // Not started yet: the old schema is untouched and no daemon was started.
        assert!(DAEMON_STARTS.with(|s| s.borrow().is_empty()));
        assert_eq!(user_version(&path), 5);
        state.waker = Some(Arc::new(|| {}));
        state.begin_library_open();
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(
            DAEMON_STARTS.with(|s| s.borrow().clone()),
            vec![Some(phoenix_db::schema::SCHEMA_VERSION)],
            "started once, after the migration"
        );
        assert_ne!(
            state.status_toast.as_deref(),
            Some("Open a Suzaku library to import files"),
            "a toast of the placeholder is stale once the library is installed"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while state.task_busy {
            assert!(
                std::time::Instant::now() < deadline,
                "the queued import never finished"
            );
            state.drain_aux();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Imported 1 file"),
            "the queued drop"
        );
        let lib = state.live_library.clone().unwrap();
        let stored: i64 = rusqlite::Connection::open(&lib.db_path)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 8);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A desktop adoption runs the CLI, whose report nobody sees: once the adopted library is
    /// installed, a toast says what the Eagle smart-folder import did.
    #[test]
    fn a_finished_adoption_announces_its_smart_folder_import() {
        let (path, dir) = old_library("launch-adopt-smart");
        {
            let db = phoenix_db::PhoenixDb::open(&path).unwrap();
            let root = phoenix_eagle::root_meta::EagleLibraryMetadata {
                smart_folders: vec![
                    serde_json::json!({"id": "E1", "name": "Fives", "conditions": [{"rules": [
                        {"property": "rating", "method": "equal", "value": 5},
                        {"property": "flash", "method": "equal", "value": "fired"}
                    ]}]}),
                ],
                ..Default::default()
            };
            phoenix_eagle::smart_folders::import_smart_folders(db.conn(), &root).unwrap();
        }
        let mut state = DesktopState::preparing_library(dir.join("missing.db"));
        state.waker = Some(Arc::new(|| {}));
        let slot: crate::state::JobSlot<Result<std::path::PathBuf, String>> =
            Arc::new(std::sync::Mutex::new(Some(Ok(path.clone()))));
        state.library_job = Some(slot);
        assert!(state.drain_library_job());
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(
            state.status_toast.as_deref(),
            Some(
                "Imported 1 Eagle Smart Folder · 1 rule not translated (details in the Smart Folders tooltips)"
            )
        );
        assert_eq!(
            state.smart_folders.last().map(|p| p.id.as_str()),
            Some("eagle-E1")
        );
        assert!(state.smart_folder_notes["eagle-E1"].contains("flash equal"));
        assert_eq!(state.announce_smart_folder_import, None, "announced once");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An adopt finished from the failed launch card goes through the same off-thread open:
    /// the daemon still starts after the migration and the files dropped meanwhile are kept.
    #[test]
    fn an_adopt_finished_on_the_launch_card_keeps_the_daemon_start_and_the_queued_drops() {
        let (path, dir) = old_library("launch-adopt");
        let mut state = DesktopState::preparing_library(dir.join("missing.db"));
        state.waker = Some(Arc::new(|| {}));
        {
            let p = state.library_preparing.as_mut().unwrap();
            p.daemon_after_open = true;
            p.error = Some("Could not open the library".to_string());
        }
        state.queue_import_until_library_opens(&[dir.join("kept.png")]);
        // The adopt worker reports the database it adopted into.
        let slot: crate::state::JobSlot<Result<std::path::PathBuf, String>> =
            Arc::new(std::sync::Mutex::new(Some(Ok(path.clone()))));
        state.library_job = Some(slot);
        assert!(state.drain_library_job());
        assert!(
            state.library_open_job.is_some(),
            "the off-thread open, not switch_to_library"
        );
        let preparing = state
            .library_preparing
            .as_ref()
            .expect("still on the launch card");
        assert_eq!(preparing.path, path);
        assert!(preparing.daemon_after_open, "the daemon start is kept");
        assert_eq!(
            preparing.queued_imports,
            vec![dir.join("kept.png")],
            "the drop is kept"
        );
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(
            DAEMON_STARTS.with(|s| s.borrow().clone()),
            vec![Some(phoenix_db::schema::SCHEMA_VERSION)],
            "started once, after the migration"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retargeting_while_an_open_is_running_queues_the_new_path_without_a_toast() {
        let (path, dir) = old_library("launch-retarget-busy");
        let (other, other_dir) = old_library("launch-retarget-other");
        let mut state = DesktopState::preparing_library(path.clone());
        state.waker = Some(Arc::new(|| {}));
        state.begin_library_open();
        assert!(state.library_open_job.is_some());
        state.retarget_library_open(other.clone());
        assert_eq!(
            state.library_preparing.as_ref().unwrap().path,
            path,
            "unchanged"
        );
        assert_eq!(
            state.library_preparing.as_ref().unwrap().next_path,
            Some(other.clone())
        );
        assert!(state.status_toast.is_none(), "{:?}", state.status_toast);
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(
            state.active_library_path().as_deref(),
            Some(other.as_path())
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other_dir);
    }

    #[test]
    fn only_the_launch_notice_survives_the_install() {
        let (path, dir) = old_library("launch-notice");
        let mut state = DesktopState::preparing_library(path);
        state.waker = Some(Arc::new(|| {}));
        state.show_launch_notice("launch notice".to_string());
        state.begin_library_open();
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(state.status_toast.as_deref(), Some("launch notice"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retarget_and_next_path_clear_pending_backup_restore() {
        let temp = tempfile::tempdir().unwrap();
        let db_a = temp.path().join("a").join("suzaku.db");
        let db_b = temp.path().join("b").join("suzaku.db");
        let backups = temp.path().join("backups");
        std::fs::create_dir_all(db_a.parent().unwrap()).unwrap();
        std::fs::create_dir_all(db_b.parent().unwrap()).unwrap();
        {
            let a = phoenix_db::PhoenixDb::open(&db_a).unwrap();
            a.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (1, 'LRT0000001', 'lib-a', 'png', 'image', 1000, 1000, '')",
                    [],
                )
                .unwrap();
            let b = phoenix_db::PhoenixDb::open(&db_b).unwrap();
            b.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (1, 'LRT0000002', 'lib-b', 'png', 'image', 1000, 1000, '')",
                    [],
                )
                .unwrap();
        }
        let bk_a = phoenix_db::layout::create_backup(
            &db_a,
            &backups,
            phoenix_db::layout::BackupOptions::default(),
        )
        .unwrap();

        // 1. Retargeting from a failed restore card for Library A to Library B clears
        // pending_backup_restore and opens Library B cleanly without touching Library B.
        let mut state = DesktopState::preparing_library(db_a.clone());
        state.waker = Some(Arc::new(|| {}));
        if let Some(p) = state.library_preparing.as_mut() {
            p.error = Some("Restore failed: busy".into());
            p.pending_backup_restore = Some(BackupRestoreRequest {
                backup_path: bk_a.entry.path.clone(),
                safety_dir: backups.clone(),
            });
        }
        state.retarget_library_open(db_b.clone());
        assert!(
            state
                .library_preparing
                .as_ref()
                .unwrap()
                .pending_backup_restore
                .is_none(),
            "retarget_library_open must clear pending_backup_restore"
        );
        drain_until(&mut state, |s| s.live_library.is_some());
        assert_eq!(state.active_library_path().as_deref(), Some(db_b.as_path()));

        // 2. Queued `next_path` handoff in drain_library_open also clears pending_backup_restore.
        let mut state2 = DesktopState::preparing_library(db_a.clone());
        state2.waker = Some(Arc::new(|| {}));
        if let Some(p) = state2.library_preparing.as_mut() {
            p.pending_backup_restore = Some(BackupRestoreRequest {
                backup_path: bk_a.entry.path.clone(),
                safety_dir: backups.clone(),
            });
            p.next_path = Some(db_b.clone());
        }
        let slot: JobSlot<OpenResult> = Arc::new(Mutex::new(Some(Err(OpenFailure {
            message: "simulated failure".into(),
            offer: None,
            backup_restore_completed: false,
        }))));
        state2.library_open_job = Some(LibraryOpenJob {
            slot,
            stage: Arc::new(Mutex::new(String::new())),
        });
        assert!(state2.drain_library_open());
        assert!(
            state2
                .library_preparing
                .as_ref()
                .unwrap()
                .pending_backup_restore
                .is_none(),
            "next_path handoff must clear pending_backup_restore"
        );
        drain_until(&mut state2, |s| s.live_library.is_some());
        assert_eq!(
            state2.active_library_path().as_deref(),
            Some(db_b.as_path())
        );

        // 3. Post-swap open failure clears pending_backup_restore so Retry only re-opens the DB
        // and does not run restore_backup a second time.
        let mut state3 = DesktopState::preparing_library(db_a.clone());
        state3.waker = Some(Arc::new(|| {}));
        if let Some(p) = state3.library_preparing.as_mut() {
            p.pending_backup_restore = Some(BackupRestoreRequest {
                backup_path: bk_a.entry.path.clone(),
                safety_dir: backups.clone(),
            });
        }
        let slot: JobSlot<OpenResult> = Arc::new(Mutex::new(Some(Err(OpenFailure {
            message: "simulated post-swap open failure".into(),
            offer: None,
            backup_restore_completed: true,
        }))));
        state3.library_open_job = Some(LibraryOpenJob {
            slot,
            stage: Arc::new(Mutex::new(String::new())),
        });
        assert!(state3.drain_library_open());
        assert!(
            state3
                .library_preparing
                .as_ref()
                .unwrap()
                .pending_backup_restore
                .is_none(),
            "post-swap failure must clear pending_backup_restore before Retry"
        );
        let backups_before_retry = phoenix_db::layout::list_backups(&backups, None)
            .unwrap()
            .len();
        state3.retry_library_open();
        drain_until(&mut state3, |s| s.live_library.is_some());
        assert_eq!(
            phoenix_db::layout::list_backups(&backups, None)
                .unwrap()
                .len(),
            backups_before_retry,
            "Retry after post-swap failure must not run restore_backup again"
        );
    }

    #[test]
    fn begin_backup_restore_releases_active_eagle_watcher_and_blocks_concurrent_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let lib_root = temp.path().join("Studio.library");
        std::fs::create_dir_all(lib_root.join("images")).unwrap();
        std::fs::write(
            lib_root.join("metadata.json"),
            r#"{"folders":[],"smartFolders":[],"quickAccess":[],"tagsGroups":[],"modificationTime":1,"applicationVersion":"4.0.0"}"#,
        )
        .unwrap();
        let db_dir = temp.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("suzaku.db");
        let backups = temp.path().join("backups");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                    [lib_root.to_string_lossy().as_ref()],
                )
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (1, 'EWR0000001', 'before', 'png', 'image', 1000, 1000, '')",
                    [],
                )
                .unwrap();
        }
        let bk = phoenix_db::layout::create_backup(
            &db_path,
            &backups,
            phoenix_db::layout::BackupOptions::default(),
        )
        .unwrap();
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text)
                     VALUES (2, 'EWR0000002', 'after', 'png', 'image', 1000, 1000, '')",
                    [],
                )
                .unwrap();
        }

        let lib = Arc::new(LiveLibrary::open(&db_path).unwrap());
        let boot = lib.bootstrap().unwrap();
        let watcher =
            crate::library::eagle_sync::start_eagle_watcher(Arc::clone(&lib), Arc::new(|_| {}))
                .expect("eagle watcher starts for adopted library");
        let mut state = DesktopState::from_library(lib, boot);
        state.prefs.backup.destination = backups.display().to_string();
        state.eagle_watcher = Some(Arc::new(watcher));

        // Refuse restore while a backup job or snapshot job is running.
        state.backup.create_job = Some(Arc::new(Mutex::new(None)));
        state.begin_backup_restore(bk.entry.clone());
        assert!(state.library_preparing.is_none());
        assert!(
            state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("active backup"))
        );
        state.backup.create_job = None;

        state.snapshot_job = Some(Arc::new(Mutex::new(None)));
        state.begin_backup_restore(bk.entry.clone());
        assert!(state.library_preparing.is_none());
        state.snapshot_job = None;

        // Now restore succeeds even though an active EagleWatcherHandle was holding Arc<LiveLibrary>.
        state.begin_backup_restore(bk.entry);
        assert!(state.eagle_watcher.is_none());
        assert!(state.library_preparing.is_some());
        drain_until(&mut state, |s| s.live_library.is_some());
        let count: i64 = phoenix_db::PhoenixDb::open_reader(&db_path)
            .unwrap()
            .conn()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
}
