//! Receipt checks and installation are shared across library switches, like the
//! rest of the desktop model manager. A probe can never replace an active job.

use std::sync::Arc;

use phoenix_ai::local_models::{DownloadControl, DownloadOutcome};
use rune::Tx;

use super::{Install, Stage};
use crate::state::DesktopState;

#[derive(Debug, Clone, Default)]
pub(crate) enum Status {
    #[default]
    Missing,
    Checking,
    Ready,
    Running(Stage, Arc<DownloadControl>),
    Paused(Stage),
    Failed(String),
}

#[derive(Default)]
pub(crate) struct Setup {
    install: Option<Install>,
    status: Status,
    changed: bool,
    // Remember the visible progress so an idle transfer never drives a render loop.
    last_progress: Option<(Stage, u64, bool, bool, bool)>,
}

impl DesktopState {
    pub fn wd3_install(&self) -> Option<Install> {
        Install::new(&self.ai_models_dir()?, self.ai_ui.data_root.as_deref()?)
    }

    pub fn wd3_ready(&self) -> bool {
        let ai = self.ai_rt.lock();
        matches!(ai.wd3.status, Status::Ready) && ai.wd3.install == self.wd3_install()
    }

    pub(crate) fn wd3_status(&self) -> Status {
        let ai = self.ai_rt.lock();
        if ai.wd3.install == self.wd3_install() {
            ai.wd3.status.clone()
        } else {
            Status::Missing
        }
    }

    pub fn wd3_running(&self) -> bool {
        matches!(self.ai_rt.lock().wd3.status, Status::Running(..))
    }

    pub fn poll_wd3(&self, tx: &mut Tx) -> bool {
        let mut shared = self.ai_rt.lock();
        let changed = std::mem::take(&mut shared.wd3.changed);
        if self.settings_open
            && self.settings_tab == crate::state::SettingsTab::AutoTagging
            && let Status::Running(stage, control) = &shared.wd3.status
        {
            tx.wake_after(std::time::Duration::from_millis(250));
            let now = (
                *stage,
                control.downloaded() / 250_000,
                control.is_verifying(),
                control.is_paused(),
                control.is_cancelled(),
            );
            return shared.wd3.last_progress.replace(now) != Some(now) || changed;
        }
        shared.wd3.last_progress = None;
        changed
    }

    pub fn refresh_wd3(&self) {
        let Some(install) = self.wd3_install() else {
            return;
        };
        {
            let mut shared = self.ai_rt.lock();
            let setup = &mut shared.wd3;
            if matches!(setup.status, Status::Running(..))
                || (setup.install.as_ref() == Some(&install)
                    && matches!(
                        setup.status,
                        Status::Checking | Status::Paused(_) | Status::Failed(_)
                    ))
            {
                return;
            }
            setup.install = Some(install.clone());
            setup.status = Status::Checking;
        }
        let (rt, wake) = (self.ai_rt.clone(), self.waker.clone());
        let job = move || {
            let ready = install.installed();
            let mut shared = rt.lock();
            let setup = &mut shared.wd3;
            if setup.install.as_ref() == Some(&install) && matches!(setup.status, Status::Checking)
            {
                setup.status = if ready {
                    Status::Ready
                } else {
                    Status::Missing
                };
                setup.changed = true;
            }
            drop(shared);
            if let Some(w) = wake {
                w();
            }
        };
        if self.waker.is_none() {
            job();
        } else if std::thread::Builder::new()
            .name("wd3-check".into())
            .spawn(job)
            .is_err()
        {
            self.wd3_failed("Could not check the models folder".into());
        }
    }

    pub fn wd3_failed(&self, reason: String) {
        let mut shared = self.ai_rt.lock();
        shared.wd3.status = Status::Failed(reason);
        shared.wd3.changed = true;
    }

    pub fn start_wd3_setup(&self) {
        let Some(install) = self.wd3_install() else {
            return;
        };
        if !crate::plugins::is_plugin_enabled(self, crate::autotagger::PLUGIN_ID) {
            return;
        }
        let control = Arc::new(DownloadControl::new());
        {
            let mut shared = self.ai_rt.lock();
            if matches!(shared.wd3.status, Status::Running(..)) {
                return;
            }
            shared.wd3.install = Some(install.clone());
            shared.wd3.status = Status::Running(Stage::Runtime, control.clone());
        }
        let library = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.library_root.clone());
        let (rt, wake) = (self.ai_rt.clone(), self.waker.clone());
        let job = move || {
            let paths: Vec<_> = library.as_deref().into_iter().collect();
            let mut current = Stage::Runtime;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                install.setup(&paths, &control, |stage| {
                    current = stage;
                    rt.lock().wd3.status = Status::Running(stage, control.clone());
                    if let Some(w) = &wake {
                        w();
                    }
                })
            }))
            .unwrap_or_else(|_| Err("WD3 setup stopped unexpectedly. Please retry.".into()));
            let status = match result {
                Ok(DownloadOutcome::Completed(_)) => Status::Ready,
                Ok(DownloadOutcome::Cancelled) => Status::Missing,
                Ok(DownloadOutcome::Paused) => Status::Paused(current),
                Err(msg) => Status::Failed(msg),
            };
            let mut shared = rt.lock();
            shared.wd3.status = status;
            shared.wd3.changed = true;
            drop(shared);
            if let Some(w) = wake {
                w();
            }
        };
        if std::thread::Builder::new()
            .name("wd3-setup".into())
            .spawn(job)
            .is_err()
        {
            self.wd3_failed("Could not start the WD3 installer".into());
        }
    }

    pub fn cancel_wd3_setup(&self) {
        let mut shared = self.ai_rt.lock();
        let setup = &mut shared.wd3;
        match &setup.status {
            Status::Running(_, control) => control.cancel(),
            Status::Failed(_) => {
                setup.status = Status::Missing;
                setup.changed = true;
            }
            Status::Paused(stage) => {
                let stage = *stage;
                let library = self
                    .live_library
                    .as_ref()
                    .and_then(|lib| lib.library_root.clone());
                let Some(install) = setup.install.clone() else {
                    return;
                };
                // Keep a second install from racing cleanup of the old part.
                let control = Arc::new(DownloadControl::new());
                control.cancel();
                setup.status = Status::Running(Stage::Runtime, control);
                drop(shared);
                let (rt, wake) = (self.ai_rt.clone(), self.waker.clone());
                let result =
                    std::thread::Builder::new()
                        .name("wd3-cancel".into())
                        .spawn(move || {
                            let paths = library.as_deref().into_iter().collect::<Vec<_>>();
                            let result = install.cancel_partial(stage, &paths);
                            let mut shared = rt.lock();
                            shared.wd3.status = match result {
                                Ok(()) => Status::Missing,
                                Err(msg) => Status::Failed(msg),
                            };
                            shared.wd3.changed = true;
                            drop(shared);
                            if let Some(w) = wake {
                                w();
                            }
                        });
                if result.is_err() {
                    self.wd3_failed("Could not remove partial downloads".into());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MODEL, VOCAB};
    use super::*;
    use crate::library::ImportReport;
    use crate::state::SettingsTab;
    use phoenix_core::ItemId;
    use rune::{Env, Runtime};
    use std::fs;

    fn test_state(tmp: &tempfile::TempDir) -> (DesktopState, crate::plugins::TestPluginsGuard) {
        let mut state = DesktopState::default();
        let guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut state,
            &[crate::autotagger::PLUGIN_ID],
        );
        state.ai_ui.data_root = Some(tmp.path().join("data"));
        state.open_settings(SettingsTab::AutoTagging);
        (state, guard)
    }

    fn until_idle(state: &DesktopState) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.wd3_running() {
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
    }

    #[test]
    fn failed_setup_and_dismiss_never_touch_protected_paths_or_another_partial() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut state, _guard) = test_state(&tmp);
        state.prefs.ai_models.local.models_dir =
            tmp.path().join("Cards.library").display().to_string();
        let invalid = state.wd3_install().unwrap();
        fs::create_dir_all(&invalid.model).unwrap();
        let part = phoenix_ai::local_models::part_path(&invalid.model.join(MODEL.name));
        fs::write(&part, b"leave alone").unwrap();
        state.start_wd3_setup();
        until_idle(&state);
        assert!(matches!(state.wd3_status(), Status::Failed(_)));
        state.cancel_wd3_setup();
        until_idle(&state);
        assert!(matches!(state.wd3_status(), Status::Missing));
        assert_eq!(fs::read(&part).unwrap(), b"leave alone");
        assert!(!invalid.runtime.exists());
        state.prefs.ai_models.local.models_dir.clear();
        let usable = state.wd3_install().unwrap();
        usable.prepare(&[]).unwrap();
        let vocab = phoenix_ai::local_models::part_path(&usable.model.join(VOCAB.name));
        let model = phoenix_ai::local_models::part_path(&usable.model.join(MODEL.name));
        fs::write(&vocab, b"first").unwrap();
        fs::write(&model, b"second").unwrap();
        {
            let mut shared = state.ai_rt.lock();
            shared.wd3.install = Some(usable);
            shared.wd3.status = Status::Paused(Stage::Model);
        }
        state.cancel_wd3_setup();
        until_idle(&state);
        assert!(!model.exists());
        assert_eq!(fs::read(vocab).unwrap(), b"first");
    }

    #[cfg(unix)]
    #[test]
    fn folder_aliases_cannot_put_runtime_or_models_in_a_library() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _guard) = test_state(&tmp);
        let setup = state.wd3_install().unwrap();
        let lib = tmp.path().join("Pictures");
        fs::create_dir_all(&lib).unwrap();
        let parent = setup.model.parent().unwrap();
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&lib, parent).unwrap();
        assert!(setup.prepare(&[&lib]).is_err());
        assert!(!setup.runtime.exists());
        assert!(lib.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn new_manual_imports_queue_only_with_a_ready_enabled_model_and_explicit_opt_in() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut state, _guard) = test_state(&tmp);
        let report = || ImportReport {
            imported: vec![ItemId(4), ItemId(6)],
            duplicates: vec![ItemId(2)],
            ..Default::default()
        };
        state.prefs.wd3_review_on_import = true;
        state.finish_import(report(), None);
        assert!(state.pending_tag_review.is_empty());
        state.ai_rt.lock().wd3.status = Status::Ready;
        assert!(state.wd3_ready());
        state.prefs.wd3_review_on_import = false;
        state.finish_import(report(), None);
        state.prefs.wd3_review_on_import = true;
        state.auto_import.import_in_flight = true;
        state.finish_import(report(), None);
        state.prefs.read_only_mode = true;
        state.finish_import(report(), None);
        state.prefs.read_only_mode = false;
        crate::plugins::set_plugin_enabled(&mut state, crate::autotagger::PLUGIN_ID, false);
        state.finish_import(report(), None);
        crate::plugins::set_plugin_enabled(&mut state, crate::autotagger::PLUGIN_ID, true);
        assert!(state.pending_tag_review.is_empty());
        state.finish_import(report(), None);
        assert_eq!(state.pending_tag_review, [ItemId(4), ItemId(6)]);
        state.prefs.wd3_review_on_import = false;
        state.settings_open = false;
        state.drain_auto_tag();
        assert!(state.pending_tag_review.is_empty());
        assert!(state.tag_review.is_none());
    }

    #[test]
    fn install_controls_render_only_valid_actions_and_stable_progress_stops_redrawing() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _guard) = test_state(&tmp);
        let control = Arc::new(DownloadControl::new());
        state.ai_rt.lock().wd3.status = Status::Running(Stage::Model, control.clone());
        let mut rt = Runtime::new(state, crate::view, (1366.0, 768.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("set-autotag-pause").is_some());
        assert!(rt.presented("set-autotag-cancel").is_some());
        assert!(rt.presented("set-autotag-install").is_none());
        rt.update(|s, tx| {
            assert!(s.poll_wd3(tx));
            assert!(!s.poll_wd3(tx));
        });
        let (x, y) = rt.find("set-autotag-pause").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.02);
        assert!(control.is_paused());
        for status in [
            Status::Paused(Stage::Model),
            Status::Failed("Checksum mismatch".into()),
        ] {
            rt.update(|s, _| s.ai_rt.lock().wd3.status = status);
            rt.frame(0.5);
            assert!(rt.presented("set-autotag-install").is_some());
            assert!(rt.presented("set-autotag-cancel").is_some());
            assert!(rt.presented("set-autotag-pause").is_none());
        }
        rt.update(|s, _| s.ai_rt.lock().wd3.status = Status::Ready);
        rt.frame(0.5);
        assert!(rt.presented("set-autotag-engine").is_some());
        assert!(rt.presented("set-autotag-repair").is_some());
        assert!(rt.presented("set-autotag-install").is_none());
        assert!(!tmp.path().join("data").exists());
    }
}
