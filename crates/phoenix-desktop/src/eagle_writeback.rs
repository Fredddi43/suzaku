//! "Sync to Eagle": the explicit action that writes Suzaku's changes back into the adopted Eagle
//! library in Eagle's format (`phoenix_eagle::sync_back`). Nothing else in Suzaku writes Eagle's
//! files. The flow is a dialog: a dry run counts what would change, the person confirms, the run
//! reports progress and can be cancelled (an interrupted run resumes next time).
//!
//! Both the dry run and the run happen on worker threads; the dialog reads their shared progress.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use phoenix_eagle::sync_back::{
    self, GateOptions, Progress, SyncError, SyncOptions, SyncPlan, SyncReport,
};

use crate::dialogs::Dialog;
use crate::state::{DesktopState, JobSlot};

/// Where the flow is.
#[derive(Debug, Clone, Default)]
pub enum Stage {
    #[default]
    Idle,
    /// The dry run is counting.
    Planning,
    /// The counts are in; waiting for the person.
    Confirm {
        plan: Box<SyncPlan>,
        /// The person chose to go on although Eagle holds changes Suzaku has not imported.
        allow_newer: bool,
        full: bool,
    },
    /// Writing.
    Running,
    /// Finished (or failed): the text the dialog shows.
    Done {
        headline: String,
        details: Vec<String>,
        ok: bool,
    },
}

enum JobResult {
    Plan {
        result: Result<SyncPlan, SyncError>,
        full: bool,
        allow_newer: bool,
        version: i64,
    },
    Applied(Result<(SyncPlan, SyncReport), SyncError>),
}

/// The flow's state, a field of [`DesktopState`].
#[derive(Clone)]
pub struct EagleWriteback {
    pub stage: Stage,
    job: Option<JobSlot<JobResult>>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Option<Progress>>>,
    /// What counts as "Eagle may be using the library" (tests switch it off).
    pub gate: GateOptions,
    planned_library: Weak<crate::library::LiveLibrary>,
    planned_version: i64,
}

impl Default for EagleWriteback {
    fn default() -> Self {
        Self {
            stage: Stage::Idle,
            job: None,
            planned_library: Weak::new(),
            planned_version: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(Mutex::new(None)),
            gate: if cfg!(test) {
                GateOptions::disabled()
            } else {
                GateOptions::default()
            },
        }
    }
}

impl EagleWriteback {
    /// `phase` and the fraction (0..=1) of the running step, for the dialog.
    pub fn progress(&self) -> Option<(String, f32)> {
        let p = self.progress.lock().ok()?.clone()?;
        let fraction = if p.total == 0 {
            0.0
        } else {
            (p.done as f32 / p.total as f32).clamp(0.0, 1.0)
        };
        let text = if p.total > 0 {
            format!("{} — {} of {}", p.phase, p.done, p.total)
        } else {
            p.phase.to_string()
        };
        Some((text, fraction))
    }

    pub fn is_busy(&self) -> bool {
        self.job.is_some()
    }
}

impl DesktopState {
    /// Opens the Sync to Eagle dialog and starts the dry run.
    pub fn open_sync_to_eagle(&mut self) {
        if self.reject_if_read_only("sync to Eagle") {
            return;
        }
        let Some(lib) = self
            .live_library
            .clone()
            .filter(|l| l.library_root.is_some())
        else {
            self.status_toast_filter = None;
            self.status_toast = Some("Open an adopted Eagle library to sync to Eagle".to_string());
            return;
        };
        let _ = lib;
        self.open_dialog(Dialog::SyncToEagle);
        match self.eagle_writeback.stage {
            // A run in progress (the dialog was closed meanwhile) just shows itself again.
            Stage::Planning | Stage::Running => {}
            _ => self.writeback_plan(false, false),
        }
    }

    /// Starts the dry run (`full`: compare every item with Eagle's file).
    pub fn writeback_plan(&mut self, full: bool, allow_newer: bool) {
        self.preview_writeback(full, allow_newer, false);
    }

    fn preview_writeback(&mut self, full: bool, allow_newer: bool, overwrite_conflicts: bool) {
        if self.eagle_writeback.job.is_some() {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let Some(root) = lib.library_root.clone() else {
            return;
        };
        let mut opts = SyncOptions::new(lib.data_dir());
        opts.full = full;
        opts.gate = self.eagle_writeback.gate.clone();
        opts.allow_eagle_newer = allow_newer;
        opts.overwrite_conflicts = overwrite_conflicts;
        self.eagle_writeback.planned_library = Arc::downgrade(&lib);
        self.eagle_writeback.stage = Stage::Planning;
        let slot = self.spawn_writeback(move |progress, cancel| {
            let gate = lib.eagle_sync_gate_handle();
            let _pass = gate.lock().unwrap_or_else(|e| e.into_inner());
            let version = lib.current_data_version();
            let result = sync_back::plan(&lib.db_path, &root, &opts, progress, cancel);
            JobResult::Plan {
                result,
                full,
                allow_newer,
                version,
            }
        });
        self.eagle_writeback.job = Some(slot);
    }

    /// The person confirmed the counted plan: write.
    pub fn writeback_confirm(&mut self) {
        if self.reject_if_read_only("sync to Eagle") {
            self.writeback_cancel();
            return;
        }
        let Stage::Confirm {
            plan,
            allow_newer,
            full,
        } = &self.eagle_writeback.stage
        else {
            return;
        };
        let (allow_newer, full) = (*allow_newer, *full);
        if plan.is_empty() || plan.eagle_in_use.is_some() || self.eagle_writeback.job.is_some() {
            return;
        }
        if plan.eagle_newer.is_some() && !allow_newer {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let Some(root) = lib.library_root.clone() else {
            return;
        };
        let mut opts = SyncOptions::new(lib.data_dir());
        opts.full = full;
        opts.gate = self.eagle_writeback.gate.clone();
        opts.allow_eagle_newer = allow_newer;
        opts.overwrite_conflicts = plan.overwrite_conflicts;
        opts.expected_root = Some(plan.root_digest);
        opts.confirmed = Some(plan.confirmation.clone());
        let version = self.eagle_writeback.planned_version;
        if !self
            .eagle_writeback
            .planned_library
            .ptr_eq(&Arc::downgrade(&lib))
        {
            self.status_toast =
                Some("The library changed. Preview this library before syncing.".to_string());
            self.writeback_cancel();
            return;
        }
        self.eagle_writeback.stage = Stage::Running;
        let slot = self.spawn_writeback(move |progress, cancel| {
            let gate = lib.eagle_sync_gate_handle();
            let _pass = gate.lock().unwrap_or_else(|e| e.into_inner());
            if version == 0 || lib.current_data_version() != version {
                return JobResult::Applied(Err(SyncError::Invalid(
                    "Suzaku changed since the preview. Preview the sync again.".into(),
                )));
            }
            JobResult::Applied(sync_back::apply(
                &lib.db_path,
                &root,
                &opts,
                progress,
                cancel,
            ))
        });
        self.eagle_writeback.job = Some(slot);
    }

    fn spawn_writeback(
        &mut self,
        work: impl FnOnce(&mut dyn FnMut(&Progress), &AtomicBool) -> JobResult + Send + 'static,
    ) -> JobSlot<JobResult> {
        let slot: JobSlot<JobResult> = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        self.eagle_writeback.cancel = Arc::clone(&cancel);
        *self
            .eagle_writeback
            .progress
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let progress_cell = Arc::clone(&self.eagle_writeback.progress);
        let waker = self.waker.clone();
        let worker_slot = slot.clone();
        let spawned = std::thread::Builder::new()
            .name("suzaku-eagle-writeback".into())
            .spawn(move || {
                let wake = waker.clone();
                let mut on_progress = |p: &Progress| {
                    *progress_cell.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
                    if let Some(w) = &wake {
                        w();
                    }
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(&mut on_progress, &cancel)
                }));
                let result = outcome.unwrap_or_else(|_| {
                    JobResult::Applied(Err(SyncError::Io("the sync stopped unexpectedly".into())))
                });
                if let Ok(mut g) = worker_slot.lock() {
                    *g = Some(result);
                }
                if let Some(w) = waker {
                    w();
                }
            });
        if let Err(e) = spawned {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(JobResult::Applied(Err(
                SyncError::Io(format!("could not start the worker ({e})")),
            )));
        }
        slot
    }

    /// Cancels a running write (it can be resumed later) or closes the flow.
    pub fn writeback_cancel(&mut self) {
        if self.eagle_writeback.job.is_some() {
            self.eagle_writeback.cancel.store(true, Ordering::Release);
        } else {
            self.eagle_writeback.stage = Stage::Idle;
            self.close_dialog();
        }
    }

    /// Acknowledge external changes without granting per-item overwrites.
    pub fn writeback_allow_newer(&mut self) {
        let Stage::Confirm { full, .. } = &self.eagle_writeback.stage else {
            return;
        };
        self.writeback_plan(*full, true);
    }

    /// Recompute the counts before enabling or discarding replacement of
    /// specific conflicting items. This action itself never publishes.
    pub fn writeback_review_conflicts(&mut self) {
        let Stage::Confirm {
            full,
            allow_newer,
            plan,
        } = &self.eagle_writeback.stage
        else {
            return;
        };
        if !plan.can_override_items()
            || plan.eagle_in_use.is_some()
            || (plan.eagle_newer.is_some() && !*allow_newer)
        {
            return;
        }
        self.preview_writeback(*full, true, !plan.overwrite_conflicts);
    }

    /// "Compare every item" on the confirmation: a slow, exact dry run.
    pub fn writeback_plan_full(&mut self) {
        self.writeback_plan(true, false);
    }

    /// Takes a finished job's result. `true` when something changed on screen.
    pub fn drain_eagle_writeback(&mut self) -> bool {
        let Some(slot) = self.eagle_writeback.job.clone() else {
            return false;
        };
        let Some(result) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return false;
        };
        self.eagle_writeback.job = None;
        if self.eagle_writeback.cancel.load(Ordering::Acquire)
            && matches!(result, JobResult::Plan { .. })
        {
            self.eagle_writeback.stage = Stage::Idle;
            if self.dialog == Some(Dialog::SyncToEagle) {
                self.close_dialog();
            }
            return true;
        }
        match result {
            JobResult::Plan {
                result,
                full,
                allow_newer,
                version,
            } => {
                self.eagle_writeback.planned_version = version;
                self.eagle_writeback.stage = match result {
                    Ok(plan) => Stage::Confirm {
                        plan: Box::new(plan),
                        allow_newer,
                        full,
                    },
                    Err(e) => done_failed(&e),
                };
            }
            JobResult::Applied(result) => {
                let stage = match result {
                    Ok((_plan, report)) => done_report(&report),
                    Err(e) => done_failed(&e),
                };
                if let Stage::Done {
                    headline, ok: true, ..
                } = &stage
                {
                    self.status_toast_filter = None;
                    self.status_toast = Some(headline.clone());
                }
                self.eagle_writeback.stage = stage;
                // Folder ids and Eagle ids were written to the database.
                self.reload_library_metadata_async();
            }
        }
        true
    }

    /// Whether a library is open that Sync to Eagle applies to.
    pub fn can_sync_to_eagle(&self) -> bool {
        self.has_adopted_eagle_library() && !self.is_read_only()
    }

    /// Where Eagle's files for this library are backed up before a sync rewrites them.
    pub fn eagle_backup_dir(&self) -> Option<PathBuf> {
        self.live_library
            .as_ref()
            .map(|l| l.data_dir().join("eagle-sync").join("backups"))
    }
}

fn done_failed(e: &SyncError) -> Stage {
    let headline = match e {
        SyncError::EagleRunning(_) => "Quit Eagle first".to_string(),
        SyncError::EagleNewer(_) => "Eagle has changes Suzaku has not imported".to_string(),
        _ => "Could not sync to Eagle".to_string(),
    };
    Stage::Done {
        headline,
        details: vec![e.to_string()],
        ok: false,
    }
}

fn done_report(r: &SyncReport) -> Stage {
    let mut parts = Vec::new();
    if r.new_items > 0 {
        parts.push(format!("{} new", r.new_items));
    }
    if r.changed_items > 0 {
        parts.push(format!("{} changed", r.changed_items));
    }
    if r.deleted_items > 0 {
        parts.push(format!("{} deleted", r.deleted_items));
    }
    if r.folders_written {
        parts.push("folders".to_string());
    }
    if r.tag_groups_written {
        parts.push("tag groups".to_string());
    }
    let what = if parts.is_empty() {
        "nothing to write".to_string()
    } else {
        parts.join(" · ")
    };
    let headline = if r.cancelled {
        format!("Sync to Eagle stopped ({what} written so far). Run it again to continue.")
    } else {
        format!("Synced to Eagle: {what}")
    };
    let mut details = Vec::new();
    if r.conflicts > 0 {
        let items = if r.conflicts == 1 {
            "1 item".into()
        } else {
            format!("{} items", r.conflicts)
        };
        details.push(format!("Suzaku skipped {items} because of conflicting source data. Review the originals in Eagle."));
    }
    for (id, why) in r.skipped.examples.iter().take(5) {
        details.push(format!("{id}: {why}"));
    }
    if r.skipped.len() > 5 {
        details.push(format!(
            "…and {} more that could not be written",
            r.skipped.len() - 5
        ));
    }
    if let Some(dir) = &r.backup_dir {
        details.push(format!(
            "Every rewritten file was copied to {} first.",
            dir.display()
        ));
    }
    Stage::Done {
        headline,
        details,
        ok: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eagle_fixture(tag: &str) -> (std::sync::Arc<crate::library::LiveLibrary>, PathBuf) {
        let lib = crate::state::test_adopted_eagle_library(tag);
        let root = lib.library_root.clone().unwrap();
        std::fs::write(
            root.join("metadata.json"),
            r#"{"folders":[],"smartFolders":[],"quickAccess":[],"tagsGroups":[],"modificationTime":1,"applicationVersion":"4.0.0"}"#,
        )
        .unwrap();
        let info = root.join("images/MX27WCY67882G.info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("metadata.json"),
            r#"{"id":"MX27WCY67882G","name":"a","size":3,"btime":1,"mtime":1,"ext":"png","tags":[],"folders":[],"isDeleted":false,"url":"","annotation":"","modificationTime":1,"lastModified":5}"#,
        )
        .unwrap();
        let db = rusqlite::Connection::open(&lib.db_path).unwrap();
        db.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text, eagle_extra_json)
             VALUES (1, 'MX27WCY67882G', 'a', 'png', 'image', 1, 1, '', '{\"lastModified\":5}')",
            [],
        )
        .unwrap();
        db.execute("DELETE FROM eagle_dirty", []).unwrap();
        db.execute(
            "INSERT OR REPLACE INTO schema_meta (key, value) VALUES ('eagle_dirty_seeded', '1')",
            [],
        )
        .unwrap();
        db.execute("UPDATE items SET rating = 3 WHERE id = 1", [])
            .unwrap();
        (lib, root)
    }

    fn wait_for(s: &mut DesktopState, done: impl Fn(&Stage) -> bool) {
        for _ in 0..1200 {
            s.drain_eagle_writeback();
            if done(&s.eagle_writeback.stage) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!(
            "the Sync to Eagle flow did not settle: {:?}",
            s.eagle_writeback.stage
        );
    }

    #[test]
    fn the_dialog_counts_first_writes_only_after_confirmation_and_reports() {
        let (lib, root) = eagle_fixture("writeback-flow");
        let mut s = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        s.open_sync_to_eagle();
        assert_eq!(s.dialog, Some(Dialog::SyncToEagle));
        wait_for(&mut s, |st| matches!(st, Stage::Confirm { .. }));
        let Stage::Confirm { plan, .. } = s.eagle_writeback.stage.clone() else {
            panic!()
        };
        assert_eq!(plan.changed_items.len(), 1);
        let file = root.join("images/MX27WCY67882G.info/metadata.json");
        assert!(
            !std::fs::read_to_string(&file).unwrap().contains("\"star\""),
            "counting wrote nothing"
        );
        // Confirming through the dialog's own path writes.
        s.dialog_confirm();
        assert_eq!(s.dialog, Some(Dialog::SyncToEagle));
        assert!(matches!(s.eagle_writeback.stage, Stage::Running));
        wait_for(&mut s, |st| matches!(st, Stage::Done { .. }));
        let Stage::Done { headline, ok, .. } = s.eagle_writeback.stage.clone() else {
            panic!()
        };
        assert!(ok && headline.contains("1 changed"), "{headline}");
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("\"star\":3")
        );
        assert_eq!(s.status_toast.as_deref(), Some(headline.as_str()));
    }

    #[test]
    fn eagle_running_blocks_the_write_and_read_only_mode_refuses_the_dialog() {
        let (lib, root) = eagle_fixture("writeback-gate");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut s = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        s.eagle_writeback.gate = GateOptions {
            api_port: listener.local_addr().unwrap().port(),
            probe_api: true,
            probe_processes: false,
            recent_write: std::time::Duration::ZERO,
        };
        s.open_sync_to_eagle();
        wait_for(&mut s, |st| matches!(st, Stage::Confirm { .. }));
        let Stage::Confirm { plan, .. } = s.eagle_writeback.stage.clone() else {
            panic!()
        };
        assert!(plan.eagle_in_use.is_some());
        s.dialog_confirm();
        assert!(
            matches!(s.eagle_writeback.stage, Stage::Confirm { .. }),
            "confirming is refused while Eagle runs"
        );
        assert!(
            !std::fs::read_to_string(root.join("images/MX27WCY67882G.info/metadata.json"))
                .unwrap()
                .contains("star")
        );

        let mut ro = DesktopState {
            live_library: s.live_library.clone(),
            ..DesktopState::default()
        };
        ro.toggle_read_only_mode();
        ro.open_sync_to_eagle();
        assert_ne!(ro.dialog, Some(Dialog::SyncToEagle));
    }

    #[test]
    fn confirmation_is_bound_to_the_previewed_database_and_root() {
        for change_db in [true, false] {
            let (lib, root) = eagle_fixture(if change_db {
                "writeback-changed-db"
            } else {
                "writeback-changed-root"
            });
            let mut s = DesktopState {
                live_library: Some(lib.clone()),
                ..DesktopState::default()
            };
            s.open_sync_to_eagle();
            wait_for(&mut s, |st| matches!(st, Stage::Confirm { .. }));
            if change_db {
                rusqlite::Connection::open(&lib.db_path)
                    .unwrap()
                    .execute("UPDATE items SET rating = 4 WHERE id = 1", [])
                    .unwrap();
            } else {
                std::fs::write(root.join("mtime.json"), r#"{"all":1}"#).unwrap();
            }
            s.writeback_confirm();
            wait_for(&mut s, |st| matches!(st, Stage::Done { .. }));
            let Stage::Done {
                ok: false, details, ..
            } = &s.eagle_writeback.stage
            else {
                panic!()
            };
            assert!(details[0].contains("preview"), "{details:?}");
            assert!(
                !std::fs::read_to_string(root.join("images/MX27WCY67882G.info/metadata.json"))
                    .unwrap()
                    .contains("star")
            );
        }
    }

    #[test]
    fn an_unindexed_item_edit_after_preview_stops_even_a_reviewed_replacement() {
        for overwrite in [false, true] {
            let (lib, root) = eagle_fixture(if overwrite {
                "writeback-stale-override"
            } else {
                "writeback-stale-item"
            });
            let mut s = DesktopState {
                live_library: Some(lib),
                ..DesktopState::default()
            };
            let file = root.join("images/MX27WCY67882G.info/metadata.json");
            if overwrite {
                std::fs::write(root.join("mtime.json"), r#"{"all":1,"MX27WCY67882G":6}"#).unwrap();
            }
            s.open_sync_to_eagle();
            wait_for(&mut s, |st| matches!(st, Stage::Confirm { .. }));
            if overwrite {
                s.writeback_allow_newer();
                wait_for(&mut s, |st| {
                    matches!(
                        st,
                        Stage::Confirm {
                            allow_newer: true,
                            ..
                        }
                    )
                });
                s.writeback_review_conflicts();
                wait_for(
                    &mut s,
                    |st| matches!(st, Stage::Confirm { plan, .. } if plan.overwrite_conflicts),
                );
            }
            let mut edited: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            edited["annotation"] = serde_json::json!("after preview");
            std::fs::write(&file, edited.to_string()).unwrap();
            s.writeback_confirm();
            wait_for(&mut s, |st| matches!(st, Stage::Done { .. }));
            let Stage::Done {
                ok: false, details, ..
            } = &s.eagle_writeback.stage
            else {
                panic!("accepted a stale plan")
            };
            assert!(details[0].contains("preview"), "{details:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), edited.to_string());
        }
    }

    #[test]
    fn allowing_unimported_changes_never_implicitly_replaces_a_conflicting_item() {
        let (lib, root) = eagle_fixture("writeback-override");
        std::fs::write(root.join("mtime.json"), r#"{"all":1,"MX27WCY67882G":6}"#).unwrap();
        let mut s = DesktopState {
            live_library: Some(lib),
            ..DesktopState::default()
        };
        s.open_sync_to_eagle();
        wait_for(&mut s, |st| matches!(st, Stage::Confirm { .. }));
        s.writeback_confirm();
        assert!(
            matches!(&s.eagle_writeback.stage, Stage::Confirm { plan, allow_newer: false, .. } if plan.eagle_newer.is_some())
        );
        s.writeback_allow_newer();
        wait_for(&mut s, |st| {
            matches!(
                st,
                Stage::Confirm {
                    allow_newer: true,
                    ..
                }
            )
        });
        let file = root.join("images/MX27WCY67882G.info/metadata.json");
        assert!(!std::fs::read_to_string(&file).unwrap().contains("star"));
        let Stage::Confirm { plan, .. } = &s.eagle_writeback.stage else {
            panic!()
        };
        assert!(!plan.overwrite_conflicts && plan.changed_items.is_empty());
        assert_eq!(plan.conflicting_edits.len(), 1);
        assert!(
            crate::dialogs::sync_to_eagle_notes(plan)
                .join(" ")
                .contains("skip 1 item")
        );
        s.writeback_review_conflicts();
        wait_for(
            &mut s,
            |st| matches!(st, Stage::Confirm { plan, .. } if plan.overwrite_conflicts),
        );
        let Stage::Confirm { plan, .. } = &s.eagle_writeback.stage else {
            panic!()
        };
        assert_eq!(plan.changed_items.len(), 1);
        assert!(
            crate::dialogs::sync_to_eagle_notes(plan)
                .join(" ")
                .contains("replace")
        );
        assert!(!std::fs::read_to_string(&file).unwrap().contains("star"));
        s.writeback_confirm();
        wait_for(&mut s, |st| matches!(st, Stage::Done { .. }));
        assert!(
            std::fs::read_to_string(file)
                .unwrap()
                .contains("\"star\":3")
        );
    }

    #[test]
    fn a_failed_run_explains_itself_and_a_report_names_what_was_written() {
        let Stage::Done { headline, ok, .. } =
            done_failed(&SyncError::EagleRunning("Eagle is running".into()))
        else {
            panic!()
        };
        assert!(!ok && headline == "Quit Eagle first");
        let report = SyncReport {
            new_items: 2,
            changed_items: 5,
            folders_written: true,
            ..SyncReport::default()
        };
        let Stage::Done { headline, ok, .. } = done_report(&report) else {
            panic!()
        };
        assert!(
            ok && headline == "Synced to Eagle: 2 new · 5 changed · folders",
            "{headline}"
        );
        let cancelled = SyncReport {
            cancelled: true,
            changed_items: 1,
            ..SyncReport::default()
        };
        let Stage::Done { headline, .. } = done_report(&cancelled) else {
            panic!()
        };
        assert!(
            headline.contains("stopped") && headline.contains("Run it again"),
            "{headline}"
        );
    }
}
