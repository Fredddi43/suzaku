//! Off-thread setup, verification, removal, lazy engine loading, and async semantic text
//! encoding with generation guards for SigLIP2.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use phoenix_ai::local_models::{DownloadControl, DownloadOutcome};
use rune::Tx;

use super::inference::Siglip2Embedder;
use super::{Install, Stage};
use crate::filters::SimilarSet;
use crate::state::DesktopState;

/// Maximum semantic matches returned per natural-language search query.
pub(crate) const SEMANTIC_TOP_K: usize = 500;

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

pub(crate) struct SemanticQueryResult {
    pub(crate) generation: u64,
    pub(crate) query_text: String,
    pub(crate) result: Result<Vec<u32>, String>,
}

#[derive(Default)]
pub(crate) struct Setup {
    pub(crate) install: Option<Install>,
    pub(crate) status: Status,
    pub(crate) changed: bool,
    pub(crate) engine: Option<Arc<dyn Siglip2Embedder>>,
    pub(crate) last_progress: Option<(Stage, u64, bool, bool, bool)>,
    pub(crate) pending_semantic: Vec<SemanticQueryResult>,
    pub(crate) backfill_dirty: bool,
    pub(crate) backfill_restart_requested: bool,
    pub(crate) semantic_generation: Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) test_became_ready_triggers: usize,
    #[cfg(test)]
    pub(crate) test_backfill_restart_triggers: usize,
}

impl DesktopState {
    pub fn siglip2_install(&self) -> Option<Install> {
        Install::new(&self.ai_models_dir()?, self.ai_ui.data_root.as_deref()?)
    }

    pub fn siglip2_ready(&self) -> bool {
        let ai = self.ai_rt.lock();
        matches!(ai.siglip2.status, Status::Ready)
            && (ai.siglip2.engine.is_some() || ai.siglip2.install == self.siglip2_install())
    }

    pub(crate) fn siglip2_status(&self) -> Status {
        let ai = self.ai_rt.lock();
        if ai.siglip2.engine.is_some() || ai.siglip2.install == self.siglip2_install() {
            ai.siglip2.status.clone()
        } else {
            Status::Missing
        }
    }

    pub fn siglip2_running(&self) -> bool {
        matches!(self.ai_rt.lock().siglip2.status, Status::Running(..))
    }

    /// Injects a deterministic embedder and marks SigLIP2 ready (for tests).
    #[cfg(test)]
    pub(crate) fn set_siglip2_engine_for_test(&self, engine: Arc<dyn Siglip2Embedder>) {
        let mut shared = self.ai_rt.lock();
        shared.siglip2.install = self.siglip2_install();
        shared.siglip2.engine = Some(engine);
        shared.siglip2.status = Status::Ready;
        shared.siglip2.changed = true;
    }

    /// Polls setup progress, backfill status updates, and finished async semantic queries.
    pub fn poll_siglip2(&mut self, tx: &mut Tx) -> bool {
        let finished_queries: Vec<SemanticQueryResult>;
        let became_ready: bool;
        let restart_backfill: bool;
        let mut changed: bool;
        {
            let mut shared = self.ai_rt.lock();
            let status_changed = std::mem::take(&mut shared.siglip2.changed);
            let backfill_dirty = std::mem::take(&mut shared.siglip2.backfill_dirty);
            restart_backfill = std::mem::take(&mut shared.siglip2.backfill_restart_requested);
            changed = status_changed || backfill_dirty || restart_backfill;
            // Only an actual status transition into `Ready` (never `backfill_dirty` progress
            // updates!) counts as `became_ready`.
            became_ready = status_changed && matches!(shared.siglip2.status, Status::Ready);
            #[cfg(test)]
            if became_ready {
                shared.siglip2.test_became_ready_triggers += 1;
            }
            #[cfg(test)]
            if became_ready || restart_backfill {
                shared.siglip2.test_backfill_restart_triggers += 1;
            }
            finished_queries = std::mem::take(&mut shared.siglip2.pending_semantic);
            if self.settings_open
                && self.settings_tab == crate::state::SettingsTab::AiModels
                && self.ai_ui.section == crate::ai_settings::AiSection::Local
                && let Status::Running(stage, control) = &shared.siglip2.status
            {
                tx.wake_after(std::time::Duration::from_millis(250));
                let now = (
                    *stage,
                    control.downloaded() / 250_000,
                    control.is_verifying(),
                    control.is_paused(),
                    control.is_cancelled(),
                );
                if shared.siglip2.last_progress.replace(now) != Some(now) {
                    changed = true;
                }
            } else {
                shared.siglip2.last_progress = None;
            }
        }
        if became_ready || restart_backfill {
            self.spawn_siglip2_backfill_if_allowed();
        }
        if became_ready && self.extra.scope.visual_meaning && !self.search_query.trim().is_empty() {
            self.trigger_semantic_search();
        }
        for done in finished_queries {
            changed |= self.apply_semantic_query_result(done);
        }
        changed
    }

    /// Checks on disk (off the UI thread) whether SigLIP2 is already installed and ready.
    pub fn refresh_siglip2(&self) {
        let Some(install) = self.siglip2_install() else {
            return;
        };
        {
            let mut shared = self.ai_rt.lock();
            let setup = &mut shared.siglip2;
            if setup.engine.is_some() && matches!(setup.status, Status::Ready) {
                return;
            }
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
            let setup = &mut shared.siglip2;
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
            .name("siglip2-check".into())
            .spawn(job)
            .is_err()
        {
            self.siglip2_failed("Could not check the models folder".into());
        }
    }

    pub fn siglip2_failed(&self, reason: String) {
        let mut shared = self.ai_rt.lock();
        shared.siglip2.status = Status::Failed(reason);
        shared.siglip2.changed = true;
    }

    pub fn start_siglip2_setup(&self) {
        let Some(install) = self.siglip2_install() else {
            return;
        };
        let control = Arc::new(DownloadControl::new());
        {
            let mut shared = self.ai_rt.lock();
            if matches!(shared.siglip2.status, Status::Running(..)) {
                return;
            }
            shared.siglip2.install = Some(install.clone());
            shared.siglip2.engine = None;
            shared.siglip2.status = Status::Running(Stage::Runtime, control.clone());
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
                    rt.lock().siglip2.status = Status::Running(stage, control.clone());
                    if let Some(w) = &wake {
                        w();
                    }
                })
            }))
            .unwrap_or_else(|_| Err("SigLIP2 setup stopped unexpectedly. Please retry.".into()));
            let status = match result {
                Ok(DownloadOutcome::Completed(_)) => Status::Ready,
                Ok(DownloadOutcome::Cancelled) => Status::Missing,
                Ok(DownloadOutcome::Paused) => Status::Paused(current),
                Err(msg) => Status::Failed(msg),
            };
            let mut shared = rt.lock();
            shared.siglip2.status = status;
            shared.siglip2.changed = true;
            drop(shared);
            if let Some(w) = wake {
                w();
            }
        };
        if std::thread::Builder::new()
            .name("siglip2-setup".into())
            .spawn(job)
            .is_err()
        {
            self.siglip2_failed("Could not start the SigLIP2 installer".into());
        }
    }

    pub fn cancel_siglip2_setup(&self) {
        let mut shared = self.ai_rt.lock();
        let setup = &mut shared.siglip2;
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
                let control = Arc::new(DownloadControl::new());
                control.cancel();
                setup.status = Status::Running(Stage::Runtime, control);
                drop(shared);
                let (rt, wake) = (self.ai_rt.clone(), self.waker.clone());
                let result = std::thread::Builder::new()
                    .name("siglip2-cancel".into())
                    .spawn(move || {
                        let paths = library.as_deref().into_iter().collect::<Vec<_>>();
                        let result = install.cancel_partial(stage, &paths);
                        let mut shared = rt.lock();
                        shared.siglip2.status = match result {
                            Ok(()) => Status::Missing,
                            Err(msg) => Status::Failed(msg),
                        };
                        shared.siglip2.changed = true;
                        drop(shared);
                        if let Some(w) = wake {
                            w();
                        }
                    });
                if result.is_err() {
                    self.siglip2_failed("Could not remove partial downloads".into());
                }
            }
            _ => {}
        }
    }

    /// Removes downloaded SigLIP2 model files off the UI thread while preserving the shared
    /// ONNX Runtime (so WD3 stays intact).
    pub fn remove_siglip2_model(&mut self) {
        let Some(install) = self.siglip2_install() else {
            return;
        };
        if let Some(lib) = &self.live_library {
            lib.set_siglip2_paused(true);
        }
        self.cancel_semantic_search();
        let control = Arc::new(DownloadControl::new());
        control.cancel();
        {
            let mut shared = self.ai_rt.lock();
            if matches!(shared.siglip2.status, Status::Running(..)) {
                return;
            }
            shared.siglip2.engine = None;
            shared.siglip2.install = Some(install.clone());
            shared.siglip2.status = Status::Running(Stage::Testing, control);
        }
        let library = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.library_root.clone());
        let (rt, wake) = (self.ai_rt.clone(), self.waker.clone());
        let job = move || {
            let paths: Vec<_> = library.as_deref().into_iter().collect();
            let result = install.remove_model(&paths);
            let mut shared = rt.lock();
            shared.siglip2.status = match result {
                Ok(()) => Status::Missing,
                Err(msg) => Status::Failed(msg),
            };
            shared.siglip2.changed = true;
            drop(shared);
            if let Some(w) = wake {
                w();
            }
        };
        if self.waker.is_none() {
            job();
        } else if std::thread::Builder::new()
            .name("siglip2-remove".into())
            .spawn(job)
            .is_err()
        {
            self.siglip2_failed("Could not remove the SigLIP2 model".into());
        }
    }

    /// Resolves or lazily loads the verified SigLIP2 ONNX engine (always called on a worker thread).
    pub(crate) fn load_or_get_siglip2_engine(
        ai_rt: &crate::ai_settings::AiRuntime,
        install: Option<Install>,
    ) -> Result<Arc<dyn Siglip2Embedder>, String> {
        {
            let shared = ai_rt.lock();
            if let Some(engine) = &shared.siglip2.engine {
                return Ok(Arc::clone(engine));
            }
        }
        let install = install.ok_or_else(|| "SigLIP2 is not configured".to_string())?;
        let opened: Arc<dyn Siglip2Embedder> = Arc::new(install.open()?);
        let mut shared = ai_rt.lock();
        if let Some(existing) = &shared.siglip2.engine {
            return Ok(Arc::clone(existing));
        }
        shared.siglip2.engine = Some(Arc::clone(&opened));
        Ok(opened)
    }

    /// Extracts the residual natural-language text from `search_query` (after stripping DSL ops).
    pub(crate) fn semantic_free_text(&self) -> String {
        let dsl = crate::fast_catalog::parse_search(&self.search_query);
        dsl.as_ref()
            .and_then(|d| d.text.as_deref())
            .unwrap_or("")
            .trim()
            .to_string()
    }

    /// Invalidates any in-flight semantic text encoding and clears semantic search results.
    pub fn cancel_semantic_search(&mut self) {
        let next_gen = self
            .ai_rt
            .lock()
            .siglip2
            .semantic_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        self.semantic_query_generation = next_gen;
        self.semantic_query_text.clear();
        self.semantic_busy = false;
        self.semantic_note = None;
        self.extra.semantic = None;
    }

    /// Starts (or updates/clears) an off-thread SigLIP2 natural-language text query when
    /// `Visual meaning` is enabled. Drops stale completions via `semantic_query_generation`.
    pub fn trigger_semantic_search(&mut self) {
        if !self.extra.scope.visual_meaning {
            if self.extra.semantic.is_some() || self.semantic_busy || self.semantic_note.is_some() {
                self.cancel_semantic_search();
            }
            return;
        }
        let text = self.semantic_free_text();
        if text.is_empty() {
            if self.extra.semantic.is_some()
                || self.semantic_busy
                || self.semantic_note.is_some()
                || !self.semantic_query_text.is_empty()
            {
                self.cancel_semantic_search();
            }
            return;
        }
        if !self.siglip2_ready() {
            self.cancel_semantic_search();
            self.semantic_note = Some(
                "Visual meaning requires the on-device SigLIP2 model. Set it up in AI Settings (Settings → AI Models → Local)."
                    .to_string(),
            );
            return;
        }
        // Keep the existing ranked set when the natural-language text has not changed
        // (e.g. toggling folder, tag, rating, or color filters composes immediately!).
        if text == self.semantic_query_text && (self.semantic_busy || self.extra.semantic.is_some())
        {
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            self.cancel_semantic_search();
            self.semantic_note = Some("Open a library to use Visual meaning search.".to_string());
            return;
        };

        let gen_counter = Arc::clone(&self.ai_rt.lock().siglip2.semantic_generation);
        let generation = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
        self.semantic_query_generation = generation;
        self.semantic_query_text = text.clone();
        self.semantic_busy = true;
        self.semantic_note = None;

        let ai_rt = self.ai_rt.clone();
        let install = self.siglip2_install();
        let locked_folders = self.locked_folder_ids_set();
        let waker = self.waker.clone();

        let job = move || {
            if gen_counter.load(Ordering::SeqCst) != generation {
                return;
            }
            let result = (|| -> Result<Vec<u32>, String> {
                let engine = Self::load_or_get_siglip2_engine(&ai_rt, install)?;
                if gen_counter.load(Ordering::SeqCst) != generation {
                    return Ok(Vec::new());
                }
                let query_vec = engine.embed_text(&text).map_err(|e| e.to_string())?;
                if gen_counter.load(Ordering::SeqCst) != generation {
                    return Ok(Vec::new());
                }
                lib.search_siglip2_embedding(&query_vec, SEMANTIC_TOP_K, &locked_folders)
                    .map_err(|e| e.to_string())
            })();
            if gen_counter.load(Ordering::SeqCst) != generation {
                return;
            }
            ai_rt
                .lock()
                .siglip2
                .pending_semantic
                .push(SemanticQueryResult {
                    generation,
                    query_text: text,
                    result,
                });
            if let Some(w) = waker {
                w();
            }
        };

        if self.waker.is_none() {
            job();
            let results = std::mem::take(&mut self.ai_rt.lock().siglip2.pending_semantic);
            for done in results {
                self.apply_semantic_query_result(done);
            }
        } else if std::thread::Builder::new()
            .name("siglip2-text-search".into())
            .spawn(job)
            .is_err()
        {
            self.semantic_busy = false;
            self.semantic_note = Some("Could not run Visual meaning search.".to_string());
        }
    }

    pub(crate) fn apply_semantic_query_result(&mut self, done: SemanticQueryResult) -> bool {
        if done.generation != self.semantic_query_generation || !self.extra.scope.visual_meaning {
            return false;
        }
        self.semantic_busy = false;
        match done.result {
            Ok(ids) => {
                if ids.is_empty()
                    && self
                        .live_library
                        .as_ref()
                        .is_some_and(|lib| lib.siglip2_status().indexed == 0)
                {
                    self.semantic_note = Some(
                        "No images are indexed for Visual meaning yet. Indexing runs automatically in Settings → AI Models → Local."
                            .to_string(),
                    );
                } else {
                    self.semantic_note = None;
                }
                self.extra.semantic = Some(SimilarSet {
                    ids: Arc::new(ids),
                    token: done.generation,
                    label: done.query_text,
                });
                self.refresh_live_query();
            }
            Err(msg) => {
                self.semantic_note = Some(msg);
                self.extra.semantic = None;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_settings::AiSection;
    use crate::state::SettingsTab;
    use phoenix_core::{ItemId, Result as CoreResult};
    use rune::{Env, Runtime};

    struct StubEmbedder;

    impl Siglip2Embedder for StubEmbedder {
        fn dimension(&self) -> usize {
            4
        }
        fn embed_image_path(&self, _path: &std::path::Path) -> CoreResult<Vec<f32>> {
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
        fn embed_image_rgba(&self, _w: u32, _h: u32, _rgba: &[u8]) -> CoreResult<Vec<f32>> {
            Ok(vec![1.0, 0.0, 0.0, 0.0])
        }
        fn embed_text(&self, text: &str) -> CoreResult<Vec<f32>> {
            if text.contains("sunset") {
                Ok(vec![1.0, 0.0, 0.0, 0.0])
            } else {
                Ok(vec![0.0, 1.0, 0.0, 0.0])
            }
        }
    }

    #[test]
    fn missing_model_shows_non_blocking_hint_and_stale_generation_results_are_dropped() {
        let (lib, dir) = crate::library::tests::seeded_library("siglip2-setup-fallback");
        let lib = Arc::new(lib);
        crate::library::tests::install_catalog(&lib);
        lib.reset_siglip2_index_for_test(4, 100);
        lib.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(2), &[0.0, 1.0, 0.0, 0.0])
            .unwrap();

        let mut s = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            ..DesktopState::default()
        };
        s.toggle_visual_meaning();
        assert!(s.extra.scope.visual_meaning);
        s.search_query = "golden sunset".to_string();
        s.trigger_semantic_search();

        // 1. Model not installed: graceful hint pointing to AI Settings, no crash.
        assert!(s.extra.semantic.is_none());
        let note = s.semantic_note.as_deref().expect("setup hint");
        assert!(note.contains("AI Settings"), "{note}");

        // 2. Once model is ready, inline test execution ranks item 1 first for "sunset".
        s.set_siglip2_engine_for_test(Arc::new(StubEmbedder));
        s.trigger_semantic_search();
        assert!(s.semantic_note.is_none());
        let current_gen = s.semantic_query_generation;
        assert_eq!(s.extra.semantic.as_ref().unwrap().ids.as_ref(), &vec![1, 2]);

        // 3. A stale async result with an older generation is strictly dropped.
        let applied = s.apply_semantic_query_result(SemanticQueryResult {
            generation: current_gen - 1,
            query_text: "stale".to_string(),
            result: Ok(vec![2, 1]),
        });
        assert!(!applied, "stale generation must be dropped");
        assert_eq!(s.extra.semantic.as_ref().unwrap().ids.as_ref(), &vec![1, 2]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ai_settings_visual_search_card_renders_all_states_and_controls() {
        let tmp = tempfile::tempdir().unwrap();
        let (lib, lib_dir) = crate::library::tests::seeded_library("siglip2-card-ui");
        let lib = Arc::new(lib);
        let mut state = DesktopState {
            live_library: Some(Arc::clone(&lib)),
            ..DesktopState::default()
        };
        state.ai_ui.data_root = Some(tmp.path().join("data"));
        state.ai_ui.section = AiSection::Local;
        state.open_settings(SettingsTab::AiModels);

        let mut rt = Runtime::new(state, crate::view, (1366.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        // Not installed state
        assert!(rt.presented("settings-ai-siglip2").is_some());
        assert!(rt.presented("set-ai-siglip2-badge-missing").is_some());
        assert!(rt.presented("set-ai-siglip2-install").is_some());

        // Downloading state with Pause / Cancel
        let control = Arc::new(DownloadControl::new());
        rt.update(|s, _| {
            let mut sh = s.ai_rt.lock();
            sh.siglip2.install = s.siglip2_install();
            sh.siglip2.status = Status::Running(Stage::VisionModel, control.clone());
        });
        rt.frame(0.5);
        assert!(rt.presented("set-ai-siglip2-pause-dl").is_some());
        assert!(rt.presented("set-ai-siglip2-cancel").is_some());
        assert!(rt.presented("set-ai-siglip2-install").is_none());

        // Ready state with Clear Index, Repair, Remove Model
        rt.update(|s, _| {
            s.set_siglip2_engine_for_test(Arc::new(StubEmbedder));
            s.live_library
                .as_ref()
                .unwrap()
                .siglip2_state
                .lock()
                .unwrap()
                .total_eligible = 5;
        });
        rt.frame(1.0);
        assert!(rt.presented("set-ai-siglip2-badge-ready").is_some());
        assert!(rt.presented("set-ai-siglip2-pause").is_some());
        assert!(rt.presented("set-ai-siglip2-clear-index").is_some());
        assert!(rt.presented("set-ai-siglip2-repair").is_some());
        assert!(rt.presented("set-ai-siglip2-remove").is_some());

        // Pause toggles to Resume
        rt.update(|s, _| s.toggle_siglip2_paused());
        rt.frame(1.5);
        assert!(rt.presented("set-ai-siglip2-resume").is_some());

        let _ = std::fs::remove_dir_all(&lib_dir);
    }

    #[test]
    fn backfill_dirty_while_ready_never_retriggers_became_ready_or_respawn() {
        let state = DesktopState::default();
        state.set_siglip2_engine_for_test(Arc::new(StubEmbedder));
        // Clear the initial `changed` flag so we are in steady-state `Ready`.
        state.ai_rt.lock().siglip2.changed = false;

        let mut rt = Runtime::new(state, crate::view, (800.0, 600.0), Env::new(true, 1.0));
        rt.frame(0.0);

        // Simulate worker progress callback setting `backfill_dirty = true` while Ready.
        rt.update(|s, tx| {
            s.ai_rt.lock().siglip2.backfill_dirty = true;
            assert!(s.poll_siglip2(tx));
        });
        {
            let sh = rt.state.ai_rt.lock();
            assert_eq!(
                sh.siglip2.test_became_ready_triggers, 0,
                "backfill_dirty must NEVER trigger became_ready"
            );
            assert_eq!(
                sh.siglip2.test_backfill_restart_triggers, 0,
                "backfill_dirty must NEVER respawn the backfill worker"
            );
        }

        // Explicit restart flag (from Clear Index) restarts backfill without re-firing became_ready.
        rt.update(|s, tx| {
            s.ai_rt.lock().siglip2.backfill_restart_requested = true;
            assert!(s.poll_siglip2(tx));
        });
        {
            let sh = rt.state.ai_rt.lock();
            assert_eq!(sh.siglip2.test_became_ready_triggers, 0);
            assert_eq!(sh.siglip2.test_backfill_restart_triggers, 1);
        }

        // Genuine status transition (`changed = true` with `Status::Ready`) fires became_ready once.
        rt.update(|s, tx| {
            s.ai_rt.lock().siglip2.changed = true;
            assert!(s.poll_siglip2(tx));
        });
        {
            let sh = rt.state.ai_rt.lock();
            assert_eq!(sh.siglip2.test_became_ready_triggers, 1);
            assert_eq!(sh.siglip2.test_backfill_restart_triggers, 2);
        }
    }

    #[test]
    fn relock_and_app_lock_cancel_semantic_search_and_wipe_stale_results() {
        let (lib, dir) = crate::library::tests::seeded_library("siglip2-relock-cancel");
        let lib = Arc::new(lib);
        crate::library::tests::install_catalog(&lib);
        lib.reset_siglip2_index_for_test(4, 100);
        lib.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(2), &[0.0, 1.0, 0.0, 0.0])
            .unwrap();

        let boot = lib.bootstrap().expect("boot");
        let mut s = DesktopState::from_library(Arc::clone(&lib), boot);
        s.set_siglip2_engine_for_test(Arc::new(StubEmbedder));
        s.toggle_visual_meaning();
        s.search_query = "sunset".to_string();
        s.trigger_semantic_search();
        assert!(s.extra.semantic.is_some());
        let gen_before_lock = s.semantic_query_generation;

        // App lock immediately cancels semantic search, wipes extra.semantic, and bumps generation.
        s.engage_lock_for_tests();
        assert!(s.extra.semantic.is_none());
        assert!(!s.semantic_busy);
        assert!(s.semantic_query_generation > gen_before_lock);
        assert!(
            !s.apply_semantic_query_result(SemanticQueryResult {
                generation: gen_before_lock,
                query_text: "sunset".to_string(),
                result: Ok(vec![1, 2]),
            }),
            "in-flight semantic result from before App Lock must be dropped"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_library_flushes_old_sidecar_bumps_generation_and_drains_pending_semantic() {
        let (lib1, dir1) = crate::library::tests::seeded_library("siglip2-switch-1");
        let (lib2, dir2) = crate::library::tests::seeded_library("siglip2-switch-2");
        let lib1 = Arc::new(lib1);
        let lib2 = Arc::new(lib2);
        lib1.reset_siglip2_index_for_test(4, 100);
        lib1.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        assert!(!lib1.siglip2_sidecar_path().exists());

        let boot1 = lib1.bootstrap().expect("boot1");
        let boot2 = lib2.bootstrap().expect("boot2");
        let mut s = DesktopState::from_library(Arc::clone(&lib1), boot1);
        let gen_before = s
            .ai_rt
            .lock()
            .siglip2
            .semantic_generation
            .load(Ordering::SeqCst);
        s.ai_rt
            .lock()
            .siglip2
            .pending_semantic
            .push(SemanticQueryResult {
                generation: gen_before,
                query_text: "stale-from-lib1".to_string(),
                result: Ok(vec![1]),
            });

        s.install_library(Arc::clone(&lib2), boot2);

        assert!(
            lib1.siglip2_sidecar_path().is_file(),
            "switching libraries must flush dirty vectors of the old library"
        );
        assert!(lib1.siglip2_status().paused);
        {
            let sh = s.ai_rt.lock();
            assert!(sh.siglip2.pending_semantic.is_empty());
            assert!(sh.siglip2.semantic_generation.load(Ordering::SeqCst) > gen_before);
        }

        // Also verify close flush persists < 16 dirty vectors on the active library.
        lib2.reset_siglip2_index_for_test(4, 100);
        lib2.upsert_siglip2_vector_for_test(ItemId(2), &[0.0, 1.0, 0.0, 0.0])
            .unwrap();
        assert!(!lib2.siglip2_sidecar_path().exists());
        s.flush_siglip2_index_on_close();
        assert!(lib2.siglip2_sidecar_path().is_file());

        // Toggling Read-Only Mode ON flushes dirty vectors BEFORE locking writes.
        lib2.upsert_siglip2_vector_for_test(ItemId(3), &[0.0, 0.0, 1.0, 0.0])
            .unwrap();
        s.toggle_read_only_mode();
        assert!(lib2.is_read_only());
        let saved = phoenix_ai::embeddings::InMemoryEmbeddingIndex::load_from_file(
            &lib2.siglip2_sidecar_path(),
        )
        .unwrap();
        assert!(saved.contains(ItemId(3)));

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn search_suggestion_smart_folder_and_restore_nav_clear_stale_semantic_state() {
        let (lib, dir) = crate::library::tests::seeded_library("siglip2-nav-hooks");
        let lib = Arc::new(lib);
        crate::library::tests::install_catalog(&lib);
        lib.reset_siglip2_index_for_test(4, 100);
        lib.upsert_siglip2_vector_for_test(ItemId(1), &[1.0, 0.0, 0.0, 0.0])
            .unwrap();
        lib.upsert_siglip2_vector_for_test(ItemId(2), &[0.0, 1.0, 0.0, 0.0])
            .unwrap();

        let boot = lib.bootstrap().expect("boot");
        let mut s = DesktopState::from_library(Arc::clone(&lib), boot);
        s.set_siglip2_engine_for_test(Arc::new(StubEmbedder));
        s.toggle_visual_meaning();

        // 1. Push a clean history entry before searching, then run semantic search and go Back.
        s.push_nav_history();
        s.search_query = "sunset".to_string();
        s.trigger_semantic_search();
        assert!(s.extra.semantic.is_some());
        let search_gen = s.semantic_query_generation;
        s.navigate_back();
        assert!(s.extra.semantic.is_none());
        assert!(s.semantic_query_generation > search_gen);
        assert!(
            !s.apply_semantic_query_result(SemanticQueryResult {
                generation: search_gen,
                query_text: "sunset".to_string(),
                result: Ok(vec![1]),
            }),
            "in-flight result from before navigate_back must be dropped"
        );

        // 2. Applying an operator search suggestion clears stale extra.semantic.
        s.search_query = "sunset".to_string();
        s.trigger_semantic_search();
        assert!(s.extra.semantic.is_some());
        s.apply_search_suggestion(&crate::state::SearchSuggestion {
            label: "rating:5".to_string(),
            match_start: 0,
            match_end: 0,
            kind: crate::state::SearchSuggestionKind::Operator {
                insert: "rating:5".to_string(),
                hint: "5 stars".to_string(),
            },
        });
        assert!(s.extra.semantic.is_none());

        // 3. Applying a Smart Folder with empty search query clears stale extra.semantic.
        s.search_query = "sunset".to_string();
        s.trigger_semantic_search();
        assert!(s.extra.semantic.is_some());
        let mut preset = crate::state::SmartFolderPreset::new("preset-empty", "High Rated");
        preset.min_rating = Some(4);
        s.smart_folders.push(preset);
        s.apply_smart_folder("preset-empty");
        assert!(s.extra.semantic.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
