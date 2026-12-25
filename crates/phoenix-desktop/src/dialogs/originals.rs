//! A read-only scan, file selection, then a separate explicit copy confirmation.
use super::*;
use crate::library::{
    LiveLibrary,
    originals::{MAX_FILES, MAX_RESULTS, Plan, Report},
};
use crate::state::AuxDelivery;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

const PAGE: usize = 10;

#[derive(Clone, Default)]
pub(crate) struct Draft {
    owner: Weak<LiveLibrary>,
    cancel: Arc<AtomicBool>,
    busy: bool,
    status: String,
    report: Option<Arc<Report>>,
    uncertain: bool,
    offset: usize,
    plan: Option<Arc<Plan>>,
}

enum Job {
    Scan,
    Match(Arc<Report>, Vec<PathBuf>),
    Copy(Arc<Plan>),
}

enum Outcome {
    Scanned(Report),
    Preview(Plan),
    Finished(Vec<phoenix_core::ItemId>, usize),
}

pub struct Delivery {
    cancel: Arc<AtomicBool>,
    result: Result<Outcome, String>,
}

impl DesktopState {
    pub(crate) fn find_missing_originals(&mut self) {
        let Some(owner) = self
            .live_library
            .as_ref()
            .filter(|_| !self.library_is_opening())
            .map(Arc::downgrade)
        else {
            self.status_toast = Some("Open a library before checking originals.".into());
            return;
        };
        self.open_dialog(Dialog::Originals);
        self.originals.owner = owner;
        self.queue_originals(Job::Scan);
    }

    pub(crate) fn cancel_originals(&mut self) {
        if self.dialog == Some(Dialog::Originals) {
            self.originals.cancel.store(true, Ordering::Release);
            self.originals = Draft::default();
            self.dialog = None;
        }
    }

    fn same_request(&self, token: &Arc<AtomicBool>) -> bool {
        self.dialog == Some(Dialog::Originals)
            && !self.library_is_opening()
            && !token.load(Ordering::Acquire)
            && Arc::ptr_eq(&self.originals.cancel, token)
            && self
                .live_library
                .as_ref()
                .is_some_and(|lib| self.originals.owner.ptr_eq(&Arc::downgrade(lib)))
    }

    fn queue_originals(&mut self, job: Job) {
        if self.originals.busy || !self.same_request(&self.originals.cancel) {
            return;
        }
        if !matches!(job, Job::Scan) && (self.is_read_only() || self.action_worker_busy()) {
            self.originals.status = "Relink requires a writable, idle library.".into();
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        let d = &mut self.originals;
        d.cancel.store(true, Ordering::Release);
        d.cancel = Arc::default();
        let cancel = d.cancel.clone();
        d.busy = true;
        d.plan = None;
        d.status = match &job {
            Job::Scan => {
                d.report = None;
                d.offset = 0;
                d.uncertain = false;
                "Checking active originals in the background…"
            }
            Job::Match(..) => "Checking selected files against stored content hashes…",
            Job::Copy(_) => "Copying verified files. Closing stops remaining copies.",
        }
        .into();
        let is_scan = matches!(job, Job::Scan);
        let inbox = self.aux_inbox.clone();
        let waker = self.waker.clone();
        let panic_inbox = inbox.clone();
        let panic_waker = waker.clone();
        let panic_cancel = cancel.clone();
        let run_job = move || {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let result = match job {
                Job::Scan => lib.audit_files(&cancel).map(Outcome::Scanned),
                Job::Match(report, files) => lib
                    .plan_relink(&report, files, &cancel)
                    .map(Outcome::Preview),
                Job::Copy(plan) => Ok(Outcome::Finished(
                    lib.apply_relink(&plan, &cancel),
                    plan.matches.len(),
                )),
            };
            if cancel.load(Ordering::Acquire) {
                return;
            }
            inbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(AuxDelivery::Originals(Box::new(Delivery {
                    cancel,
                    result,
                })));
            if let Some(wake) = waker {
                wake();
            }
        };
        // Run read-only audit scans on their own cancellable thread so a stale or unwinding
        // scan never blocks queued `originals_worker` rescans or relink jobs.
        if is_scan {
            if std::thread::Builder::new()
                .name("suzaku-originals-scan".into())
                .spawn(move || {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_job)).is_err()
                        && !panic_cancel.load(Ordering::Acquire)
                    {
                        panic_inbox.lock().unwrap_or_else(|e| e.into_inner()).push(
                            AuxDelivery::Originals(Box::new(Delivery {
                                cancel: panic_cancel,
                                result: Err("Originals scan interrupted.".into()),
                            })),
                        );
                        if let Some(wake) = panic_waker {
                            wake();
                        }
                    }
                })
                .is_err()
            {
                self.originals.busy = false;
                self.originals.status = "Could not start the background originals scan.".into();
            }
        } else {
            self.originals_worker.submit(run_job);
        }
    }

    pub(crate) fn accept_originals(&mut self, delivery: Delivery) {
        if !self.same_request(&delivery.cancel) || !self.originals.busy {
            return;
        }
        let d = &mut self.originals;
        d.busy = false;
        let result = delivery.result;
        let version = match &result {
            Ok(Outcome::Scanned(report)) => Some(report.version),
            Ok(Outcome::Preview(plan)) => Some(plan.version),
            _ => None,
        };
        if let Some(expected) = version
            && self
                .live_library
                .as_ref()
                .is_none_or(|lib| lib.current_data_version() != expected)
        {
            d.status = "The catalog changed. Scan again.".into();
            d.report = None;
            return;
        }
        match result {
            Err(reason) => {
                d.status = reason;
                d.report = None;
            }
            Ok(Outcome::Scanned(report)) => {
                d.status = format!(
                    "{} checked · {} missing · {} unverified",
                    report.checked, report.missing_count, report.uncertain_count
                );
                d.report = Some(Arc::new(report));
            }
            Ok(Outcome::Preview(plan)) => {
                d.status = format!(
                    "{} exact matches · {} skipped",
                    plan.matches.len(),
                    plan.rejected
                );
                if !plan.matches.is_empty() {
                    d.plan = Some(Arc::new(plan));
                }
            }
            Ok(Outcome::Finished(ids, total)) => {
                d.report = None;
                d.status = format!(
                    "Relinked {} of {total}. Changed, unsafe or inaccessible files were skipped. Scan again to refresh.",
                    ids.len()
                );
                for id in &ids {
                    self.viewer_paths.borrow_mut().remove(id);
                    self.item_media_paths.remove(id);
                }
                if !ids.is_empty() {
                    self.refresh_live_query();
                }
            }
        }
    }

    fn choose_originals(&mut self, tx: &mut Tx) {
        let Some(report) = self.originals.report.clone() else {
            return;
        };
        let token = self.originals.cancel.clone();
        tx.open_files(
            rune::FileDialogOptions {
                title: "Choose original files to verify".into(),
                ..Default::default()
            },
            move |s: &mut DesktopState, result, _| {
                if !s.same_request(&token) {
                    return;
                }
                match result {
                    Ok(Some(files)) => s.queue_originals(Job::Match(report.clone(), files)),
                    Ok(None) => (),
                    Err(_) => s.originals.status = "Could not open the file picker.".into(),
                }
            },
        );
    }
}

pub(super) fn view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let d = &state.originals;
    let mut body = col()
        .key("dialog-body")
        .w_full()
        .padding(14.0)
        .gap(10.0)
        .child(text_line(
            theme,
            "audit-status".into(),
            d.status.clone(),
            true,
        ));
    if d.busy {
        return body;
    }
    let mut buttons = row().w_full().gap(ui::GAP_ROW).flex_wrap().center_y();
    if let Some(plan) = &d.plan {
        body=body.child(text_line(theme,"audit-confirm".into(),
            "Copy these files into Suzaku uploads? Selected files and Eagle originals stay in place. Existing files are never replaced.".into(),false));
        for (i, pair) in plan.matches.iter().enumerate() {
            body = body.child(text_line(
                theme,
                format!("audit-match-{i}"),
                pair.label(),
                false,
            ));
        }
        let expected = plan.clone();
        buttons = buttons
            .child(modal_button("audit-back", "Back", false, theme, |s, _| {
                s.originals.plan = None
            }))
            .child(modal_button(
                "audit-copy",
                "Relink verified files",
                true,
                theme,
                move |s, _| {
                    if s.originals
                        .plan
                        .as_ref()
                        .is_some_and(|p| Arc::ptr_eq(p, &expected))
                    {
                        s.queue_originals(Job::Copy(expected.clone()));
                    }
                },
            ));
        return body.child(buttons);
    }
    if let Some(report) = &d.report {
        let filters = row()
            .w_full()
            .gap(ui::GAP_ROW)
            .flex_wrap()
            .child(modal_button(
                "audit-missing",
                "Missing",
                !d.uncertain,
                theme,
                |s, _| {
                    s.originals.offset = 0;
                    s.originals.uncertain = false;
                },
            ))
            .child(modal_button(
                "audit-uncertain",
                "Unverified",
                d.uncertain,
                theme,
                |s, _| {
                    s.originals.offset = 0;
                    s.originals.uncertain = true;
                },
            ));
        body = body.child(filters);
        let (rows, total) = if d.uncertain {
            (&report.uncertain, report.uncertain_count)
        } else {
            (&report.missing, report.missing_count)
        };
        if total > MAX_RESULTS {
            body = body.child(text_line(
                theme,
                "audit-limit".into(),
                format!("Only the first {MAX_RESULTS} results in this filter are listed."),
                false,
            ));
        }
        for (id, name) in rows.iter().skip(d.offset).take(PAGE) {
            body = body.child(text_line(
                theme,
                format!("audit-item-{id}"),
                format!("#{id}  {name}"),
                false,
            ));
        }
        if rows.is_empty() {
            body = body.child(text_line(
                theme,
                "audit-empty".into(),
                "No items in this filter.".into(),
                false,
            ));
        }
        if d.offset > 0 {
            buttons = buttons.child(modal_button(
                "audit-prev",
                "Previous",
                false,
                theme,
                |s, _| s.originals.offset = s.originals.offset.saturating_sub(PAGE),
            ));
        }
        if d.offset + PAGE < rows.len() {
            buttons = buttons.child(modal_button("audit-next", "Next", false, theme, |s, _| {
                s.originals.offset += PAGE
            }));
        }
        if d.uncertain {
            body=body.child(text_line(theme,"audit-manual".into(),"Check file access and ambiguous directories manually. These items cannot be relinked.".into(),false));
        } else if !rows.is_empty() {
            let note = if state.is_read_only() {
                "Read-only mode prevents relinking.".to_string()
            } else {
                buttons = buttons.child(modal_button(
                    "audit-files",
                    "Choose files…",
                    true,
                    theme,
                    DesktopState::choose_originals,
                ));
                format!(
                    "Choose up to {MAX_FILES} files outside the library. Matching checks all listed missing items and requires a unique stored content hash, size and extension. Review before copying."
                )
            };
            body = body.child(text_line(theme, "audit-hint".into(), note, false));
        }
    }
    body.child(buttons.child(modal_button(
        "audit-rescan",
        "Scan again",
        false,
        theme,
        |s, _| s.queue_originals(Job::Scan),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::tests::seeded_library;

    #[test]
    fn stale_delivery_and_library_switch_do_not_install_old_results() {
        let (lib, dir) = seeded_library("audit-request");
        let lib = Arc::new(lib);
        let mut state = DesktopState {
            live_library: Some(lib.clone()),
            ..Default::default()
        };
        state.open_dialog(Dialog::Originals);
        state.originals.owner = Arc::downgrade(&lib);
        let old = state.originals.cancel.clone();
        state.close_dialog();
        assert!(old.load(Ordering::Acquire));
        state.open_dialog(Dialog::Originals);
        state.originals.owner = Arc::downgrade(&lib);
        state.originals.busy = true;
        state.accept_originals(Delivery {
            cancel: old,
            result: Err("obsolete".into()),
        });
        assert!(state.originals.busy);
        let current = state.originals.cancel.clone();
        assert!(state.same_request(&current));
        state.live_library = None;
        assert!(!state.same_request(&current));
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_audit_allows_read_only_browsing_but_blocks_matching() {
        let (lib, dir) = seeded_library("audit-worker");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            ..Default::default()
        };
        state.prefs.read_only_mode = true;
        state.find_missing_originals();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.originals.busy && std::time::Instant::now() < deadline {
            state.drain_aux();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let report = state.originals.report.clone().unwrap();
        assert_eq!(report.missing_count, 7);
        state.queue_originals(Job::Match(report, vec![]));
        assert!(!state.originals.busy);
        assert!(!state.dialog_confirm());
        assert_eq!(state.dialog, Some(Dialog::Originals));
        state.close_dialog();
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn closing_and_reopening_audit_cancels_stale_scan_and_never_blocks_originals_worker() {
        let (lib, dir) = seeded_library("audit-cancel-restart");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            ..Default::default()
        };
        state.find_missing_originals();
        let first_cancel = state.originals.cancel.clone();
        // Close immediately (cancels first scan) and reopen right away.
        state.close_dialog();
        assert!(first_cancel.load(Ordering::Acquire));

        state.find_missing_originals();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.originals.busy && std::time::Instant::now() < deadline {
            state.drain_aux();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!state.originals.busy);
        assert_eq!(state.originals.report.as_ref().unwrap().missing_count, 7);

        // Verify `originals_worker` executes a relink match job promptly even immediately after scan.
        let report = state.originals.report.clone().unwrap();
        state.queue_originals(Job::Match(report, vec![]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.originals.busy && std::time::Instant::now() < deadline {
            state.drain_aux();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!state.originals.busy);
        state.close_dialog();
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }
}
