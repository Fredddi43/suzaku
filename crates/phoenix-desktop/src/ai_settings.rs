//! The AI Models settings engine: provider accounts with keychain keys, connection tests and
//! model lists, per-task model picks (assistant chat, vision, embeddings), and local models
//! (curated downloads, files the user points at, a managed llama.cpp server, and detection of
//! running Ollama / LM Studio servers).
//!
//! Everything that touches the network, the keychain or a large file runs on a worker thread and
//! reports through [`AiRuntime`] plus an event queue the UI thread drains in
//! [`DesktopState::drain_ai_events`]. Nothing runs on its own: a tab opening never probes
//! anything, every network call starts from a click. With no event loop to wake (tests,
//! `--snap`) a job runs inline so the same code path is testable.
//!
//! **Privacy.** Library media is never sent anywhere by this module. The vision task records which
//! account the user chose; whether that account is remote is decided from its actual base-URL
//! host ([`provider_is_remote`]) and the UI says so next to the pick. Connection tests send a
//! model-list call or a fixed one-word chat, never library content.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use phoenix_ai::client::{DetectedServer, ProviderClient, detect_local_servers};
use phoenix_ai::llama_runtime::{
    Backend, InstallOutcome, LlamaServer, RuntimePlan, ServerConfig, ServerHandle,
    check_server_binary, find_server, install_runtime, is_port_conflict, pick_free_port,
    plan_for_this_machine,
};
use phoenix_ai::local_models::{
    CATALOG, CatalogModel, DownloadControl, DownloadOutcome, catalog_find, check_models_dir_path,
    download_file, remove_catalog_model, validate_local_model, validate_models_dir,
};
use phoenix_ai::providers::{self, ProviderSpec};
use phoenix_ai::wire::{ModelInfo, Task, classify_model_id};
use rune::TextEdit;

use crate::ai_keys::{KeyStore, default_store, key_account, key_hint, resolve_key};
use crate::prefs_ext::{AiProvider, CustomLocalModel, ModelRef};
use crate::state::DesktopState;

/// The id of the account the managed local server registers.
pub const LOCAL_ACCOUNT_ID: &str = "local-llamacpp";
/// Most model ids kept per provider (a fetched list is trimmed to this).
pub const MAX_STORED_MODELS: usize = 512;

// ── Tasks ────────────────────────────────────────────────────────────────────────────────

/// What a model is picked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AiTask {
    Chat,
    Vision,
    Embeddings,
}

impl AiTask {
    pub const ALL: [AiTask; 3] = [AiTask::Chat, AiTask::Vision, AiTask::Embeddings];
    /// Tasks currently wired to active Suzaku features and shown in Settings → AI Models → Task models.
    pub const ACTIVE: [AiTask; 2] = [AiTask::Chat, AiTask::Vision];

    pub fn label(self) -> &'static str {
        match self {
            AiTask::Chat => "Assistant chat",
            AiTask::Vision => "Vision and captions",
            AiTask::Embeddings => "Embeddings",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            AiTask::Chat => "chat",
            AiTask::Vision => "vision",
            AiTask::Embeddings => "embed",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            AiTask::Chat => {
                "Answers in the sidebar assistant. Only text, item ids and metadata are sent, never images."
            }
            AiTask::Vision => {
                "Describes images from the inspector. The only task that sends library images, and only to the account chosen here (you confirm first when it is not this computer)."
            }
            AiTask::Embeddings => {
                "Turns text into vectors for search. Recorded only: nothing in Suzaku uses embeddings yet."
            }
        }
    }

    fn wire(self) -> Task {
        match self {
            AiTask::Chat => Task::Chat,
            AiTask::Vision => Task::Vision,
            AiTask::Embeddings => Task::Embeddings,
        }
    }

    fn provider_can(self, spec: &ProviderSpec) -> bool {
        match self {
            AiTask::Chat => spec.caps.chat,
            AiTask::Vision => spec.caps.vision,
            AiTask::Embeddings => spec.caps.embeddings,
        }
    }
}

/// Whether an account's base URL is a host other than this machine (so media sent to it leaves
/// the computer). Decided from the URL, never from the preset the account came from.
pub fn provider_is_remote(provider: &AiProvider) -> bool {
    !providers::is_loopback_url(&provider.base_url)
}

/// The host of an account, for messages ("api.openai.com").
pub fn provider_host(provider: &AiProvider) -> String {
    providers::url_host(&provider.base_url).unwrap_or_else(|| provider.base_url.clone())
}

// ── Shared runtime state ─────────────────────────────────────────────────────────────────

/// One line of result next to a provider ("Connected: 42 models" / an error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    pub ok: bool,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlPhase {
    Running,
    Paused,
    Failed(String),
}

/// A running, paused or failed download as the UI sees it.
#[derive(Debug, Clone)]
pub struct DownloadEntry {
    pub control: Arc<DownloadControl>,
    pub phase: DlPhase,
    /// For a multi-file download: which file (1-based) and how many.
    pub file_index: usize,
    pub file_count: usize,
    /// Bytes of the files already finished.
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// When this transfer segment started (None in frozen `--snap` scenes).
    pub started_at: Option<Instant>,
    /// Bytes already on disk when this transfer segment started.
    pub start_bytes: u64,
}

impl DownloadEntry {
    fn new(file_count: usize, bytes_total: u64) -> Self {
        Self {
            control: Arc::new(DownloadControl::new()),
            phase: DlPhase::Running,
            file_index: 1,
            file_count,
            bytes_done: 0,
            bytes_total,
            started_at: Some(Instant::now()),
            start_bytes: 0,
        }
    }

    /// A frozen entry for `--snap` scenes: `done` bytes of `total`, in `phase`.
    pub fn new_for_scene(files: usize, total: u64, done: u64, phase: DlPhase) -> Self {
        Self {
            phase,
            bytes_done: done,
            started_at: None,
            start_bytes: done,
            ..Self::new(files, total)
        }
    }

    /// Bytes on disk so far across all files.
    pub fn downloaded(&self) -> u64 {
        self.bytes_done + self.control.downloaded()
    }

    pub fn fraction(&self) -> f32 {
        if self.bytes_total == 0 {
            0.0
        } else {
            (self.downloaded() as f32 / self.bytes_total as f32).clamp(0.0, 1.0)
        }
    }

    /// Average transfer speed in bytes/sec for the active download segment.
    pub fn rate_bps(&self) -> f64 {
        let Some(started_at) = self.started_at else {
            return 0.0;
        };
        let elapsed = started_at.elapsed().as_secs_f64();
        if elapsed < 0.5 {
            return 0.0;
        }
        let delta = self.downloaded().saturating_sub(self.start_bytes);
        if delta == 0 {
            return 0.0;
        }
        delta as f64 / elapsed
    }

    /// Estimated remaining seconds based on the current transfer rate.
    pub fn eta_secs(&self) -> Option<u64> {
        let rate = self.rate_bps();
        if rate <= 1.0 || self.bytes_total == 0 {
            return None;
        }
        let remaining = self.bytes_total.saturating_sub(self.downloaded());
        if remaining == 0 {
            return None;
        }
        Some((remaining as f64 / rate).ceil() as u64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ServerPhase {
    #[default]
    Idle,
    Starting(String),
    Running {
        label: String,
        url: String,
    },
    Failed(String),
}

/// What the managed server is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSelection {
    Catalog(String),
    Custom(usize),
}

#[derive(Default)]
pub struct AiShared {
    pub(crate) wd3: crate::wd3::Setup,
    pub(crate) siglip2: crate::siglip2::Setup,
    events: VecDeque<AiEvent>,
    pub downloads: HashMap<String, DownloadEntry>,
    pub pending_delete_model: Option<String>,
    pub pending_discard_download: Option<String>,
    pub runtime: Option<DownloadEntry>,
    pub runtime_error: Option<String>,
    pub server_phase: ServerPhase,
    /// The server that finished loading, if any.
    server: Option<LlamaServer>,
    /// The server being started or running: lets Stop work while a model is still loading.
    server_handle: Option<ServerHandle>,
    /// Bumped by every Run and Stop: a worker whose generation is no longer current drops its
    /// server instead of publishing it, so the last click always wins.
    server_gen: u64,
    /// What the Local page shows about the disk. Filled by a worker ([`DesktopState::refresh_ai_disk`]),
    /// never by rendering.
    pub disk: DiskState,
    /// Provider ids with a test or model fetch in flight.
    pub busy: HashSet<String>,
    pub status: HashMap<String, StatusLine>,
    /// Model lists fetched this session, with whatever capability data the provider gave.
    pub fetched: HashMap<String, Vec<ModelInfo>>,
    pub detecting: bool,
    pub detected: Option<Vec<DetectedServer>>,
    /// Finished descriptions by item id (see `ai_vision`), and the items being described.
    pub captions: HashMap<u32, Result<crate::ai_vision::CaptionEntry, String>>,
    pub caption_busy: HashSet<u32>,
    /// Cached fallback OCR environment probe for demo mode (when no live library is open).
    pub ocr_probe: Option<(
        phoenix_ai::ocr::OcrAvailability,
        Option<phoenix_ai::ocr::OcrLanguageInfo>,
    )>,
}

/// Facts about the disk the Local page needs, gathered off the UI thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskState {
    /// Whether a worker has filled this in yet.
    pub known: bool,
    /// The `llama-server` that would run (the user's own, else the managed install).
    pub server: Option<PathBuf>,
    /// Catalogue ids whose files are all present and verified.
    pub installed: HashSet<String>,
}

/// State the workers and the UI share. Cloning shares it.
#[derive(Clone, Default)]
pub struct AiRuntime(Arc<Mutex<AiShared>>);

impl AiRuntime {
    pub fn lock(&self) -> MutexGuard<'_, AiShared> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Work a worker hands back to the UI thread (changes to preferences happen only there).
enum AiEvent {
    KeySaved {
        id: String,
        account: String,
        result: Result<String, String>,
    },
    KeyDeleted {
        id: String,
        account: String,
        result: Result<(), String>,
    },
    Fetched {
        id: String,
        result: Result<Vec<ModelInfo>, String>,
    },
    ServerReady {
        label: String,
        url: String,
        alias: String,
        vision: bool,
    },
    /// A download or install finished: re-read the disk facts.
    RefreshDisk,
    ModelsDirChecked(Result<PathBuf, String>),
    CustomModelChecked(Result<CustomLocalModel, String>),
    Toast(String),
}

/// The pages of the AI Models tab (the tab is long, so it is split).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AiSection {
    #[default]
    Providers,
    Tasks,
    Local,
    Files,
    Config,
}

/// A pending inline confirmation for a destructive AI Models action.
/// At most one confirmation is open at a time across the AI Models tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiPendingDelete {
    /// Removing a provider account (`id`), its saved keychain key, and any task defaults.
    Provider(String),
    /// Removing only the saved keychain key of a provider account (`id`).
    ProviderKey(String),
    /// Removing a custom local model entry by index in `prefs.ai_models.local.custom`.
    CustomModel(usize),
}

/// UI-thread state that is not shared with workers.
#[derive(Clone)]
pub struct AiUi {
    pub section: AiSection,
    pub key_store: Arc<dyn KeyStore>,
    /// The task whose model picker is open.
    pub task_open: Option<AiTask>,
    /// The provider whose models the open picker lists.
    pub task_provider: Option<String>,
    pub task_filter: TextEdit,
    /// The folder under which the app keeps its data (models, runtimes). `None` in tests.
    pub data_root: Option<PathBuf>,
    /// Typed in the "Use a model file" row.
    pub custom_error: Option<String>,
    /// The model file just picked, waiting for an optional projector.
    pub pending_model: Option<PathBuf>,
    pub pending_mmproj: Option<PathBuf>,
    /// A describe request waiting for the user to confirm sending an image to a remote host.
    pub caption_confirm: Option<crate::ai_vision::CaptionConfirm>,
    /// Inline two-step confirmation for removing a provider, saved key, or custom local model.
    pub pending_delete: Option<AiPendingDelete>,
    /// Inline confirmation state for "Re-index library" in the OCR Settings card.
    pub ocr_reindex_confirm: bool,
}

impl Default for AiUi {
    fn default() -> Self {
        Self {
            section: AiSection::default(),
            key_store: default_store(),
            task_open: None,
            task_provider: None,
            task_filter: TextEdit::default(),
            data_root: default_data_root(),
            custom_error: None,
            pending_model: None,
            pending_mmproj: None,
            caption_confirm: None,
            pending_delete: None,
            ocr_reindex_confirm: false,
        }
    }
}

/// Name of the file under the AI data root that lists the `llama-server`s this app started.
const SERVER_PID_FILE: &str = "llama-server.pids";

/// Stops `llama-server`s that an earlier run left behind when it crashed or was killed, and
/// empties the pid file. Call once at startup, before any local model starts. Only orphaned `llama-server` processes are signalled
/// ([`phoenix_ai::process_guard::reap_stale_servers`]), so a server owned by a live process or a
/// reused pid is never touched. A no-op without an AI data root and on Windows, where the job
/// object already ends servers with the app.
pub fn reap_stale_local_servers() {
    let Some(root) = default_data_root() else {
        return;
    };
    let reaped = phoenix_ai::process_guard::reap_stale_servers(&root.join(SERVER_PID_FILE));
    if reaped > 0 {
        eprintln!(
            "suzaku: stopped {reaped} llama-server process(es) left behind by an earlier run"
        );
    }
}

fn default_data_root() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        crate::library::LiveLibrary::user_dir()
    }
}

fn wake(waker: &Option<rune::Waker>) {
    if let Some(w) = waker {
        w();
    }
}

// ── Reading the state ────────────────────────────────────────────────────────────────────

impl DesktopState {
    /// The folder downloaded models are stored in.
    pub fn ai_models_dir(&self) -> Option<PathBuf> {
        let custom = self.prefs.ai_models.local.models_dir.trim();
        if !custom.is_empty() {
            return Some(PathBuf::from(custom));
        }
        self.ai_ui.data_root.as_ref().map(|d| d.join("models"))
    }

    /// The folder the managed llama.cpp runtime installs under.
    pub fn ai_runtimes_dir(&self) -> Option<PathBuf> {
        self.ai_ui.data_root.as_ref().map(|d| d.join("llama.cpp"))
    }

    pub fn ai_backend(&self) -> Backend {
        Backend::from_label(&self.prefs.ai_models.local.backend)
    }

    /// The runtime this machine would install for the chosen backend.
    pub fn ai_runtime_plan(&self) -> Option<RuntimePlan> {
        plan_for_this_machine(self.ai_backend()).ok()
    }

    /// The `llama-server` the Local page last found (cached: see [`DiskState`]).
    pub fn ai_server_binary(&self) -> Option<PathBuf> {
        self.ai_rt.lock().disk.server.clone()
    }

    /// Whether the disk facts have been gathered.
    pub fn ai_disk_known(&self) -> bool {
        self.ai_rt.lock().disk.known
    }

    /// Whether a catalogue model is downloaded and verified (cached).
    pub fn ai_model_installed(&self, id: &str) -> bool {
        self.ai_rt.lock().disk.installed.contains(id)
    }

    /// Re-reads the disk facts on a worker (the runtime's folder, the catalogue's files, and
    /// host OCR engine availability/languages). Called when the Local page opens and after
    /// anything that changes them: never from rendering, because stat-ing and probing stalls on
    /// slow disks or subprocess calls.
    pub fn refresh_ai_disk(&mut self) {
        let own = self.prefs.ai_models.local.server_path.trim().to_string();
        let runtimes = self.ai_runtimes_dir();
        let plan_dir = self.ai_runtime_plan().map(|p| p.dir_name());
        let models = self.ai_models_dir();
        let live_lib = self.live_library.clone();
        let ocr_langs = self.prefs.ai_models.ocr.languages.clone();
        let ui_locale = self.locale();
        let (rt, waker, inbox) = (
            self.ai_rt.clone(),
            self.waker.clone(),
            Arc::clone(&self.aux_inbox),
        );
        self.spawn_ai_job("disk", move || {
            let server = find_runtime_server(&own, runtimes.as_deref(), plan_dir.as_deref());
            let installed = models
                .as_deref()
                .map(|dir| {
                    CATALOG
                        .iter()
                        .filter(|m| m.is_installed(dir))
                        .map(|m| m.id.to_string())
                        .collect()
                })
                .unwrap_or_default();
            let mut wake_ocr_worker = false;
            let ocr_probe = if let Some(lib) = live_lib {
                let (avail, should_wake) = lib.refresh_ocr_environment_with_transition();
                wake_ocr_worker = should_wake;
                let langs = lib.ocr_status().languages;
                Some((avail, langs))
            } else {
                use phoenix_ai::ocr::{NativeOcrEngine, OcrEngine};
                let engine = NativeOcrEngine::new();
                engine.set_language_preferences(&ocr_langs, ui_locale);
                let avail = engine.availability();
                let langs = if avail.is_available() {
                    engine.language_info()
                } else {
                    None
                };
                Some((avail, langs))
            };
            let mut shared = rt.lock();
            shared.disk = DiskState {
                known: true,
                server,
                installed,
            };
            shared.ocr_probe = ocr_probe;
            drop(shared);
            if wake_ocr_worker {
                inbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(crate::state::AuxDelivery::OcrQueued);
            }
            wake(&waker);
        });
    }

    /// Switches the AI Models page; clears any open inline delete confirmation and refreshes
    /// the Local page's disk facts as it opens.
    pub fn set_ai_section(&mut self, section: AiSection) {
        self.clear_all_pending_ai_deletes();
        self.ai_ui.section = section;
        if section == AiSection::Local {
            self.refresh_ai_disk();
            self.refresh_siglip2();
        }
    }

    fn clear_local_pending_deletes(&mut self) {
        let mut shared = self.ai_rt.lock();
        shared.pending_delete_model = None;
        shared.pending_discard_download = None;
    }

    /// Cancels any open inline delete or OCR re-index confirmation across the AI Models tab.
    pub fn clear_ai_confirmations(&mut self) {
        self.ai_ui.pending_delete = None;
        self.ai_ui.ocr_reindex_confirm = false;
        self.siglip2_clear_confirm = false;
        self.clear_local_pending_deletes();
    }

    /// Cancels any open inline delete confirmation across the AI Models tab.
    pub fn clear_all_pending_ai_deletes(&mut self) {
        self.clear_ai_confirmations();
    }

    /// Cancels the active inline confirmation for removing a provider, saved key, or custom model.
    pub fn cancel_pending_ai_delete(&mut self) {
        self.ai_ui.pending_delete = None;
    }

    /// Opens an inline confirmation bar before removing provider `id`.
    pub fn request_remove_ai_provider(&mut self, id: &str) {
        if self.ai_provider(id).is_some() {
            self.clear_ai_confirmations();
            self.ai_ui.pending_delete = Some(AiPendingDelete::Provider(id.to_string()));
        }
    }

    /// Confirms and executes the pending removal of provider `id`.
    pub fn confirm_remove_ai_provider(&mut self, id: &str) {
        if self
            .ai_ui
            .pending_delete
            .take_if(|p| matches!(p, AiPendingDelete::Provider(pid) if pid == id))
            .is_some()
        {
            self.remove_ai_provider(id);
        }
    }

    /// Opens an inline confirmation bar before deleting the saved keychain key of `provider_id`.
    pub fn request_delete_ai_key(&mut self, provider_id: &str) {
        if self
            .ai_provider(provider_id)
            .is_some_and(|p| !p.key_hint.is_empty())
        {
            self.clear_ai_confirmations();
            self.ai_ui.pending_delete = Some(AiPendingDelete::ProviderKey(provider_id.to_string()));
        }
    }

    /// Confirms and executes the pending keychain key removal for `provider_id`.
    pub fn confirm_delete_ai_key(&mut self, provider_id: &str) {
        if self
            .ai_ui
            .pending_delete
            .take_if(|p| matches!(p, AiPendingDelete::ProviderKey(pid) if pid == provider_id))
            .is_some()
        {
            self.delete_ai_key(provider_id);
        }
    }

    /// Opens an inline confirmation bar before removing custom local model `index`.
    pub fn request_remove_custom_ai_model(&mut self, index: usize) {
        if index < self.prefs.ai_models.local.custom.len() {
            self.clear_ai_confirmations();
            self.ai_ui.pending_delete = Some(AiPendingDelete::CustomModel(index));
        }
    }

    /// Confirms and executes the pending removal of custom local model `index`.
    pub fn confirm_remove_custom_ai_model(&mut self, index: usize) {
        if self
            .ai_ui
            .pending_delete
            .take_if(|p| matches!(p, AiPendingDelete::CustomModel(i) if *i == index))
            .is_some()
        {
            self.remove_custom_ai_model(index);
        }
    }

    pub fn ai_provider(&self, id: &str) -> Option<&AiProvider> {
        self.prefs.ai_models.providers.iter().find(|p| p.id == id)
    }

    /// The current pick for `task`.
    pub fn ai_task_pick(&self, task: AiTask) -> Option<&ModelRef> {
        let ai = &self.prefs.ai_models;
        match task {
            AiTask::Chat => ai.default_language.as_ref(),
            AiTask::Vision => ai.default_vision.as_ref(),
            AiTask::Embeddings => ai.default_embeddings.as_ref(),
        }
    }

    /// The accounts that can serve `task` (their API supports it).
    pub fn ai_task_providers(&self, task: AiTask) -> Vec<&AiProvider> {
        self.prefs
            .ai_models
            .providers
            .iter()
            .filter(|p| task.provider_can(p.spec()))
            .collect()
    }

    /// The models of `provider_id` that fit `task`: fetched capability data when the list was
    /// fetched this session, else what the stored ids imply. Sorted, de-duplicated.
    pub fn ai_task_models(&self, provider_id: &str, task: AiTask) -> Vec<ModelInfo> {
        let Some(provider) = self.ai_provider(provider_id) else {
            return Vec::new();
        };
        let fetched = self.ai_rt.lock().fetched.get(provider_id).cloned();
        let all =
            fetched.unwrap_or_else(|| provider.models.iter().map(|id| model_from_id(id)).collect());
        all.into_iter().filter(|m| m.fits(task.wire())).collect()
    }

    /// `true` when `task`'s pick would send library images off this machine.
    pub fn ai_vision_is_remote(&self) -> Option<String> {
        let pick = self.ai_task_pick(AiTask::Vision)?;
        let provider = self.ai_provider(&pick.provider)?;
        provider_is_remote(provider).then(|| provider_host(provider))
    }
}

/// A [`ModelInfo`] from a bare id, using only what the name implies.
pub fn model_from_id(id: &str) -> ModelInfo {
    let (kind, vision) = classify_model_id(id);
    ModelInfo {
        id: id.to_string(),
        name: None,
        kind,
        vision,
        tools: None,
        context: None,
    }
}

// ── Providers: keys, tests, model lists ─────────────────────────────────────────────────

impl DesktopState {
    /// Runs `job` on a worker thread, or inline when there is no event loop to wake.
    fn spawn_ai_job(&mut self, name: &str, job: impl FnOnce() + Send + 'static) {
        if self.waker.is_some() {
            if std::thread::Builder::new()
                .name(format!("suzaku-ai-{name}"))
                .spawn(job)
                .is_err()
            {
                self.status_toast = Some("Could not start a background task".to_string());
            }
        } else {
            job();
        }
    }

    fn push_ai_event(rt: &AiRuntime, waker: &Option<rune::Waker>, event: AiEvent) {
        rt.lock().events.push_back(event);
        wake(waker);
    }

    /// Saves `key` for `provider_id` in the keychain, under the account's id **and the host it
    /// has now**. The key leaves this function's caller immediately; the hint lands through
    /// [`Self::drain_ai_events`].
    pub fn save_ai_key(&mut self, provider_id: &str, key: String) {
        let Some(base_url) = self.ai_provider(provider_id).map(|p| p.base_url.clone()) else {
            return;
        };
        let (store, rt, waker, id) = (
            self.ai_ui.key_store.clone(),
            self.ai_rt.clone(),
            self.waker.clone(),
            provider_id.to_string(),
        );
        let key = key.trim().to_string();
        if key.is_empty() {
            return;
        }
        let account = key_account(provider_id, &base_url);
        self.spawn_ai_job("key-save", move || {
            let result = store.set(&account, &key).map(|()| key_hint(&key));
            Self::push_ai_event(
                &rt,
                &waker,
                AiEvent::KeySaved {
                    id,
                    account,
                    result,
                },
            );
        });
        self.drain_ai_events();
    }

    /// Removes the saved key of `provider_id` (the one for its current address) from the keychain.
    pub fn delete_ai_key(&mut self, provider_id: &str) {
        self.ai_ui
            .pending_delete
            .take_if(|p| matches!(p, AiPendingDelete::ProviderKey(pid) if pid == provider_id));
        let Some(base_url) = self.ai_provider(provider_id).map(|p| p.base_url.clone()) else {
            return;
        };
        self.delete_key_account(provider_id, &key_account(provider_id, &base_url));
    }

    /// Removes one keychain account (`id@host`). `provider_id` is who it belonged to, for the
    /// hint that clears when it was that provider's current key.
    pub fn delete_key_account(&mut self, provider_id: &str, account: &str) {
        let (store, rt, waker) = (
            self.ai_ui.key_store.clone(),
            self.ai_rt.clone(),
            self.waker.clone(),
        );
        let (id, account) = (provider_id.to_string(), account.to_string());
        self.spawn_ai_job("key-delete", move || {
            let result = store.delete(&account);
            Self::push_ai_event(
                &rt,
                &waker,
                AiEvent::KeyDeleted {
                    id,
                    account,
                    result,
                },
            );
        });
        self.drain_ai_events();
    }

    /// Moves a saved key from the account of `old_url` to the account of the provider's current
    /// address. Only ever called after the user explicitly asked to send the saved key to the
    /// new address.
    pub fn move_ai_key(&mut self, provider_id: &str, old_url: &str) {
        let Some(new_url) = self.ai_provider(provider_id).map(|p| p.base_url.clone()) else {
            return;
        };
        let (old, new) = (
            key_account(provider_id, old_url),
            key_account(provider_id, &new_url),
        );
        if old == new {
            return;
        }
        let (store, rt, waker, id) = (
            self.ai_ui.key_store.clone(),
            self.ai_rt.clone(),
            self.waker.clone(),
            provider_id.to_string(),
        );
        self.spawn_ai_job("key-move", move || {
            let result = match store.get(&old) {
                Ok(Some(key)) => store
                    .set(&new, &key)
                    .map(|()| key_hint(&key))
                    .and_then(|hint| store.delete(&old).map(|()| hint)),
                Ok(None) => Err("there is no saved key to move".to_string()),
                Err(e) => Err(e),
            };
            Self::push_ai_event(
                &rt,
                &waker,
                AiEvent::KeySaved {
                    id,
                    account: new,
                    result,
                },
            );
        });
        self.drain_ai_events();
    }

    fn ai_client_inputs(&self, id: &str) -> Option<(&'static ProviderSpec, String, String)> {
        let p = self.ai_provider(id)?;
        Some((p.spec(), p.base_url.clone(), p.api_key_env.clone()))
    }

    /// "Test connection": proves the account's address and key with a model-list call (or, for
    /// providers that cannot, a fixed one-word chat to the first model).
    pub fn test_ai_provider(&mut self, id: &str) {
        let Some((spec, base_url, key_env)) = self.ai_client_inputs(id) else {
            return;
        };
        let model = self.ai_provider(id).and_then(|p| p.models.first().cloned());
        let (store, rt, waker, pid) = (
            self.ai_ui.key_store.clone(),
            self.ai_rt.clone(),
            self.waker.clone(),
            id.to_string(),
        );
        {
            let mut shared = rt.lock();
            if !shared.busy.insert(pid.clone()) {
                return;
            }
            shared.status.remove(&pid);
        }
        self.spawn_ai_job("test", move || {
            let outcome = resolve_key(store.as_ref(), &pid, &base_url, &key_env)
                .map_err(|e| e.to_string())
                .and_then(|key| {
                    ProviderClient::new(spec, &base_url, key)
                        .test_connection(model.as_deref())
                        .map_err(|e| e.to_string())
                });
            let mut shared = rt.lock();
            shared.busy.remove(&pid);
            match outcome {
                Ok(report) => {
                    if !report.models.is_empty() {
                        shared.fetched.insert(pid.clone(), report.models);
                    }
                    shared.status.insert(
                        pid,
                        StatusLine {
                            ok: true,
                            text: report.summary,
                        },
                    );
                }
                Err(e) => {
                    shared.status.insert(pid, StatusLine { ok: false, text: e });
                }
            }
            drop(shared);
            wake(&waker);
        });
    }

    /// "Fetch models": lists the provider's models and keeps their ids with the account.
    pub fn fetch_ai_models(&mut self, id: &str) {
        let Some((spec, base_url, key_env)) = self.ai_client_inputs(id) else {
            return;
        };
        let (store, rt, waker, pid) = (
            self.ai_ui.key_store.clone(),
            self.ai_rt.clone(),
            self.waker.clone(),
            id.to_string(),
        );
        {
            let mut shared = rt.lock();
            if !shared.busy.insert(pid.clone()) {
                return;
            }
            shared.status.remove(&pid);
        }
        self.spawn_ai_job("models", move || {
            let result = resolve_key(store.as_ref(), &pid, &base_url, &key_env)
                .map_err(|e| e.to_string())
                .and_then(|key| {
                    ProviderClient::new(spec, &base_url, key)
                        .list_models()
                        .map_err(|e| e.to_string())
                });
            rt.lock().busy.remove(&pid);
            Self::push_ai_event(&rt, &waker, AiEvent::Fetched { id: pid, result });
        });
        self.drain_ai_events();
    }

    /// Applies finished worker results on the UI thread. `true` when something changed.
    pub fn drain_ai_events(&mut self) -> bool {
        let mut changed = false;
        loop {
            let Some(event) = self.ai_rt.lock().events.pop_front() else {
                break;
            };
            changed = true;
            match event {
                AiEvent::KeySaved {
                    id,
                    account,
                    result,
                } => match result {
                    Ok(hint) => {
                        let current = self
                            .ai_provider(&id)
                            .is_some_and(|p| key_account(&p.id, &p.base_url) == account);
                        if current {
                            if let Some(p) = self
                                .prefs
                                .ai_models
                                .providers
                                .iter_mut()
                                .find(|p| p.id == id)
                            {
                                p.key_hint = hint;
                            }
                            self.save_prefs();
                        } else {
                            // The address changed (or the provider went) while the key was being
                            // saved: it belongs to an account that is no longer this one.
                            self.delete_key_account(&id, &account);
                        }
                    }
                    Err(e) => {
                        self.status_toast_filter = None;
                        self.status_toast = Some(format!("The key was not saved: {e}"));
                    }
                },
                AiEvent::KeyDeleted {
                    id,
                    account,
                    result,
                } => {
                    match result {
                        Ok(()) => {
                            // Only the provider's own current key clears its hint (a cleaned-up key of
                            // a replaced provider must not blank a new provider that reused the id).
                            if let Some(p) =
                                self.prefs.ai_models.providers.iter_mut().find(|p| {
                                    p.id == id && key_account(&p.id, &p.base_url) == account
                                })
                            {
                                p.key_hint.clear();
                            }
                            self.save_prefs();
                        }
                        Err(e) => {
                            self.status_toast_filter = None;
                            self.status_toast =
                                Some(format!("The saved key could not be removed: {e}"));
                        }
                    }
                }
                AiEvent::Fetched { id, result } => match result {
                    Ok(models) => {
                        let count = models.len();
                        let mut ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
                        ids.truncate(MAX_STORED_MODELS);
                        if let Some(p) = self
                            .prefs
                            .ai_models
                            .providers
                            .iter_mut()
                            .find(|p| p.id == id)
                        {
                            // Keep any model the user typed that the provider did not list.
                            let typed: Vec<String> = p
                                .models
                                .iter()
                                .filter(|m| !ids.contains(m))
                                .take(8)
                                .cloned()
                                .collect();
                            ids.extend(typed);
                            ids.truncate(MAX_STORED_MODELS);
                            p.models = ids;
                        }
                        let mut shared = self.ai_rt.lock();
                        shared.fetched.insert(id.clone(), models);
                        shared.status.insert(
                            id,
                            StatusLine {
                                ok: true,
                                text: if count == 0 {
                                    "The provider lists no models: type a model id".to_string()
                                } else {
                                    format!("{count} model(s) fetched")
                                },
                            },
                        );
                        drop(shared);
                        self.save_prefs();
                    }
                    Err(e) => {
                        self.ai_rt
                            .lock()
                            .status
                            .insert(id, StatusLine { ok: false, text: e });
                    }
                },
                AiEvent::ServerReady {
                    label,
                    url,
                    alias,
                    vision,
                } => {
                    self.register_local_account(&url, &alias);
                    let mut also = Vec::new();
                    if self.prefs.ai_models.default_language.is_none() {
                        self.set_default_language_model(LOCAL_ACCOUNT_ID, &alias);
                        also.push("assistant chat");
                    }
                    if vision && self.prefs.ai_models.default_vision.is_none() {
                        self.prefs.ai_models.default_vision = Some(ModelRef {
                            provider: LOCAL_ACCOUNT_ID.to_string(),
                            model: alias.clone(),
                        });
                        also.push("vision");
                    }
                    self.save_prefs();
                    self.status_toast_filter = None;
                    self.status_toast = Some(if also.is_empty() {
                        format!("{label} is running")
                    } else {
                        format!("{label} is running and now serves {}", also.join(" and "))
                    });
                }
                AiEvent::RefreshDisk => self.refresh_ai_disk(),
                AiEvent::ModelsDirChecked(result) => match result {
                    Ok(_) if self.wd3_running() || self.siglip2_running() => {
                        self.quick_toast(
                            "Finish or cancel local model setup before changing the models folder",
                        );
                    }
                    Ok(dir) => {
                        self.prefs.ai_models.local.models_dir = dir.to_string_lossy().into_owned();
                        self.refresh_wd3();
                        self.refresh_siglip2();
                        self.save_prefs();
                        self.refresh_ai_disk();
                    }
                    Err(e) => {
                        self.status_toast_filter = None;
                        self.status_toast = Some(e);
                    }
                },
                AiEvent::CustomModelChecked(result) => match result {
                    Ok(entry) => {
                        let custom = &mut self.prefs.ai_models.local.custom;
                        if let Some(existing) =
                            custom.iter_mut().find(|c| c.model_path == entry.model_path)
                        {
                            *existing = entry;
                            self.ai_ui.custom_error = None;
                        } else if custom.len() >= 32 {
                            self.ai_ui.custom_error =
                                Some("Remove a model before adding another".to_string());
                        } else {
                            custom.push(entry);
                            self.ai_ui.custom_error = None;
                            self.ai_ui.pending_model = None;
                            self.ai_ui.pending_mmproj = None;
                        }
                        self.save_prefs();
                    }
                    Err(e) => self.ai_ui.custom_error = Some(e),
                },
                AiEvent::Toast(text) => {
                    self.status_toast_filter = None;
                    self.status_toast = Some(text);
                }
            }
        }
        changed
    }

    /// Creates or updates the account for the managed server (its port changes every run).
    fn register_local_account(&mut self, url: &str, alias: &str) {
        let providers = &mut self.prefs.ai_models.providers;
        if let Some(p) = providers.iter_mut().find(|p| p.id == LOCAL_ACCOUNT_ID) {
            p.base_url = url.to_string();
            p.models = vec![alias.to_string()];
        } else {
            providers.push(AiProvider {
                id: LOCAL_ACCOUNT_ID.to_string(),
                name: "Local model (llama.cpp)".to_string(),
                base_url: url.to_string(),
                api_key_env: String::new(),
                models: vec![alias.to_string()],
                kind: "llamacpp".to_string(),
                key_hint: String::new(),
            });
        }
        // A task pointing at an older run of the server follows the new port automatically
        // (it points at the account id, not the URL). The assistant's own endpoint setting must
        // too, when this account is its pick.
        if self
            .prefs
            .ai_models
            .default_language
            .as_ref()
            .is_some_and(|r| r.provider == LOCAL_ACCOUNT_ID)
        {
            self.prefs.llm_endpoint_url = url.to_string();
        }
    }

    /// Records `(provider, model)` as the pick for `task`.
    pub fn set_ai_task_model(&mut self, task: AiTask, provider_id: &str, model: &str) {
        let model = model.trim();
        if model.is_empty() || self.ai_provider(provider_id).is_none() {
            return;
        }
        match task {
            AiTask::Chat => self.set_default_language_model(provider_id, model),
            AiTask::Vision => {
                self.prefs.ai_models.default_vision = Some(ModelRef {
                    provider: provider_id.to_string(),
                    model: model.to_string(),
                });
                self.save_prefs();
            }
            AiTask::Embeddings => {
                self.prefs.ai_models.default_embeddings = Some(ModelRef {
                    provider: provider_id.to_string(),
                    model: model.to_string(),
                });
                self.save_prefs();
            }
        }
        self.ai_ui.task_open = None;
        self.ai_ui.task_filter = TextEdit::default();
    }

    pub fn clear_ai_task_model(&mut self, task: AiTask) {
        match task {
            AiTask::Chat => self.prefs.ai_models.default_language = None,
            AiTask::Vision => self.prefs.ai_models.default_vision = None,
            AiTask::Embeddings => self.prefs.ai_models.default_embeddings = None,
        }
        self.save_prefs();
    }

    /// Opens (or closes) the model picker of `task`.
    pub fn toggle_ai_task_picker(&mut self, task: AiTask) {
        if self.ai_ui.task_open == Some(task) {
            self.ai_ui.task_open = None;
            return;
        }
        self.ai_ui.task_open = Some(task);
        self.ai_ui.task_filter = TextEdit::default();
        self.ai_ui.task_provider = self
            .ai_task_pick(task)
            .map(|r| r.provider.clone())
            .or_else(|| self.ai_task_providers(task).first().map(|p| p.id.clone()));
    }
}

// ── Local models ─────────────────────────────────────────────────────────────────────────

/// What the server worker needs, gathered on the UI thread without touching the disk.
struct ServerInputs {
    selection: LocalSelection,
    own_server: String,
    runtimes: Option<PathBuf>,
    plan_dir: Option<String>,
    models_dir: Option<PathBuf>,
    custom: Option<CustomLocalModel>,
    ctx_size: u32,
    log: PathBuf,
    pid_file: PathBuf,
}

struct ReadyServer {
    server: LlamaServer,
    vision: bool,
}

/// Finds the runtime and the model files, starts `llama-server` and waits for the model to load.
/// Registers the server's handle as soon as it exists so Stop works during the load, and gives up
/// quietly when a newer Run or Stop has made this attempt stale. A port that another process took
/// between choosing it and the server binding it is retried once on a new port.
fn run_server_job(
    inputs: &ServerInputs,
    rt: &AiRuntime,
    generation: u64,
) -> Result<ReadyServer, String> {
    let server = find_runtime_server(
        &inputs.own_server,
        inputs.runtimes.as_deref(),
        inputs.plan_dir.as_deref(),
    )
    .ok_or_else(|| {
        "Install the llama.cpp runtime first (or point at your own llama-server)".to_string()
    })?;
    let (model_path, mmproj) = match &inputs.selection {
        LocalSelection::Catalog(id) => {
            let m = catalog_find(id).ok_or("unknown model")?;
            let dir = inputs
                .models_dir
                .as_deref()
                .ok_or("Choose a models folder first")?;
            if !m.is_installed(dir) {
                return Err(format!("Download {} first", m.name));
            }
            (m.model_path(dir), m.mmproj_path(dir))
        }
        LocalSelection::Custom(_) => {
            let c = inputs
                .custom
                .as_ref()
                .ok_or("that model file is no longer in the list")?;
            let mmproj = (!c.mmproj_path.is_empty()).then(|| PathBuf::from(&c.mmproj_path));
            let files = validate_local_model(Path::new(&c.model_path), mmproj.as_deref())
                .map_err(|e| format!("{}: {e}", c.name))?;
            (files.model, files.mmproj)
        }
    };
    let vision = mmproj.is_some();
    for attempt in 0..2 {
        if rt.lock().server_gen != generation {
            return Err("superseded".to_string());
        }
        let port =
            pick_free_port().map_err(|e| format!("No free port for the local server: {e}"))?;
        let mut cfg = ServerConfig::new(server.clone(), model_path.clone(), mmproj.clone(), port);
        cfg.ctx_size = inputs.ctx_size;
        if !alias_ok(&cfg.alias) {
            cfg.alias = "local-model".to_string();
        }
        let started = LlamaServer::start(&cfg, &inputs.log, Some(&inputs.pid_file))
            .map_err(|e| e.to_string())?;
        {
            let mut shared = rt.lock();
            if shared.server_gen != generation {
                drop(shared);
                started.stop();
                return Err("superseded".to_string());
            }
            shared.server_handle = Some(started.handle());
        }
        match started.wait_ready(Duration::from_secs(900)) {
            Ok(()) => {
                return Ok(ReadyServer {
                    server: started,
                    vision,
                });
            }
            Err(e) => {
                let text = e.to_string();
                if attempt == 0 && is_port_conflict(&text) && !started.handle().is_stopped() {
                    continue;
                }
                return Err(text);
            }
        }
    }
    Err("the local server could not start".to_string())
}

/// One file of a download job.
struct DlFile {
    url: String,
    dest: PathBuf,
    size: u64,
    sha256: String,
}

/// Bytes already present on disk across `files` (completed files plus valid `.part` files),
/// used as `start_bytes` on a worker so resuming from disk does not spike the transfer speed.
fn existing_download_bytes(files: &[DlFile]) -> u64 {
    let mut total = 0u64;
    for f in files {
        if std::fs::metadata(&f.dest).is_ok_and(|m| m.is_file() && m.len() == f.size) {
            total += f.size;
            continue;
        }
        let part = phoenix_ai::local_models::part_path(&f.dest);
        if let Ok(m) = std::fs::metadata(&part)
            && m.is_file()
            && m.len() <= f.size
        {
            total += m.len();
        }
    }
    total
}

/// Downloads `files` in order with one control, updating `entry` as each completes. Pure of UI
/// state so tests can run it against a loopback server.
fn download_files(
    files: &[DlFile],
    control: &DownloadControl,
    progress: &dyn Fn(usize, u64),
) -> Result<DownloadOutcome, String> {
    let mut done = 0u64;
    let mut last = None;
    for (index, f) in files.iter().enumerate() {
        progress(index + 1, done);
        match download_file(&f.url, &f.dest, f.size, &f.sha256, control)
            .map_err(|e| e.to_string())?
        {
            DownloadOutcome::Completed(path) => {
                done += f.size;
                last = Some(path);
            }
            other => return Ok(other),
        }
    }
    Ok(DownloadOutcome::Completed(last.unwrap_or_default()))
}

impl DesktopState {
    /// Checks and stores a new models folder. The path itself is checked here (no disk access);
    /// creating the folder and testing that it is writable happens on a worker, and the setting
    /// changes when that succeeds (a failure is a toast).
    pub fn set_ai_models_dir(&mut self, dir: &Path) -> Result<(), String> {
        if self.wd3_running() {
            return Err("Finish or cancel WD3 setup before changing the models folder".into());
        }
        let library = self.active_library_path();
        let library_dir = library.as_deref().and_then(|p| p.parent());
        let protected: Vec<PathBuf> = library_dir.into_iter().map(Path::to_path_buf).collect();
        let protected_refs: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
        check_models_dir_path(dir, &protected_refs).map_err(|e| e.to_string())?;
        let (rt, waker, dir) = (self.ai_rt.clone(), self.waker.clone(), dir.to_path_buf());
        self.spawn_ai_job("models-dir", move || {
            let result = validate_models_dir(&dir, &protected_refs_owned(&protected))
                .map_err(|e| e.to_string());
            Self::push_ai_event(&rt, &waker, AiEvent::ModelsDirChecked(result));
        });
        self.drain_ai_events();
        Ok(())
    }

    pub fn reset_ai_models_dir(&mut self) {
        if self.wd3_running() || self.siglip2_running() {
            self.status_toast =
                Some("Finish or cancel local model setup before changing the models folder".into());
            return;
        }
        self.prefs.ai_models.local.models_dir.clear();
        self.refresh_wd3();
        self.refresh_siglip2();
        self.save_prefs();
        self.refresh_ai_disk();
    }

    pub fn set_ai_backend(&mut self, backend: Backend) {
        self.prefs.ai_models.local.backend = backend.key().to_string();
        self.save_prefs();
        self.refresh_ai_disk();
    }

    /// Starts (or resumes) the download of a catalogue model.
    pub fn start_ai_download(&mut self, model_id: &str) {
        let Some(model) = catalog_find(model_id) else {
            return;
        };
        let Some(dir) = self.ai_models_dir() else {
            self.status_toast = Some("Choose a models folder first".to_string());
            return;
        };
        let (rt, waker) = (self.ai_rt.clone(), self.waker.clone());
        let entry = {
            let mut shared = rt.lock();
            if shared
                .downloads
                .get(model.id)
                .is_some_and(|e| e.phase == DlPhase::Running)
            {
                return;
            }
            if shared.pending_discard_download.as_deref() == Some(model.id) {
                shared.pending_discard_download = None;
            }
            if shared.pending_delete_model.as_deref() == Some(model.id) {
                shared.pending_delete_model = None;
            }
            let mut entry = shared
                .downloads
                .remove(model.id)
                .map(|mut e| {
                    let already = e.downloaded();
                    e.control.reset();
                    e.phase = DlPhase::Running;
                    e.started_at = Some(Instant::now());
                    e.start_bytes = already;
                    e
                })
                .unwrap_or_else(|| DownloadEntry::new(model.files().len(), model.download_bytes()));
            entry.phase = DlPhase::Running;
            shared.downloads.insert(model.id.to_string(), entry.clone());
            entry
        };
        let files: Vec<DlFile> = model
            .files()
            .iter()
            .map(|f| DlFile {
                url: model.url(f),
                dest: model.dir_in(&dir).join(f.filename),
                size: f.size,
                sha256: f.sha256.to_string(),
            })
            .collect();
        let name = model.name;
        let id = model.id.to_string();
        let control = entry.control.clone();
        let finished = Arc::new(AtomicBool::new(false));
        self.spawn_ticker(&finished);
        self.spawn_ai_job("download", move || {
            let existing = existing_download_bytes(&files);
            if let Some(e) = rt.lock().downloads.get_mut(&id) {
                e.start_bytes = existing;
                e.started_at = Some(Instant::now());
            }
            let progress = |index: usize, done: u64| {
                if let Some(e) = rt.lock().downloads.get_mut(&id) {
                    e.file_index = index;
                    e.bytes_done = done;
                }
            };
            let outcome = download_files(&files, &control, &progress);
            finished.store(true, Ordering::Relaxed);
            let mut shared = rt.lock();
            let toast = match outcome {
                Ok(DownloadOutcome::Completed(_)) => {
                    shared.downloads.remove(&id);
                    Some(format!("{name} downloaded and verified"))
                }
                Ok(DownloadOutcome::Paused) => {
                    if let Some(e) = shared.downloads.get_mut(&id) {
                        e.phase = DlPhase::Paused;
                    }
                    None
                }
                Ok(DownloadOutcome::Cancelled) => {
                    shared.downloads.remove(&id);
                    None
                }
                Err(e) => {
                    if let Some(entry) = shared.downloads.get_mut(&id) {
                        entry.phase = DlPhase::Failed(e);
                    }
                    None
                }
            };
            if let Some(text) = toast {
                shared.events.push_back(AiEvent::Toast(text));
                shared.events.push_back(AiEvent::RefreshDisk);
            }
            drop(shared);
            wake(&waker);
        });
        self.drain_ai_events();
    }

    /// Wakes the UI a few times a second until `finished`, so progress bars move.
    fn spawn_ticker(&self, finished: &Arc<AtomicBool>) {
        let Some(waker) = self.waker.clone() else {
            return;
        };
        let finished = Arc::clone(finished);
        let _ = std::thread::Builder::new()
            .name("suzaku-ai-tick".into())
            .spawn(move || {
                while !finished.load(Ordering::Relaxed) {
                    waker();
                    std::thread::sleep(Duration::from_millis(300));
                }
                waker();
            });
    }

    pub fn pause_ai_download(&mut self, model_id: &str) {
        if let Some(e) = self.ai_rt.lock().downloads.get(model_id) {
            e.control.pause();
        }
    }

    pub fn request_discard_ai_download(&mut self, model_id: &str) {
        self.clear_ai_confirmations();
        let mut shared = self.ai_rt.lock();
        shared.pending_discard_download = Some(model_id.to_string());
    }

    pub fn cancel_discard_ai_download(&mut self) {
        self.ai_rt.lock().pending_discard_download = None;
    }

    /// Cancels a running or paused download and removes its partial file.
    pub fn cancel_ai_download(&mut self, model_id: &str) {
        let removed = {
            let mut shared = self.ai_rt.lock();
            if shared.pending_discard_download.as_deref() == Some(model_id) {
                shared.pending_discard_download = None;
            }
            match shared.downloads.get(model_id) {
                Some(e) if e.phase == DlPhase::Running => {
                    // The worker deletes the part file and drops the entry when it sees this.
                    e.control.cancel();
                    None
                }
                Some(_) => shared.downloads.remove(model_id),
                None => None,
            }
        };
        if removed.is_some()
            && let (Some(model), Some(dir)) = (catalog_find(model_id), self.ai_models_dir())
        {
            for f in model.files() {
                let dest = model.dir_in(&dir).join(f.filename);
                let _ = std::fs::remove_file(phoenix_ai::local_models::part_path(&dest));
            }
            let _ = std::fs::remove_dir(model.dir_in(&dir));
        }
    }

    pub fn request_delete_ai_model(&mut self, model_id: &str) {
        self.clear_ai_confirmations();
        let mut shared = self.ai_rt.lock();
        shared.pending_delete_model = Some(model_id.to_string());
    }

    pub fn cancel_delete_ai_model(&mut self) {
        self.ai_rt.lock().pending_delete_model = None;
    }

    pub fn delete_ai_model(&mut self, model_id: &str) {
        {
            let mut shared = self.ai_rt.lock();
            if shared.pending_delete_model.as_deref() == Some(model_id) {
                shared.pending_delete_model = None;
            }
        }
        let (Some(model), Some(dir)) = (catalog_find(model_id), self.ai_models_dir()) else {
            return;
        };
        if self.ai_running_selection() == Some(LocalSelection::Catalog(model_id.to_string())) {
            self.stop_ai_server();
        }
        if let Err(e) = remove_catalog_model(model, &dir) {
            self.status_toast = Some(format!("Could not delete {}: {e}", model.name));
        }
        self.refresh_ai_disk();
    }

    /// Downloads and unpacks the managed llama.cpp runtime for this machine.
    pub fn install_ai_runtime(&mut self) {
        let (Some(plan), Some(dir)) = (self.ai_runtime_plan(), self.ai_runtimes_dir()) else {
            self.status_toast =
                Some("There is no prebuilt llama.cpp for this computer".to_string());
            return;
        };
        let (rt, waker) = (self.ai_rt.clone(), self.waker.clone());
        let entry = {
            let mut shared = rt.lock();
            if shared
                .runtime
                .as_ref()
                .is_some_and(|e| e.phase == DlPhase::Running)
            {
                return;
            }
            shared.runtime_error = None;
            let entry = shared
                .runtime
                .take()
                .inspect(|e| e.control.reset())
                .unwrap_or_else(|| DownloadEntry::new(plan.archives.len(), plan.download_bytes()));
            shared.runtime = Some(DownloadEntry {
                phase: DlPhase::Running,
                ..entry.clone()
            });
            entry
        };
        let control = entry.control.clone();
        let finished = Arc::new(AtomicBool::new(false));
        self.spawn_ticker(&finished);
        self.spawn_ai_job("runtime", move || {
            let outcome = install_runtime(&plan, &dir, &control);
            finished.store(true, Ordering::Relaxed);
            let mut shared = rt.lock();
            match outcome {
                Ok(InstallOutcome::Installed(server)) => {
                    shared.runtime = None;
                    shared.events.push_back(AiEvent::RefreshDisk);
                    let check = check_server_binary(&server);
                    match check {
                        Ok(version) => shared
                            .events
                            .push_back(AiEvent::Toast(format!("llama.cpp installed ({version})"))),
                        Err(e) => shared.runtime_error = Some(e.to_string()),
                    }
                }
                Ok(InstallOutcome::Paused) => {
                    if let Some(e) = shared.runtime.as_mut() {
                        e.phase = DlPhase::Paused;
                    }
                }
                Ok(InstallOutcome::Cancelled) => shared.runtime = None,
                Err(e) => {
                    shared.runtime = None;
                    shared.runtime_error = Some(e.to_string());
                }
            }
            drop(shared);
            wake(&waker);
        });
        self.drain_ai_events();
    }

    pub fn pause_ai_runtime(&mut self) {
        if let Some(e) = self.ai_rt.lock().runtime.as_ref() {
            e.control.pause();
        }
    }

    pub fn cancel_ai_runtime(&mut self) {
        let mut shared = self.ai_rt.lock();
        match shared.runtime.as_ref() {
            Some(e) if e.phase == DlPhase::Running => e.control.cancel(),
            Some(_) => shared.runtime = None,
            None => {}
        }
    }

    /// What the managed server is running now, if anything.
    pub fn ai_running_selection(&self) -> Option<LocalSelection> {
        match &self.ai_rt.lock().server_phase {
            ServerPhase::Running { label, .. } | ServerPhase::Starting(label) => {
                self.selection_for_label(label)
            }
            _ => None,
        }
    }

    fn selection_for_label(&self, label: &str) -> Option<LocalSelection> {
        if let Some(m) = CATALOG.iter().find(|m| m.name == label) {
            return Some(LocalSelection::Catalog(m.id.to_string()));
        }
        self.prefs
            .ai_models
            .local
            .custom
            .iter()
            .position(|c| c.name == label)
            .map(LocalSelection::Custom)
    }

    /// Starts the managed server on `selection` (a downloaded catalogue model or a file the
    /// user added). Any server that is running or still loading is stopped first, so a second Run
    /// never loads two models at once and the model picked last is the one that ends up running.
    /// Everything that touches the disk (finding the runtime, checking the files, loading the
    /// model) happens on the worker; the account and the task picks update when it answers.
    pub fn run_ai_local_model(&mut self, selection: LocalSelection) {
        let label = match &selection {
            LocalSelection::Catalog(id) => match catalog_find(id) {
                Some(m) => m.name.to_string(),
                None => return,
            },
            LocalSelection::Custom(i) => match self.prefs.ai_models.local.custom.get(*i) {
                Some(c) => c.name.clone(),
                None => return,
            },
        };
        let Some(root) = self
            .ai_ui
            .data_root
            .clone()
            .or_else(|| self.ai_models_dir())
        else {
            self.status_toast = Some("Choose a models folder before starting a local model".into());
            return;
        };
        let inputs = ServerInputs {
            selection: selection.clone(),
            own_server: self.prefs.ai_models.local.server_path.trim().to_string(),
            runtimes: self.ai_runtimes_dir(),
            plan_dir: self.ai_runtime_plan().map(|p| p.dir_name()),
            models_dir: self.ai_models_dir(),
            custom: match &selection {
                LocalSelection::Custom(i) => self.prefs.ai_models.local.custom.get(*i).cloned(),
                LocalSelection::Catalog(_) => None,
            },
            ctx_size: self.prefs.ai_models.local.ctx_size.clamp(1024, 262_144),
            log: root.join("logs").join("llama-server.log"),
            pid_file: root.join(SERVER_PID_FILE),
        };
        let (rt, waker) = (self.ai_rt.clone(), self.waker.clone());
        let (generation, superseded, previous) = {
            let mut shared = rt.lock();
            shared.server_gen += 1;
            shared.server_phase = ServerPhase::Starting(label.clone());
            (
                shared.server_gen,
                shared.server_handle.take(),
                shared.server.take(),
            )
        };
        if let Some(h) = superseded {
            h.stop();
        }
        drop(previous); // Drop kills the process.
        self.spawn_ai_job("server", move || {
            let outcome = run_server_job(&inputs, &rt, generation);
            let mut shared = rt.lock();
            if shared.server_gen != generation {
                // Stopped or replaced while loading: that click already set the phase.
                return;
            }
            match outcome {
                Ok(ReadyServer { server, vision }) => {
                    let url = server.base_url();
                    let alias = server.alias().to_string();
                    shared.server = Some(server);
                    shared.server_phase = ServerPhase::Running {
                        label: label.clone(),
                        url: url.clone(),
                    };
                    shared.events.push_back(AiEvent::ServerReady {
                        label,
                        url,
                        alias,
                        vision,
                    });
                }
                Err(e) => {
                    shared.server_handle = None;
                    shared.server_phase = ServerPhase::Failed(e);
                }
            }
            drop(shared);
            wake(&waker);
        });
        self.drain_ai_events();
    }

    /// Stops the managed server, including one that is still loading its model.
    pub fn stop_ai_server(&mut self) {
        let (handle, server) = {
            let mut shared = self.ai_rt.lock();
            shared.server_gen += 1; // a worker still loading must not publish its server
            shared.server_phase = ServerPhase::Idle;
            (shared.server_handle.take(), shared.server.take())
        };
        if let Some(h) = handle {
            h.stop();
        }
        drop(server); // Drop kills the process.
    }

    /// Adds a model file the user pointed at (and its optional projector). Both files' headers are
    /// read on a worker; the model joins the list (or `ai_ui.custom_error` says why not) when the
    /// check finishes.
    pub fn add_custom_ai_model(&mut self, model: &Path, mmproj: Option<&Path>) {
        let (rt, waker) = (self.ai_rt.clone(), self.waker.clone());
        let (model, mmproj) = (model.to_path_buf(), mmproj.map(Path::to_path_buf));
        self.spawn_ai_job("model-file", move || {
            let result = validate_local_model(&model, mmproj.as_deref())
                .map_err(|e| e.to_string())
                .map(|files| {
                    let name = files
                        .name
                        .clone()
                        .filter(|n| !n.trim().is_empty())
                        .or_else(|| model.file_stem().map(|s| s.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| "Local model".to_string());
                    CustomLocalModel {
                        name,
                        model_path: files.model.to_string_lossy().into_owned(),
                        mmproj_path: files
                            .mmproj
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    }
                });
            Self::push_ai_event(&rt, &waker, AiEvent::CustomModelChecked(result));
        });
        self.drain_ai_events();
    }

    pub fn remove_custom_ai_model(&mut self, index: usize) {
        self.ai_ui
            .pending_delete
            .take_if(|p| matches!(p, AiPendingDelete::CustomModel(_)));
        if self.ai_running_selection() == Some(LocalSelection::Custom(index)) {
            self.stop_ai_server();
        }
        let custom = &mut self.prefs.ai_models.local.custom;
        if index < custom.len() {
            custom.remove(index);
            self.save_prefs();
        }
    }

    /// "Detect running servers": probes Ollama, LM Studio, llama.cpp and vLLM on their default
    /// local addresses. Click-only, never automatic.
    pub fn detect_ai_servers(&mut self) {
        let (rt, waker) = (self.ai_rt.clone(), self.waker.clone());
        {
            let mut shared = rt.lock();
            if shared.detecting {
                return;
            }
            shared.detecting = true;
        }
        self.spawn_ai_job("detect", move || {
            let found = detect_local_servers();
            let mut shared = rt.lock();
            shared.detecting = false;
            shared.detected = Some(found);
            drop(shared);
            wake(&waker);
        });
    }

    /// Adds a detected server as a provider account (no key: local servers need none).
    pub fn add_detected_ai_server(&mut self, provider_kind: &str) {
        let found = self
            .ai_rt
            .lock()
            .detected
            .as_ref()
            .and_then(|d| d.iter().find(|s| s.provider_id == provider_kind).cloned());
        let Some(found) = found else { return };
        if self
            .prefs
            .ai_models
            .providers
            .iter()
            .any(|p| p.kind == found.provider_id && p.base_url == found.base_url)
        {
            self.status_toast = Some(format!("{} is already added", found.name));
            return;
        }
        let id = crate::ai_models::unique_provider_id(
            &self.prefs.ai_models.providers,
            found.provider_id,
        );
        let mut models: Vec<String> = found.models.iter().map(|m| m.id.clone()).collect();
        models.truncate(MAX_STORED_MODELS);
        self.prefs.ai_models.providers.push(AiProvider {
            id: id.clone(),
            name: found.name.to_string(),
            base_url: found.base_url.clone(),
            api_key_env: String::new(),
            models,
            kind: found.provider_id.to_string(),
            key_hint: String::new(),
        });
        self.ai_rt.lock().fetched.insert(id, found.models);
        self.save_prefs();
        self.status_toast = Some(format!("{} added", found.name));
    }
}

/// The `llama-server` to run: the user's own file, else the managed install. Touches the disk.
fn protected_refs_owned(paths: &[PathBuf]) -> Vec<&Path> {
    paths.iter().map(PathBuf::as_path).collect()
}

fn find_runtime_server(
    own: &str,
    runtimes: Option<&Path>,
    plan_dir: Option<&str>,
) -> Option<PathBuf> {
    if !own.is_empty() {
        let p = PathBuf::from(own);
        return p.is_file().then_some(p);
    }
    find_server(&runtimes?.join(plan_dir?))
}

/// A server alias is a plain model name: it becomes a command-line value and a model id.
fn alias_ok(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 120
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
}

/// A one-line description of a catalogue model for the list.
pub fn catalog_summary(m: &CatalogModel) -> String {
    format!(
        "{} · {} · {} download · about {:.0} GB of video memory (estimate) · {}",
        m.params,
        m.quant,
        human_bytes(m.download_bytes()),
        m.estimated_vram_gb(),
        m.licence
    )
}

pub fn human_bytes(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server tests stop servers process-wide: they take turns.
    #[cfg(unix)]
    static SERVER_TESTS: Mutex<()> = Mutex::new(());
    use crate::ai_keys::MemoryKeyStore;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const KEY: &str = "sk-test-NOT-A-REAL-KEY-1234";

    fn provider(id: &str, kind: &str, base_url: &str, models: &[&str]) -> AiProvider {
        AiProvider {
            id: id.into(),
            name: id.into(),
            base_url: base_url.into(),
            api_key_env: String::new(),
            models: models.iter().map(|m| m.to_string()).collect(),
            kind: kind.into(),
            key_hint: String::new(),
        }
    }

    /// Serves canned `(status, body)` replies to successive connections and records requests.
    fn serve(replies: Vec<(u16, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let join = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut buf = vec![0u8; 16384];
                let mut n = 0;
                loop {
                    let k = stream.read(&mut buf[n..]).unwrap_or(0);
                    n += k;
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if k == 0 || text.contains("\r\n\r\n") {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
            seen
        });
        (format!("http://{addr}/v1"), join)
    }

    fn state_with(p: AiProvider) -> DesktopState {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(p);
        s
    }

    // ── keys ──

    #[test]
    fn a_saved_key_goes_to_the_keychain_and_only_its_hint_reaches_the_settings() {
        let mut s = state_with(provider(
            "openai",
            "openai",
            "https://api.openai.com/v1",
            &[],
        ));
        s.save_ai_key("openai", KEY.to_string());
        let p = s.ai_provider("openai").unwrap();
        assert_eq!(p.key_hint, "…1234");
        let account = key_account("openai", &p.base_url);
        assert_eq!(
            s.ai_ui.key_store.get(&account).unwrap().as_deref(),
            Some(KEY)
        );
        let saved = serde_json::to_string(&s.prefs.ai_models).unwrap();
        assert!(
            !saved.contains(KEY) && !saved.contains("NOT-A-REAL"),
            "the key must not be in the settings: {saved}"
        );
        let exported = crate::ai_models::export_config(&s.prefs.ai_models);
        assert!(
            !exported.contains(KEY) && !exported.contains("1234"),
            "nor in an export: {exported}"
        );
        s.delete_ai_key("openai");
        assert_eq!(s.ai_provider("openai").unwrap().key_hint, "");
        assert_eq!(s.ai_ui.key_store.get(&account).unwrap(), None);
    }

    #[test]
    fn with_no_keychain_the_key_is_refused_not_written_to_a_file() {
        let store = Arc::new(MemoryKeyStore::default());
        store.unavailable.store(true, Ordering::Relaxed);
        let mut s = state_with(provider(
            "openai",
            "openai",
            "https://api.openai.com/v1",
            &[],
        ));
        s.ai_ui.key_store = store;
        s.save_ai_key("openai", KEY.to_string());
        assert_eq!(
            s.ai_provider("openai").unwrap().key_hint,
            "",
            "no hint for a key that was not saved"
        );
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("not saved") && toast.contains("environment variable"),
            "{toast}"
        );
        assert!(!toast.contains(KEY));
    }

    // ── test connection / fetch models ──

    #[test]
    fn test_connection_sends_the_saved_key_and_reports_in_words() {
        let (base, server) = serve(vec![(
            200,
            r#"{"data":[{"id":"gpt-4o-mini"},{"id":"text-embedding-3-small"}]}"#.into(),
        )]);
        let mut s = state_with(provider("acme", "custom", &base, &[]));
        s.ai_ui
            .key_store
            .set(&key_account("acme", &base), KEY)
            .unwrap();
        s.test_ai_provider("acme");
        let requests = server.join().unwrap();
        assert!(
            requests[0].to_ascii_lowercase().contains(&format!(
                "authorization: bearer {}",
                KEY.to_ascii_lowercase()
            )),
            "{}",
            requests[0]
        );
        let shared = s.ai_rt.lock();
        let status = shared.status.get("acme").unwrap();
        assert!(status.ok && status.text.contains("2 model"), "{status:?}");
        assert!(!status.text.contains(KEY));
        assert!(shared.busy.is_empty());
    }

    #[test]
    fn a_wrong_key_is_reported_without_echoing_it() {
        let (base, server) = serve(vec![(
            401,
            format!(r#"{{"error":{{"message":"bad key {KEY}"}}}}"#),
        )]);
        let mut s = state_with(provider("acme", "custom", &base, &[]));
        s.ai_ui
            .key_store
            .set(&key_account("acme", &base), KEY)
            .unwrap();
        s.test_ai_provider("acme");
        server.join().unwrap();
        let shared = s.ai_rt.lock();
        let status = shared.status.get("acme").unwrap();
        assert!(!status.ok && !status.text.contains(KEY), "{status:?}");
    }

    #[test]
    fn an_unreachable_host_says_so_in_words() {
        let mut s = state_with(provider("acme", "custom", "http://127.0.0.1:9/v1", &[]));
        s.test_ai_provider("acme");
        let status = s.ai_rt.lock().status.get("acme").cloned().unwrap();
        assert!(
            !status.ok && status.text.contains("could not connect"),
            "{status:?}"
        );
    }

    #[test]
    fn fetched_models_are_kept_with_the_account_and_filtered_per_task() {
        let list = r#"{"data":[{"id":"gpt-4o-mini"},{"id":"text-embedding-3-small"},{"id":"whisper-1"},{"id":"llama-3.3-70b"}]}"#;
        let (base, server) = serve(vec![(200, list.into())]);
        let mut s = state_with(provider("acme", "custom", &base, &["my-typed-model"]));
        s.fetch_ai_models("acme");
        server.join().unwrap();
        let p = s.ai_provider("acme").unwrap();
        assert!(
            p.models.contains(&"gpt-4o-mini".to_string())
                && p.models.contains(&"my-typed-model".to_string()),
            "{:?}",
            p.models
        );
        let ids = |task| -> Vec<String> {
            s.ai_task_models("acme", task)
                .into_iter()
                .map(|m| m.id)
                .collect()
        };
        assert_eq!(ids(AiTask::Embeddings), ["text-embedding-3-small"]);
        let chat = ids(AiTask::Chat);
        assert!(
            chat.contains(&"gpt-4o-mini".to_string())
                && !chat.contains(&"whisper-1".to_string())
                && !chat.contains(&"text-embedding-3-small".to_string()),
            "{chat:?}"
        );
        assert!(ids(AiTask::Vision).contains(&"gpt-4o-mini".to_string()));
        assert!(!ids(AiTask::Vision).contains(&"text-embedding-3-small".to_string()));
    }

    #[test]
    fn a_failed_fetch_keeps_the_stored_models_and_reports_the_error() {
        let (base, server) = serve(vec![(500, "{}".into())]);
        let mut s = state_with(provider("acme", "custom", &base, &["keep-me"]));
        s.fetch_ai_models("acme");
        server.join().unwrap();
        assert_eq!(s.ai_provider("acme").unwrap().models, ["keep-me"]);
        assert!(!s.ai_rt.lock().status.get("acme").unwrap().ok);
    }

    // ── tasks ──

    #[test]
    fn task_providers_are_filtered_by_what_their_api_can_do() {
        let mut s = DesktopState::default();
        for (id, kind) in [
            ("a", "anthropic"),
            ("o", "openai"),
            ("d", "deepseek"),
            ("p", "perplexity"),
        ] {
            s.prefs
                .ai_models
                .providers
                .push(provider(id, kind, "https://x.test/v1", &[]));
        }
        let ids = |task| -> Vec<&str> {
            s.ai_task_providers(task)
                .iter()
                .map(|p| p.id.as_str())
                .collect()
        };
        assert_eq!(ids(AiTask::Chat), ["a", "o", "d", "p"]);
        assert_eq!(
            ids(AiTask::Vision),
            ["a", "o"],
            "DeepSeek and Perplexity have no vision"
        );
        assert_eq!(
            ids(AiTask::Embeddings),
            ["o"],
            "only OpenAI here has embeddings"
        );
    }

    #[test]
    fn picking_a_task_model_records_it_and_chat_also_repoints_the_assistant() {
        let mut s = state_with(provider(
            "o",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o-mini"],
        ));
        s.set_ai_task_model(AiTask::Vision, "o", "gpt-4o-mini");
        s.set_ai_task_model(AiTask::Embeddings, "o", "text-embedding-3-small");
        s.set_ai_task_model(AiTask::Chat, "o", "gpt-4o-mini");
        assert_eq!(s.ai_task_pick(AiTask::Vision).unwrap().model, "gpt-4o-mini");
        assert_eq!(
            s.ai_task_pick(AiTask::Embeddings).unwrap().model,
            "text-embedding-3-small"
        );
        assert_eq!(s.prefs.llm_endpoint_url, "https://api.openai.com/v1");
        s.clear_ai_task_model(AiTask::Vision);
        assert!(s.ai_task_pick(AiTask::Vision).is_none());
        s.set_ai_task_model(AiTask::Chat, "nope", "m");
        s.set_ai_task_model(AiTask::Chat, "o", "  ");
        assert_eq!(
            s.ai_task_pick(AiTask::Chat).unwrap().model,
            "gpt-4o-mini",
            "bad picks change nothing"
        );
    }

    #[test]
    fn a_remote_vision_pick_is_flagged_from_its_host_and_a_local_one_is_not() {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(provider(
            "o",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o"],
        ));
        // An account named like a local preset but pointing at a remote host is still remote.
        s.prefs.ai_models.providers.push(provider(
            "ollama",
            "ollama",
            "https://gpu.example.test/v1",
            &["llava"],
        ));
        s.prefs.ai_models.providers.push(provider(
            "lm",
            "lmstudio",
            "http://127.0.0.1:1234/v1",
            &["qwen-vl"],
        ));
        assert_eq!(
            s.ai_vision_is_remote(),
            None,
            "nothing chosen: nothing leaves the machine"
        );
        s.set_ai_task_model(AiTask::Vision, "o", "gpt-4o");
        assert_eq!(s.ai_vision_is_remote().as_deref(), Some("api.openai.com"));
        s.set_ai_task_model(AiTask::Vision, "ollama", "llava");
        assert_eq!(s.ai_vision_is_remote().as_deref(), Some("gpu.example.test"));
        s.set_ai_task_model(AiTask::Vision, "lm", "qwen-vl");
        assert_eq!(s.ai_vision_is_remote(), None);
    }

    #[test]
    fn the_task_picker_opens_on_the_current_provider_and_toggles() {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(provider(
            "o",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o"],
        ));
        s.prefs.ai_models.providers.push(provider(
            "a",
            "anthropic",
            "https://api.anthropic.com/v1",
            &["claude"],
        ));
        s.toggle_ai_task_picker(AiTask::Vision);
        assert_eq!(
            (s.ai_ui.task_open, s.ai_ui.task_provider.as_deref()),
            (Some(AiTask::Vision), Some("o")),
            "the first account that can do the task"
        );
        s.toggle_ai_task_picker(AiTask::Vision);
        s.set_ai_task_model(AiTask::Vision, "a", "claude");
        s.toggle_ai_task_picker(AiTask::Vision);
        assert_eq!(
            s.ai_ui.task_provider.as_deref(),
            Some("a"),
            "opens on the account already chosen"
        );
        s.toggle_ai_task_picker(AiTask::Vision);
        assert_eq!(s.ai_ui.task_open, None);
    }

    // ── local models ──

    #[test]
    fn the_models_folder_is_checked_and_never_inside_the_active_library() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = DesktopState::default();
        assert!(
            s.ai_models_dir().is_none(),
            "no default in tests: the choice is explicit"
        );
        s.set_ai_models_dir(&tmp.path().join("models")).unwrap();
        assert_eq!(s.ai_models_dir().unwrap(), tmp.path().join("models"));
        assert!(
            s.set_ai_models_dir(&tmp.path().join("Photos.library/models"))
                .is_err()
        );
        assert!(s.set_ai_models_dir(Path::new("relative")).is_err());
        assert_eq!(
            s.ai_models_dir().unwrap(),
            tmp.path().join("models"),
            "a refused folder changes nothing"
        );
        s.reset_ai_models_dir();
        assert!(s.ai_models_dir().is_none());
    }

    #[test]
    fn a_download_job_reports_each_file_and_stops_on_pause() {
        // Two files served by a loopback server; the control is paused after the first.
        let a = vec![7u8; 200_000];
        let b = vec![9u8; 150_000];
        let tmp = tempfile::tempdir().unwrap();
        let serve_file = |body: Vec<u8>| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                }
            });
            format!("http://{addr}/f")
        };
        let files = vec![
            DlFile {
                url: serve_file(a.clone()),
                dest: tmp.path().join("m/a.gguf"),
                size: a.len() as u64,
                sha256: phoenix_ai::local_models::sha256_bytes(&a),
            },
            DlFile {
                url: serve_file(b.clone()),
                dest: tmp.path().join("m/b.gguf"),
                size: b.len() as u64,
                sha256: phoenix_ai::local_models::sha256_bytes(&b),
            },
        ];
        let control = DownloadControl::new();
        let seen = Mutex::new(Vec::new());
        let outcome = download_files(&files, &control, &|i, done| {
            seen.lock().unwrap().push((i, done))
        })
        .unwrap();
        assert!(matches!(outcome, DownloadOutcome::Completed(_)));
        assert_eq!(
            *seen.lock().unwrap(),
            [(1, 0), (2, 200_000)],
            "the second file starts after the first's bytes"
        );
        assert_eq!(std::fs::read(tmp.path().join("m/b.gguf")).unwrap(), b);
    }

    #[test]
    fn cancelling_a_paused_download_removes_its_entry_and_part_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = DesktopState::default();
        s.set_ai_models_dir(tmp.path()).unwrap();
        let model = catalog_find("qwen3-1.7b").unwrap();
        let dest = model.model_path(tmp.path());
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let part = phoenix_ai::local_models::part_path(&dest);
        std::fs::write(&part, b"partial").unwrap();
        let mut entry = DownloadEntry::new(1, model.download_bytes());
        entry.phase = DlPhase::Paused;
        s.ai_rt.lock().downloads.insert(model.id.to_string(), entry);
        s.cancel_ai_download(model.id);
        assert!(s.ai_rt.lock().downloads.is_empty());
        assert!(!part.exists() && !dest.parent().unwrap().exists());
    }

    #[test]
    fn a_progress_fraction_spans_all_files() {
        let mut e = DownloadEntry::new(2, 1000);
        e.bytes_done = 600;
        assert!((e.fraction() - 0.6).abs() < 1e-6);
        e.bytes_total = 0;
        assert_eq!(e.fraction(), 0.0);
    }

    #[test]
    fn model_files_are_validated_before_they_are_listed_and_listed_once() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("x.gguf");
        std::fs::write(&bad, b"not gguf").unwrap();
        let mut s = DesktopState::default();
        s.add_custom_ai_model(&bad, None);
        assert!(
            s.ai_ui.custom_error.as_deref().unwrap().contains("GGUF"),
            "{:?}",
            s.ai_ui.custom_error
        );
        assert!(s.prefs.ai_models.local.custom.is_empty());
        // A minimal valid GGUF header (arch only).
        let mut g = Vec::new();
        g.extend_from_slice(b"GGUF");
        g.extend_from_slice(&3u32.to_le_bytes());
        g.extend_from_slice(&0u64.to_le_bytes());
        g.extend_from_slice(&1u64.to_le_bytes());
        let t = "general.architecture";
        g.extend_from_slice(&(t.len() as u64).to_le_bytes());
        g.extend_from_slice(t.as_bytes());
        g.extend_from_slice(&8u32.to_le_bytes());
        g.extend_from_slice(&5u64.to_le_bytes());
        g.extend_from_slice(b"llama");
        let good = tmp.path().join("my-model.gguf");
        std::fs::write(&good, &g).unwrap();
        s.add_custom_ai_model(&good, None);
        s.add_custom_ai_model(&good, None);
        assert_eq!(s.ai_ui.custom_error, None);
        assert_eq!(s.prefs.ai_models.local.custom.len(), 1);
        assert_eq!(s.prefs.ai_models.local.custom[0].name, "my-model");
        s.remove_custom_ai_model(0);
        assert!(s.prefs.ai_models.local.custom.is_empty());
    }

    #[test]
    fn running_a_model_needs_the_runtime_and_the_files_first() {
        let mut s = DesktopState::default();
        s.run_ai_local_model(LocalSelection::Catalog("qwen3-8b".into()));
        assert!(s.status_toast.as_deref().unwrap().contains("models folder"));
        assert_eq!(s.ai_rt.lock().server_phase, ServerPhase::Idle);
        let root = tempfile::tempdir().unwrap();
        s.ai_ui.data_root = Some(root.path().into());
        s.run_ai_local_model(LocalSelection::Catalog("qwen3-8b".into()));
        assert!(
            matches!(&s.ai_rt.lock().server_phase, ServerPhase::Failed(e) if e.contains("Install the llama.cpp runtime"))
        );
    }

    #[test]
    fn a_ready_server_registers_an_account_and_fills_only_empty_tasks() {
        let mut s = DesktopState::default();
        s.ai_rt.lock().events.push_back(AiEvent::ServerReady {
            label: "Qwen3-VL 8B Instruct".into(),
            url: "http://127.0.0.1:40001/v1".into(),
            alias: "Qwen3VL-8B".into(),
            vision: true,
        });
        assert!(s.drain_ai_events());
        let p = s.ai_provider(LOCAL_ACCOUNT_ID).unwrap();
        assert_eq!(
            (p.kind.as_str(), p.base_url.as_str(), p.models.as_slice()),
            (
                "llamacpp",
                "http://127.0.0.1:40001/v1",
                ["Qwen3VL-8B".to_string()].as_slice()
            )
        );
        assert_eq!(
            s.ai_task_pick(AiTask::Chat).unwrap().provider,
            LOCAL_ACCOUNT_ID
        );
        assert_eq!(
            s.ai_task_pick(AiTask::Vision).unwrap().provider,
            LOCAL_ACCOUNT_ID
        );
        assert!(!provider_is_remote(p), "the managed server is this machine");
        // A second run on a new port moves the account and the assistant endpoint; picks stay.
        s.set_ai_task_model(AiTask::Vision, LOCAL_ACCOUNT_ID, "Qwen3VL-8B");
        s.ai_rt.lock().events.push_back(AiEvent::ServerReady {
            label: "Qwen3-VL 8B Instruct".into(),
            url: "http://127.0.0.1:40002/v1".into(),
            alias: "Qwen3VL-8B".into(),
            vision: true,
        });
        s.drain_ai_events();
        assert_eq!(
            s.ai_provider(LOCAL_ACCOUNT_ID).unwrap().base_url,
            "http://127.0.0.1:40002/v1"
        );
        assert_eq!(s.prefs.llm_endpoint_url, "http://127.0.0.1:40002/v1");
        assert_eq!(s.prefs.ai_models.providers.len(), 1);
    }

    #[test]
    fn a_remote_vision_pick_is_never_replaced_by_a_local_server_starting() {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(provider(
            "o",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o"],
        ));
        s.set_ai_task_model(AiTask::Vision, "o", "gpt-4o");
        s.ai_rt.lock().events.push_back(AiEvent::ServerReady {
            label: "x".into(),
            url: "http://127.0.0.1:1/v1".into(),
            alias: "m".into(),
            vision: true,
        });
        s.drain_ai_events();
        assert_eq!(s.ai_task_pick(AiTask::Vision).unwrap().provider, "o");
    }

    #[test]
    fn detected_servers_become_accounts_once() {
        let mut s = DesktopState::default();
        s.ai_rt.lock().detected = Some(vec![DetectedServer {
            provider_id: "ollama",
            name: "Ollama",
            base_url: "http://127.0.0.1:11434/v1".into(),
            models: vec![model_from_id("qwen3:8b"), model_from_id("llava:7b")],
        }]);
        s.add_detected_ai_server("ollama");
        s.add_detected_ai_server("ollama");
        assert_eq!(s.prefs.ai_models.providers.len(), 1);
        let p = &s.prefs.ai_models.providers[0];
        assert_eq!(
            (p.kind.as_str(), p.models.len(), p.api_key_env.as_str()),
            ("ollama", 2, "")
        );
    }

    #[test]
    fn detection_is_click_only_and_finds_nothing_on_a_quiet_machine_state() {
        let s = DesktopState::default();
        assert!(
            s.ai_rt.lock().detected.is_none(),
            "nothing probed until asked"
        );
        assert!(!s.ai_rt.lock().detecting);
    }

    #[test]
    fn server_aliases_are_plain_names() {
        assert!(alias_ok("Qwen3VL-8B-Instruct-Q4_K_M"));
        assert!(!alias_ok("a b"));
        assert!(!alias_ok("--flag"[..0].trim()), "empty");
        assert!(!alias_ok("x;rm"));
    }

    #[test]
    fn catalogue_summaries_state_that_vram_is_an_estimate() {
        let s = catalog_summary(catalog_find("qwen3-vl-8b").unwrap());
        assert!(
            s.contains("estimate") && s.contains("Apache-2.0") && s.contains("GB"),
            "{s}"
        );
        assert_eq!(human_bytes(1_500_000_000), "1.5 GB");
        assert_eq!(human_bytes(450_000_000), "450 MB");
    }

    // ── review round: server lifecycle, disk cache, off-thread checks ──

    #[cfg(unix)]
    fn gguf_file(dir: &Path, name: &str) -> PathBuf {
        let mut g = Vec::new();
        g.extend_from_slice(b"GGUF");
        g.extend_from_slice(&3u32.to_le_bytes());
        g.extend_from_slice(&0u64.to_le_bytes());
        g.extend_from_slice(&1u64.to_le_bytes());
        let key = "general.architecture";
        g.extend_from_slice(&(key.len() as u64).to_le_bytes());
        g.extend_from_slice(key.as_bytes());
        g.extend_from_slice(&8u32.to_le_bytes());
        g.extend_from_slice(&5u64.to_le_bytes());
        g.extend_from_slice(b"llama");
        let p = dir.join(name);
        std::fs::write(&p, g).unwrap();
        p
    }

    /// A state with a fake `llama-server` that never becomes healthy (a model that is still
    /// loading) and two model files, with a waker so jobs run on worker threads.
    #[cfg(unix)]
    fn loading_state(tmp: &Path) -> DesktopState {
        use std::os::unix::fs::PermissionsExt;
        let server = tmp.join("llama-server");
        std::fs::write(&server, "#!/bin/sh\nexec sleep 300\n").unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = DesktopState::default();
        s.ai_ui.data_root = Some(tmp.join("data"));
        s.prefs.ai_models.local.server_path = server.to_string_lossy().into_owned();
        s.waker = Some(Arc::new(|| {}));
        for name in ["one.gguf", "two.gguf"] {
            let f = gguf_file(tmp, name);
            s.prefs.ai_models.local.custom.push(CustomLocalModel {
                name: name.into(),
                model_path: f.to_string_lossy().into_owned(),
                mmproj_path: String::new(),
            });
        }
        s
    }

    #[cfg(unix)]
    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_during_a_model_load_sticks() {
        let _turn = SERVER_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let mut s = loading_state(tmp.path());
        s.run_ai_local_model(LocalSelection::Custom(0));
        assert!(matches!(
            s.ai_rt.lock().server_phase,
            ServerPhase::Starting(_)
        ));
        wait_until("the server process to exist", || {
            s.ai_rt.lock().server_handle.is_some()
        });
        let handle = s.ai_rt.lock().server_handle.clone().unwrap();
        s.stop_ai_server();
        assert_eq!(
            s.ai_rt.lock().server_phase,
            ServerPhase::Idle,
            "Stop is immediate"
        );
        wait_until("the loading process to be killed", || handle.is_stopped());
        // Give the worker time to notice and finish; it must not undo the Stop.
        std::thread::sleep(Duration::from_millis(800));
        let shared = s.ai_rt.lock();
        assert_eq!(
            shared.server_phase,
            ServerPhase::Idle,
            "the worker did not turn it back into Running or Failed"
        );
        assert!(
            shared.server.is_none()
                && shared
                    .events
                    .iter()
                    .all(|e| !matches!(e, AiEvent::ServerReady { .. }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_second_run_replaces_the_first_instead_of_loading_both() {
        let _turn = SERVER_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let mut s = loading_state(tmp.path());
        s.run_ai_local_model(LocalSelection::Custom(0));
        wait_until("the first server", || {
            s.ai_rt.lock().server_handle.is_some()
        });
        let first = s.ai_rt.lock().server_handle.clone().unwrap();
        s.run_ai_local_model(LocalSelection::Custom(1));
        assert!(
            first.is_stopped(),
            "the first load was stopped, not left to finish"
        );
        assert_eq!(
            s.ai_rt.lock().server_phase,
            ServerPhase::Starting("two.gguf".into()),
            "the model picked last is the one starting"
        );
        wait_until("the second server", || {
            s.ai_rt
                .lock()
                .server_handle
                .as_ref()
                .is_some_and(|h| !h.is_stopped())
        });
        s.stop_ai_server();
        let second_stopped = {
            let h = s.ai_rt.lock().server_handle.clone();
            h.is_none()
        };
        assert!(second_stopped);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(s.ai_rt.lock().server_phase, ServerPhase::Idle);
    }

    #[test]
    fn the_local_pages_disk_facts_come_from_a_refresh_not_from_rendering() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = DesktopState::default();
        s.ai_ui.data_root = Some(tmp.path().join("data"));
        assert!(!s.ai_disk_known(), "nothing is read until asked");
        assert!(!s.ai_model_installed("qwen3-1.7b") && s.ai_server_binary().is_none());
        let model = catalog_find("qwen3-1.7b").unwrap();
        let dir = s.ai_models_dir().unwrap();
        std::fs::create_dir_all(model.dir_in(&dir)).unwrap();
        let path = model.model_path(&dir);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(model.model.size)
            .unwrap();
        std::fs::write(
            phoenix_ai::local_models::verified_marker(&path),
            model.model.sha256,
        )
        .unwrap();
        // Still the cached answer: the disk changed but nothing refreshed.
        assert!(!s.ai_model_installed("qwen3-1.7b"));
        s.refresh_ai_disk(); // inline without a waker
        assert!(s.ai_disk_known() && s.ai_model_installed("qwen3-1.7b"));
        assert!(!s.ai_model_installed("qwen3-8b"));
        // Opening the Local page refreshes.
        std::fs::remove_dir_all(&dir).unwrap();
        s.set_ai_section(AiSection::Local);
        assert!(!s.ai_model_installed("qwen3-1.7b"));
        // A user's own llama-server is found through the same refresh.
        let own = tmp.path().join("my-llama-server");
        std::fs::write(&own, b"x").unwrap();
        s.prefs.ai_models.local.server_path = own.to_string_lossy().into_owned();
        s.refresh_ai_disk();
        assert_eq!(s.ai_server_binary().as_deref(), Some(own.as_path()));
    }

    #[test]
    fn the_models_folder_check_runs_on_a_worker_and_only_then_changes_the_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = DesktopState {
            waker: Some(Arc::new(|| {})),
            ..DesktopState::default()
        };
        let dir = tmp.path().join("models");
        s.set_ai_models_dir(&dir).unwrap();
        // Path checks are synchronous; creating the folder is the worker's.
        wait_for(|| {
            s.drain_ai_events();
            s.prefs.ai_models.local.models_dir == dir.to_string_lossy()
        });
        assert!(dir.is_dir());
        // A file where the folder should be is reported as a toast and changes nothing.
        let file = tmp.path().join("afile");
        std::fs::write(&file, b"x").unwrap();
        s.set_ai_models_dir(&file).unwrap();
        wait_for(|| {
            s.drain_ai_events();
            s.status_toast.is_some()
        });
        assert!(
            s.status_toast.as_deref().unwrap().contains("is a file"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.prefs.ai_models.local.models_dir, dir.to_string_lossy());
    }

    fn wait_for(mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_model_file_is_checked_on_a_worker_too() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = DesktopState {
            waker: Some(Arc::new(|| {})),
            ..DesktopState::default()
        };
        s.add_custom_ai_model(&gguf_file(tmp.path(), "w.gguf"), None);
        assert!(
            s.prefs.ai_models.local.custom.is_empty(),
            "nothing is applied on the calling thread"
        );
        wait_for(|| {
            s.drain_ai_events();
            !s.prefs.ai_models.local.custom.is_empty()
        });
        assert_eq!(s.prefs.ai_models.local.custom[0].name, "w");
    }

    #[test]
    fn delete_and_discard_confirmations_and_transfer_eta_account_for_resumed_bytes() {
        let mut s = DesktopState::default();
        s.request_delete_ai_model("qwen3-1.7b");
        assert_eq!(
            s.ai_rt.lock().pending_delete_model.as_deref(),
            Some("qwen3-1.7b")
        );
        assert!(s.ai_rt.lock().pending_discard_download.is_none());

        // Requesting discard clears pending delete and vice versa.
        s.request_discard_ai_download("qwen3-8b");
        assert_eq!(
            s.ai_rt.lock().pending_discard_download.as_deref(),
            Some("qwen3-8b")
        );
        assert!(s.ai_rt.lock().pending_delete_model.is_none());
        s.cancel_discard_ai_download();
        assert!(s.ai_rt.lock().pending_discard_download.is_none());

        // Resuming from 500 MB already on disk measures speed only on newly transferred bytes.
        let mut entry = DownloadEntry::new(1, 1_000_000_000);
        entry.start_bytes = 500_000_000;
        entry.bytes_done = 600_000_000;
        entry.started_at = Some(Instant::now() - Duration::from_secs(10));
        let rate = entry.rate_bps();
        assert!((8_000_000.0..=12_000_000.0).contains(&rate), "rate={rate}");
        let eta = entry.eta_secs().expect("eta");
        assert!((35..=50).contains(&eta), "eta={eta}");
    }

    #[test]
    fn inline_delete_confirmations_guard_provider_key_and_custom_model_removal() {
        let mut s = state_with(provider(
            "openai",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o", "text-embedding-3-small"],
        ));
        s.save_ai_key("openai", KEY.to_string());
        s.set_ai_task_model(AiTask::Chat, "openai", "gpt-4o");
        s.set_ai_task_model(AiTask::Vision, "openai", "gpt-4o");
        s.set_ai_task_model(AiTask::Embeddings, "openai", "text-embedding-3-small");
        let account = key_account("openai", "https://api.openai.com/v1");

        // 1. Saved key removal: request -> cancel leaves intact; request -> confirm deletes key.
        s.request_delete_ai_key("openai");
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::ProviderKey("openai".into()))
        );
        assert_eq!(
            s.ai_ui.key_store.get(&account).unwrap().as_deref(),
            Some(KEY),
            "requesting key deletion must not touch keychain yet"
        );
        s.cancel_pending_ai_delete();
        assert_eq!(s.ai_ui.pending_delete, None);
        assert_eq!(s.ai_provider("openai").unwrap().key_hint, "…1234");

        // Confirming with no pending request is a no-op.
        s.confirm_delete_ai_key("openai");
        assert_eq!(s.ai_provider("openai").unwrap().key_hint, "…1234");

        s.request_delete_ai_key("openai");
        s.confirm_delete_ai_key("openai");
        assert_eq!(s.ai_ui.pending_delete, None);
        assert_eq!(s.ai_provider("openai").unwrap().key_hint, "");
        assert_eq!(s.ai_ui.key_store.get(&account).unwrap(), None);

        // 2. Provider removal: re-save key, request -> cancel leaves intact; request -> confirm
        //    deletes provider, keychain entry, and all task assignments (including embeddings).
        s.save_ai_key("openai", KEY.to_string());
        s.request_remove_ai_provider("openai");
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::Provider("openai".into()))
        );
        assert!(s.ai_provider("openai").is_some());
        s.cancel_pending_ai_delete();
        assert!(s.ai_provider("openai").is_some());
        assert!(s.ai_task_pick(AiTask::Embeddings).is_some());

        s.request_remove_ai_provider("openai");
        s.confirm_remove_ai_provider("openai");
        assert_eq!(s.ai_ui.pending_delete, None);
        assert!(s.ai_provider("openai").is_none());
        assert!(s.ai_task_pick(AiTask::Chat).is_none());
        assert!(s.ai_task_pick(AiTask::Vision).is_none());
        assert!(s.ai_task_pick(AiTask::Embeddings).is_none());
        assert_eq!(s.ai_ui.key_store.get(&account).unwrap(), None);

        // 3. Custom local model removal: request -> cancel keeps entry; request -> confirm removes.
        s.prefs.ai_models.local.custom.push(CustomLocalModel {
            name: "Local GGUF".into(),
            model_path: "/tmp/local.gguf".into(),
            mmproj_path: String::new(),
        });
        s.request_remove_custom_ai_model(0);
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::CustomModel(0))
        );
        assert_eq!(s.prefs.ai_models.local.custom.len(), 1);
        s.cancel_pending_ai_delete();
        assert_eq!(s.prefs.ai_models.local.custom.len(), 1);

        s.request_remove_custom_ai_model(0);
        s.confirm_remove_custom_ai_model(0);
        assert_eq!(s.ai_ui.pending_delete, None);
        assert!(s.prefs.ai_models.local.custom.is_empty());
    }

    #[test]
    fn at_most_one_ai_delete_confirmation_is_active_and_navigation_or_edit_clears_it() {
        let mut s = state_with(provider(
            "openai",
            "openai",
            "https://api.openai.com/v1",
            &["gpt-4o"],
        ));
        s.save_ai_key("openai", KEY.to_string());
        s.prefs.ai_models.local.custom.push(CustomLocalModel {
            name: "Local GGUF".into(),
            model_path: "/tmp/local.gguf".into(),
            mmproj_path: String::new(),
        });

        // Opening another confirmation replaces the previous one, including Local catalog deletes.
        s.request_remove_ai_provider("openai");
        s.request_delete_ai_key("openai");
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::ProviderKey("openai".into()))
        );
        s.request_delete_ai_model("qwen3-1.7b");
        assert_eq!(s.ai_ui.pending_delete, None);
        assert_eq!(
            s.ai_rt.lock().pending_delete_model.as_deref(),
            Some("qwen3-1.7b")
        );
        s.request_remove_custom_ai_model(0);
        assert!(s.ai_rt.lock().pending_delete_model.is_none());
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::CustomModel(0))
        );

        // Switching AI Models sub-tabs clears any pending confirmation.
        s.set_ai_section(AiSection::Tasks);
        assert_eq!(s.ai_ui.pending_delete, None);

        // Starting to edit a provider clears any pending confirmation.
        s.set_ai_section(AiSection::Providers);
        s.request_remove_ai_provider("openai");
        assert_eq!(
            s.ai_ui.pending_delete,
            Some(AiPendingDelete::Provider("openai".into()))
        );
        s.edit_ai_provider("openai");
        assert_eq!(s.ai_ui.pending_delete, None);
    }

    #[test]
    fn install_library_defers_ocr_probe_in_headless_and_triggers_off_thread_probe_with_waker() {
        use phoenix_ai::ocr::{OcrAvailability, OcrEngine, OcrError, OcrLanguageInfo};
        use std::sync::atomic::AtomicUsize;

        struct InstallProbeEngine {
            avail_calls: AtomicUsize,
            lang_calls: AtomicUsize,
        }

        impl OcrEngine for InstallProbeEngine {
            fn engine_id(&self) -> &str {
                "install-probe-mock"
            }
            fn availability(&self) -> OcrAvailability {
                self.avail_calls.fetch_add(1, Ordering::SeqCst);
                OcrAvailability::Available {
                    engine_id: "install-probe-mock".into(),
                    label: "Install Probe Mock".into(),
                }
            }
            fn extract_text(&self, _path: &Path) -> Result<String, OcrError> {
                Ok(String::new())
            }
            fn language_info(&self) -> Option<OcrLanguageInfo> {
                self.lang_calls.fetch_add(1, Ordering::SeqCst);
                Some(OcrLanguageInfo {
                    installed: vec!["eng".into()],
                    active: vec!["eng".into()],
                    missing: Vec::new(),
                    auto_mode: true,
                })
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("phoenix.db");
        let _db = phoenix_db::PhoenixDb::open(&db_path).expect("create db");

        // 1. Headless mode (waker == None): install_library performs ZERO synchronous OCR probes.
        let lib_headless = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("open"));
        let engine_headless = Arc::new(InstallProbeEngine {
            avail_calls: AtomicUsize::new(0),
            lang_calls: AtomicUsize::new(0),
        });
        lib_headless
            .set_ocr_engine_unprobed_for_test(Arc::clone(&engine_headless) as Arc<dyn OcrEngine>);
        let boot_headless = lib_headless.bootstrap().expect("boot");

        let mut s_headless = DesktopState::default();
        assert!(s_headless.waker.is_none());
        s_headless.install_library(Arc::clone(&lib_headless), boot_headless);
        assert_eq!(
            engine_headless.avail_calls.load(Ordering::SeqCst),
            0,
            "headless install_library must not synchronously probe OCR"
        );
        assert_eq!(engine_headless.lang_calls.load(Ordering::SeqCst), 0);
        assert!(!s_headless.ai_disk_known());
        assert!(
            !lib_headless.ocr_status().probed,
            "headless install_library leaves OCR status unprobed"
        );

        // 2. Interactive mode (waker == Some): install_library triggers off-thread refresh_ai_disk
        //    AFTER restoring waker and ai_rt, even when OCR is disabled and library is read-only.
        let lib_live = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("open live"));
        let engine_live = Arc::new(InstallProbeEngine {
            avail_calls: AtomicUsize::new(0),
            lang_calls: AtomicUsize::new(0),
        });
        lib_live.set_ocr_engine_unprobed_for_test(Arc::clone(&engine_live) as Arc<dyn OcrEngine>);
        lib_live.set_ocr_paused(true);
        assert!(!lib_live.ocr_status().probed);
        let boot_live = lib_live.bootstrap().expect("boot live");

        let mut s_live = DesktopState::default();
        s_live.prefs.ai_models.ocr.enabled = false;
        s_live.prefs.read_only_mode = true;
        let shared_rt = s_live.ai_rt.clone();
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = Arc::clone(&woke);
        s_live.waker = Some(Arc::new(move || {
            woke_cb.store(true, Ordering::SeqCst);
        }));

        s_live.install_library(Arc::clone(&lib_live), boot_live);

        // Wait for the background disk/OCR probe to finish and wake the UI.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !s_live.ai_disk_known() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            s_live.ai_disk_known(),
            "install_library with waker must populate restored ai_rt.disk off-thread"
        );
        assert!(
            shared_rt.lock().disk.known,
            "probe must write into the preserved old.ai_rt instance"
        );
        assert_eq!(engine_live.avail_calls.load(Ordering::SeqCst), 1);
        assert_eq!(engine_live.lang_calls.load(Ordering::SeqCst), 1);
        let status = lib_live.ocr_status();
        assert!(
            status.probed,
            "OCR status becomes probed after async refresh"
        );
        assert!(status.available);
        assert_eq!(status.engine_label, "Install Probe Mock");
        assert!(
            status.paused,
            "initial background probe must preserve paused OCR queue state"
        );
        assert!(woke.load(Ordering::SeqCst));
    }

    #[test]
    fn install_library_clears_click_through_and_keeps_armed_if_native_disable_fails() {
        let _guard = crate::window_pin::lock_overlay_state_for_test();
        crate::window_pin::init(false, crate::window_pin::DEFAULT_OPACITY);
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        crate::tray_app::set_tray_live_for_test(Some(true));
        crate::tray_app::set_tray_host_live_for_test(Some(true));

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("phoenix.db");
        let _db = phoenix_db::PhoenixDb::open(&db_path).expect("create db");

        // 1. Successful native disable on library switch clears both state and native click-through
        //    and restores native pin to DESIRED (false).
        let mut s = DesktopState::default();
        assert!(s.set_click_through(true));
        assert!(s.click_through);
        assert!(crate::window_pin::is_click_through());
        assert!(crate::window_pin::native_pin_state_for_test());

        let lib1 = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("open 1"));
        let boot1 = lib1.bootstrap().expect("boot 1");
        s.install_library(lib1, boot1);
        assert!(!s.click_through);
        assert!(
            !crate::window_pin::is_click_through(),
            "install_library must clear native window_pin::CLICK_THROUGH"
        );
        assert!(
            !crate::window_pin::native_pin_state_for_test(),
            "install_library must restore native pin to DESIRED (false)"
        );

        // 2. If native disable fails during library switch, state.click_through stays true so
        //    the tray escape hatch and persistent pill remain armed for retry.
        assert!(s.set_click_through(true));
        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Failed("x11 sync".into()),
        ));
        let lib2 = Arc::new(crate::library::LiveLibrary::open(&db_path).expect("open 2"));
        let boot2 = lib2.bootstrap().expect("boot 2");
        s.install_library(lib2, boot2);
        assert!(
            s.click_through,
            "failed native disable during install_library must keep state.click_through armed"
        );
        assert!(crate::window_pin::is_click_through());

        crate::window_pin::set_apply_override_for_test(Some(
            crate::window_pin::OverlayApplyResult::Applied,
        ));
        assert!(s.set_click_through(false));
        assert!(!s.click_through);
        assert!(!crate::window_pin::is_click_through());

        crate::tray_app::set_tray_host_live_for_test(None);
        crate::tray_app::set_tray_live_for_test(None);
        crate::window_pin::set_apply_override_for_test(None);
    }
}
