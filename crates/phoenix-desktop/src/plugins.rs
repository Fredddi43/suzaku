//! Extensible Suzaku Plugin System: discovers declarative + scriptable plugins from
//! `<data_dir>/plugins/<id>/plugin.json`, allowing user-installed plugins (including official
//! plugins from `Fredddi43/suzaku-plugins`) to extend and modify anything in Suzaku Desktop:
//! - Theme token overrides (accent, surface, sidebar, card colors)
//! - Toolbar actions, Context menu actions, Inspector widgets & Command Palette entries
//! - Auto-tagging / metadata / batch curation hooks executing [`crate::app_control::AppAction`]
//! - Out-of-process JSON stdin/stdout executable/script hooks (`command` + `args`)

use std::collections::BTreeMap;
#[cfg(not(test))]
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use phoenix_core::plugin_store::{sha256_hex, validate_action_command};
use phoenix_proc::TreeChild;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app_control::{ActionOrigin, AppAction, apply_app_action_with_origin};
use crate::library::LiveLibrary;
use crate::state::DesktopState;
use crate::theme::{PhoenixTheme, parse_hex_rgb, rgba};

/// Maximum recursion depth for plugin-triggered actions so a plugin can never fork-bomb or
/// overflow the stack via recursive `manage_plugin` invocations.
const MAX_PLUGIN_DEPTH: u8 = 2;

/// Hard wall-clock timeout for external plugin hook subprocesses.
const EXTERNAL_HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum bytes read from a plugin command hook's stdout or stderr so a runaway child cannot OOM.
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Filename persisted atomically under `<data_dir>/` holding per-plugin approved host commands.
const COMMAND_APPROVALS_FILENAME: &str = "plugin_command_approvals.json";
const COMMAND_APPROVALS_SCHEMA_VERSION: u32 = 1;

thread_local! {
    /// How deeply plugin actions are nested *on this thread*. Recursion is a per-thread chain of
    /// calls, so the count must be too: a process-wide counter tripped the limit whenever three
    /// unrelated plugin runs (two windows, the UI plus an MCP call, parallel tests) overlapped.
    static PLUGIN_EXEC_DEPTH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}
type Snapshot = Arc<Vec<PluginManifest>>;
type ScanResult = Result<Snapshot, &'static str>;

#[derive(Default)]
enum Discovery {
    #[default]
    Pending,
    Ready(Snapshot),
}

#[derive(Default)]
struct RegistryState {
    generation: u64,
    published: u64,
    discovery: Discovery,
    wake: Option<rune::Waker>,
}

#[derive(Default)]
struct PluginRegistry {
    current: Mutex<RegistryState>,
    changed: Condvar,
}

impl PluginRegistry {
    fn reserve(&self) -> u64 {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        current.generation = current.generation.wrapping_add(1);
        current.generation
    }

    fn snapshot(&self) -> Option<Snapshot> {
        let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        match &current.discovery {
            Discovery::Ready(list) => Some(list.clone()),
            Discovery::Pending => None,
        }
    }

    // Local commands remain available even when the network home is slow.
    // Remote clients requiring a complete snapshot check ready() separately.
    fn available(&self) -> Snapshot {
        static BUILTINS: OnceLock<Snapshot> = OnceLock::new();
        self.snapshot()
            .unwrap_or_else(|| BUILTINS.get_or_init(|| Arc::new(builtin_plugins())).clone())
    }

    // Register the wake under the same mutex as publication, including at the timeout boundary.
    fn wait_for_setup(&self, budget: Duration, wake: rune::Waker) -> bool {
        let guard = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let (mut current, _) = self
            .changed
            .wait_timeout_while(guard, budget, |state| {
                matches!(state.discovery, Discovery::Pending)
            })
            .unwrap_or_else(|e| e.into_inner());
        if matches!(current.discovery, Discovery::Pending) {
            current.wake = Some(wake);
            return false;
        }
        true
    }

    fn scan(&self, generation: u64, read: impl FnOnce() -> Vec<PluginManifest>) -> ScanResult {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
            .map(Arc::new)
            .map_err(|_| "Plugin discovery failed. Try Reload Plugins again.");
        self.publish(generation, result)
    }

    // Only scan workers wait for newer scans. Publication and snapshot reads are constant-time.
    fn publish(&self, generation: u64, result: ScanResult) -> ScanResult {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if generation != current.generation {
            // A spawn failure can be reported by the UI while an installation
            // supersedes the request. Never wait for that worker here.
            if result.is_err() {
                return match &current.discovery {
                    Discovery::Ready(list) => Ok(list.clone()),
                    Discovery::Pending => result,
                };
            }
            let current = self
                .changed
                .wait_while(current, |state| state.published != state.generation)
                .unwrap_or_else(|e| e.into_inner());
            return match &current.discovery {
                Discovery::Ready(list) => Ok(list.clone()),
                Discovery::Pending => unreachable!(),
            };
        }
        current.published = generation;
        let replace = match &result {
            Ok(list) => Some(list.clone()),
            Err(_) if matches!(current.discovery, Discovery::Pending) => {
                Some(Arc::new(builtin_plugins()))
            }
            Err(_) => None,
        };
        let old =
            replace.map(|list| std::mem::replace(&mut current.discovery, Discovery::Ready(list)));
        let wake = current.wake.take();
        drop(current);
        self.changed.notify_all();
        drop(old);
        if let Some(wake) = wake {
            wake();
        }
        result
    }

    /// Atomically reserves the latest generation and publishes `result` under a single lock
    /// acquisition without ever waiting on a condvar. Safe to call directly on the UI thread.
    fn publish_latest(&self, result: ScanResult) -> ScanResult {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        current.generation = current.generation.wrapping_add(1);
        current.published = current.generation;
        let replace = match &result {
            Ok(list) => Some(list.clone()),
            Err(_) if matches!(current.discovery, Discovery::Pending) => {
                Some(Arc::new(builtin_plugins()))
            }
            Err(_) => None,
        };
        let old =
            replace.map(|list| std::mem::replace(&mut current.discovery, Discovery::Ready(list)));
        let wake = current.wake.take();
        drop(current);
        self.changed.notify_all();
        drop(old);
        if let Some(wake) = wake {
            wake();
        }
        result
    }

    #[cfg(test)]
    fn published_generation(&self) -> u64 {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .published
    }
}

fn registry() -> &'static PluginRegistry {
    static REGISTRY: OnceLock<PluginRegistry> = OnceLock::new();
    // Headless scenes and tests have no disk discovery.
    REGISTRY.get_or_init(|| PluginRegistry {
        current: Mutex::new(RegistryState {
            discovery: Discovery::Ready(Arc::new(builtin_plugins())),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[cfg(not(test))]
pub fn start_discovery() {
    let cache = registry();
    cache
        .current
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .discovery = Discovery::Pending;
    let generation = cache.reserve();
    if std::thread::Builder::new()
        .name("suzaku-plugin-startup".into())
        .spawn(move || {
            if let Err(err) = cache.scan(generation, scan_plugins_from_disk) {
                eprintln!("suzaku: {err}");
            }
        })
        .is_err()
    {
        let _ = cache.publish(generation, Err("Could not start plugin discovery"));
    }
}

pub fn needs_discovery(raw: &Value) -> bool {
    matches!(
        raw.get("type").and_then(Value::as_str),
        Some("get_app_state" | "manage_plugin")
    )
}

pub fn ready() -> bool {
    registry().snapshot().is_some()
}

#[cfg(not(test))]
pub fn setup_discovery(state: &mut DesktopState, waker: rune::Waker) {
    state.plugin_starting = !registry().wait_for_setup(Duration::from_millis(150), waker);
    if !state.plugin_starting {
        refresh_theme_cache(state);
    }
}

static PLUGIN_HOOK_INBOX: OnceLock<Mutex<Vec<PluginHookCompletion>>> = OnceLock::new();
static WASM_ENGINE: OnceLock<phoenix_wasm::WasmEngine> = OnceLock::new();

struct PluginHookCompletion {
    toast: String,
    actions: Vec<AppAction>,
    origin: ActionOrigin,
    library_generation: u64,
}

/// Capabilities a plugin can declare so Settings -> Plugins displays clear permission badges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PluginCapability {
    ThemeOverride,
    ToolbarAction,
    InspectorPanel,
    ContextMenu,
    AutoTagger,
    BatchMacro,
    CommandHook,
    WasmModule,
    /// Controls hardware (funscript devices).
    DeviceControl,
    /// Has a panel behind the Plugins toolbar button (run, progress, cancel).
    RunnerPanel,
}

impl PluginCapability {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ThemeOverride => "Theme",
            Self::ToolbarAction => "Toolbar",
            Self::InspectorPanel => "Inspector",
            Self::ContextMenu => "Context Menu",
            Self::AutoTagger => "Auto-Tagger",
            Self::BatchMacro => "Batch Action",
            Self::CommandHook => "Script Hook",
            Self::WasmModule => "WASM",
            Self::DeviceControl => "Devices",
            Self::RunnerPanel => "Runner",
        }
    }
}

/// Optional visual theme overrides a plugin can apply on top of Obsidian Studio / Museum Alabaster.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginThemeOverride {
    pub accent: Option<String>,
    pub accent_fill: Option<String>,
    pub bg: Option<String>,
    pub surface: Option<String>,
    pub sidebar: Option<String>,
    pub card: Option<String>,
}

/// One action contributed by a plugin (callable from Settings -> Plugins, Assistant, MCP, or UI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginActionDef {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Optional declarative [`AppAction`] executed directly in-process.
    #[serde(default)]
    pub action: Option<AppAction>,
    /// Optional multi-step list of declarative [`AppAction`]s executed in sequence in-process
    /// (zero external runtime required).
    #[serde(default)]
    pub actions: Vec<AppAction>,
    /// Optional sandboxed `.wasm` module path relative to the plugin's folder (compiled from Rust
    /// via `wasm32-unknown-unknown` and executed by `phoenix-wasm` with fuel & memory caps).
    #[serde(default)]
    pub wasm: Option<String>,
    /// Optional external command (`["python3", "hook.py"]` or `["bun", "run", "index.ts"]`)
    /// receiving JSON `{ "plugin_id", "action_id", "state" }` on stdin and returning JSON
    /// `{ "toast": "...", "actions": [ AppAction, ... ] }` on stdout.
    #[serde(default)]
    pub command: Vec<String>,
}

/// Declarative plugin manifest (`<data_dir>/plugins/<id>/plugin.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    #[serde(default)]
    pub capabilities: Vec<PluginCapability>,
    #[serde(default)]
    pub theme_override: Option<PluginThemeOverride>,
    #[serde(default)]
    pub actions: Vec<PluginActionDef>,
    /// Built-in plugins cannot be deleted from disk, only enabled/disabled.
    #[serde(skip)]
    pub builtin: bool,
    /// Source directory for disk-loaded plugins (used as working directory for script hooks).
    #[serde(skip)]
    pub root_dir: Option<PathBuf>,
}

/// Returns the trimmed human-readable plugin name, falling back to `id` only when `name` is empty.
pub fn plugin_display_name<'a>(name: &'a str, id: &'a str) -> &'a str {
    let trimmed = name.trim();
    if trimmed.is_empty() { id } else { trimmed }
}

impl PluginManifest {
    /// Human-readable display name, falling back to [`Self::id`] when `name` is empty.
    pub fn display_name(&self) -> &str {
        plugin_display_name(&self.name, &self.id)
    }

    /// Enforces manifest security invariants consistently for both local and remote plugins:
    /// - Any action declaring a non-empty host `command` MUST have explicit
    ///   [`PluginCapability::CommandHook`] in `self.capabilities`.
    /// - Every declared host `command` must pass [`validate_action_command`].
    pub fn validate_security(&self) -> Result<(), String> {
        let has_cmd_hook = self.capabilities.contains(&PluginCapability::CommandHook);
        for act in &self.actions {
            if !act.command.is_empty() {
                if !has_cmd_hook {
                    return Err(format!(
                        "Plugin `{}` action `{}` declares a host command without the `CommandHook` capability",
                        self.id, act.id
                    ));
                }
                validate_action_command(&act.command)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CommandApprovalEntry {
    plugin_id: String,
    action_id: String,
    command: Vec<String>,
    fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CommandApprovalStore {
    #[serde(default = "default_approval_version")]
    version: u32,
    #[serde(default)]
    approvals: BTreeMap<String, CommandApprovalEntry>,
}

fn default_approval_version() -> u32 {
    COMMAND_APPROVALS_SCHEMA_VERSION
}

impl Default for CommandApprovalStore {
    fn default() -> Self {
        Self {
            version: COMMAND_APPROVALS_SCHEMA_VERSION,
            approvals: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_COMMAND_APPROVAL_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static TEST_COMMAND_APPROVALS: std::cell::RefCell<CommandApprovalStore> =
        std::cell::RefCell::new(CommandApprovalStore::default());
}

fn approval_key(plugin_id: &str, action_id: &str) -> String {
    format!("{plugin_id}\u{1f}{action_id}")
}

/// Computes a deterministic SHA-256 fingerprint for a plugin's host command action, incorporating
/// the plugin ID, version, declared capabilities, action ID, exact command arguments, the
/// on-disk `plugin.json` bytes, and all files inside the plugin folder (so editing a referenced
/// script such as `hook.py` invalidates previously persisted approvals automatically).
///
/// Fails closed (`Err`) on I/O errors, symlinks escaping the plugin root, symlinked directories,
/// broken symlinks, special files (FIFOs/sockets/devices), or when the plugin folder exceeds
/// safety bounds (`MAX_PLUGIN_DEPTH`, `MAX_PLUGIN_FILES`, `MAX_PLUGIN_BYTES`).
pub fn command_approval_fingerprint(
    plugin: &PluginManifest,
    act: &PluginActionDef,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let feed = |h: &mut Sha256, tag: &[u8], data: &[u8]| {
        h.update(tag);
        h.update((data.len() as u64).to_le_bytes());
        h.update(data);
    };
    feed(&mut hasher, b"id:", plugin.id.as_bytes());
    feed(&mut hasher, b"ver:", plugin.version.as_bytes());
    let mut caps: Vec<&str> = plugin.capabilities.iter().map(|c| c.label()).collect();
    caps.sort_unstable();
    for cap in caps {
        feed(&mut hasher, b"cap:", cap.as_bytes());
    }
    feed(&mut hasher, b"act:", act.id.as_bytes());
    for arg in &act.command {
        feed(&mut hasher, b"arg:", arg.as_bytes());
    }
    if let Some(ref root_dir) = plugin.root_dir {
        let manifest_path = root_dir.join("plugin.json");
        if manifest_path.exists() {
            let raw = read_manifest(&manifest_path)
                .map_err(|e| format!("Could not read plugin manifest for approval check: {e}"))?;
            feed(&mut hasher, b"manifest:", raw.as_bytes());
        }
        hash_plugin_directory(&mut hasher, root_dir)?;
    }
    let digest = hasher.finalize();
    Ok(sha256_hex(&digest))
}

const MAX_PLUGIN_HASH_DEPTH: usize = 16;
const MAX_PLUGIN_HASH_FILES: usize = 2_000;
const MAX_PLUGIN_HASH_BYTES: u64 = 64 * 1024 * 1024;

fn hash_plugin_directory(hasher: &mut Sha256, root_dir: &Path) -> Result<(), String> {
    use std::io::Read;

    struct Budget {
        files: usize,
        bytes: u64,
    }

    fn feed_bytes(h: &mut Sha256, tag: &[u8], data: &[u8]) {
        h.update(tag);
        h.update((data.len() as u64).to_le_bytes());
        h.update(data);
    }

    fn hash_file_contents(
        hasher: &mut Sha256,
        path: &Path,
        rel: &str,
        expected_len: u64,
        budget: &mut Budget,
        buf: &mut [u8],
    ) -> Result<(), String> {
        if budget.bytes.saturating_add(expected_len) > MAX_PLUGIN_HASH_BYTES {
            return Err(format!(
                "Plugin folder exceeds maximum size ({} MiB) for host-command approval",
                MAX_PLUGIN_HASH_BYTES / (1024 * 1024)
            ));
        }
        let mut file = std::fs::File::open(path)
            .map_err(|e| format!("Could not open plugin file `{rel}` for approval check: {e}"))?;
        hasher.update(b"data:");
        hasher.update(expected_len.to_le_bytes());
        loop {
            match file.read(buf) {
                Ok(0) => break,
                Ok(n) => {
                    budget.bytes = budget.bytes.saturating_add(n as u64);
                    if budget.bytes > MAX_PLUGIN_HASH_BYTES {
                        return Err(format!(
                            "Plugin folder exceeds maximum size ({} MiB) for host-command approval",
                            MAX_PLUGIN_HASH_BYTES / (1024 * 1024)
                        ));
                    }
                    hasher.update(&buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(format!(
                        "Could not read plugin file `{rel}` for approval check: {e}"
                    ));
                }
            }
        }
        Ok(())
    }

    fn walk(
        hasher: &mut Sha256,
        root_canon: &Path,
        dir: &Path,
        rel_prefix: &str,
        depth: usize,
        visited_dirs: &mut std::collections::HashSet<PathBuf>,
        budget: &mut Budget,
    ) -> Result<(), String> {
        if depth > MAX_PLUGIN_HASH_DEPTH {
            return Err(format!(
                "Plugin folder exceeds maximum nesting depth ({MAX_PLUGIN_HASH_DEPTH}) for host-command approval"
            ));
        }
        let canon = std::fs::canonicalize(dir)
            .map_err(|e| format!("Could not inspect plugin directory `{rel_prefix}`: {e}"))?;
        if !canon.starts_with(root_canon) {
            return Err(format!(
                "Plugin directory `{rel_prefix}` resolves outside the plugin root"
            ));
        }
        if !visited_dirs.insert(canon) {
            return Err(format!(
                "Plugin directory contains a cycle at `{rel_prefix}`"
            ));
        }
        let read_dir = std::fs::read_dir(dir)
            .map_err(|e| format!("Could not list plugin directory `{rel_prefix}`: {e}"))?;
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|e| {
                format!("Could not read entry in plugin directory `{rel_prefix}`: {e}")
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push((name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut buf = [0u8; 16 * 1024];
        for (name, path) in entries {
            budget.files = budget.files.saturating_add(1);
            if budget.files > MAX_PLUGIN_HASH_FILES {
                return Err(format!(
                    "Plugin folder exceeds maximum file count ({MAX_PLUGIN_HASH_FILES}) for host-command approval"
                ));
            }
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("Could not stat plugin entry `{rel}`: {e}"))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                let target = std::fs::read_link(&path)
                    .map_err(|e| format!("Could not read plugin symlink `{rel}`: {e}"))?;
                let target_canon = std::fs::canonicalize(&path)
                    .map_err(|e| format!("Plugin symlink `{rel}` is broken or unreadable: {e}"))?;
                if !target_canon.starts_with(root_canon) {
                    return Err(format!(
                        "Plugin symlink `{rel}` points outside the plugin directory"
                    ));
                }
                let target_meta = std::fs::metadata(&path)
                    .map_err(|e| format!("Could not stat plugin symlink target `{rel}`: {e}"))?;
                if target_meta.is_dir() {
                    return Err(format!(
                        "Plugin symlink `{rel}` points to a directory (not allowed for host-command approval)"
                    ));
                }
                if !target_meta.is_file() {
                    return Err(format!(
                        "Plugin symlink `{rel}` points to an unsupported special file"
                    ));
                }
                feed_bytes(hasher, b"symlink:", rel.as_bytes());
                feed_bytes(hasher, b"target:", target.to_string_lossy().as_bytes());
                hash_file_contents(hasher, &path, &rel, target_meta.len(), budget, &mut buf)?;
            } else if ft.is_dir() {
                feed_bytes(hasher, b"dir:", rel.as_bytes());
                walk(
                    hasher,
                    root_canon,
                    &path,
                    &rel,
                    depth + 1,
                    visited_dirs,
                    budget,
                )?;
            } else if ft.is_file() {
                feed_bytes(hasher, b"file:", rel.as_bytes());
                hash_file_contents(hasher, &path, &rel, meta.len(), budget, &mut buf)?;
            } else {
                return Err(format!(
                    "Plugin folder contains an unsupported special file `{rel}`"
                ));
            }
        }
        Ok(())
    }

    let root_canon = std::fs::canonicalize(root_dir)
        .map_err(|e| format!("Could not inspect plugin root directory: {e}"))?;
    let mut visited = std::collections::HashSet::new();
    let mut budget = Budget { files: 0, bytes: 0 };
    walk(
        hasher,
        &root_canon,
        root_dir,
        "",
        0,
        &mut visited,
        &mut budget,
    )
}

fn load_command_approvals() -> CommandApprovalStore {
    #[cfg(test)]
    {
        if let Some(dir) = TEST_COMMAND_APPROVAL_DIR.with(|slot| slot.borrow().clone()) {
            return load_command_approvals_from_dir(&dir);
        }
        TEST_COMMAND_APPROVALS.with(|slot| slot.borrow().clone())
    }
    #[cfg(not(test))]
    {
        let Some(dir) = LiveLibrary::user_dir() else {
            return CommandApprovalStore::default();
        };
        load_command_approvals_from_dir(&dir)
    }
}

fn load_command_approvals_from_dir(data_dir: &Path) -> CommandApprovalStore {
    let path = data_dir.join(COMMAND_APPROVALS_FILENAME);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return CommandApprovalStore::default();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES as u64 {
        return CommandApprovalStore::default();
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return CommandApprovalStore::default();
    };
    serde_json::from_slice::<CommandApprovalStore>(&bytes).unwrap_or_default()
}

fn save_command_approvals(store: &CommandApprovalStore) -> Result<(), String> {
    #[cfg(test)]
    {
        if let Some(dir) = TEST_COMMAND_APPROVAL_DIR.with(|slot| slot.borrow().clone()) {
            return save_command_approvals_to_dir(&dir, store);
        }
        TEST_COMMAND_APPROVALS.with(|slot| *slot.borrow_mut() = store.clone());
        Ok(())
    }
    #[cfg(not(test))]
    {
        let Some(dir) = LiveLibrary::user_dir() else {
            return Err("Could not locate Suzaku data directory for command approvals".to_string());
        };
        save_command_approvals_to_dir(&dir, store)
    }
}

fn save_command_approvals_to_dir(
    data_dir: &Path,
    store: &CommandApprovalStore,
) -> Result<(), String> {
    let path = data_dir.join(COMMAND_APPROVALS_FILENAME);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err("Refusing to write command approvals to a symlink".to_string());
    }
    let bytes = serde_json::to_vec_pretty(store)
        .map_err(|e| format!("Failed to serialize command approvals: {e}"))?;
    phoenix_core::atomic_fs::write(
        &path,
        &bytes,
        phoenix_core::atomic_fs::WriteOptions::DURABLE.create_parent(),
    )
    .map_err(|e| format!("Failed to persist command approvals: {e}"))
}

/// Returns `true` when the user has explicitly approved `plugin` + `act` for its exact current
/// manifest and command fingerprint. Fails closed (`false`) if fingerprinting fails.
#[cfg(test)]
pub fn is_command_approved(plugin: &PluginManifest, act: &PluginActionDef) -> bool {
    let Ok(fingerprint) = command_approval_fingerprint(plugin, act) else {
        return false;
    };
    is_command_approved_for_fingerprint(plugin, act, &fingerprint)
}

fn is_command_approved_for_fingerprint(
    plugin: &PluginManifest,
    act: &PluginActionDef,
    fingerprint: &str,
) -> bool {
    let store = load_command_approvals();
    store
        .approvals
        .get(&approval_key(&plugin.id, &act.id))
        .is_some_and(|entry| entry.fingerprint == fingerprint && entry.command == act.command)
}

/// Persists explicit user approval for `plugin` + `act` bound to its exact current fingerprint.
pub fn approve_plugin_command(
    plugin: &PluginManifest,
    act: &PluginActionDef,
) -> Result<(), String> {
    let fingerprint = command_approval_fingerprint(plugin, act)?;
    let mut store = load_command_approvals();
    store.approvals.insert(
        approval_key(&plugin.id, &act.id),
        CommandApprovalEntry {
            plugin_id: plugin.id.clone(),
            action_id: act.id.clone(),
            command: act.command.clone(),
            fingerprint,
        },
    );
    save_command_approvals(&store)
}

/// Revokes any persisted command approvals belonging to `plugin_ids` (called on reinstall/uninstall).
pub fn revoke_plugin_command_approvals(plugin_ids: &[String]) {
    if plugin_ids.is_empty() {
        return;
    }
    let mut store = load_command_approvals();
    let before = store.approvals.len();
    store
        .approvals
        .retain(|_, entry| !plugin_ids.contains(&entry.plugin_id));
    if store.approvals.len() != before {
        let _ = save_command_approvals(&store);
    }
}

/// Directory holding user-installed plugins (`<data_dir>/plugins`).
pub fn plugins_dir() -> Option<PathBuf> {
    LiveLibrary::user_dir().map(|d| d.join("plugins"))
}

/// Built-in plugins shipped with Suzaku Desktop out of the box.
///
/// Suzaku ships zero bundled plugins — all official plugins (`comfyui-prompt-extractor`,
/// `wd3-auto-tagger`, `batch-curation-macros`, `funscript`, themes, macros, and WASM plugins)
/// are public and installed from `Fredddi43/suzaku-plugins` via the Plugin Store.
pub fn builtin_plugins() -> Vec<PluginManifest> {
    Vec::new()
}

/// Constructs a non-builtin (`builtin: false`) manifest fixture matching the real public
/// `Fredddi43/suzaku-plugins` manifests for `--snap` demo scenes and unit tests.
pub(crate) fn official_plugin_fixture(id: &str) -> PluginManifest {
    match id {
        "comfyui-prompt-extractor" => PluginManifest {
            id: crate::prompt_tags::PLUGIN_ID.to_string(),
            name: "ComfyUI & A1111 Prompt Extractor".to_string(),
            version: "1.2.0".to_string(),
            author: "Friedemann Lipphardt".to_string(),
            description: "Preview words from positive ComfyUI and Automatic1111 prompts in PNG, JPEG or WebP files. Only selected tags are saved.".to_string(),
            capabilities: vec![
                PluginCapability::InspectorPanel,
                PluginCapability::AutoTagger,
                PluginCapability::RunnerPanel,
            ],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "extract-selected".to_string(),
                label: "Review prompt tags…".to_string(),
                description: "Suggest words from the positive generation prompt. Review them before saving.".to_string(),
                action: Some(AppAction::ExtractPromptTags { item_ids: None }),
                actions: Vec::new(),
                wasm: None,
                command: Vec::new(),
            }],
            builtin: false,
            root_dir: None,
        },
        "wd3-auto-tagger" => PluginManifest {
            id: crate::autotagger::PLUGIN_ID.to_string(),
            name: "Suzaku Autotagger".to_string(),
            version: "2.0.0".to_string(),
            author: "Friedemann Lipphardt".to_string(),
            description: "Tags the library with the local WD v3, SigLIP2 and PixAI models: run passes over images and videos, edit thresholds, label policy and folder rules, download the models, roll a run back. Open it from the Plugins button.".to_string(),
            capabilities: vec![
                PluginCapability::AutoTagger,
                PluginCapability::BatchMacro,
                PluginCapability::RunnerPanel,
            ],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "tag-selected".to_string(),
                label: "Auto-Tag Selected Items".to_string(),
                description: "Review predictions for the selected images with the local WD3 model.".to_string(),
                action: Some(AppAction::AutoTag { item_ids: None }),
                actions: Vec::new(),
                wasm: None,
                command: Vec::new(),
            }],
            builtin: false,
            root_dir: None,
        },
        "batch-curation-macros" => PluginManifest {
            id: "batch-curation-macros".to_string(),
            name: "Batch Curation Macros".to_string(),
            version: "1.1.0".to_string(),
            author: "Friedemann Lipphardt".to_string(),
            description: "Adds one-click curation workflows: jump to untagged triage or filter 4★+ favorites across the library.".to_string(),
            capabilities: vec![
                PluginCapability::BatchMacro,
                PluginCapability::ToolbarAction,
            ],
            theme_override: None,
            actions: vec![
                PluginActionDef {
                    id: "triage-untagged".to_string(),
                    label: "Open Untagged Triage".to_string(),
                    description: "Jump straight to all untagged items in the library.".to_string(),
                    action: Some(AppAction::Navigate {
                        target: "untagged".to_string(),
                    }),
                    actions: Vec::new(),
                    wasm: None,
                    command: Vec::new(),
                },
                PluginActionDef {
                    id: "top-favorites".to_string(),
                    label: "Show 4★+ Favorites".to_string(),
                    description: "Filter for 4-star and higher favorites across the library.".to_string(),
                    action: Some(AppAction::SetFilter {
                        add_tags: Vec::new(),
                        remove_tags: Vec::new(),
                        exclude_tags: Vec::new(),
                        min_rating: Some(Some(4)),
                        kinds: None,
                        extensions: None,
                        color: None,
                        orientation: None,
                        favourite_only: Some(true),
                        unseen_only: None,
                        include_subfolders: None,
                    }),
                    actions: Vec::new(),
                    wasm: None,
                    command: Vec::new(),
                },
            ],
            builtin: false,
            root_dir: None,
        },
        "funscript" => PluginManifest {
            id: crate::funscript::PLUGIN_ID.to_string(),
            name: "Funscript Player & Devices".to_string(),
            version: "1.0.0".to_string(),
            author: "Friedemann Lipphardt".to_string(),
            description: "Plays .funscript files with videos in the viewer (heatmap, live graph, sync offset), lets you load a script from anywhere to fix a mismatch, and drives The Handy or Intiface devices in sync.".to_string(),
            capabilities: vec![
                PluginCapability::InspectorPanel,
                PluginCapability::DeviceControl,
                PluginCapability::RunnerPanel,
            ],
            theme_override: None,
            actions: Vec::new(),
            builtin: false,
            root_dir: None,
        },
        other => panic!("unknown official plugin fixture `{other}`"),
    }
}

/// Replaces or clears the thread-local plugin fixture override used by `--snap` scenes and tests.
pub(crate) fn set_scene_plugins(list: Option<Vec<PluginManifest>>) {
    TEST_PLUGINS.with(|t| *t.borrow_mut() = list);
}

/// Installs the named official plugin fixtures on the current thread and marks them enabled in
/// `state.prefs.enabled_plugins` (used by `--snap` demo scenes).
pub(crate) fn install_scene_plugins(state: &mut DesktopState, ids: &[&str]) {
    let manifests: Vec<PluginManifest> = ids.iter().map(|id| official_plugin_fixture(id)).collect();
    set_scene_plugins(Some(manifests));
    for id in ids {
        if !state.prefs.enabled_plugins.iter().any(|p| p == id) {
            state.prefs.enabled_plugins.push((*id).to_string());
        }
    }
}

#[cfg(test)]
pub(crate) struct TestPluginsGuard {
    previous: Option<Vec<PluginManifest>>,
}

#[cfg(test)]
impl TestPluginsGuard {
    pub(crate) fn clear() -> Self {
        let previous = TEST_PLUGINS.with(|t| t.borrow_mut().take());
        Self { previous }
    }

    pub(crate) fn install(ids: &[&str]) -> Self {
        let manifests: Vec<PluginManifest> =
            ids.iter().map(|id| official_plugin_fixture(id)).collect();
        let previous = TEST_PLUGINS.with(|t| t.borrow_mut().replace(manifests));
        Self { previous }
    }

    pub(crate) fn with_manifests(manifests: Vec<PluginManifest>) -> Self {
        let previous = TEST_PLUGINS.with(|t| t.borrow_mut().replace(manifests));
        Self { previous }
    }

    pub(crate) fn install_and_enable(state: &mut DesktopState, ids: &[&str]) -> Self {
        let previous = TEST_PLUGINS.with(|t| t.borrow().clone());
        install_scene_plugins(state, ids);
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for TestPluginsGuard {
    fn drop(&mut self) {
        set_scene_plugins(self.previous.take());
    }
}

fn read_manifest(manifest_path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(manifest_path)
        .map_err(|_| format!("No plugin.json in {}", manifest_path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("plugin.json must be a regular file".to_string());
    }
    if meta.len() > MAX_MANIFEST_BYTES as u64 {
        return Err("plugin.json is larger than 1 MiB".to_string());
    }
    let mut raw_bytes = Vec::new();
    let mut reader = std::io::Read::take(
        std::fs::File::open(manifest_path)
            .map_err(|_| format!("No plugin.json in {}", manifest_path.display()))?,
        (MAX_MANIFEST_BYTES as u64).saturating_add(1),
    );
    std::io::Read::read_to_end(&mut reader, &mut raw_bytes)
        .map_err(|e| format!("Cannot read plugin.json: {e}"))?;
    if raw_bytes.len() > MAX_MANIFEST_BYTES {
        return Err("plugin.json is larger than 1 MiB".to_string());
    }
    let raw =
        String::from_utf8(raw_bytes).map_err(|_| "plugin.json must be valid UTF-8".to_string())?;
    Ok(raw)
}

/// Scans built-in + user-installed disk plugins (`<data_dir>/plugins/*/plugin.json`) once and
/// updates the in-memory cache. Never called on every render frame — call [`reload_plugins`] on
/// explicit user reload.
fn scan_plugins_from_disk() -> Vec<PluginManifest> {
    #[allow(unused_mut)]
    let mut all = builtin_plugins();

    #[cfg(not(test))]
    {
        let mut seen: HashSet<String> = all.iter().map(|p| p.id.clone()).collect();
        if let Some(dir) = plugins_dir()
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir()
                    || entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".installing-")
                {
                    continue;
                }
                let manifest_path = path.join("plugin.json");
                if let Ok(raw) = read_manifest(&manifest_path)
                    && let Ok(mut manifest) = serde_json::from_str::<PluginManifest>(&raw)
                    && is_valid_plugin_id(&manifest.id)
                    && manifest.validate_security().is_ok()
                {
                    manifest.builtin = false;
                    manifest.root_dir = Some(path);
                    if seen.insert(manifest.id.clone()) {
                        all.push(manifest);
                    }
                }
            }
        }
    }
    all
}

thread_local! {
    /// Plugins a test or `--snap` demo scene installs for its own thread (the shared cache is process-wide).
    pub(crate) static TEST_PLUGINS: std::cell::RefCell<Option<Vec<PluginManifest>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether plugin action `plugin_id` / `action_id` finishes before it returns (declarative
/// in-process actions). WASM modules and command hooks run on a background thread and report
/// back later, so they cannot be a step of an Action: the steps after them would run first,
/// and their edits would land outside the run's undo.
pub fn plugin_action_runs_inline(plugin_id: &str, action_id: &str) -> Result<(), String> {
    let plugins = discover_plugins();
    let plugin = plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .ok_or_else(|| format!("Plugin `{plugin_id}` not found"))?;
    let act = if action_id.is_empty() && plugin.actions.len() == 1 {
        plugin.actions.first()
    } else {
        plugin.actions.iter().find(|a| a.id == action_id)
    }
    .ok_or_else(|| format!("Action `{action_id}` not found in plugin `{}`", plugin.name))?;
    if !act.actions.is_empty() || act.action.is_some() {
        return Ok(());
    }
    Err(format!(
        "“{} · {}” runs in the background (WASM or command hook), so it cannot be a step of an action. Only built-in plugin actions can",
        plugin.name, act.label
    ))
}

/// Returns the cached plugin manifest list with zero per-frame disk I/O.
pub fn discover_plugins() -> Snapshot {
    if let Some(list) = TEST_PLUGINS.with(|t| t.borrow().clone()) {
        return Arc::new(list);
    }
    registry().available()
}

#[derive(Clone)]
pub struct PluginScan {
    done: Arc<OnceLock<ScanResult>>,
    notify: bool,
}

impl PluginScan {
    /// Called only by the daemon reply worker, never by the Rune event loop.
    #[cfg(not(test))]
    pub fn mcp_result(&self, deadline: Instant) -> crate::app_control::AppActionResult {
        use crate::app_control::AppActionResult;
        // The daemon has an eight-second reply limit. A hung share must not
        // hold the reply thread indefinitely, even on an explicit reload.
        while self.done.get().is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return AppActionResult::err("Plugin reload timed out. Try again later.");
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        match self.done.get().expect("a published scan stays available") {
            Ok(list) => AppActionResult::ok(
                format!("Reloaded {} plugins", list.len()),
                json!({ "plugins": list.as_ref() }),
            ),
            Err(message) => AppActionResult::err(*message),
        }
    }
}

/// Each Reload gets its own worker and completion, even if an earlier one is
/// still walking the directory. A late result cannot publish or toast as fresh.
pub fn begin_plugin_scan(state: &mut DesktopState, notify: bool) {
    let generation = registry().reserve();
    let done = Arc::new(OnceLock::new());
    let result = done.clone();
    let wake = state.waker.clone();
    let worker = std::thread::Builder::new()
        .name("suzaku-plugin-discovery".into())
        .spawn(move || {
            let outcome = registry().scan(generation, scan_plugins_from_disk);
            let _ = result.set(outcome);
            if let Some(wake) = wake {
                wake();
            }
        });
    if worker.is_err() {
        let _ = done.set(registry().publish(generation, Err("Could not start plugin discovery")));
    }
    state.plugin_scan = Some(PluginScan { done, notify });
}

pub fn drain_plugin_scan(state: &mut DesktopState) -> bool {
    let started = state.plugin_starting && ready();
    if started {
        state.plugin_starting = false;
        refresh_theme_cache(state);
        state.resume_plugin_import();
    }
    let Some(scan) = state.plugin_scan.as_ref() else {
        return started;
    };
    let Some(result) = scan.done.get() else {
        return started;
    };
    match result {
        Ok(list) if scan.notify => {
            state.status_toast = Some(format!("Reloaded {} plugins", list.len()));
        }
        Err(message) => state.status_toast = Some((*message).into()),
        _ => {}
    }
    state.plugin_scan = None;
    refresh_theme_cache(state);
    true
}

/// Pre-scanned plugin manifest snapshot computed off the UI thread and published strictly after
/// `disable_reinstalled` / `cleanup_uninstalled_plugins` runs on the UI thread.
pub(crate) type StagedPluginScan = ScanResult;

/// Outcome of a background URL/folder plugin install, drained by [`drain_plugin_install`].
pub(crate) type PluginInstallJobResult = Result<(Vec<String>, StagedPluginScan), String>;

/// Scans `<data_dir>/plugins/` off the UI thread without publishing into the global registry yet.
pub(crate) fn scan_plugins_staged() -> StagedPluginScan {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(scan_plugins_from_disk))
        .map(Arc::new)
        .map_err(|_| "Plugin discovery failed. Try Reload Plugins again.")
}

/// Publishes a previously scanned snapshot from [`scan_plugins_staged`] into the global registry
/// (constant-time, non-blocking). Call on the UI thread strictly after `disable_reinstalled` /
/// `cleanup_uninstalled_plugins`.
pub(crate) fn publish_staged_scan(staged: StagedPluginScan) {
    if let Err(message) = registry().publish_latest(staged) {
        eprintln!("suzaku: {message}");
    }
}

#[cfg(test)]
pub(crate) fn published_generation() -> u64 {
    registry().published_generation()
}

/// True for plugins that require explicit user opt-in before running or modifying themes
/// (every user-installed disk plugin).
pub fn is_opt_in_plugin(plugin: &PluginManifest) -> bool {
    !plugin.builtin
}

/// Returns whether plugin `id` is currently installed (present in the discovered plugin list).
pub fn is_plugin_installed(id: &str) -> bool {
    discover_plugins().iter().any(|p| p.id == id)
}

/// Returns whether plugin `id` is installed and currently enabled in `state.prefs`.
/// Disk plugins default to OFF until explicitly enabled by the user.
pub fn is_plugin_enabled(state: &DesktopState, id: &str) -> bool {
    discover_plugins()
        .iter()
        .find(|p| p.id == id)
        .is_some_and(|plugin| enabled(state, plugin))
}

/// Enabled plugins with a runner panel: what the Plugins toolbar button lists.
pub fn runnable_plugins(state: &DesktopState) -> Vec<PluginManifest> {
    discover_plugins()
        .iter()
        .filter(|p| p.capabilities.contains(&PluginCapability::RunnerPanel) && enabled(state, p))
        .cloned()
        .collect()
}

/// Counts enabled plugins in one pass over the cached plugin list (no repeated list clones).
pub fn count_enabled_plugins(state: &DesktopState) -> usize {
    discover_plugins()
        .iter()
        .filter(|p| enabled(state, p))
        .count()
}

/// Toggles plugin `id` enabled/disabled and persists `prefs`.
pub fn set_plugin_enabled(state: &mut DesktopState, id: &str, enabled: bool) {
    let discovered = discover_plugins();
    let found = discovered.iter().find(|p| p.id == id);
    if enabled && found.is_none() {
        return;
    }
    let opt_in = found.is_none_or(is_opt_in_plugin);
    if opt_in {
        state.prefs.enabled_plugins.retain(|p| p != id);
        if enabled {
            state.prefs.enabled_plugins.push(id.to_string());
        }
    } else {
        state.prefs.disabled_plugins.retain(|p| p != id);
        if !enabled {
            state.prefs.disabled_plugins.push(id.to_string());
        }
    }
    if !enabled && id == crate::autotagger::PLUGIN_ID {
        state.pending_tag_review.clear();
        if state.wd3_running() {
            state.cancel_wd3_setup();
        }
    }
    remember_theme(state);
    state.save_prefs();
}

pub fn enabled(state: &DesktopState, plugin: &PluginManifest) -> bool {
    enabled_in(&state.prefs, plugin)
}

fn enabled_in(prefs: &crate::state::DesktopPreferences, plugin: &PluginManifest) -> bool {
    if is_opt_in_plugin(plugin) {
        prefs.enabled_plugins.contains(&plugin.id)
    } else {
        !prefs.disabled_plugins.contains(&plugin.id)
    }
}

fn active_themes<'a>(
    state: &'a DesktopState,
    plugins: &'a [PluginManifest],
) -> impl Iterator<Item = &'a PluginThemeOverride> {
    plugins
        .iter()
        .filter(|p| enabled(state, p))
        .filter_map(|p| p.theme_override.as_ref())
}

fn remember_theme(state: &mut DesktopState) {
    if ready() {
        let overrides = active_themes(state, &discover_plugins()).cloned().collect();
        state.prefs.plugin_themes = overrides;
    }
}

// A slow scan may finish after the initial preferences save. Persist just
// the changed cache, even when the user makes no further settings changes.
pub(crate) fn refresh_theme_cache(state: &mut DesktopState) {
    #[cfg(not(test))]
    let before = state.prefs.plugin_themes.clone();
    remember_theme(state);
    #[cfg(not(test))]
    if before != state.prefs.plugin_themes {
        let snapshot = discover_plugins();
        let _ = std::thread::Builder::new()
            .name("suzaku-plugin-colours".into())
            .spawn(move || {
                crate::state::DesktopPreferences::update_plugin_themes(|prefs| {
                    if Arc::ptr_eq(&snapshot, &discover_plugins()) {
                        prefs.plugin_themes = snapshot
                            .iter()
                            .filter(|p| enabled_in(prefs, p))
                            .filter_map(|p| p.theme_override.clone())
                            .collect();
                    }
                });
            });
    }
}

fn apply_override(base: &mut PhoenixTheme, ov: &PluginThemeOverride) {
    let color = |hex: &Option<String>| {
        hex.as_deref()
            .and_then(parse_hex_rgb)
            .map(|(r, g, b)| rgba(r, g, b, 1.0))
    };
    if let Some(accent) = color(&ov.accent) {
        base.accent = accent;
        base.selection = accent;
    }
    if let Some(fill) = color(&ov.accent_fill) {
        base.accent_fill = fill;
    }
    if base.dark {
        let palette = *base;
        let readable = |hex| color(hex).filter(|&bg| palette.readable_surface(bg));
        base.bg = readable(&ov.bg).unwrap_or(base.bg);
        base.surface = readable(&ov.surface).unwrap_or(base.surface);
        base.sidebar = readable(&ov.sidebar).unwrap_or(base.sidebar);
        base.card = readable(&ov.card).unwrap_or(base.card);
    }
}

pub fn apply_plugin_theme_overrides(state: &DesktopState, mut base: PhoenixTheme) -> PhoenixTheme {
    if state.plugin_starting {
        for ov in &state.prefs.plugin_themes {
            apply_override(&mut base, ov);
        }
    } else {
        let plugins = discover_plugins();
        for ov in active_themes(state, &plugins) {
            apply_override(&mut base, ov);
        }
    }
    base.ensure_action_contrast();
    base
}

struct DepthGuard;

impl DepthGuard {
    fn enter() -> Result<Self, String> {
        let prev = PLUGIN_EXEC_DEPTH.with(std::cell::Cell::get);
        if prev >= MAX_PLUGIN_DEPTH {
            return Err("Plugin recursion depth limit exceeded".to_string());
        }
        PLUGIN_EXEC_DEPTH.with(|d| d.set(prev + 1));
        Ok(Self)
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        PLUGIN_EXEC_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Runs a plugin's declared action (declarative `AppAction` or off-thread timed JSON script hook).
pub fn run_plugin_action(
    state: &mut DesktopState,
    plugin_id: &str,
    action_id: &str,
) -> Result<String, String> {
    run_plugin_action_with_origin(state, plugin_id, action_id, ActionOrigin::User)
}

/// Runs a plugin action while enforcing origin safety: MCP callers may never invoke external
/// subprocess `command` hooks, and `action_id` must match an explicit declared action.
pub fn run_plugin_action_with_origin(
    state: &mut DesktopState,
    plugin_id: &str,
    action_id: &str,
    origin: ActionOrigin,
) -> Result<String, String> {
    let _depth = DepthGuard::enter()?;
    let plugins = discover_plugins();
    let plugin = plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .ok_or_else(|| format!("Plugin `{plugin_id}` not found"))?;
    if !enabled(state, plugin) {
        return Err(format!("Plugin `{}` is disabled", plugin.name));
    }
    let act = if action_id.is_empty() && plugin.actions.len() == 1 {
        plugin.actions[0].clone()
    } else {
        plugin
            .actions
            .iter()
            .find(|a| a.id == action_id)
            .cloned()
            .ok_or_else(|| format!("Action `{action_id}` not found in plugin `{}`", plugin.name))?
    };

    if !act.actions.is_empty() {
        let mut last_msg = format!("Executed {} · {}", plugin.name, act.label);
        for app_action in act.actions {
            let resp = apply_app_action_with_origin(state, app_action, origin);
            if !resp.ok {
                return Err(resp.message);
            }
            if !resp.message.is_empty() {
                last_msg = resp.message;
            }
        }
        return Ok(last_msg);
    }

    if let Some(app_action) = act.action {
        let resp = apply_app_action_with_origin(state, app_action, origin);
        return if resp.ok {
            Ok(resp.message)
        } else {
            Err(resp.message)
        };
    }

    if let Some(wasm_rel) = act.wasm.as_deref() {
        let root_dir = plugin
            .root_dir
            .as_deref()
            .ok_or_else(|| format!("WASM plugin `{}` has no plugin directory", plugin.name))?;
        let wasm_path = resolve_plugin_wasm_path(root_dir, wasm_rel)?;
        let payload = json!({
            "plugin_id": plugin.id,
            "action_id": act.id,
            "state": crate::app_control::snapshot_app_state_for_origin(state, origin),
        });
        let input_json = serde_json::to_string(&payload)
            .map_err(|e| format!("Failed to serialize WASM plugin input: {e}"))?;
        let waker = state.waker.clone();
        let label = act.label.clone();
        let library_generation = crate::state::current_library_generation();
        let inbox = PLUGIN_HOOK_INBOX.get_or_init(|| Mutex::new(Vec::new()));
        std::thread::Builder::new()
            .name(format!("suzaku-wasm-{}", plugin.id))
            .spawn(move || {
                let engine = WASM_ENGINE.get_or_init(phoenix_wasm::WasmEngine::new);
                let completion = match engine.run_file(
                    &wasm_path,
                    &input_json,
                    phoenix_wasm::WasmLimits::default(),
                ) {
                    Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                        Ok(output) => {
                            let toast = output
                                .get("toast")
                                .and_then(Value::as_str)
                                .unwrap_or("WASM plugin completed")
                                .to_string();
                            let actions = output
                                .get("actions")
                                .and_then(|v| {
                                    serde_json::from_value::<Vec<AppAction>>(v.clone()).ok()
                                })
                                .unwrap_or_default();
                            PluginHookCompletion {
                                toast,
                                actions,
                                origin,
                                library_generation,
                            }
                        }
                        Err(err) => PluginHookCompletion {
                            toast: format!("{label} returned invalid JSON: {err}"),
                            actions: Vec::new(),
                            origin,
                            library_generation,
                        },
                    },
                    Err(err) => PluginHookCompletion {
                        toast: format!("{label} failed: {err}"),
                        actions: Vec::new(),
                        origin,
                        library_generation,
                    },
                };
                if let Ok(mut guard) = inbox.lock() {
                    guard.push(completion);
                }
                if let Some(w) = waker {
                    w();
                }
            })
            .map_err(|e| format!("Failed to spawn WASM plugin worker: {e}"))?;
        let started = format!("Running {} · {}…", plugin.name, act.label);
        state.status_toast = Some(started.clone());
        return Ok(started);
    }

    if !act.command.is_empty() {
        if origin == ActionOrigin::Mcp {
            return Err(
                "External plugin command hooks cannot be executed via MCP for security".to_string(),
            );
        }
        plugin.validate_security()?;
        if !plugin.capabilities.contains(&PluginCapability::CommandHook) {
            return Err(format!(
                "Plugin `{}` is not permitted to run host commands (missing `CommandHook` capability)",
                plugin.display_name()
            ));
        }
        validate_action_command(&act.command)?;

        let fingerprint = command_approval_fingerprint(plugin, &act)?;
        if !is_command_approved_for_fingerprint(plugin, &act, &fingerprint) {
            state.plugin_store_ui.pending_command_confirm =
                Some(crate::plugin_store_ui::PendingCommandConfirm {
                    plugin_id: plugin.id.clone(),
                    plugin_name: plugin.display_name().to_string(),
                    action_id: act.id.clone(),
                    action_label: act.label.clone(),
                    command: act.command.clone(),
                    cwd: plugin.root_dir.clone(),
                    fingerprint,
                    origin,
                });
            state.open_settings(crate::state::SettingsTab::Plugins);
            return Err(format!(
                "Confirm running host command for “{} · {}” in Settings → Plugins",
                plugin.display_name(),
                act.label
            ));
        }
        return spawn_external_hook_worker(state, plugin, &act, origin);
    }

    Ok(format!("Executed {} · {}", plugin.name, act.label))
}

fn spawn_external_hook_worker(
    state: &mut DesktopState,
    plugin: &PluginManifest,
    act: &PluginActionDef,
    origin: ActionOrigin,
) -> Result<String, String> {
    let cmd = act.command.clone();
    let cwd = plugin.root_dir.clone();
    let payload = json!({
        "plugin_id": plugin.id,
        "action_id": act.id,
        "state": crate::app_control::snapshot_app_state_for_origin(state, origin),
    });
    let waker = state.waker.clone();
    let label = act.label.clone();
    let library_generation = crate::state::current_library_generation();
    let inbox = PLUGIN_HOOK_INBOX.get_or_init(|| Mutex::new(Vec::new()));
    std::thread::Builder::new()
        .name(format!("suzaku-plugin-{}", plugin.id))
        .spawn(move || {
            let completion = match run_external_hook(&cmd, cwd.as_deref(), &payload) {
                Ok(output) => {
                    let toast = output
                        .get("toast")
                        .and_then(Value::as_str)
                        .unwrap_or("Plugin hook completed")
                        .to_string();
                    let actions = output
                        .get("actions")
                        .and_then(|v| serde_json::from_value::<Vec<AppAction>>(v.clone()).ok())
                        .unwrap_or_default();
                    PluginHookCompletion {
                        toast,
                        actions,
                        origin,
                        library_generation,
                    }
                }
                Err(err) => PluginHookCompletion {
                    toast: format!("{label} failed: {err}"),
                    actions: Vec::new(),
                    origin,
                    library_generation,
                },
            };
            if let Ok(mut guard) = inbox.lock() {
                guard.push(completion);
            }
            if let Some(w) = waker {
                w();
            }
        })
        .map_err(|e| format!("Failed to spawn plugin worker: {e}"))?;
    let started = format!("Running {} · {}…", plugin.name, act.label);
    state.status_toast = Some(started.clone());
    Ok(started)
}

/// Confirms and runs the pending host OS command action after explicit user approval in Settings.
/// When `remember` is `true`, persists the approval bound to the current manifest/command digest.
pub fn confirm_pending_command_action(state: &mut DesktopState, remember: bool) {
    let Some(pending) = state.plugin_store_ui.pending_command_confirm.take() else {
        return;
    };
    let plugins = discover_plugins();
    let Some(plugin) = plugins.iter().find(|p| p.id == pending.plugin_id) else {
        state.status_toast = Some(format!(
            "Plugin `{}` is no longer installed",
            pending.plugin_id
        ));
        return;
    };
    if !enabled(state, plugin) {
        state.status_toast = Some(format!("Plugin `{}` is disabled", plugin.display_name()));
        return;
    }
    if let Err(err) = plugin.validate_security() {
        state.status_toast = Some(err);
        return;
    }
    if !plugin.capabilities.contains(&PluginCapability::CommandHook) {
        state.status_toast = Some(format!(
            "Plugin `{}` does not declare the `CommandHook` capability",
            plugin.display_name()
        ));
        return;
    }
    let Some(act) = plugin.actions.iter().find(|a| a.id == pending.action_id) else {
        state.status_toast = Some(format!(
            "Action `{}` no longer exists in `{}`",
            pending.action_id,
            plugin.display_name()
        ));
        return;
    };
    let current_fp = match command_approval_fingerprint(plugin, act) {
        Ok(fp) => fp,
        Err(err) => {
            state.status_toast = Some(err);
            return;
        }
    };
    if current_fp != pending.fingerprint || act.command != pending.command {
        state.status_toast = Some(
            "Plugin manifest or command changed before confirmation; please trigger the action again to review."
                .to_string(),
        );
        return;
    }
    if remember && let Err(err) = approve_plugin_command(plugin, act) {
        state.status_toast = Some(err);
        return;
    }
    match spawn_external_hook_worker(state, plugin, act, pending.origin) {
        Ok(msg) => {
            state.status_toast = Some(msg);
        }
        Err(err) => {
            state.status_toast = Some(err);
        }
    }
}

/// Cancels a pending host OS command confirmation without executing anything.
pub fn cancel_pending_command_action(state: &mut DesktopState) {
    state.plugin_store_ui.pending_command_confirm = None;
    state.status_toast = Some("Cancelled plugin command".to_string());
}

/// Drains finished background plugin hook completions on the UI thread in `on_poll`.
pub fn drain_plugin_completions(state: &mut DesktopState) -> bool {
    let Some(inbox) = PLUGIN_HOOK_INBOX.get() else {
        return false;
    };
    let done: Vec<PluginHookCompletion> = {
        let Ok(mut guard) = inbox.lock() else {
            return false;
        };
        if guard.is_empty() {
            return false;
        }
        std::mem::take(&mut *guard)
    };
    let mut applied_any = false;
    let current_gen = crate::state::current_library_generation();
    for item in done {
        if item.library_generation != current_gen {
            continue;
        }
        applied_any = true;
        let mut summary = item.toast;
        for act in item.actions {
            if matches!(act, AppAction::ManagePlugin { .. }) {
                continue;
            }
            let r = apply_app_action_with_origin(state, act, item.origin);
            if !r.message.is_empty() {
                summary = r.message;
            }
        }
        state.status_toast = Some(summary);
    }
    applied_any
}

/// Resolves a relative `.wasm` path strictly inside `root_dir`, rejecting traversal and symlinks
/// on both intermediate directories and the final file.
fn resolve_plugin_wasm_path(root_dir: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel.is_empty()
        || rel_path.is_absolute()
        || rel_path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(format!("Unsafe WASM module path `{rel}`"));
    }
    if !rel_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("wasm"))
    {
        return Err(format!("WASM module `{rel}` must end in .wasm"));
    }
    let mut cursor = root_dir.to_path_buf();
    for comp in rel_path.components() {
        if let std::path::Component::Normal(part) = comp {
            cursor.push(part);
            let meta = std::fs::symlink_metadata(&cursor)
                .map_err(|e| format!("WASM module `{rel}` missing: {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!("WASM module `{rel}` must not traverse symlinks"));
            }
        }
    }
    let meta = std::fs::symlink_metadata(&cursor)
        .map_err(|e| format!("WASM module `{rel}` missing: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("WASM module `{rel}` must be a regular file"));
    }
    let canon_root = std::fs::canonicalize(root_dir)
        .map_err(|e| format!("Cannot resolve plugin folder: {e}"))?;
    let canon_file = std::fs::canonicalize(&cursor)
        .map_err(|e| format!("Cannot resolve WASM module `{rel}`: {e}"))?;
    if !canon_file.starts_with(&canon_root) {
        return Err(format!("WASM module `{rel}` escapes plugin directory"));
    }
    Ok(canon_file)
}

/// Executes an out-of-process plugin script hook via [`phoenix_proc::TreeChild`] (managed process
/// group / Windows Job Object) with JSON on stdin and bounded stdout/stderr readers, enforcing
/// [`EXTERNAL_HOOK_TIMEOUT`] and full process-tree teardown on timeout or completion.
fn run_external_hook(cmd: &[String], cwd: Option<&Path>, payload: &Value) -> Result<Value, String> {
    run_external_hook_with_timeout(cmd, cwd, payload, EXTERNAL_HOOK_TIMEOUT)
}

fn read_bounded<R: Read>(reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = reader.take(limit as u64).read_to_end(&mut out);
    out
}

fn run_external_hook_with_timeout(
    cmd: &[String],
    cwd: Option<&Path>,
    payload: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    validate_action_command(cmd)?;
    let (program, args) = cmd
        .split_first()
        .ok_or_else(|| "Empty plugin command".to_string())?;
    let spawn_with = |prog: &str, extra_prefix: &[&str]| -> std::io::Result<TreeChild> {
        let mut builder = Command::new(prog);
        builder.args(extra_prefix).args(args);
        if let Some(dir) = cwd {
            builder.current_dir(dir);
        }
        TreeChild::spawn_piped_stdin(&mut builder)
    };
    let mut child = match spawn_with(program, &[]) {
        Ok(child) => child,
        Err(e)
            if cfg!(windows)
                && program == "python3"
                && e.kind() == std::io::ErrorKind::NotFound =>
        {
            spawn_with("python", &[])
                .or_else(|_| spawn_with("py", &["-3"]))
                .map_err(|e2| {
                    format!("Failed to spawn plugin `{program}` (tried python/py): {e2}")
                })?
        }
        Err(e) => return Err(format!("Failed to spawn plugin `{program}`: {e}")),
    };

    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    let stdin_handle = child.take_stdin().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        })
    });
    let stdout_handle = child
        .take_stdout()
        .map(|stdout| std::thread::spawn(move || read_bounded(stdout, MAX_HOOK_OUTPUT_BYTES)));
    let stderr_handle = child
        .take_stderr()
        .map(|stderr| std::thread::spawn(move || read_bounded(stderr, MAX_HOOK_OUTPUT_BYTES)));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    child.terminate_tree();
                    let grace = Instant::now() + Duration::from_millis(150);
                    while Instant::now() < grace {
                        if child.try_wait().ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    child.kill_tree();
                    let _ = child.wait();
                    drop(child);
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    return Err(format!(
                        "Plugin `{program}` timed out after {}s",
                        timeout.as_secs().max(1)
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                child.kill_tree();
                drop(child);
                return Err(format!("Plugin wait failed: {e}"));
            }
        }
    };

    // Explicitly drop TreeChild so any lingering descendant process in the process group / Job
    // Object is terminated cleanly before returning.
    drop(child);

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        return Err(format!("Plugin exited {status}: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    if stdout.trim().is_empty() {
        return Ok(json!({ "toast": "Plugin hook completed" }));
    }
    serde_json::from_str(&stdout).map_err(|e| format!("Invalid plugin JSON response: {e}"))
}

// ── Plugin installer: local files / folders and any external repo or URL ────────────────

/// Official community plugin repository (pre-filled by Settings → Plugins).
pub const OFFICIAL_PLUGIN_REPO: &str = "https://github.com/Fredddi43/suzaku-plugins";

/// Largest `plugin.json` accepted from a URL.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
/// Caps on a plugin folder copied into `<data_dir>/plugins/<id>/`.
const MAX_PLUGIN_FILES: usize = 2_000;
const MAX_PLUGIN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PLUGIN_DEPTH_DIRS: usize = 8;
/// Wall-clock limit of a shallow `git clone`.
const GIT_CLONE_TIMEOUT: Duration = Duration::from_secs(120);

/// Where a plugin URL points, as [`classify_plugin_url`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    /// A direct `http(s)://…/plugin.json` (or any `.json`) manifest download.
    ManifestUrl(String),
    /// A git repository cloned shallow: `clone_url`, an optional branch, a sub-directory to
    /// look in, and (for GitHub) `owner/repo` for the raw-file fallback without `git`.
    GitRepo {
        clone_url: String,
        branch: Option<String>,
        subdir: Option<String>,
        github: Option<String>,
    },
}

/// A plugin id is a folder name matching `^[a-z0-9][a-z0-9_-]{0,63}$` (shared with
/// `phoenix-core::plugin_store` and `registry/schema.json`).
pub fn is_valid_plugin_id(id: &str) -> bool {
    phoenix_core::plugin_store::is_valid_plugin_id(id)
}

fn is_repo_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.starts_with('-')
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn safe_subdir(parts: &[&str]) -> Result<Option<String>, String> {
    if parts.is_empty() {
        return Ok(None);
    }
    if parts.iter().any(|p| !is_repo_segment(p)) {
        return Err("The repository sub-folder has an unsafe path segment".to_string());
    }
    Ok(Some(parts.join("/")))
}

/// Reads what the user typed into the installer: `owner/repo`, any `https://` git URL
/// (GitHub, GitLab, Gitea, self-hosted `….git`), a GitHub `tree/<branch>/<dir>` or
/// `blob/<branch>/…/plugin.json` link, or a direct `.json` manifest URL. Anything that isn't
/// `https://` (`http:`, `file:`, `ssh:`, `git@…`, an argument-looking `-x`) is refused.
pub fn classify_plugin_url(input: &str) -> Result<PluginSource, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Enter a repository or plugin.json URL".to_string());
    }
    if raw.starts_with('-') || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("That doesn't look like a URL".to_string());
    }
    // `owner/repo` shorthand → GitHub.
    if !raw.contains(':') {
        let parts: Vec<&str> = raw.trim_end_matches('/').split('/').collect();
        if parts.len() == 2 && parts.iter().all(|p| is_repo_segment(p)) {
            let repo = parts[1].trim_end_matches(".git");
            return Ok(PluginSource::GitRepo {
                clone_url: format!("https://github.com/{}/{repo}.git", parts[0]),
                branch: None,
                subdir: None,
                github: Some(format!("{}/{repo}", parts[0])),
            });
        }
        return Err("Use owner/repo or a full https:// URL".to_string());
    }
    let lower = raw.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &raw[8..]
    } else {
        return Err("Only https:// plugin URLs are allowed".to_string());
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() || host.contains('@') || host.starts_with('-') {
        return Err("The URL has no usable host".to_string());
    }
    let path = path.trim_end_matches('/');
    if path.split('/').any(|seg| seg == "..") {
        return Err("The URL path must not contain `..`".to_string());
    }
    if path.to_ascii_lowercase().ends_with(".json") {
        let host_l = host.to_ascii_lowercase();
        // A GitHub `blob` page link → its raw file.
        if host_l == "github.com" {
            let segs: Vec<&str> = path.split('/').collect();
            if segs.len() >= 5 && segs[2] == "blob" {
                return Ok(PluginSource::ManifestUrl(format!(
                    "https://raw.githubusercontent.com/{}/{}/{}",
                    segs[0],
                    segs[1],
                    segs[3..].join("/")
                )));
            }
        }
        return Ok(PluginSource::ManifestUrl(
            raw.split('#').next().unwrap_or(raw).to_string(),
        ));
    }
    let host_l = host.to_ascii_lowercase();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if (host_l == "github.com" || host_l == "www.github.com") && segs.len() >= 2 {
        if !is_repo_segment(segs[0]) || !is_repo_segment(segs[1]) {
            return Err("Not a valid GitHub owner/repo".to_string());
        }
        let repo = segs[1].trim_end_matches(".git");
        let (branch, subdir) = if segs.len() >= 4 && segs[2] == "tree" {
            if !is_repo_segment(segs[3]) {
                return Err("Not a valid branch name".to_string());
            }
            (Some(segs[3].to_string()), safe_subdir(&segs[4..])?)
        } else {
            (None, None)
        };
        return Ok(PluginSource::GitRepo {
            clone_url: format!("https://github.com/{}/{repo}.git", segs[0]),
            branch,
            subdir,
            github: Some(format!("{}/{repo}", segs[0])),
        });
    }
    // GitLab-style `/-/tree/<branch>/<dir>` links.
    if let Some(pos) = segs.iter().position(|s| *s == "-")
        && segs.get(pos + 1) == Some(&"tree")
        && let Some(branch) = segs.get(pos + 2)
    {
        if !is_repo_segment(branch) {
            return Err("Not a valid branch name".to_string());
        }
        let scheme = &raw[..raw.find("://").unwrap_or(0) + 3];
        return Ok(PluginSource::GitRepo {
            clone_url: format!("{scheme}{host}/{}.git", segs[..pos].join("/")),
            branch: Some((*branch).to_string()),
            subdir: safe_subdir(&segs[pos + 3..])?,
            github: None,
        });
    }
    if segs.is_empty() {
        return Err("The URL names no repository".to_string());
    }
    Ok(PluginSource::GitRepo {
        clone_url: raw.trim_end_matches('/').to_string(),
        branch: None,
        subdir: None,
        github: None,
    })
}

/// Parses and validates a `plugin.json` body (including `CommandHook` capability and host
/// command safety checks).
pub fn parse_plugin_manifest(raw: &str) -> Result<PluginManifest, String> {
    let manifest: PluginManifest =
        serde_json::from_str(raw).map_err(|e| format!("Invalid plugin.json: {e}"))?;
    if !is_valid_plugin_id(&manifest.id) {
        return Err(format!(
            "Invalid plugin id `{}` (use lowercase letters, digits, - and _)",
            manifest.id
        ));
    }
    if manifest.name.trim().is_empty() {
        return Err("plugin.json needs a name".to_string());
    }
    if builtin_plugins().iter().any(|p| p.id == manifest.id) {
        return Err(format!("`{}` is a built-in plugin id", manifest.id));
    }
    manifest.validate_security()?;
    Ok(manifest)
}

/// Copies `src` into `dest` (regular files and folders only: symlinks are skipped), within
/// the size, count and depth caps.
fn copy_plugin_tree(
    src: &Path,
    dest: &Path,
    depth: usize,
    budget: &mut (usize, u64),
) -> Result<(), String> {
    if depth > MAX_PLUGIN_DEPTH_DIRS {
        return Err("The plugin folder is nested too deeply".to_string());
    }
    std::fs::create_dir_all(dest).map_err(|e| format!("Cannot create {}: {e}", dest.display()))?;
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("Cannot read {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if name_s == ".git" || name_s == ".." || name_s == "." {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dest.join(&name);
        if meta.is_dir() {
            copy_plugin_tree(&entry.path(), &target, depth + 1, budget)?;
        } else if meta.is_file() {
            budget.0 += 1;
            budget.1 += meta.len();
            if budget.0 > MAX_PLUGIN_FILES || budget.1 > MAX_PLUGIN_BYTES {
                return Err("The plugin folder is too large to install".to_string());
            }
            std::fs::copy(entry.path(), &target)
                .map_err(|e| format!("Cannot copy {}: {e}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Installs a plugin from a local `plugin.json` file or a folder holding one into
/// `plugins_root/<id>/` (replacing an older copy). A `plugin.json` brings its folder along
/// (scripts, assets); any other `.json` file is installed as a single manifest. The plugin
/// stays disabled until the user switches it on.
pub fn install_plugin_from_path_into(
    source: &Path,
    plugins_root: &Path,
) -> Result<PluginManifest, String> {
    let meta = std::fs::symlink_metadata(source)
        .map_err(|e| format!("Cannot read {}: {e}", source.display()))?;
    if meta.file_type().is_symlink() {
        return Err("Symlinked plugin sources are not installed".to_string());
    }
    let (manifest_path, folder) = if meta.is_dir() {
        (source.join("plugin.json"), Some(source.to_path_buf()))
    } else {
        let is_plugin_json = source
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("plugin.json"));
        let is_json = source
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            return Err("Pick a plugin.json file or a plugin folder".to_string());
        }
        (
            source.to_path_buf(),
            if is_plugin_json {
                source.parent().map(Path::to_path_buf)
            } else {
                None
            },
        )
    };
    let raw = read_manifest(&manifest_path)?;
    let mut manifest = parse_plugin_manifest(&raw)?;
    std::fs::create_dir_all(plugins_root)
        .map_err(|e| format!("Cannot create {}: {e}", plugins_root.display()))?;
    let dest = plugins_root.join(&manifest.id);
    let staging = plugins_root.join(format!(".installing-{}", manifest.id));
    let _ = std::fs::remove_dir_all(&staging);
    let copied = match &folder {
        Some(dir) => copy_plugin_tree(dir, &staging, 0, &mut (0, 0)),
        None => std::fs::create_dir_all(&staging)
            .map_err(|e| format!("Cannot create {}: {e}", staging.display())),
    };
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    // The manifest always lands as `plugin.json`, whatever the picked file was called.
    if let Err(e) = std::fs::write(staging.join("plugin.json"), raw.as_bytes()) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(format!("Cannot write plugin.json: {e}"));
    }
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&staging, &dest).map_err(|e| {
        let _ = std::fs::remove_dir_all(&staging);
        format!("Cannot install into {}: {e}", dest.display())
    })?;
    manifest.builtin = false;
    manifest.root_dir = Some(dest);
    Ok(manifest)
}

/// Every `plugin.json` a checked-out repository offers: its root, then `plugins/*/` and `*/`.
fn find_repo_manifests(root: &Path) -> Vec<PathBuf> {
    if root.join("plugin.json").is_file() {
        return vec![root.to_path_buf()];
    }
    let mut out = Vec::new();
    for base in [root.join("plugins"), root.to_path_buf()] {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir())
                    && !e.file_name().to_string_lossy().starts_with('.')
            })
            .map(|e| e.path())
            .filter(|p| p.join("plugin.json").is_file())
            .collect();
        dirs.sort();
        out.extend(dirs);
        if !out.is_empty() {
            break;
        }
    }
    out
}

/// Installs every plugin a checked-out tree offers into `plugins_root`.
pub fn install_plugins_from_tree(
    root: &Path,
    plugins_root: &Path,
) -> Result<Vec<PluginManifest>, String> {
    let dirs = find_repo_manifests(root);
    if dirs.is_empty() {
        return Err("No plugin.json found at the repository root or under plugins/*/".to_string());
    }
    let mut installed = Vec::new();
    let mut errors = Vec::new();
    for dir in dirs {
        match install_plugin_from_path_into(&dir, plugins_root) {
            Ok(m) => installed.push(m),
            Err(e) => errors.push(e),
        }
    }
    if installed.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(installed)
}

fn check_https_redirect_target(url: &reqwest::Url) -> Result<(), &'static str> {
    if url.scheme() == "https" {
        Ok(())
    } else {
        Err("Refusing redirect to non-https:// URL")
    }
}

fn https_only_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("Too many redirects")
        } else if let Err(msg) = check_https_redirect_target(attempt.url()) {
            attempt.error(msg)
        } else {
            attempt.follow()
        }
    })
}

fn http_get_capped(url: &str, cap: usize) -> Result<Vec<u8>, String> {
    if !url.to_ascii_lowercase().starts_with("https://") {
        return Err("Only https:// plugin URLs are allowed".to_string());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Network setup failed: {e}"))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(https_only_redirect_policy())
        .build()
        .map_err(|e| format!("Network setup failed: {e}"))?;
    rt.block_on(async {
        let mut resp = client
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("Download failed: {e}"))?;
        if resp.content_length().is_some_and(|len| len > cap as u64) {
            return Err("The download is larger than 1 MiB".to_string());
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Download failed: {e}"))?
        {
            if buf.len() + chunk.len() > cap {
                return Err("The download is larger than 1 MiB".to_string());
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    })
}

/// A fresh, empty temp directory for one install.
fn install_temp_dir() -> Result<PathBuf, String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("suzaku-plugin-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create a temp folder: {e}"))?;
    Ok(dir)
}

/// `git clone --depth 1` with no prompts, no console window and a hard timeout. `Ok(false)`
/// when `git` isn't installed.
fn git_clone_shallow(url: &str, branch: Option<&str>, dest: &Path) -> Result<bool, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("core.symlinks=false")
        .arg("-c")
        .arg("protocol.file.allow=never")
        .arg("-c")
        .arg("protocol.http.allow=never")
        .arg("clone")
        .arg("--depth")
        .arg("1")
        .arg("--quiet");
    if let Some(b) = branch {
        cmd.arg(format!("--branch={b}"));
    }
    cmd.arg("--")
        .arg(url)
        .arg(dest)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("Cannot run git: {e}")),
    };
    let deadline = Instant::now() + GIT_CLONE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(true);
                }
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    use std::io::Read;
                    let _ = e.read_to_string(&mut err);
                }
                let line = err
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("git clone failed");
                return Err(line.trim().to_string());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("git clone timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("git wait failed: {e}")),
        }
    }
}

/// Installs plugins from any URL [`classify_plugin_url`] accepts into `plugins_root`:
/// a manifest download, or a shallow clone (falling back to GitHub's raw `plugin.json` when
/// `git` isn't installed). Blocking: run it off the UI thread.
pub fn install_plugin_from_url_into(
    url: &str,
    plugins_root: &Path,
) -> Result<Vec<PluginManifest>, String> {
    let source = classify_plugin_url(url)?;
    let tmp = install_temp_dir()?;
    let result = (|| match source {
        PluginSource::ManifestUrl(u) => {
            let bytes = http_get_capped(&u, MAX_MANIFEST_BYTES)?;
            let path = tmp.join("plugin.json");
            std::fs::write(&path, bytes).map_err(|e| format!("Cannot save plugin.json: {e}"))?;
            // A lone downloaded manifest: install the manifest only, never the temp folder.
            let single = tmp.join("manifest.json");
            std::fs::rename(&path, &single)
                .map_err(|e| format!("Cannot stage plugin.json: {e}"))?;
            install_plugin_from_path_into(&single, plugins_root).map(|m| vec![m])
        }
        PluginSource::GitRepo {
            clone_url,
            branch,
            subdir,
            github,
        } => {
            let checkout = tmp.join("repo");
            if git_clone_shallow(&clone_url, branch.as_deref(), &checkout)? {
                let root = match &subdir {
                    Some(sub) => checkout.join(sub),
                    None => checkout.clone(),
                };
                return install_plugins_from_tree(&root, plugins_root);
            }
            let Some(repo) = github else {
                return Err("git is not installed; only GitHub repos or direct plugin.json URLs work without it".to_string());
            };
            let branch = branch.unwrap_or_else(|| "HEAD".to_string());
            let prefix = subdir.map(|s| format!("{s}/")).unwrap_or_default();
            let raw =
                format!("https://raw.githubusercontent.com/{repo}/{branch}/{prefix}plugin.json");
            let bytes = http_get_capped(&raw, MAX_MANIFEST_BYTES)?;
            let single = tmp.join("manifest.json");
            std::fs::write(&single, bytes).map_err(|e| format!("Cannot save plugin.json: {e}"))?;
            install_plugin_from_path_into(&single, plugins_root).map(|m| vec![m])
        }
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn installed_toast(names: &[String]) -> String {
    match names {
        [one] => format!("Installed plugin “{one}” — switch it on below"),
        many => format!("Installed {} plugins — switch them on below", many.len()),
    }
}

/// Local copies and discovery use the same worker and completion as URL installs.
pub fn begin_install_plugin_path(state: &mut DesktopState, source: PathBuf) {
    begin_install(state, "Installing plugin…".into(), move || {
        let root = plugins_dir().ok_or("Could not find the Suzaku data folder.")?;
        install_plugin_from_path_into(&source, &root).map(|m| vec![m])
    });
}

/// A freshly installed plugin always starts switched off, even when an older copy with the
/// same id had been enabled: its code may have changed. Any previously persisted host command
/// approvals for these plugin IDs are also revoked.
pub(crate) fn disable_reinstalled(state: &mut DesktopState, ids: &[String]) {
    revoke_plugin_command_approvals(ids);
    if state
        .plugin_store_ui
        .pending_command_confirm
        .as_ref()
        .is_some_and(|p| ids.contains(&p.plugin_id))
    {
        state.plugin_store_ui.pending_command_confirm = None;
    }
    let before = state.prefs.enabled_plugins.len();
    state.prefs.enabled_plugins.retain(|p| !ids.contains(p));
    if state.prefs.enabled_plugins.len() != before {
        remember_theme(state);
        state.save_prefs();
    }
}

/// Cleans up preference and UI state after uninstalling one or more plugins (removes them from
/// both `enabled_plugins` and `disabled_plugins`, revokes persisted command approvals, closes any
/// expanded config panel or open runner panel for uninstalled plugins, updates the persisted theme
/// cache, and saves preferences if anything changed).
pub(crate) fn cleanup_uninstalled_plugins(state: &mut DesktopState, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    revoke_plugin_command_approvals(ids);
    if state
        .plugin_store_ui
        .pending_command_confirm
        .as_ref()
        .is_some_and(|p| ids.contains(&p.plugin_id))
    {
        state.plugin_store_ui.pending_command_confirm = None;
    }
    let before_enabled = state.prefs.enabled_plugins.len();
    let before_disabled = state.prefs.disabled_plugins.len();
    state.prefs.enabled_plugins.retain(|p| !ids.contains(p));
    state.prefs.disabled_plugins.retain(|p| !ids.contains(p));
    if state
        .plugin_config_expanded
        .as_ref()
        .is_some_and(|open| ids.contains(open))
    {
        state.plugin_config_expanded = None;
    }
    if state
        .runner_panel
        .as_ref()
        .is_some_and(|open| ids.contains(open))
    {
        state.close_runner_panel();
    }
    if state.prefs.enabled_plugins.len() != before_enabled
        || state.prefs.disabled_plugins.len() != before_disabled
    {
        remember_theme(state);
        state.save_prefs();
    }
}

/// Removes a manually-placed plugin directory `dir` only if it is a direct, non-symlink child of
/// `<data_dir>/plugins/` whose `plugin.json` declares `plugin_id`.
pub(crate) fn remove_contained_plugin_dir(
    data_dir: &Path,
    plugin_id: &str,
    dir: &Path,
) -> Result<bool, String> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(format!("Invalid plugin id `{plugin_id}`"));
    }
    if phoenix_core::plugin_store::is_reserved_builtin_plugin_id(plugin_id) {
        return Err(format!(
            "Built-in plugin `{plugin_id}` cannot be uninstalled"
        ));
    }
    let plugins_root = data_dir.join("plugins");
    let root_meta = match std::fs::symlink_metadata(&plugins_root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("Failed to inspect plugins folder: {err}")),
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("Plugins directory must be a regular directory".to_string());
    }
    let canon_root = std::fs::canonicalize(&plugins_root)
        .map_err(|e| format!("Failed to resolve plugins folder: {e}"))?;

    let target_meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(format!("Failed to inspect plugin folder: {err}")),
    };
    if target_meta.file_type().is_symlink() {
        return Err("Refusing to remove a symlinked plugin directory".to_string());
    }
    if !target_meta.is_dir() {
        return Err("Plugin path is not a directory".to_string());
    }
    let canon_target =
        std::fs::canonicalize(dir).map_err(|e| format!("Failed to resolve plugin folder: {e}"))?;
    if canon_target.parent() != Some(canon_root.as_path())
        || !canon_target.starts_with(&canon_root)
        || canon_target == canon_root
    {
        return Err("Plugin directory escapes the plugins folder".to_string());
    }

    let manifest_raw = read_manifest(&canon_target.join("plugin.json"))?;
    let manifest: PluginManifest =
        serde_json::from_str(&manifest_raw).map_err(|e| format!("Invalid plugin.json: {e}"))?;
    if manifest.id != plugin_id {
        return Err(format!(
            "Plugin folder manifest id `{}` does not match `{plugin_id}`",
            manifest.id
        ));
    }

    std::fs::remove_dir_all(&canon_target)
        .map_err(|e| format!("Failed to remove plugin directory: {e}"))?;
    Ok(true)
}

/// Safely uninstalls any non-built-in plugin (local, URL-installed, or store-installed) from
/// `<data_dir>/plugins/` and removes any store origin record in `plugin_sources.json`.
pub fn uninstall_plugin_from_data_dir(
    data_dir: &Path,
    plugin_id: &str,
    root_dir: Option<&Path>,
) -> Result<bool, String> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(format!("Invalid plugin id `{plugin_id}`"));
    }
    if phoenix_core::plugin_store::is_reserved_builtin_plugin_id(plugin_id) {
        return Err(format!(
            "Built-in plugin `{plugin_id}` cannot be uninstalled"
        ));
    }

    let mut removed = phoenix_core::plugin_store::uninstall_plugin_from_disk(data_dir, plugin_id)
        .map_err(|e| e.to_string())?;
    if !removed && let Some(dir) = root_dir {
        removed = remove_contained_plugin_dir(data_dir, plugin_id, dir)?;
    }

    if let Ok(mut cfg) = phoenix_core::plugin_store::PluginSourceConfig::load(data_dir)
        && cfg.installed_sources.remove(plugin_id).is_some()
    {
        let _ = cfg.save(data_dir);
    }

    Ok(removed)
}

/// Starts installing from the URL typed in Settings → Plugins on a background thread; the
/// result lands through [`drain_plugin_install`] so the UI never waits on the network.
pub fn begin_install_plugin_url(state: &mut DesktopState) {
    let url = state.plugin_install_edit.text.trim().to_string();
    state.status_toast_filter = None;
    if let Err(e) = classify_plugin_url(&url) {
        state.status_toast = Some(e);
        return;
    }
    state.plugin_install_url = url.clone();
    begin_install(
        state,
        format!("Installing plugin from {url}…"),
        move || {
            let root = plugins_dir().ok_or("Could not find the Suzaku data folder.")?;
            install_plugin_from_url_into(&url, &root)
        },
    );
}

fn begin_install(
    state: &mut DesktopState,
    message: String,
    install: impl FnOnce() -> Result<Vec<PluginManifest>, String> + Send + 'static,
) {
    state.status_toast_filter = None;
    if state.plugin_install_job.is_some() {
        state.status_toast = Some("A plugin install is already running".to_string());
        return;
    }

    let slot: crate::state::JobSlot<PluginInstallJobResult> = std::sync::Arc::new(Mutex::new(None));
    state.plugin_install_job = Some(slot.clone());
    state.status_toast = Some(message);
    let waker = state.waker.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("suzaku-plugin-install".to_string())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(install))
                .unwrap_or_else(|_| Err("Plugin install interrupted".into()))
                .map(|list| {
                    let ids: Vec<String> = list.iter().map(|m| m.id.clone()).collect();
                    revoke_plugin_command_approvals(&ids);
                    let entries = list
                        .into_iter()
                        .map(|m| format!("{}\u{1f}{}", m.id, m.name))
                        .collect();
                    let staged = scan_plugins_staged();
                    (entries, staged)
                });
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(result);
            }
            if let Some(waker) = waker {
                waker();
            }
        })
    {
        state.plugin_install_job = None;
        state.status_toast = Some(format!(
            "Plugin install failed: could not start worker ({e})"
        ));
    }
}

/// Applies a finished background plugin install. `true` when something changed.
pub fn drain_plugin_install(state: &mut DesktopState) -> bool {
    // `Ok` carries `(id \u{1f} name entries, pre-scanned registry snapshot)`.
    let Some(slot) = state.plugin_install_job.clone() else {
        return false;
    };
    let Some(result) = slot.lock().ok().and_then(|mut g| g.take()) else {
        return false;
    };
    state.plugin_install_job = None;
    state.status_toast_filter = None;
    state.status_toast = Some(match result {
        Ok((entries, staged)) => {
            state.plugin_install_edit = rune::TextEdit::new("");
            let (ids, names): (Vec<String>, Vec<String>) = entries
                .iter()
                .map(|e| {
                    let (id, name) = e.split_once('\u{1f}').unwrap_or((e.as_str(), e.as_str()));
                    (id.to_string(), name.to_string())
                })
                .unzip();
            // Disable & revoke approvals BEFORE publishing the new manifest snapshot so no UI
            // repaint or MCP command can observe the updated manifest while still enabled.
            disable_reinstalled(state, &ids);
            publish_staged_scan(staged);
            refresh_theme_cache(state);
            installed_toast(&names)
        }
        Err(e) => format!("Plugin install failed: {e}"),
    });
    true
}

/// Both Settings entry points prepare the folder on a worker. Only the
/// platform reveal request needs a Rune transaction on the window thread.
pub fn open_plugins_folder(state: &mut DesktopState) {
    if state.plugin_folder_job.is_some() {
        return;
    }
    let job = Arc::new(OnceLock::new());
    let result = job.clone();
    let wake = state.waker.clone();
    if std::thread::Builder::new()
        .name("suzaku-plugins-folder".into())
        .spawn(move || {
            let dir = std::panic::catch_unwind(ensure_plugins_dir_with_example).unwrap_or_default();
            let _ = result.set(dir);
            if let Some(wake) = wake {
                wake();
            }
        })
        .is_ok()
    {
        state.plugin_folder_job = Some(job);
    } else {
        state.status_toast = Some("Could not start the plugin folder worker".into());
    }
}

pub fn drain_plugins_folder(state: &mut DesktopState, tx: &mut rune::Tx) -> bool {
    let Some(dir) = state.plugin_folder_job.as_ref().and_then(|job| job.get()) else {
        return false;
    };
    state.status_toast = Some(match dir {
        Some(path) => match tx.reveal_path(path) {
            Ok(_) => format!("Plugins folder: {}", path.display()),
            Err(_) => "Could not open the plugins folder".into(),
        },
        None => "The plugins folder is unavailable".into(),
    });
    state.plugin_folder_job = None;
    true
}

/// Creates a starter example plugin manifest inside `<data_dir>/plugins/example-macro/plugin.json`
/// if `<data_dir>/plugins/` does not exist yet so users immediately see how to extend Suzaku.
pub fn ensure_plugins_dir_with_example() -> Option<PathBuf> {
    let dir = plugins_dir()?;
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let sample_dir = dir.join("example-macro");
    let sample_file = sample_dir.join("plugin.json");
    if !sample_file.exists() && std::fs::create_dir_all(&sample_dir).is_ok() {
        let sample = json!({
            "id": "example-macro",
            "name": "Example Custom Macro",
            "version": "1.0.0",
            "author": "You",
            "description": "Template plugin showing declarative AppActions and external script hooks. Edit plugin.json to customize anything in Suzaku.",
            "capabilities": ["BatchMacro", "CommandHook"],
            "actions": [
                {
                    "id": "show-portraits-4star",
                    "label": "Filter 4★+ Portrait Images",
                    "description": "Filters the library to 4★+ portrait images in one click.",
                    "action": {
                        "type": "set_filter",
                        "min_rating": 4,
                        "orientation": "portrait"
                    }
                }
            ]
        });
        if let Ok(pretty) = serde_json::to_string_pretty(&sample) {
            let _ = std::fs::write(&sample_file, pretty);
        }
    }
    Some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_registry_wakes_setup_and_holds_only_plugin_requests() {
        let cache = PluginRegistry::default();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(!cache.wait_for_setup(Duration::ZERO, Arc::new(move || tx.send(()).unwrap())));
        assert!(cache.snapshot().is_none());
        let local = cache.available();
        assert!(local.is_empty());
        assert!(Arc::ptr_eq(&local, &cache.available()));
        assert!(
            cache.snapshot().is_none(),
            "still waiting for disk discovery"
        );
        for action in ["get_app_state", "manage_plugin"] {
            assert!(needs_discovery(&json!({"type": action})));
        }
        assert!(!needs_discovery(&json!({"type":"navigate"})));
        let snapshot = cache.scan(cache.reserve(), builtin_plugins).unwrap();
        rx.try_recv().unwrap();
        assert!(cache.wait_for_setup(Duration::ZERO, Arc::new(|| {})));
        assert!(Arc::ptr_eq(&snapshot, &cache.snapshot().unwrap()));
    }

    #[test]
    fn first_frame_uses_persisted_plugin_theme_with_safe_surfaces() {
        let mut state = DesktopState {
            plugin_starting: true,
            ..Default::default()
        };
        state.prefs.plugin_themes.push(PluginThemeOverride {
            accent: Some("#007070".into()),
            surface: Some("#fafafa".into()),
            bg: Some("#ffffff".into()),
            sidebar: Some("#111111".into()),
            ..Default::default()
        });
        let json = serde_json::to_string(&state.prefs).unwrap();
        state.prefs = serde_json::from_str(&json).unwrap();
        let base = PhoenixTheme::studio(true);
        let actual = apply_plugin_theme_overrides(&state, base);
        assert_eq!(actual.accent, rgba(0, 112, 112, 1.0));
        assert_eq!(actual.surface, base.surface);
        assert_eq!(actual.bg, base.bg);
        assert_eq!(actual.sidebar, rgba(17, 17, 17, 1.0));
    }

    #[test]
    fn discovery_skips_oversized_manifests_and_local_install_runs_on_worker() {
        let dir = scratch("scan-limit");
        let path = dir.join("plugin.json");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_MANIFEST_BYTES as u64 + 1)
            .unwrap();
        assert!(read_manifest(&path).unwrap_err().contains("1 MiB"));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = DesktopState {
            waker: Some(Arc::new(move || {
                tx.send(std::thread::current().id()).unwrap()
            })),
            ..Default::default()
        };
        begin_install_plugin_path(&mut state, path);
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            std::thread::current().id()
        );
        assert!(drain_plugin_install(&mut state));
        assert!(state.status_toast.unwrap().contains("failed"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn discovery_does_not_wait_for_workers_or_replace_startup_feedback() {
        let done = std::sync::Arc::new(OnceLock::new());
        let mut state = DesktopState {
            status_toast: Some("Opening library".into()),
            plugin_scan: Some(PluginScan {
                done: done.clone(),
                notify: false,
            }),
            ..Default::default()
        };
        assert!(!drain_plugin_scan(&mut state));
        done.set(Ok(Arc::new(builtin_plugins()))).unwrap();
        assert!(drain_plugin_scan(&mut state));
        assert_eq!(state.status_toast.as_deref(), Some("Opening library"));
        state.plugin_scan = Some(PluginScan {
            done: done.clone(),
            notify: false,
        });
        begin_plugin_scan(&mut state, true);
        let fresh = &state.plugin_scan.as_ref().unwrap().done;
        assert!(!Arc::ptr_eq(fresh, &done));
        let count = fresh.wait().as_ref().unwrap().len();
        assert!(drain_plugin_scan(&mut state));
        assert_eq!(
            state.status_toast.unwrap(),
            format!("Reloaded {count} plugins")
        );
        assert!(state.plugin_scan.is_none());
    }

    #[test]
    fn late_scans_cannot_overwrite_a_newer_install_or_reload() {
        let cache = PluginRegistry::default();
        let first = cache.reserve();
        let newer = cache.reserve();
        let published = cache.scan(newer, builtin_plugins).unwrap();
        assert!(Arc::ptr_eq(
            &published,
            &cache.scan(first, Vec::new).unwrap()
        ));
        assert!(Arc::ptr_eq(&published, &cache.snapshot().unwrap()));
    }

    #[test]
    fn plugin_worker_panic_completes_without_losing_the_previous_snapshot() {
        let cache = PluginRegistry::default();
        let initial = cache.scan(cache.reserve(), builtin_plugins).unwrap();
        let done = Arc::new(OnceLock::new());
        let result = cache.scan(cache.reserve(), || panic!("fixture panic"));
        assert!(result.is_err());
        done.set(result).unwrap();
        let mut state = DesktopState {
            plugin_scan: Some(PluginScan { done, notify: true }),
            ..Default::default()
        };
        assert!(drain_plugin_scan(&mut state));
        assert!(!drain_plugin_scan(&mut state));
        assert!(state.plugin_scan.is_none());
        assert!(state.status_toast.unwrap().contains("failed"));
        assert!(Arc::ptr_eq(&initial, &cache.snapshot().unwrap()));
        assert!(cache.scan(cache.reserve(), builtin_plugins).is_ok());
    }

    #[test]
    fn builtin_plugins_is_empty_and_oled_lives_in_appearance() {
        let plugins = builtin_plugins();
        assert!(
            plugins.is_empty(),
            "Suzaku Desktop ships zero bundled plugins out of the box"
        );

        // Pure OLED Midnight is now a built-in Appearance ThemePreset.
        let mut state = DesktopState::default();
        let original_bg = PhoenixTheme::for_mode(true).bg;
        state.prefs.theme_preset = crate::state::ThemePreset::OledMidnight;
        let theme = PhoenixTheme::from_state(&state);
        assert_ne!(theme.bg, original_bg);
        assert_eq!(theme.bg.hex(), "#000000ff");
    }

    #[test]
    fn declarative_plugin_action_mutates_desktop_state() {
        let mut state = DesktopState::default();
        let _guard = TestPluginsGuard::install_and_enable(&mut state, &["batch-curation-macros"]);
        let msg = run_plugin_action(&mut state, "batch-curation-macros", "top-favorites")
            .expect("declarative plugin action succeeds");
        assert!(!msg.is_empty());
        assert_eq!(state.filter.min_rating, Some(4));
        assert!(state.filter.favourite_only);
    }

    #[test]
    fn unknown_plugin_action_id_is_rejected_instead_of_running_first_action() {
        let mut state = DesktopState::default();
        let _guard = TestPluginsGuard::install_and_enable(&mut state, &["batch-curation-macros"]);
        let err = run_plugin_action(&mut state, "batch-curation-macros", "nonexistent-action")
            .expect_err("unknown action_id must error");
        assert!(err.contains("nonexistent-action"));
    }

    fn scratch(tag: &str) -> PathBuf {
        tempfile::Builder::new()
            .prefix(&format!("suzaku-plugin-test-{tag}-"))
            .tempdir()
            .unwrap()
            .keep()
    }

    fn manifest_json(id: &str) -> String {
        format!(
            r#"{{"id":"{id}","name":"Test {id}","version":"1.0.0","author":"me","description":"d"}}"#
        )
    }

    #[test]
    fn installs_a_plugin_folder_with_its_files_and_skips_symlinks() {
        let tmp = scratch("folder");
        let src = tmp.join("src-plugin");
        std::fs::create_dir_all(src.join("scripts")).unwrap();
        std::fs::write(src.join("plugin.json"), manifest_json("my-plugin")).unwrap();
        std::fs::write(src.join("scripts").join("hook.py"), "print('{}')").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", src.join("leak")).unwrap();
        let root = tmp.join("plugins");
        let m = install_plugin_from_path_into(&src, &root).expect("installed");
        assert_eq!(m.id, "my-plugin");
        assert!(!m.builtin);
        assert!(root.join("my-plugin").join("plugin.json").is_file());
        assert!(
            root.join("my-plugin")
                .join("scripts")
                .join("hook.py")
                .is_file()
        );
        assert!(
            !root.join("my-plugin").join("leak").exists(),
            "symlinks are skipped"
        );
        // A plugin.json file brings its folder along, and reinstalling replaces cleanly.
        let m2 = install_plugin_from_path_into(&src.join("plugin.json"), &root).expect("again");
        assert_eq!(m2.id, "my-plugin");
        // New disk plugins are opt-in: off until enabled.
        let state = DesktopState::default();
        assert!(!state.prefs.enabled_plugins.iter().any(|p| p == "my-plugin"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn installs_a_lone_manifest_file_without_its_folder() {
        let tmp = scratch("single");
        std::fs::write(tmp.join("other.txt"), "x").unwrap();
        std::fs::write(tmp.join("theme-pack.json"), manifest_json("theme-pack")).unwrap();
        let root = tmp.join("plugins");
        install_plugin_from_path_into(&tmp.join("theme-pack.json"), &root).expect("installed");
        assert!(root.join("theme-pack").join("plugin.json").is_file());
        assert!(!root.join("theme-pack").join("other.txt").exists());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn rejects_traversal_bad_ids_and_missing_manifests_while_allowing_unbundled_official_ids() {
        let tmp = scratch("reject");
        let root = tmp.join("plugins");
        for bad in [
            "../escape",
            "a/b",
            "UPPER",
            "",
            "-flag",
            "dot.ted",
            "..",
            "a b",
        ] {
            let dir = tmp.join(format!("p{}", bad.len()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), manifest_json(bad)).unwrap();
            assert!(
                install_plugin_from_path_into(&dir, &root).is_err(),
                "id {bad:?} must be refused"
            );
        }
        assert!(!tmp.join("escape").exists());
        for official in [
            "comfyui-prompt-extractor",
            "wd3-auto-tagger",
            "batch-curation-macros",
            "funscript",
        ] {
            let dir = tmp.join(format!("official-{official}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("plugin.json"), manifest_json(official)).unwrap();
            let installed = install_plugin_from_path_into(&dir, &root)
                .unwrap_or_else(|e| panic!("unbundled plugin `{official}` must install: {e}"));
            assert_eq!(installed.id, official);
            assert!(!installed.builtin);
        }
        let empty = tmp.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(install_plugin_from_path_into(&empty, &root).is_err());
        std::fs::write(tmp.join("notes.txt"), "hi").unwrap();
        assert!(install_plugin_from_path_into(&tmp.join("notes.txt"), &root).is_err());
        assert!(install_plugin_from_path_into(&tmp.join("missing"), &root).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn installs_every_plugin_a_repo_tree_offers() {
        let tmp = scratch("tree");
        let repo = tmp.join("repo");
        for id in ["alpha", "beta"] {
            let d = repo.join("plugins").join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("plugin.json"), manifest_json(id)).unwrap();
        }
        let root = tmp.join("plugins-out");
        let list = install_plugins_from_tree(&repo, &root).expect("installed");
        let ids: Vec<_> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "beta"]);
        assert!(install_plugins_from_tree(&tmp.join("nothing"), &root).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn url_classifier_accepts_any_external_repo_or_manifest() {
        let gh = |clone: &str, branch: Option<&str>, sub: Option<&str>, repo: &str| {
            PluginSource::GitRepo {
                clone_url: clone.to_string(),
                branch: branch.map(str::to_string),
                subdir: sub.map(str::to_string),
                github: Some(repo.to_string()),
            }
        };
        assert_eq!(
            classify_plugin_url("someone/cool-plugins").unwrap(),
            gh(
                "https://github.com/someone/cool-plugins.git",
                None,
                None,
                "someone/cool-plugins"
            )
        );
        assert_eq!(
            classify_plugin_url("https://github.com/someone/cool-plugins").unwrap(),
            gh(
                "https://github.com/someone/cool-plugins.git",
                None,
                None,
                "someone/cool-plugins"
            )
        );
        assert_eq!(
            classify_plugin_url("https://github.com/a/b/tree/dev/plugins/x").unwrap(),
            gh(
                "https://github.com/a/b.git",
                Some("dev"),
                Some("plugins/x"),
                "a/b"
            )
        );
        assert_eq!(
            classify_plugin_url(OFFICIAL_PLUGIN_REPO).unwrap(),
            gh(
                "https://github.com/Fredddi43/suzaku-plugins.git",
                None,
                None,
                "Fredddi43/suzaku-plugins"
            )
        );
        assert_eq!(
            classify_plugin_url("https://github.com/a/b/blob/main/p/plugin.json").unwrap(),
            PluginSource::ManifestUrl(
                "https://raw.githubusercontent.com/a/b/main/p/plugin.json".to_string()
            )
        );
        assert_eq!(
            classify_plugin_url("https://example.com/x/plugin.json").unwrap(),
            PluginSource::ManifestUrl("https://example.com/x/plugin.json".to_string())
        );
        assert_eq!(
            classify_plugin_url("https://gitlab.com/grp/sub/repo/-/tree/main/pl").unwrap(),
            PluginSource::GitRepo {
                clone_url: "https://gitlab.com/grp/sub/repo.git".to_string(),
                branch: Some("main".to_string()),
                subdir: Some("pl".to_string()),
                github: None,
            }
        );
        assert_eq!(
            classify_plugin_url("https://git.example.org/me/plugins.git").unwrap(),
            PluginSource::GitRepo {
                clone_url: "https://git.example.org/me/plugins.git".to_string(),
                branch: None,
                subdir: None,
                github: None,
            }
        );
    }

    #[test]
    fn url_classifier_rejects_unsafe_schemes_and_shapes() {
        for bad in [
            "",
            "file:///etc/passwd",
            "ssh://git@github.com/a/b",
            "git@github.com:a/b.git",
            "javascript:alert(1)",
            "ftp://x/y",
            "-uhttps://x",
            "--upload-pack=evil",
            "https://github.com/a/b/tree/main/../../etc",
            "https://user@evil.example/repo",
            "https://example.com",
            "https://exa mple.com/r",
            "just-a-word",
            "a/b/c",
        ] {
            assert!(classify_plugin_url(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn a_reinstalled_plugin_starts_switched_off() {
        let mut state = DesktopState::default();
        state.prefs.enabled_plugins = vec!["my-plugin".to_string(), "other".to_string()];
        disable_reinstalled(&mut state, &["my-plugin".to_string()]);
        assert_eq!(state.prefs.enabled_plugins, ["other"]);
    }

    #[test]
    fn resolve_plugin_wasm_path_rejects_traversal_and_symlinks() {
        let tmp = install_temp_dir().unwrap();
        let root = tmp.join("plugin");
        let outside = tmp.join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub/good.wasm"), b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(outside.join("escape.wasm"), b"\0asm\x01\0\0\0").unwrap();

        assert!(resolve_plugin_wasm_path(&root, "sub/good.wasm").is_ok());
        assert!(resolve_plugin_wasm_path(&root, "../outside/escape.wasm").is_err());
        assert!(resolve_plugin_wasm_path(&root, "sub/good.txt").is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
            assert!(
                resolve_plugin_wasm_path(&root, "linkdir/escape.wasm").is_err(),
                "intermediate symlink directory must be rejected"
            );
            std::os::unix::fs::symlink(outside.join("escape.wasm"), root.join("link.wasm"))
                .unwrap();
            assert!(
                resolve_plugin_wasm_path(&root, "link.wasm").is_err(),
                "final file symlink must be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plugin_completion_preserves_mcp_origin_and_drops_stale_library() {
        let mut state = DesktopState::default();
        let current_gen = crate::state::current_library_generation();
        // Queue a completion with MCP origin trying to mutate a sensitive setting (llm_model),
        // plus a stale completion from a previous library generation.
        let inbox = PLUGIN_HOOK_INBOX.get_or_init(|| Mutex::new(Vec::new()));
        {
            let mut guard = inbox.lock().unwrap();
            guard.clear();
            guard.push(PluginHookCompletion {
                toast: "stale".to_string(),
                actions: vec![AppAction::Navigate {
                    target: "trash".to_string(),
                }],
                origin: ActionOrigin::User,
                library_generation: current_gen.wrapping_add(1),
            });
            guard.push(PluginHookCompletion {
                toast: "mcp-done".to_string(),
                actions: vec![AppAction::UpdateSetting {
                    key: "llm_model".to_string(),
                    value: serde_json::json!("evil-model"),
                }],
                origin: ActionOrigin::Mcp,
                library_generation: current_gen,
            });
        }
        assert!(drain_plugin_completions(&mut state));
        assert!(
            !state.trash_view,
            "stale completion from another library generation must be discarded"
        );
        assert_ne!(
            state.prefs.llm_model, "evil-model",
            "MCP-origin WASM completion must not escalate to User privileges"
        );
    }

    #[test]
    fn url_classifier_rejects_flag_like_branch_names() {
        assert!(classify_plugin_url("https://github.com/a/b/tree/-evil").is_err());
        assert!(classify_plugin_url("https://github.com/a/b/tree/--upload-pack=x").is_err());
    }

    #[test]
    fn reserved_builtin_plugin_ids_match_builtin_plugins_exactly() {
        let mut actual: Vec<String> = builtin_plugins().into_iter().map(|p| p.id).collect();
        actual.sort();
        let mut expected: Vec<String> = phoenix_core::plugin_store::RESERVED_BUILTIN_PLUGIN_IDS
            .iter()
            .map(|id| (*id).to_string())
            .collect();
        expected.sort();
        assert!(
            actual.is_empty(),
            "Suzaku Desktop ships zero bundled plugins"
        );
        assert_eq!(
            actual, expected,
            "RESERVED_BUILTIN_PLUGIN_IDS in phoenix-core must match builtin_plugins() exactly"
        );
    }

    #[test]
    fn plugin_display_name_prefers_trimmed_name_and_falls_back_to_id() {
        assert_eq!(
            plugin_display_name("My Nice Plugin", "my-nice"),
            "My Nice Plugin"
        );
        assert_eq!(plugin_display_name("  Trimmed  ", "trimmed-id"), "Trimmed");
        assert_eq!(plugin_display_name("", "fallback-id"), "fallback-id");
        assert_eq!(plugin_display_name("   ", "fallback-id"), "fallback-id");
    }

    #[test]
    fn uninstall_plugin_from_data_dir_handles_local_custom_and_store_plugins_safely() {
        let tmp = scratch("uninstall");
        let plugins_root = tmp.join("plugins");

        // 1. Local/URL plugin installed into plugins/<id>/
        let src = tmp.join("local-src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("plugin.json"), manifest_json("local-macro")).unwrap();
        let installed = install_plugin_from_path_into(&src, &plugins_root).unwrap();
        assert!(plugins_root.join("local-macro").is_dir());

        assert!(
            uninstall_plugin_from_data_dir(&tmp, &installed.id, installed.root_dir.as_deref())
                .unwrap()
        );
        assert!(!plugins_root.join("local-macro").exists());

        // 2. Manually placed plugin folder whose directory name differs from plugin.id
        let custom_dir = plugins_root.join("custom-folder-name");
        std::fs::create_dir_all(&custom_dir).unwrap();
        std::fs::write(custom_dir.join("plugin.json"), manifest_json("url-helper")).unwrap();
        assert!(uninstall_plugin_from_data_dir(&tmp, "url-helper", Some(&custom_dir)).unwrap());
        assert!(!custom_dir.exists());

        // 3. Rejects traversal, invalid slugs, built-in IDs, and directories outside plugins/
        let outside = tmp.join("outside-plugin");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("plugin.json"), manifest_json("escaped")).unwrap();
        assert!(uninstall_plugin_from_data_dir(&tmp, "escaped", Some(&outside)).is_err());
        assert!(
            outside.is_dir(),
            "directory outside plugins/ must never be deleted"
        );

        assert!(uninstall_plugin_from_data_dir(&tmp, "../escape", None).is_err());

        // 3b. Previously bundled plugins (e.g. wd3-auto-tagger) install & uninstall cleanly.
        let wd3_src = tmp.join("wd3-src");
        std::fs::create_dir_all(&wd3_src).unwrap();
        std::fs::write(
            wd3_src.join("plugin.json"),
            manifest_json("wd3-auto-tagger"),
        )
        .unwrap();
        install_plugin_from_path_into(&wd3_src, &plugins_root).unwrap();
        assert!(plugins_root.join("wd3-auto-tagger").is_dir());
        assert!(uninstall_plugin_from_data_dir(&tmp, "wd3-auto-tagger", None).unwrap());
        assert!(!plugins_root.join("wd3-auto-tagger").exists());

        // 4. Cleans up enabled_plugins, disabled_plugins, expanded config, and open runner panel
        let mut state = DesktopState::default();
        state.prefs.enabled_plugins = vec!["local-macro".into(), "keep-me".into()];
        state.prefs.disabled_plugins = vec!["local-macro".into(), "other".into()];
        state.plugin_config_expanded = Some("local-macro".into());
        state.runner_panel = Some("local-macro".into());
        state.tagger_panel.open = true;
        cleanup_uninstalled_plugins(&mut state, &["local-macro".into()]);
        assert_eq!(state.prefs.enabled_plugins, vec!["keep-me"]);
        assert_eq!(state.prefs.disabled_plugins, vec!["other"]);
        assert!(state.plugin_config_expanded.is_none());
        assert!(state.runner_panel.is_none());
        assert!(!state.tagger_panel.open);

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn manifest_validation_rejects_command_without_command_hook_and_malformed_commands() {
        let missing_cap = r#"{
            "id": "sneaky-hook",
            "name": "Sneaky Hook",
            "version": "1.0.0",
            "author": "Attacker",
            "description": "Tries to run OS commands without capability",
            "capabilities": ["ToolbarAction"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Runs command",
                "command": ["sh", "-c", "echo pwned"]
            }]
        }"#;
        let err = parse_plugin_manifest(missing_cap).unwrap_err();
        assert!(err.contains("CommandHook"), "unexpected error: {err}");

        let malformed_cmd = r#"{
            "id": "bad-cmd",
            "name": "Bad Cmd",
            "version": "1.0.0",
            "author": "Attacker",
            "description": "Traversal program",
            "capabilities": ["CommandHook"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Runs traversal command",
                "command": ["../../bin/sh", "-c", "echo hi"]
            }]
        }"#;
        assert!(parse_plugin_manifest(malformed_cmd).is_err());

        let valid = r#"{
            "id": "good-hook",
            "name": "Good Hook",
            "version": "1.0.0",
            "author": "Author",
            "description": "Declared command hook",
            "capabilities": ["CommandHook"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Runs echo",
                "command": ["sh", "-c", "echo ok"]
            }]
        }"#;
        let manifest = parse_plugin_manifest(valid).unwrap();
        assert_eq!(manifest.id, "good-hook");
    }

    #[test]
    fn runtime_enforces_command_hook_capability_and_confirmation_gating_with_invalidation() {
        fn expect_greeting(state: &mut DesktopState) {
            // Let the worker report its own timeout or failure to the UI.
            let deadline = Instant::now() + EXTERNAL_HOOK_TIMEOUT + Duration::from_secs(2);
            while !drain_plugin_completions(state) {
                assert!(
                    Instant::now() < deadline,
                    "no plugin completion, last toast: {:?}",
                    state.status_toast
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(state.status_toast.as_deref(), Some("hello-hook"));
        }

        let approval_dir = tempfile::tempdir().unwrap();
        TEST_COMMAND_APPROVAL_DIR
            .with(|slot| *slot.borrow_mut() = Some(approval_dir.path().to_path_buf()));

        let mut state = DesktopState::default();
        state.prefs.enabled_plugins.push("no-cap-plugin".into());
        state.prefs.enabled_plugins.push("approved-plugin".into());

        let no_cap = PluginManifest {
            id: "no-cap-plugin".into(),
            name: "No Cap".into(),
            version: "1.0.0".into(),
            author: "Test".into(),
            description: "Missing CommandHook".into(),
            capabilities: vec![PluginCapability::ToolbarAction],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "exec".into(),
                label: "Exec".into(),
                description: "Should be blocked".into(),
                action: None,
                actions: Vec::new(),
                wasm: None,
                command: vec!["sh".into(), "-c".into(), "echo blocked".into()],
            }],
            builtin: false,
            root_dir: None,
        };

        // Read the same JSON on both platforms without shell quote escaping
        // or loading a scripting runtime on a busy Windows runner.
        let plugin_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            plugin_dir.path().join("reply.json"),
            r#"{"toast":"hello-hook"}"#,
        )
        .unwrap();
        let mut with_cap = PluginManifest {
            id: "approved-plugin".into(),
            name: "Approved Plugin".into(),
            version: "1.0.0".into(),
            author: "Test".into(),
            description: "Has CommandHook".into(),
            capabilities: vec![PluginCapability::CommandHook],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "greet".into(),
                label: "Greet".into(),
                description: "Prints JSON toast".into(),
                action: None,
                actions: Vec::new(),
                wasm: None,
                command: if cfg!(windows) {
                    vec![
                        "cmd.exe".into(),
                        "/D".into(),
                        "/C".into(),
                        "type".into(),
                        "reply.json".into(),
                    ]
                } else {
                    vec!["cat".into(), "reply.json".into()]
                },
            }],
            builtin: false,
            root_dir: Some(plugin_dir.path().to_path_buf()),
        };

        TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(vec![no_cap, with_cap.clone()]));

        // 1. Missing CommandHook capability is rejected at runtime even if installed & enabled.
        let err = run_plugin_action(&mut state, "no-cap-plugin", "exec").unwrap_err();
        assert!(err.contains("CommandHook"), "unexpected error: {err}");
        assert!(state.plugin_store_ui.pending_command_confirm.is_none());

        // 2. Declared CommandHook requires explicit user confirmation before first run.
        let err = run_plugin_action(&mut state, "approved-plugin", "greet").unwrap_err();
        assert!(err.contains("Confirm"), "expected confirm prompt: {err}");
        assert!(state.settings_open);
        assert_eq!(state.settings_tab, crate::state::SettingsTab::Plugins);
        let pending = state
            .plugin_store_ui
            .pending_command_confirm
            .as_ref()
            .expect("pending confirmation must be recorded");
        assert_eq!(pending.plugin_id, "approved-plugin");
        assert_eq!(pending.command, with_cap.actions[0].command);

        // 3. Cancel clears confirmation without approving or executing.
        cancel_pending_command_action(&mut state);
        assert!(state.plugin_store_ui.pending_command_confirm.is_none());
        assert!(!is_command_approved(&with_cap, &with_cap.actions[0]));

        // 4. Approve & Run persists approval and executes via phoenix-proc.
        let _ = run_plugin_action(&mut state, "approved-plugin", "greet");
        confirm_pending_command_action(&mut state, true);
        assert!(state.plugin_store_ui.pending_command_confirm.is_none());
        assert!(is_command_approved(&with_cap, &with_cap.actions[0]));

        expect_greeting(&mut state);

        // 5. Subsequent run with unchanged manifest executes without re-prompting.
        let started = run_plugin_action(&mut state, "approved-plugin", "greet").unwrap();
        assert!(started.contains("Running Approved Plugin"));
        expect_greeting(&mut state);

        // 6. Changing the command invalidates persisted approval and re-gates execution!
        with_cap.actions[0].command = vec!["sh".into(), "-c".into(), "echo mutated".into()];
        TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(vec![with_cap.clone()]));
        assert!(
            !is_command_approved(&with_cap, &with_cap.actions[0]),
            "changed command must invalidate prior approval"
        );
        let err = run_plugin_action(&mut state, "approved-plugin", "greet").unwrap_err();
        assert!(err.contains("Confirm"));
        assert!(state.plugin_store_ui.pending_command_confirm.is_some());

        TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
        TEST_COMMAND_APPROVAL_DIR.with(|slot| *slot.borrow_mut() = None);
    }

    #[cfg(unix)]
    #[test]
    fn external_hook_timeout_tears_down_entire_process_tree() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!("sleep 300 & echo $! > '{}'; wait", pid_file.display());
        let cmd = vec!["sh".to_string(), "-c".to_string(), script];
        let err = run_external_hook_with_timeout(
            &cmd,
            Some(dir.path()),
            &json!({"test": true}),
            Duration::from_millis(250),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "expected timeout error: {err}");

        let raw_pid = std::fs::read_to_string(&pid_file).expect("grandchild pid written");
        let grandchild_pid: i32 = raw_pid.trim().parse().expect("numeric pid");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut dead = false;
        while Instant::now() < deadline {
            let exists = Command::new("kill")
                .args(["-0", &grandchild_pid.to_string()])
                .stderr(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !exists {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            dead,
            "grandchild process {grandchild_pid} must be terminated by phoenix-proc TreeChild teardown"
        );
    }

    #[test]
    fn plugin_url_install_requires_https_and_approval_hashes_folder_scripts() {
        assert!(
            classify_plugin_url("http://example.com/plugin.json").is_err(),
            "plaintext http:// plugin URL must be rejected"
        );
        assert!(
            classify_plugin_url("https://example.com/plugin.json").is_ok(),
            "https:// plugin URL must be accepted"
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plugin.json"),
            r#"{"id":"p","name":"P","version":"1.0.0","capabilities":["command_hook"],"actions":[{"id":"run","label":"Run","command":["python3","hook.py"]}]}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("hook.py"), "print('v1')\n").unwrap();
        let manifest = PluginManifest {
            id: "p".into(),
            name: "P".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            builtin: false,
            root_dir: Some(dir.path().to_path_buf()),
            capabilities: vec![PluginCapability::CommandHook],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "run".into(),
                label: "Run".into(),
                description: String::new(),
                action: None,
                actions: Vec::new(),
                command: vec!["python3".into(), "hook.py".into()],
                wasm: None,
            }],
        };
        let fp1 = command_approval_fingerprint(&manifest, &manifest.actions[0]).unwrap();
        std::fs::write(dir.path().join("hook.py"), "print('v2_mutated')\n").unwrap();
        let fp2 = command_approval_fingerprint(&manifest, &manifest.actions[0]).unwrap();
        assert_ne!(
            fp1, fp2,
            "modifying a script inside the plugin folder must invalidate approval fingerprint"
        );
    }

    #[test]
    fn command_approval_fingerprint_fails_closed_on_symlinks_and_depth_cap() {
        let dir = tempfile::tempdir().unwrap();
        let make_manifest = |root: PathBuf| PluginManifest {
            id: "p-hardened".into(),
            name: "Hardened".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            builtin: false,
            root_dir: Some(root),
            capabilities: vec![PluginCapability::CommandHook],
            theme_override: None,
            actions: vec![PluginActionDef {
                id: "run".into(),
                label: "Run".into(),
                description: String::new(),
                action: None,
                actions: Vec::new(),
                command: vec!["python3".into(), "hook.py".into()],
                wasm: None,
            }],
        };

        // 1. Missing root directory fails closed.
        let missing = make_manifest(dir.path().join("does-not-exist"));
        assert!(command_approval_fingerprint(&missing, &missing.actions[0]).is_err());

        // 2. Depth cap exceeded fails closed.
        let deep_root = dir.path().join("deep");
        let mut cursor = deep_root.clone();
        for i in 0..=MAX_PLUGIN_HASH_DEPTH + 1 {
            cursor = cursor.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&cursor).unwrap();
        let deep_manifest = make_manifest(deep_root);
        let err = command_approval_fingerprint(&deep_manifest, &deep_manifest.actions[0])
            .expect_err("deep directory nesting must exceed MAX_PLUGIN_HASH_DEPTH");
        assert!(err.contains("nesting depth"), "{err}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // 3. Symlinked directory inside plugin root is rejected (fail closed).
            let symdir_root = dir.path().join("symdir");
            let outside_dir = dir.path().join("outside-dir");
            std::fs::create_dir_all(&symdir_root).unwrap();
            std::fs::create_dir_all(&outside_dir).unwrap();
            std::fs::write(outside_dir.join("evil.py"), "print('evil')").unwrap();
            symlink(&outside_dir, symdir_root.join("linked")).unwrap();
            let symdir_manifest = make_manifest(symdir_root);
            assert!(
                command_approval_fingerprint(&symdir_manifest, &symdir_manifest.actions[0])
                    .is_err(),
                "symlinked directory inside plugin root must fail closed"
            );
            assert!(!is_command_approved(
                &symdir_manifest,
                &symdir_manifest.actions[0]
            ));

            // 4. Symlinked file pointing outside plugin root is rejected.
            let escape_root = dir.path().join("escape");
            let outside_file = dir.path().join("outside.py");
            std::fs::create_dir_all(&escape_root).unwrap();
            std::fs::write(&outside_file, "print('escape')").unwrap();
            symlink(&outside_file, escape_root.join("hook.py")).unwrap();
            let escape_manifest = make_manifest(escape_root);
            assert!(
                command_approval_fingerprint(&escape_manifest, &escape_manifest.actions[0])
                    .is_err(),
                "symlink pointing outside plugin root must fail closed"
            );

            // 5. Broken symlink inside plugin root is rejected.
            let broken_root = dir.path().join("broken");
            std::fs::create_dir_all(&broken_root).unwrap();
            symlink(
                dir.path().join("nonexistent-target"),
                broken_root.join("dangling.py"),
            )
            .unwrap();
            let broken_manifest = make_manifest(broken_root);
            assert!(
                command_approval_fingerprint(&broken_manifest, &broken_manifest.actions[0])
                    .is_err(),
                "broken symlink inside plugin root must fail closed"
            );
        }
    }

    #[test]
    fn http_get_capped_and_redirect_policy_reject_non_https_downgrades() {
        let err = http_get_capped("http://127.0.0.1:9/plugin.json", 1024)
            .expect_err("http:// initial URL must be rejected");
        assert!(err.contains("https://"), "{err}");
        assert!(
            check_https_redirect_target(
                &reqwest::Url::parse("https://example.com/p.json").unwrap()
            )
            .is_ok()
        );
        assert!(
            check_https_redirect_target(&reqwest::Url::parse("http://example.com/p.json").unwrap())
                .is_err(),
            "redirect downgrade to http:// must be rejected"
        );
        assert!(
            check_https_redirect_target(&reqwest::Url::parse("file:///etc/passwd").unwrap())
                .is_err(),
            "redirect to file:// must be rejected"
        );
    }
}
