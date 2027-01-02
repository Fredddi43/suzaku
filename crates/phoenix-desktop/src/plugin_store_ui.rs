//! Settings → Plugins → **Plugin Sources** and **Plugin Store** UI & background worker.
//!
//! Users can add multiple plugin source JSON URLs without auto-installing any plugin (controlled
//! by `auto_install_on_add`, OFF by default), browse all aggregated store entries with search,
//! pick which source to install or switch from whenever multiple sources offer the same plugin ID,
//! and explicitly install or uninstall plugins.
//!
//! All network and disk operations run off the UI thread and talk to the local `suzakud` HTTP API
//! (`/api/plugins/store`, `/api/plugins/sources/*`, `/api/plugins/store/*`), falling back safely
//! to local `<data_dir>/plugin_sources.json`, strict HTTPS-only SSRF-checked downloads, and
//! [`phoenix_core::plugin_store`]'s shared containment-checked disk install/uninstall helpers if
//! the daemon is not running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use phoenix_core::now_ms;
use phoenix_core::plugin_store::{
    AggregatedStorePlugin, InstalledPluginOrigin, MAX_PLUGIN_SOURCES, PluginSourceCatalog,
    PluginSourceConfig, PluginSourceOffer, PluginSourceRecord, PluginStoreSnapshot,
    StorePluginEntry, VerifiedManifestSummary, aggregate_store_catalog,
    inspect_plugin_manifest_value, install_plugin_manifest_to_disk, is_reserved_builtin_plugin_id,
    is_valid_plugin_id,
};
use phoenix_core::plugin_store_fetch::{
    MAX_CONCURRENT_STORE_FETCHES, ResolvedStoreManifest, StoreFetchPolicy, build_store_client,
    fetch_and_validate_catalog_with_client, resolve_manifest_for_entry,
    resolve_manifest_with_client,
};
use phoenix_protocol::loopback::{LoopbackError, LoopbackRequest, send_request};
use rune::{Align, Color, El, TextEdit, col, el, icon, row, text, text_input};
use serde_json::{Value, json};

use crate::assets;
use crate::library::LiveLibrary;
use crate::settings::{card, setting_row, small_button, toggle_switch};
use crate::state::{DesktopState, JobSlot};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_META_MEDIUM, TYPE_MICRO, TYPE_MICRO_SEMIBOLD,
    TYPE_SUBHEAD, rgba,
};

/// Official community plugin registry feed published by the repository website.
pub const COMMUNITY_PLUGIN_SOURCE_URL: &str =
    "https://fredddi43.github.io/suzaku/plugins-source.json";

/// Maximum width of dynamic pill/chip/CTA labels so long source names never overflow a 1280×720
/// settings modal.
const MAX_BADGE_WIDTH: f32 = 340.0;
const MAX_CHIP_WIDTH: f32 = 340.0;
const MAX_PILL_WIDTH: f32 = 220.0;
const MAX_CTA_WIDTH: f32 = 360.0;

/// Verified manifest review awaiting explicit user confirmation before installing a store plugin
/// that declares `CommandHook` or host OS commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingStoreInstallReview {
    pub plugin_id: String,
    pub source_id: String,
    pub source_name: String,
    pub version: String,
    pub verified: VerifiedManifestSummary,
    /// True when the catalog entry omitted `CommandHook` even though the actual manifest declares it.
    pub catalog_omitted_command_hook: bool,
}

/// Pending runtime confirmation before executing an installed plugin's host OS command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCommandConfirm {
    pub plugin_id: String,
    pub plugin_name: String,
    pub action_id: String,
    pub action_label: String,
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub fingerprint: String,
    pub origin: crate::app_control::ActionOrigin,
}

/// Outcome of an off-thread plugin store operation, drained on the UI thread by [`drain_job`].
#[derive(Debug, Clone)]
pub struct PluginStoreJobResult {
    pub config: Result<PluginSourceConfig, String>,
    pub toast: Option<String>,
    pub clear_source_input: bool,
    pub rescan_plugins: bool,
    pub disable_installed_ids: Vec<String>,
    pub uninstalled_ids: Vec<String>,
    pub pending_install_review: Option<PendingStoreInstallReview>,
    pub clear_install_review: bool,
}

#[cfg(test)]
thread_local! {
    /// Isolated data directory override for headless plugin store/uninstall tests.
    static TEST_STORE_DATA_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_store_data_dir(dir: Option<PathBuf>) {
    TEST_STORE_DATA_DIR.with(|slot| *slot.borrow_mut() = dir);
}

fn store_data_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_STORE_DATA_DIR.with(|slot| slot.borrow().clone()) {
        return Some(dir);
    }
    LiveLibrary::user_dir()
}

/// Worker envelope bundling the store result with an optional pre-scanned plugin registry
/// snapshot so publication happens on the UI thread strictly after `disable_reinstalled` /
/// `cleanup_uninstalled_plugins`.
#[derive(Debug, Clone)]
pub struct PluginStoreJobEnvelope {
    pub result: PluginStoreJobResult,
    pub staged_scan: Option<crate::plugins::StagedPluginScan>,
}

/// UI state for Settings → Plugins → Sources & Store.
#[derive(Debug, Clone)]
pub struct PluginStoreUiState {
    pub loaded: bool,
    pub config: PluginSourceConfig,
    pub source_url_edit: TextEdit,
    /// Feed address of a clicked `suzaku://add-plugin-source` link, until it can be shown.
    pub pending_source_link: Option<String>,
    pub search_edit: TextEdit,
    /// Chosen `source_id` per `plugin_id` when multiple sources offer the same plugin ID.
    pub selected_source_for_plugin: BTreeMap<String, String>,
    pub busy_job: Option<JobSlot<PluginStoreJobEnvelope>>,
    pub busy_label: Option<String>,
    pub last_error: Option<String>,
    /// Verified manifest awaiting explicit user confirmation before installing a `CommandHook` plugin.
    pub pending_install_review: Option<PendingStoreInstallReview>,
    /// Unapproved host OS command awaiting explicit user confirmation before runtime execution.
    pub pending_command_confirm: Option<PendingCommandConfirm>,
}

impl Default for PluginStoreUiState {
    fn default() -> Self {
        Self {
            loaded: false,
            config: PluginSourceConfig::default(),
            source_url_edit: TextEdit::new(""),
            pending_source_link: None,
            search_edit: TextEdit::new(""),
            selected_source_for_plugin: BTreeMap::new(),
            busy_job: None,
            busy_label: None,
            last_error: None,
            pending_install_review: None,
            pending_command_confirm: None,
        }
    }
}

impl PluginStoreUiState {
    /// Returns the currently selected offer for `plugin` using the reconciled `installed_origin`
    /// (explicit user selection if still valid, otherwise the live installed source if offered,
    /// otherwise the first offer).
    pub fn selected_offer_with_origin<'a>(
        &self,
        plugin: &'a AggregatedStorePlugin,
        installed_origin: Option<&InstalledPluginOrigin>,
    ) -> Option<&'a PluginSourceOffer> {
        if let Some(chosen) = self.selected_source_for_plugin.get(&plugin.id)
            && let Some(offer) = plugin.offers.iter().find(|o| o.source_id == *chosen)
        {
            return Some(offer);
        }
        if let Some(origin) = installed_origin
            && let Some(offer) = plugin
                .offers
                .iter()
                .find(|o| o.source_id == origin.source_id)
        {
            return Some(offer);
        }
        plugin.offers.first()
    }
}

/// Loads or refreshes `<data_dir>/plugin_sources.json` (preferring `suzakud`) whenever Settings →
/// Plugins is opened or re-entered and no store operation is already in flight. Does not
/// permanently latch `loaded = true` on errors so re-entering retries cleanly.
pub fn ensure_loaded(state: &mut DesktopState) {
    #[cfg(test)]
    {
        if state.plugin_store_ui.busy_job.is_none() {
            state.plugin_store_ui.loaded = true;
        }
    }
    #[cfg(not(test))]
    {
        if state.plugin_store_ui.busy_job.is_some() {
            return;
        }
        spawn_store_job(state, "Loading plugin store…", move |data_dir| {
            let config = fetch_store_via_daemon_or_local(&data_dir);
            PluginStoreJobResult {
                config,
                toast: None,
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: false,
            }
        });
    }
}

/// Drains a finished background plugin store job into `DesktopState`. Returns `true` when state
/// changed and the UI should repaint.
pub fn drain_job(state: &mut DesktopState) -> bool {
    let Some(slot) = state.plugin_store_ui.busy_job.clone() else {
        return false;
    };
    let Some(envelope) = slot.lock().ok().and_then(|mut g| g.take()) else {
        return false;
    };
    let PluginStoreJobEnvelope {
        result,
        staged_scan,
    } = envelope;
    state.plugin_store_ui.busy_job = None;
    state.plugin_store_ui.busy_label = None;
    if result.clear_install_review {
        state.plugin_store_ui.pending_install_review = None;
    }
    if let Some(review) = result.pending_install_review {
        state.plugin_store_ui.pending_install_review = Some(review);
    }
    match result.config {
        Ok(cfg) => {
            state.plugin_store_ui.config = cfg;
            state.plugin_store_ui.loaded = true;
            state.plugin_store_ui.last_error = None;
            if result.clear_source_input {
                state.plugin_store_ui.source_url_edit = TextEdit::new("");
            }
            if !result.disable_installed_ids.is_empty() {
                crate::plugins::disable_reinstalled(state, &result.disable_installed_ids);
            }
            if !result.uninstalled_ids.is_empty() {
                crate::plugins::cleanup_uninstalled_plugins(state, &result.uninstalled_ids);
            }
            // Publish the pre-scanned manifest snapshot strictly AFTER disabling reinstalled IDs
            // and cleaning up uninstalled IDs so no UI repaint or MCP call can see an unrevoked
            // manifest as enabled.
            if let Some(staged) = staged_scan {
                crate::plugins::publish_staged_scan(staged);
                crate::plugins::refresh_theme_cache(state);
            } else if result.rescan_plugins {
                crate::plugins::begin_plugin_scan(state, false);
            }
            if let Some(msg) = result.toast {
                state.status_toast_filter = None;
                state.status_toast = Some(msg);
            }
        }
        Err(err) => {
            state.plugin_store_ui.loaded = false;
            state.plugin_store_ui.last_error = Some(err.clone());
            state.status_toast_filter = None;
            state.status_toast = Some(format!("Plugin store: {err}"));
        }
    }
    true
}

fn check_writable_for_ui(state: &mut DesktopState) -> bool {
    if state.prefs.read_only_mode {
        state.status_toast_filter = None;
        state.status_toast = Some(
            "Read-Only Mode is on; turn it off to modify plugin sources or install/uninstall plugins"
                .to_string(),
        );
        return false;
    }
    true
}

fn spawn_store_job(
    state: &mut DesktopState,
    label: &str,
    work: impl FnOnce(std::path::PathBuf) -> PluginStoreJobResult + Send + 'static,
) {
    if state.plugin_store_ui.busy_job.is_some() {
        state.status_toast_filter = None;
        state.status_toast = Some("A plugin store operation is already running".to_string());
        return;
    }
    let Some(data_dir) = store_data_dir() else {
        state.plugin_store_ui.last_error =
            Some("Could not locate Suzaku data directory.".to_string());
        return;
    };
    let slot: JobSlot<PluginStoreJobEnvelope> = Arc::new(Mutex::new(None));
    state.plugin_store_ui.busy_job = Some(slot.clone());
    state.plugin_store_ui.busy_label = Some(label.to_string());
    state.plugin_store_ui.last_error = None;
    let waker = state.waker.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("suzaku-plugin-store".to_string())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(data_dir)))
                .unwrap_or_else(|_| PluginStoreJobResult {
                    config: Err("Plugin store operation interrupted".to_string()),
                    toast: None,
                    clear_source_input: false,
                    rescan_plugins: false,
                    disable_installed_ids: Vec::new(),
                    uninstalled_ids: Vec::new(),
                    pending_install_review: None,
                    clear_install_review: false,
                });
            // Pre-scan the plugins folder on this worker thread without publishing yet; `drain_job`
            // publishes strictly after `disable_reinstalled` / `cleanup_uninstalled_plugins`.
            let staged_scan = (outcome.rescan_plugins && outcome.config.is_ok())
                .then(crate::plugins::scan_plugins_staged);
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(PluginStoreJobEnvelope {
                    result: outcome,
                    staged_scan,
                });
            }
            if let Some(wake) = waker {
                wake();
            }
        })
    {
        state.plugin_store_ui.busy_job = None;
        state.plugin_store_ui.busy_label = None;
        state.plugin_store_ui.last_error = Some(format!("Failed to start worker: {err}"));
    }
}

/// Adds the typed source JSON URL to the Plugin Store without auto-installing unless
/// `auto_install_on_add` is explicitly enabled.
pub fn begin_add_source(state: &mut DesktopState) {
    if !check_writable_for_ui(state) {
        return;
    }
    let url = state
        .plugin_store_ui
        .source_url_edit
        .text
        .trim()
        .to_string();
    if url.is_empty() {
        state.plugin_store_ui.last_error = Some("Enter a plugin source JSON URL".to_string());
        return;
    }
    let confirm_auto_install = state.plugin_store_ui.config.auto_install_on_add;
    spawn_store_job(state, "Adding plugin source…", move |data_dir| {
        match add_source_via_daemon_or_local(&data_dir, &url, confirm_auto_install) {
            Ok((cfg, source_name, auto_installed)) => {
                let toast = if auto_installed.is_empty() {
                    format!(
                        "Added source “{source_name}” to Plugin Store (no plugins auto-installed)"
                    )
                } else {
                    format!(
                        "Added source “{source_name}” and installed {} plugin(s) — switch them on below",
                        auto_installed.len()
                    )
                };
                PluginStoreJobResult {
                    config: Ok(cfg),
                    toast: Some(toast),
                    clear_source_input: true,
                    rescan_plugins: !auto_installed.is_empty(),
                    disable_installed_ids: auto_installed,
                    uninstalled_ids: Vec::new(),
                    pending_install_review: None,
                    clear_install_review: false,
                }
            }
            Err(err) => PluginStoreJobResult {
                config: Err(err),
                toast: None,
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: false,
            },
        }
    });
}

/// Refreshes one source (`Some(id)`) or all enabled sources (`None`). Never auto-installs.
pub fn begin_refresh_sources(state: &mut DesktopState, source_id: Option<String>) {
    if !check_writable_for_ui(state) {
        return;
    }
    let label = if source_id.is_some() {
        "Refreshing source…"
    } else {
        "Refreshing plugin sources…"
    };
    spawn_store_job(
        state,
        label,
        move |data_dir| match refresh_sources_via_daemon_or_local(&data_dir, source_id.as_deref()) {
            Ok((cfg, refreshed_count, error_count)) => {
                let toast = if error_count == 0 {
                    if refreshed_count == 0 {
                        "No enabled plugin sources to refresh".to_string()
                    } else {
                        format!("Refreshed {refreshed_count} plugin source(s)")
                    }
                } else if refreshed_count == 0 {
                    format!(
                        "Failed to refresh {error_count} plugin source(s) — check error details below"
                    )
                } else {
                    format!(
                        "Refreshed {refreshed_count} plugin source(s); {error_count} failed — check error details below"
                    )
                };
                PluginStoreJobResult {
                    config: Ok(cfg),
                    toast: Some(toast),
                    clear_source_input: false,
                    rescan_plugins: false,
                    disable_installed_ids: Vec::new(),
                    uninstalled_ids: Vec::new(),
                    pending_install_review: None,
                    clear_install_review: false,
                }
            }
            Err(err) => PluginStoreJobResult {
                config: Err(err),
                toast: None,
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: false,
            },
        },
    );
}

/// Enables or disables a configured plugin source.
pub fn begin_toggle_source(state: &mut DesktopState, source_id: String, enabled: bool) {
    if !check_writable_for_ui(state) {
        return;
    }
    spawn_store_job(state, "Updating source…", move |data_dir| {
        let res = toggle_source_via_daemon_or_local(&data_dir, &source_id, enabled);
        PluginStoreJobResult {
            config: res,
            toast: Some(if enabled {
                format!("Enabled plugin source `{source_id}`")
            } else {
                format!("Disabled plugin source `{source_id}`")
            }),
            clear_source_input: false,
            rescan_plugins: false,
            disable_installed_ids: Vec::new(),
            uninstalled_ids: Vec::new(),
            pending_install_review: None,
            clear_install_review: false,
        }
    });
}

/// Removes a configured plugin source without deleting already-installed plugins.
pub fn begin_remove_source(state: &mut DesktopState, source_id: String) {
    if !check_writable_for_ui(state) {
        return;
    }
    spawn_store_job(state, "Removing source…", move |data_dir| {
        let res = remove_source_via_daemon_or_local(&data_dir, &source_id);
        PluginStoreJobResult {
            config: res,
            toast: Some(format!(
                "Removed plugin source `{source_id}` (installed plugins kept)"
            )),
            clear_source_input: false,
            rescan_plugins: false,
            disable_installed_ids: Vec::new(),
            uninstalled_ids: Vec::new(),
            pending_install_review: None,
            clear_install_review: false,
        }
    });
}

/// Updates the `auto_install_on_add` setting (default `false`). Never mutates the persisted
/// setting optimistically when busy or before the daemon/disk save succeeds.
pub fn begin_set_auto_install(state: &mut DesktopState, enabled: bool) {
    if !check_writable_for_ui(state) {
        return;
    }
    if state.plugin_store_ui.busy_job.is_some() {
        state.status_toast_filter = None;
        state.status_toast = Some("A plugin store operation is already running".to_string());
        return;
    }
    #[cfg(test)]
    {
        state.plugin_store_ui.config.auto_install_on_add = enabled;
    }
    #[cfg(not(test))]
    spawn_store_job(state, "Saving store setting…", move |data_dir| {
        let res = set_auto_install_via_daemon_or_local(&data_dir, enabled);
        PluginStoreJobResult {
            config: res,
            toast: Some(if enabled {
                "Auto-install on adding a source enabled".to_string()
            } else {
                "Auto-install on adding a source disabled (store-only)".to_string()
            }),
            clear_source_input: false,
            rescan_plugins: false,
            disable_installed_ids: Vec::new(),
            uninstalled_ids: Vec::new(),
            pending_install_review: None,
            clear_install_review: false,
        }
    });
}

/// Explicitly installs or switches `plugin_id` from the user's chosen `source_id`.
///
/// Never trusts self-reported catalog capability badges alone: always inspects and validates the
/// actual manifest first, pausing for explicit user confirmation whenever the verified manifest
/// declares `CommandHook` or any host `actions[].command`.
pub fn begin_install_from_source(
    state: &mut DesktopState,
    plugin_id: String,
    source_id: String,
    source_name: String,
) {
    if !check_writable_for_ui(state) {
        return;
    }
    let config_snapshot = state.plugin_store_ui.config.clone();
    spawn_store_job(
        state,
        &format!("Inspecting `{plugin_id}` manifest from {source_name}…"),
        move |data_dir| match inspect_and_maybe_install_from_source(
            &data_dir,
            &config_snapshot,
            &plugin_id,
            &source_id,
            &source_name,
            false,
            StoreFetchPolicy::STRICT,
        ) {
            Ok(InstallStepOutcome::NeedsConfirmation(review)) => PluginStoreJobResult {
                config: Ok(config_snapshot),
                toast: Some(format!(
                    "Review OS command permissions for `{plugin_id}` before installing"
                )),
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: Some(review),
                clear_install_review: false,
            },
            Ok(InstallStepOutcome::Installed(cfg)) => PluginStoreJobResult {
                config: Ok(cfg),
                toast: Some(format!(
                    "Installed `{plugin_id}` from {source_name} — switch it on below"
                )),
                clear_source_input: false,
                rescan_plugins: true,
                disable_installed_ids: vec![plugin_id],
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: true,
            },
            Err(err) => PluginStoreJobResult {
                config: Err(err),
                toast: None,
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: true,
            },
        },
    );
}

/// Completes a previously reviewed `CommandHook` plugin store installation after the user
/// explicitly reviewed the verified manifest capabilities and exact OS commands.
pub fn begin_confirm_install_from_source(state: &mut DesktopState) {
    if !check_writable_for_ui(state) {
        return;
    }
    let Some(review) = state.plugin_store_ui.pending_install_review.clone() else {
        return;
    };
    let config_snapshot = state.plugin_store_ui.config.clone();
    let plugin_id = review.plugin_id.clone();
    let source_id = review.source_id.clone();
    let source_name = review.source_name.clone();
    spawn_store_job(
        state,
        &format!("Installing `{plugin_id}` from {source_name}…"),
        move |data_dir| match inspect_and_maybe_install_from_source(
            &data_dir,
            &config_snapshot,
            &plugin_id,
            &source_id,
            &source_name,
            true,
            StoreFetchPolicy::STRICT,
        ) {
            Ok(InstallStepOutcome::Installed(cfg)) => PluginStoreJobResult {
                config: Ok(cfg),
                toast: Some(format!(
                    "Installed `{plugin_id}` from {source_name} — switch it on below"
                )),
                clear_source_input: false,
                rescan_plugins: true,
                disable_installed_ids: vec![plugin_id],
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: true,
            },
            Ok(InstallStepOutcome::NeedsConfirmation(review)) => PluginStoreJobResult {
                config: Ok(config_snapshot),
                toast: Some(format!(
                    "Review OS command permissions for `{plugin_id}` before installing"
                )),
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: Some(review),
                clear_install_review: false,
            },
            Err(err) => PluginStoreJobResult {
                config: Err(err),
                toast: None,
                clear_source_input: false,
                rescan_plugins: false,
                disable_installed_ids: Vec::new(),
                uninstalled_ids: Vec::new(),
                pending_install_review: None,
                clear_install_review: true,
            },
        },
    );
}

/// Cancels a pending `CommandHook` plugin store installation review.
pub fn cancel_install_review(state: &mut DesktopState) {
    state.plugin_store_ui.pending_install_review = None;
    state.status_toast_filter = None;
    state.status_toast = Some("Cancelled plugin installation".to_string());
}

/// Uninstalls `plugin_id` from `<data_dir>/plugins/<plugin_id>` (or a containment-verified
/// `root_dir` for manually placed local/URL plugins), clears its store origin and saved
/// enabled/disabled state, and triggers a plugin rescan.
pub fn begin_uninstall_plugin(
    state: &mut DesktopState,
    plugin_id: String,
    display_name: String,
    root_dir: Option<PathBuf>,
) {
    if !check_writable_for_ui(state) {
        return;
    }
    if !is_valid_plugin_id(&plugin_id) {
        state.status_toast_filter = None;
        state.status_toast = Some(format!("Cannot uninstall invalid plugin `{plugin_id}`"));
        return;
    }
    if is_reserved_builtin_plugin_id(&plugin_id) {
        let label = crate::plugins::plugin_display_name(&display_name, &plugin_id);
        state.status_toast_filter = None;
        state.status_toast = Some(format!("Built-in plugin “{label}” cannot be uninstalled"));
        return;
    }
    let label = crate::plugins::plugin_display_name(&display_name, &plugin_id).to_string();
    spawn_store_job(state, &format!("Uninstalling {label}…"), move |data_dir| {
        let res = uninstall_via_daemon_or_local(&data_dir, &plugin_id, root_dir.as_deref());
        PluginStoreJobResult {
            config: res,
            toast: Some(format!("Uninstalled plugin “{label}”")),
            clear_source_input: false,
            rescan_plugins: true,
            disable_installed_ids: Vec::new(),
            uninstalled_ids: vec![plugin_id],
            pending_install_review: None,
            clear_install_review: false,
        }
    });
}

// ── Settings → Plugins UI Cards ─────────────────────────────────────────────────────────

/// Settings → Plugins → **Plugin Sources** management card.
pub fn plugin_sources_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let store_ui = &state.plugin_store_ui;
    let busy = store_ui.busy_job.is_some();
    let source_count = store_ui.config.sources.len();

    let mut c = card(theme)
        .key("settings-plugin-sources")
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(ui::GAP_ROW)
                .child(
                    text(format!("Plugin Sources ({source_count})"))
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    small_button(
                        "settings-plugin-sources-refresh-all",
                        if busy { "Working…" } else { "Refresh All" },
                        &assets::REFRESH,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| begin_refresh_sources(s, None)),
                ),
        )
        .child(
            text("Add plugin source JSON URLs to populate the Plugin Store below. Adding a source never auto-installs plugins unless you explicitly opt in.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    row()
                        .h(28.0)
                        .px(8.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .center_y()
                        .radius(7.0)
                        .fill(theme.sidebar)
                        .border(1.0, theme.border)
                        .child(
                            text_input(&store_ui.source_url_edit, TYPE_MICRO.mono())
                                .key("settings-plugin-source-url-input")
                                .label("Add Source URL")
                                .single_line()
                                .h(24.0)
                                .align_y(Align::Center)
                                .grow(1.0)
                                .min_w(0.0)
                                .fill(Color::TRANSPARENT)
                                .focusable(true)
                                .placeholder(
                                    "Add Source URL… (https://.../plugins.json)",
                                    theme.text_tertiary,
                                )
                                .color(theme.text_primary)
                                .caret_color(theme.accent)
                                .on_edit(|s: &mut DesktopState| {
                                    &mut s.plugin_store_ui.source_url_edit
                                })
                                .on_submit(|s: &mut DesktopState, _tx| begin_add_source(s)),
                        ),
                )
                .child(
                    small_button(
                        "settings-plugin-source-add",
                        if busy { "Working…" } else { "Add Source URL…" },
                        &assets::PLUS,
                        theme,
                    )
                    .on_press(begin_add_source),
                ),
        )
        .child(
            row()
                .key("settings-community-plugin-source")
                .w_full()
                .min_w(0.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .role("button")
                .label("Use the Suzaku Community Registry source URL")
                .focusable(true)
                .hover_brightness(1.1)
                .on_press(|s: &mut DesktopState| {
                    s.plugin_store_ui.source_url_edit =
                        TextEdit::new(COMMUNITY_PLUGIN_SOURCE_URL);
                })
                .child(icon(&assets::PUZZLE, 12.0).color(theme.accent))
                .child(
                    text(format!(
                        "Use Community Registry · {COMMUNITY_PLUGIN_SOURCE_URL}"
                    ))
                    .font(TYPE_MICRO)
                    .color(theme.accent)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
                ),
        )
        .child(setting_row(
            "Auto-Install When Adding Source",
            "Off by default. When off, adding a source JSON only populates the Plugin Store and never installs plugins automatically.",
            toggle_switch(
                "settings-plugin-store-auto-install",
                "Auto-Install When Adding Source",
                store_ui.config.auto_install_on_add,
                theme,
                |s: &mut DesktopState| {
                    let next = !s.plugin_store_ui.config.auto_install_on_add;
                    begin_set_auto_install(s, next);
                },
            ),
            theme,
        ));

    if let Some(ref label) = store_ui.busy_label {
        c = c.child(
            text(label.as_str())
                .font(TYPE_MICRO)
                .color(theme.accent)
                .w_full()
                .min_w(0.0)
                .truncate(),
        );
    }

    if let Some(ref err) = store_ui.last_error {
        c = c.child(
            row()
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(7.0)
                .radius(7.0)
                .fill(rgba(239, 68, 68, 0.12))
                .border(1.0, rgba(239, 68, 68, 0.35))
                .child(
                    text(err.as_str())
                        .font(TYPE_MICRO)
                        .color(rgba(248, 113, 113, 1.0))
                        .w_full()
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }

    if store_ui.config.sources.is_empty() {
        c = c.child(
            text("No plugin sources configured yet. Add a source JSON URL above to browse plugins in the store.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    } else {
        let mut list = col().w_full().min_w(0.0).gap(8.0);
        for source in &store_ui.config.sources {
            list = list.child(source_row(source, theme));
        }
        c = c.child(list);
    }

    c
}

fn source_row(source: &PluginSourceRecord, theme: &PhoenixTheme) -> El {
    let sid_refresh = source.id.clone();
    let sid_toggle = source.id.clone();
    let sid_remove = source.id.clone();
    let next_enabled = !source.enabled;
    let entry_count = source
        .cached_catalog
        .as_ref()
        .map_or(0, |cat| cat.plugins.len());

    let mut info = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .child(
                    text(&source.name)
                        .font(TYPE_BODY_MEDIUM)
                        .color(if source.enabled {
                            theme.text_primary
                        } else {
                            theme.text_tertiary
                        })
                        .grow(1.0)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
                .child(
                    row()
                        .h(18.0)
                        .px(6.0)
                        .center()
                        .radius(9.0)
                        .fill(theme.ctl)
                        .child(
                            text(format!("{entry_count} plugins"))
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_secondary),
                        ),
                ),
        )
        .child(
            text(&source.url)
                .font(TYPE_MICRO.mono())
                .color(theme.text_tertiary)
                .w_full()
                .min_w(0.0)
                .shrink()
                .truncate(),
        );

    if let Some(ref err) = source.last_error {
        info = info.child(
            text(format!("Last error: {err}"))
                .font(TYPE_MICRO)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    row()
        .key(format!("plugin-source-row-{}", source.id))
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(10.0)
        .gap(8.0)
        .center_y()
        .radius(8.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(info)
        .child(
            small_button(
                format!("plugin-source-refresh-{}", source.id),
                "Refresh",
                &assets::REFRESH,
                theme,
            )
            .on_press(move |s: &mut DesktopState| {
                begin_refresh_sources(s, Some(sid_refresh.clone()));
            }),
        )
        .child(toggle_switch(
            format!("plugin-source-toggle-{}", source.id),
            format!("Enable source {}", source.name),
            source.enabled,
            theme,
            move |s: &mut DesktopState| {
                begin_toggle_source(s, sid_toggle.clone(), next_enabled);
            },
        ))
        .child(
            small_button(
                format!("plugin-source-remove-{}", source.id),
                "Remove",
                &assets::TRASH,
                theme,
            )
            .on_press(move |s: &mut DesktopState| {
                begin_remove_source(s, sid_remove.clone());
            }),
        )
}

/// Renders an explicit confirmation banner when a user triggers an installed plugin's host OS
/// command (`actions[].command`) that has not yet been approved for the current manifest/command.
pub fn pending_command_confirm_card(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let pending = state.plugin_store_ui.pending_command_confirm.as_ref()?;
    let cmd_display = pending.command.join(" ");
    let mut c = card(theme)
        .key("plugin-cmd-confirm-card")
        .fill(rgba(239, 68, 68, 0.08))
        .border(1.0, rgba(239, 68, 68, 0.42))
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(icon(&assets::LOCK, 15.0).color(rgba(248, 113, 113, 1.0)))
                .child(
                    text(format!(
                        "Confirm host OS command for “{} · {}”",
                        pending.plugin_name, pending.action_label
                    ))
                    .font(TYPE_SUBHEAD)
                    .color(theme.text_primary)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
                ),
        )
        .child(
            text("This plugin requests running an external program under your user account. Only allow commands from plugins you trust. Approval resets automatically if the plugin manifest or command changes.")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .px(9.0)
                .py(7.0)
                .gap(3.0)
                .radius(6.0)
                .fill(theme.sidebar)
                .border(1.0, theme.border)
                .child(
                    text(format!("Command: {cmd_display}"))
                        .key("plugin-cmd-confirm-command")
                        .font(TYPE_MICRO.mono())
                        .color(theme.text_primary)
                        .w_full()
                        .min_w(0.0)
                        .wrap(),
                ),
        );

    if let Some(ref cwd) = pending.cwd {
        c = c.child(
            text(format!("Working folder: {}", cwd.display()))
                .font(TYPE_MICRO.mono())
                .color(theme.text_tertiary)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    c = c.child(
        row()
            .w_full()
            .min_w(0.0)
            .flex_wrap()
            .gap(8.0)
            .child(
                small_button(
                    "plugin-cmd-confirm-approve",
                    "Approve & Run",
                    &assets::CHECK,
                    theme,
                )
                .on_press(|s: &mut DesktopState| {
                    crate::plugins::confirm_pending_command_action(s, true);
                }),
            )
            .child(
                small_button(
                    "plugin-cmd-confirm-once",
                    "Run Once",
                    &assets::EXTERNAL_LINK,
                    theme,
                )
                .on_press(|s: &mut DesktopState| {
                    crate::plugins::confirm_pending_command_action(s, false);
                }),
            )
            .child(
                small_button(
                    "plugin-cmd-confirm-cancel",
                    "Cancel",
                    &assets::X_MARK,
                    theme,
                )
                .on_press(|s: &mut DesktopState| {
                    crate::plugins::cancel_pending_command_action(s);
                }),
            ),
    );
    Some(c)
}

fn install_review_banner(review: &PendingStoreInstallReview, theme: &PhoenixTheme) -> El {
    let caps_text = if review.verified.capabilities.is_empty() {
        "None".to_string()
    } else {
        review.verified.capabilities.join(", ")
    };

    let mut box_el = col()
        .key("plugin-store-install-confirm")
        .w_full()
        .min_w(0.0)
        .px(11.0)
        .py(11.0)
        .gap(8.0)
        .radius(8.0)
        .fill(rgba(245, 158, 11, 0.10))
        .border(1.0, rgba(245, 158, 11, 0.45))
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(icon(&assets::LOCK, 14.0).color(rgba(251, 191, 36, 1.0)))
                .child(
                    text(format!(
                        "Confirm install: “{}” ({} v{}) declares OS command access",
                        review.verified.name, review.plugin_id, review.version
                    ))
                    .font(TYPE_BODY_MEDIUM)
                    .color(theme.text_primary)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
                ),
        )
        .child(
            text(format!(
                "Verified manifest capabilities (from {}): {caps_text}",
                review.source_name
            ))
            .key("plugin-store-install-confirm-caps")
            .font(TYPE_MICRO)
            .color(theme.text_secondary)
            .w_full()
            .min_w(0.0)
            .wrap(),
        );

    if review.catalog_omitted_command_hook {
        box_el = box_el.child(
            text("Warning: The source catalog did not advertise CommandHook, but the actual plugin manifest requests host OS command execution.")
                .key("plugin-store-install-confirm-mismatch")
                .font(TYPE_MICRO_SEMIBOLD)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    if !review.verified.host_commands.is_empty() {
        let mut cmd_list = col()
            .w_full()
            .min_w(0.0)
            .px(9.0)
            .py(7.0)
            .gap(4.0)
            .radius(6.0)
            .fill(theme.sidebar)
            .border(1.0, theme.border)
            .child(
                text("Declared host OS command(s):")
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.text_secondary),
            );
        for cmd in &review.verified.host_commands {
            cmd_list = cmd_list.child(
                text(format!("{}: {}", cmd.action_label, cmd.command.join(" ")))
                    .key(format!("plugin-store-install-cmd-{}", cmd.action_id))
                    .font(TYPE_MICRO.mono())
                    .color(theme.text_primary)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
            );
        }
        box_el = box_el.child(cmd_list);
    }

    box_el.child(
        row()
            .w_full()
            .min_w(0.0)
            .flex_wrap()
            .gap(8.0)
            .child(
                small_button(
                    "plugin-store-install-confirm-accept",
                    "Confirm & Install",
                    &assets::CHECK,
                    theme,
                )
                .on_press(begin_confirm_install_from_source),
            )
            .child(
                small_button(
                    "plugin-store-install-confirm-cancel",
                    "Cancel",
                    &assets::X_MARK,
                    theme,
                )
                .on_press(cancel_install_review),
            ),
    )
}

/// Settings → Plugins → **Plugin Store** browser card.
pub fn plugin_store_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let store_ui = &state.plugin_store_ui;
    let all_plugins = aggregate_store_catalog(&store_ui.config);
    let query = store_ui.search_edit.text.trim().to_ascii_lowercase();

    let filtered: Vec<&AggregatedStorePlugin> = all_plugins
        .iter()
        .filter(|plugin| matches_store_query(plugin, &query))
        .collect();

    let count_label = if query.is_empty() {
        format!("Plugin Store ({})", all_plugins.len())
    } else {
        format!("Plugin Store ({}/{})", filtered.len(), all_plugins.len())
    };

    let mut search_bar = row()
        .w_full()
        .min_w(0.0)
        .h(28.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(7.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(icon(&assets::SEARCH, 13.0).color(theme.text_tertiary))
        .child(
            text_input(&store_ui.search_edit, TYPE_MICRO)
                .key("settings-plugin-store-search")
                .label("Search Plugin Store")
                .single_line()
                .h(24.0)
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(Color::TRANSPARENT)
                .focusable(true)
                .placeholder(
                    "Search store plugins by name, ID, capability, or source…",
                    theme.text_tertiary,
                )
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(|s: &mut DesktopState| &mut s.plugin_store_ui.search_edit),
        );

    if !query.is_empty() {
        search_bar = search_bar.child(
            row()
                .key("settings-plugin-store-search-clear")
                .size(20.0, 20.0)
                .center()
                .radius(5.0)
                .role("button")
                .label("Clear store search")
                .focusable(true)
                .hover_fill(theme.ctl_strong)
                .on_press(|s: &mut DesktopState| {
                    s.plugin_store_ui.search_edit = TextEdit::new("");
                })
                .child(icon(&assets::X_MARK, 11.0).color(theme.text_secondary)),
        );
    }

    let mut c = card(theme)
        .key("settings-plugin-store")
        .child(
            text(count_label)
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary)
                .w_full()
                .min_w(0.0)
                .truncate(),
        )
        .child(search_bar);

    if let Some(ref review) = store_ui.pending_install_review {
        c = c.child(install_review_banner(review, theme));
    }

    if all_plugins.is_empty() {
        c = c.child(
            text("No plugins in the store yet. Add and enable a plugin source above to browse available plugins.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        );
    } else if filtered.is_empty() {
        c = c.child(
            text(format!(
                "No store plugins match “{}”.",
                store_ui.search_edit.text.trim()
            ))
            .font(TYPE_META)
            .color(theme.text_tertiary)
            .w_full()
            .wrap(),
        );
    } else {
        let discovered = crate::plugins::discover_plugins();
        let mut list = col().w_full().min_w(0.0).gap(10.0);
        for plugin in filtered {
            list = list.child(store_plugin_row(
                state,
                store_ui,
                plugin,
                &discovered,
                theme,
            ));
        }
        c = c.child(list);
    }

    c
}

fn matches_store_query(plugin: &AggregatedStorePlugin, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    plugin.id.to_ascii_lowercase().contains(query)
        || plugin.name.to_ascii_lowercase().contains(query)
        || plugin.description.to_ascii_lowercase().contains(query)
        || plugin.offers.iter().any(|offer| {
            offer.source_name.to_ascii_lowercase().contains(query)
                || offer
                    .capabilities
                    .iter()
                    .any(|c| c.to_ascii_lowercase().contains(query))
                || offer
                    .permissions
                    .iter()
                    .any(|p| p.to_ascii_lowercase().contains(query))
        })
}

fn bounded_installed_badge(label: &str, theme: &PhoenixTheme) -> El {
    let (bg, border, fg) = if theme.dark {
        (
            rgba(34, 197, 94, 0.16),
            rgba(74, 222, 128, 0.38),
            rgba(134, 239, 172, 1.0),
        )
    } else {
        (
            rgba(22, 163, 74, 0.12),
            rgba(22, 163, 74, 0.34),
            rgba(21, 128, 61, 1.0),
        )
    };
    row()
        .h(24.0)
        .px(9.0)
        .max_w(MAX_BADGE_WIDTH)
        .min_w(0.0)
        .shrink()
        .center_y()
        .radius(ui::RADIUS_PANEL)
        .fill(bg)
        .border(1.0, border)
        .child(
            text(label)
                .font(TYPE_MICRO_SEMIBOLD)
                .color(fg)
                .min_w(0.0)
                .shrink()
                .truncate(),
        )
}

fn store_plugin_row(
    state: &DesktopState,
    store_ui: &PluginStoreUiState,
    plugin: &AggregatedStorePlugin,
    discovered: &[crate::plugins::PluginManifest],
    theme: &PhoenixTheme,
) -> El {
    // Reconcile store metadata with the actual discovered plugins on disk so an uninstalled
    // plugin can never show an Enable toggle (even with a stale `installed_sources` entry) and a
    // locally installed plugin without a store origin still displays as installed + uninstallable.
    let installed_manifest = discovered.iter().find(|p| p.id == plugin.id);
    let is_installed = installed_manifest.is_some();
    let installed_origin = is_installed
        .then_some(plugin.installed_from.as_ref())
        .flatten();
    let Some(selected) = store_ui.selected_offer_with_origin(plugin, installed_origin) else {
        return el();
    };

    let mut header_left = row()
        .grow(1.0)
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .flex_wrap()
        .child(
            text(&plugin.name)
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .max_w(MAX_CTA_WIDTH)
                .min_w(0.0)
                .shrink()
                .truncate(),
        )
        .child(
            text(&plugin.id)
                .font(TYPE_MICRO.mono())
                .color(theme.text_tertiary)
                .max_w(MAX_PILL_WIDTH)
                .min_w(0.0)
                .shrink()
                .truncate(),
        )
        .child(
            row()
                .h(18.0)
                .px(6.0)
                .max_w(MAX_PILL_WIDTH)
                .min_w(0.0)
                .center_y()
                .radius(5.0)
                .fill(theme.ctl)
                .child(
                    text(format!("v{}", selected.version))
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.text_secondary)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                ),
        );

    if let Some(manifest) = installed_manifest {
        let badge_label = match installed_origin {
            Some(origin) => format!("Installed · {} v{}", origin.source_name, origin.version),
            None if !manifest.version.trim().is_empty() => {
                format!("Installed · Local v{}", manifest.version.trim())
            }
            None => "Installed · Local".to_string(),
        };
        header_left = header_left.child(bounded_installed_badge(&badge_label, theme));
    }

    let mut header = row()
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(8.0)
        .child(header_left);

    if let Some(manifest) = installed_manifest {
        let is_enabled = crate::plugins::enabled(state, manifest);
        let pid_toggle = plugin.id.clone();
        let display_name_toggle =
            crate::plugins::plugin_display_name(&plugin.name, &plugin.id).to_string();
        header = header.child(toggle_switch(
            format!("store-plugin-toggle-{}", plugin.id),
            format!("Enable {display_name_toggle}"),
            is_enabled,
            theme,
            move |s: &mut DesktopState| {
                let next = !crate::plugins::is_plugin_enabled(s, &pid_toggle);
                crate::plugins::set_plugin_enabled(s, &pid_toggle, next);
                if crate::plugins::is_plugin_enabled(s, &pid_toggle) == next {
                    s.status_toast_filter = None;
                    s.status_toast = Some(format!(
                        "{} plugin “{display_name_toggle}”",
                        if next { "Enabled" } else { "Disabled" }
                    ));
                }
            },
        ));
    }

    let mut entry_col = col()
        .key(format!("store-plugin-card-{}", plugin.id))
        .w_full()
        .min_w(0.0)
        .px(11.0)
        .py(11.0)
        .gap(8.0)
        .radius(8.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(header);

    if !plugin.description.trim().is_empty() {
        entry_col = entry_col.child(
            text(&plugin.description)
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    // Capabilities & permissions pills: prefer verified inline manifest capabilities when
    // available rather than trusting self-reported catalog badges alone.
    let verified_inline = selected
        .entry
        .manifest
        .as_ref()
        .and_then(|val| inspect_plugin_manifest_value(val).ok());
    let displayed_caps: &[String] = match &verified_inline {
        Some(summary) => &summary.capabilities,
        None => &selected.capabilities,
    };
    let caps_verified = verified_inline.is_some();

    if !displayed_caps.is_empty() || !selected.permissions.is_empty() {
        let mut pills = row().w_full().min_w(0.0).flex_wrap().gap(5.0);
        for cap in displayed_caps {
            let is_cmd_hook = cap == "CommandHook";
            let (fill, border, fg) = if is_cmd_hook {
                (
                    rgba(239, 68, 68, 0.14),
                    rgba(239, 68, 68, 0.42),
                    rgba(248, 113, 113, 1.0),
                )
            } else {
                (theme.ctl, theme.border, theme.text_secondary)
            };
            pills = pills.child(
                row()
                    .h(20.0)
                    .px(7.0)
                    .max_w(MAX_PILL_WIDTH)
                    .min_w(0.0)
                    .center_y()
                    .radius(5.0)
                    .fill(fill)
                    .border(1.0, border)
                    .child(
                        text(if is_cmd_hook {
                            "CommandHook (OS Commands)"
                        } else {
                            cap.as_str()
                        })
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(fg)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                    ),
            );
        }
        for perm in &selected.permissions {
            pills = pills.child(
                row()
                    .h(20.0)
                    .px(7.0)
                    .max_w(MAX_PILL_WIDTH)
                    .min_w(0.0)
                    .gap(4.0)
                    .center_y()
                    .radius(5.0)
                    .fill(rgba(245, 158, 11, 0.12))
                    .border(1.0, rgba(245, 158, 11, 0.35))
                    .child(icon(&assets::LOCK, 10.0).color(rgba(251, 191, 36, 1.0)))
                    .child(
                        text(perm)
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(rgba(251, 191, 36, 1.0))
                            .min_w(0.0)
                            .shrink()
                            .truncate(),
                    ),
            );
        }
        entry_col = entry_col.child(pills);
        if !caps_verified {
            entry_col = entry_col.child(
                text("Catalog badges are self-reported; actual manifest capabilities are verified before install.")
                    .font(TYPE_MICRO)
                    .color(theme.text_tertiary)
                    .w_full()
                    .min_w(0.0)
                    .wrap(),
            );
        }
    }
    if let Some(ref summary) = verified_inline
        && !summary.host_commands.is_empty()
    {
        let preview_cmds = summary
            .host_commands
            .iter()
            .map(|c| format!("{}: {}", c.action_label, c.command.join(" ")))
            .collect::<Vec<_>>()
            .join(" · ");
        entry_col = entry_col.child(
            text(format!("Declared OS command(s): {preview_cmds}"))
                .font(TYPE_MICRO.mono())
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    }

    // Multi-source picker whenever 2+ enabled sources offer the same plugin ID
    if plugin.has_multiple_sources() {
        let mut picker_row = row().w_full().min_w(0.0).flex_wrap().gap(6.0);
        for offer in &plugin.offers {
            let is_selected = offer.source_id == selected.source_id;
            let is_installed_source =
                installed_origin.is_some_and(|o| o.source_id == offer.source_id);
            let pid = plugin.id.clone();
            let sid = offer.source_id.clone();
            let label = if is_installed_source {
                format!("{} · v{} (installed)", offer.source_name, offer.version)
            } else {
                format!("{} · v{}", offer.source_name, offer.version)
            };
            picker_row = picker_row.child(
                row()
                    .key(format!(
                        "store-plugin-pick-{}-{}",
                        plugin.id, offer.source_id
                    ))
                    .h(24.0)
                    .px(9.0)
                    .max_w(MAX_CHIP_WIDTH)
                    .min_w(0.0)
                    .shrink()
                    .center_y()
                    .radius(6.0)
                    .role("button")
                    .label(format!(
                        "Select source {} for {}",
                        offer.source_name, plugin.name
                    ))
                    .focusable(true)
                    .press_scale(0.97)
                    .fill(if is_selected { theme.selrow } else { theme.ctl })
                    .hover_fill(if is_selected {
                        theme.selrow
                    } else {
                        theme.ctl_strong
                    })
                    .border(
                        1.0,
                        if is_selected {
                            theme.accent
                        } else {
                            theme.border
                        },
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.plugin_store_ui
                            .selected_source_for_plugin
                            .insert(pid.clone(), sid.clone());
                    })
                    .child(
                        text(label)
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(if is_selected {
                                theme.accent
                            } else {
                                theme.text_primary
                            })
                            .min_w(0.0)
                            .shrink()
                            .truncate(),
                    ),
            );
        }
        entry_col = entry_col.child(
            col()
                .w_full()
                .min_w(0.0)
                .gap(5.0)
                .child(
                    text(format!(
                        "Available from {} sources — choose source:",
                        plugin.offers.len()
                    ))
                    .font(TYPE_MICRO_SEMIBOLD)
                    .color(theme.text_tertiary)
                    .w_full()
                    .min_w(0.0)
                    .truncate(),
                )
                .child(picker_row),
        );
    } else {
        entry_col = entry_col.child(
            text(format!("Source: {}", selected.source_name))
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .min_w(0.0)
                .truncate(),
        );
    }

    // Explicit Install / Switch Source / Uninstall actions
    let install_label = match (installed_manifest, installed_origin) {
        (None, _) => format!("Install from {}", selected.source_name),
        (Some(_), Some(origin)) if origin.source_id != selected.source_id => {
            format!("Switch Source ({})", selected.source_name)
        }
        (Some(_), Some(origin)) if origin.version != selected.version => {
            format!("Update from {}", selected.source_name)
        }
        (Some(_), _) => format!("Reinstall from {}", selected.source_name),
    };

    let pid_install = plugin.id.clone();
    let sid_install = selected.source_id.clone();
    let sname_install = selected.source_name.clone();

    let mut actions = row()
        .w_full()
        .min_w(0.0)
        .flex_wrap()
        .gap(8.0)
        .center_y()
        .child(
            row()
                .key(format!("store-plugin-install-{}", plugin.id))
                .h(28.0)
                .px(11.0)
                .max_w(MAX_CTA_WIDTH)
                .min_w(0.0)
                .shrink()
                .gap(6.0)
                .center_y()
                .radius(7.0)
                .role("button")
                .label(install_label.clone())
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.accent)
                .hover_brightness(1.08)
                .on_press(move |s: &mut DesktopState| {
                    begin_install_from_source(
                        s,
                        pid_install.clone(),
                        sid_install.clone(),
                        sname_install.clone(),
                    );
                })
                .child(icon(&assets::FOLDER_DOWNLOAD, 13.0).color(Color::WHITE))
                .child(
                    text(install_label)
                        .font(TYPE_META_MEDIUM)
                        .color(Color::WHITE)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                ),
        );

    if let Some(manifest) = installed_manifest
        && !manifest.builtin
    {
        let pid_uninstall = plugin.id.clone();
        let pname_uninstall = plugin.name.clone();
        let root_uninstall = manifest.root_dir.clone();
        actions = actions.child(
            small_button(
                format!("store-plugin-uninstall-{}", plugin.id),
                "Uninstall",
                &assets::TRASH,
                theme,
            )
            .on_press(move |s: &mut DesktopState| {
                begin_uninstall_plugin(
                    s,
                    pid_uninstall.clone(),
                    pname_uninstall.clone(),
                    root_uninstall.clone(),
                );
            }),
        );
    }

    entry_col.child(actions)
}

// ── Daemon HTTP Client + Safe Local Fallback ────────────────────────────────────────────

fn daemon_request_json(
    data_dir: &Path,
    method: &'static str,
    path: &'static str,
    payload: Option<&Value>,
) -> Result<Option<Value>, String> {
    let port = phoenix_protocol::loopback::read_daemon_port(data_dir);
    let token = phoenix_protocol::loopback::read_rpc_token(data_dir);
    let body_bytes = payload
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|e| format!("failed to encode request: {e}"))?;

    match send_request(LoopbackRequest {
        port,
        method,
        path,
        token: token.as_deref(),
        body: body_bytes.as_deref(),
        connect_timeout: Duration::from_millis(800),
        read_timeout: Duration::from_secs(30),
        write_timeout: Duration::from_secs(5),
        max_response_bytes: 4 * 1024 * 1024,
    }) {
        Ok(resp) => {
            let parsed: Value = serde_json::from_slice(&resp.body)
                .map_err(|e| format!("invalid daemon JSON response: {e}"))?;
            if (200..300).contains(&resp.status) {
                Ok(Some(parsed))
            } else {
                let msg = parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("daemon rejected plugin store request");
                Err(msg.to_string())
            }
        }
        Err(LoopbackError::Unreachable(_)) => Ok(None),
        Err(LoopbackError::Transport(e)) | Err(LoopbackError::InvalidResponse(e)) => {
            Err(format!("daemon communication error: {e}"))
        }
    }
}

fn config_from_store_value(store: &Value) -> Result<PluginSourceConfig, String> {
    let snap: PluginStoreSnapshot = serde_json::from_value(store.clone())
        .map_err(|e| format!("invalid plugin store snapshot: {e}"))?;
    Ok(PluginSourceConfig {
        version: phoenix_core::plugin_store::PLUGIN_SOURCE_SCHEMA_VERSION,
        sources: snap.sources,
        installed_sources: snap.installed_sources,
        auto_install_on_add: snap.auto_install_on_add,
    })
}

#[cfg(not(test))]
fn fetch_store_via_daemon_or_local(data_dir: &Path) -> Result<PluginSourceConfig, String> {
    if let Some(resp) = daemon_request_json(data_dir, "GET", "/api/plugins/store", None)?
        && let Some(data) = resp.get("data")
    {
        return config_from_store_value(data);
    }
    PluginSourceConfig::load(data_dir)
}

fn add_source_via_daemon_or_local(
    data_dir: &Path,
    url: &str,
    confirm_auto_install: bool,
) -> Result<(PluginSourceConfig, String, Vec<String>), String> {
    let payload = json!({
        "url": url,
        "confirmAutoInstall": confirm_auto_install,
    });
    if let Some(resp) =
        daemon_request_json(data_dir, "POST", "/api/plugins/sources/add", Some(&payload))?
    {
        let data = resp
            .get("data")
            .ok_or_else(|| "missing data field in daemon response".to_string())?;
        let cfg = config_from_store_value(&data["store"])?;
        let source_name = data["source"]["name"].as_str().unwrap_or(url).to_string();
        let auto_installed: Vec<String> = data["auto_installed"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        return Ok((cfg, source_name, auto_installed));
    }

    // Standalone local fallback (strict HTTPS-only + SSRF-checked + source cap) when suzakud is
    // not running.
    add_source_local_with_policy(
        data_dir,
        url,
        confirm_auto_install,
        StoreFetchPolicy::STRICT,
    )
}

fn add_source_local_with_policy(
    data_dir: &Path,
    url: &str,
    confirm_auto_install: bool,
    policy: StoreFetchPolicy,
) -> Result<(PluginSourceConfig, String, Vec<String>), String> {
    let mut cfg = PluginSourceConfig::load(data_dir)?;
    if cfg.sources.len() >= MAX_PLUGIN_SOURCES {
        return Err(format!(
            "cannot add more than {MAX_PLUGIN_SOURCES} plugin sources"
        ));
    }
    if cfg.find_source_by_url(url).is_some() {
        return Err(format!("plugin source URL `{url}` is already added"));
    }
    let catalog = fetch_catalog_local_with_policy(url, policy)?;
    let source_name = catalog.name.clone();
    let id = cfg.generate_source_id(&source_name);
    let now = now_ms();
    cfg.add_source(PluginSourceRecord {
        id: id.clone(),
        name: source_name.clone(),
        url: url.to_string(),
        enabled: true,
        added_at_ms: now,
        last_fetched_at_ms: Some(now),
        last_error: None,
        cached_catalog: Some(catalog.clone()),
    })?;
    let mut auto_installed = Vec::new();
    if cfg.auto_install_on_add && confirm_auto_install {
        // Never silently hijack a plugin already installed from another source, and never
        // auto-install plugins that declare CommandHook / host OS commands.
        let candidates: Vec<StorePluginEntry> = catalog
            .plugins
            .iter()
            .filter(|entry| !cfg.installed_sources.contains_key(&entry.id))
            .cloned()
            .collect();
        let resolved = resolve_manifests_batch_local(&candidates, policy)?;
        for (entry, resolved_manifest) in resolved {
            if resolved_manifest.summary.has_command_hook {
                continue;
            }
            if install_plugin_manifest_to_disk(data_dir, &entry.id, &resolved_manifest.bytes)
                .is_ok()
            {
                cfg.installed_sources.insert(
                    entry.id.clone(),
                    InstalledPluginOrigin {
                        source_id: id.clone(),
                        source_name: source_name.clone(),
                        version: entry.version,
                        installed_at_ms: now_ms(),
                    },
                );
                auto_installed.push(entry.id);
            }
        }
    }
    cfg.save(data_dir)?;
    Ok((cfg, source_name, auto_installed))
}

fn refresh_sources_via_daemon_or_local(
    data_dir: &Path,
    source_id: Option<&str>,
) -> Result<(PluginSourceConfig, usize, usize), String> {
    let payload = json!({ "sourceId": source_id });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/sources/refresh",
        Some(&payload),
    )? {
        let cfg = config_from_store_value(&resp["data"]["store"])?;
        let refreshed_count = resp["data"]["refreshed"].as_array().map_or(0, Vec::len);
        let error_count = resp["data"]["errors"].as_array().map_or(0, Vec::len);
        return Ok((cfg, refreshed_count, error_count));
    }

    refresh_sources_local_with_policy(data_dir, source_id, StoreFetchPolicy::STRICT)
}

fn refresh_sources_local_with_policy(
    data_dir: &Path,
    source_id: Option<&str>,
    policy: StoreFetchPolicy,
) -> Result<(PluginSourceConfig, usize, usize), String> {
    let mut cfg = PluginSourceConfig::load(data_dir)?;
    let targets: Vec<(usize, String)> = cfg
        .sources
        .iter()
        .enumerate()
        .filter(|(_, src)| match source_id {
            Some(target) => src.id == target,
            None => src.enabled,
        })
        .map(|(idx, src)| (idx, src.url.clone()))
        .collect();

    let fetched = fetch_catalogs_batch_local(&targets, policy)?;
    let now = now_ms();
    let mut refreshed_count = 0usize;
    let mut error_count = 0usize;
    let mut single_error: Option<String> = None;
    for (idx, outcome) in fetched {
        if let Some(src) = cfg.sources.get_mut(idx) {
            match outcome {
                Ok(cat) => {
                    src.cached_catalog = Some(cat);
                    src.last_fetched_at_ms = Some(now);
                    src.last_error = None;
                    refreshed_count += 1;
                }
                Err(err) => {
                    src.last_error = Some(err.clone());
                    error_count += 1;
                    if source_id.is_some() {
                        single_error = Some(err);
                    }
                }
            }
        }
    }
    cfg.save(data_dir)?;
    if let Some(err) = single_error {
        return Err(err);
    }
    Ok((cfg, refreshed_count, error_count))
}

fn toggle_source_via_daemon_or_local(
    data_dir: &Path,
    source_id: &str,
    enabled: bool,
) -> Result<PluginSourceConfig, String> {
    let payload = json!({ "sourceId": source_id, "enabled": enabled });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/sources/toggle",
        Some(&payload),
    )? {
        return config_from_store_value(&resp["data"]["store"]);
    }

    let mut cfg = PluginSourceConfig::load(data_dir)?;
    cfg.set_source_enabled(source_id, enabled)?;
    cfg.save(data_dir)?;
    Ok(cfg)
}

fn remove_source_via_daemon_or_local(
    data_dir: &Path,
    source_id: &str,
) -> Result<PluginSourceConfig, String> {
    let payload = json!({ "sourceId": source_id });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/sources/remove",
        Some(&payload),
    )? {
        return config_from_store_value(&resp["data"]["store"]);
    }

    let mut cfg = PluginSourceConfig::load(data_dir)?;
    cfg.remove_source(source_id)
        .ok_or_else(|| format!("plugin source `{source_id}` not found"))?;
    cfg.save(data_dir)?;
    Ok(cfg)
}

#[cfg(not(test))]
fn set_auto_install_via_daemon_or_local(
    data_dir: &Path,
    enabled: bool,
) -> Result<PluginSourceConfig, String> {
    let payload = json!({ "autoInstallOnAdd": enabled });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/store/settings",
        Some(&payload),
    )? {
        return config_from_store_value(&resp["data"]["store"]);
    }

    let mut cfg = PluginSourceConfig::load(data_dir)?;
    cfg.auto_install_on_add = enabled;
    cfg.save(data_dir)?;
    Ok(cfg)
}

enum InstallStepOutcome {
    NeedsConfirmation(PendingStoreInstallReview),
    Installed(PluginSourceConfig),
}

fn inspect_and_maybe_install_from_source(
    data_dir: &Path,
    config_snapshot: &PluginSourceConfig,
    plugin_id: &str,
    source_id: &str,
    source_name: &str,
    confirmed: bool,
    policy: StoreFetchPolicy,
) -> Result<InstallStepOutcome, String> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(format!("invalid plugin id `{plugin_id}`"));
    }
    if is_reserved_builtin_plugin_id(plugin_id) {
        return Err(format!(
            "plugin id `{plugin_id}` is reserved by a built-in Suzaku plugin"
        ));
    }

    // Look up the offer from persisted config (falling back to the UI snapshot when disk has no
    // saved config yet, e.g. in unit tests), and ALWAYS inspect/verify the actual manifest before
    // installing rather than trusting self-reported catalog badges.
    let disk_cfg = PluginSourceConfig::load(data_dir).unwrap_or_else(|_| config_snapshot.clone());
    let (resolved_source_name, entry) =
        if let Some((src, entry)) = disk_cfg.find_offer(plugin_id, source_id) {
            if !src.enabled {
                return Err(format!("plugin source `{source_id}` is disabled"));
            }
            (src.name.clone(), entry.clone())
        } else if let Some((src, entry)) = config_snapshot.find_offer(plugin_id, source_id) {
            if !src.enabled {
                return Err(format!("plugin source `{source_id}` is disabled"));
            }
            (src.name.clone(), entry.clone())
        } else {
            return Err(format!(
                "plugin `{plugin_id}` is not offered by `{source_id}`"
            ));
        };

    let resolved = resolve_manifest_local(&entry, policy)?;
    if resolved.summary.has_command_hook && !confirmed {
        let catalog_claimed_cmd = entry.capabilities.iter().any(|c| c == "CommandHook");
        return Ok(InstallStepOutcome::NeedsConfirmation(
            PendingStoreInstallReview {
                plugin_id: plugin_id.to_string(),
                source_id: source_id.to_string(),
                source_name: if resolved_source_name.trim().is_empty() {
                    source_name.to_string()
                } else {
                    resolved_source_name
                },
                version: entry.version.clone(),
                verified: resolved.summary,
                catalog_omitted_command_hook: !catalog_claimed_cmd,
            },
        ));
    }

    let payload = json!({ "pluginId": plugin_id, "sourceId": source_id });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/store/install",
        Some(&payload),
    )? {
        return Ok(InstallStepOutcome::Installed(config_from_store_value(
            &resp["data"]["store"],
        )?));
    }

    let mut cfg = PluginSourceConfig::load(data_dir)?;
    if cfg.find_offer(plugin_id, source_id).is_none() {
        cfg = config_snapshot.clone();
    }
    install_plugin_manifest_to_disk(data_dir, &entry.id, &resolved.bytes)
        .map_err(|e| e.to_string())?;
    cfg.installed_sources.insert(
        plugin_id.to_string(),
        InstalledPluginOrigin {
            source_id: source_id.to_string(),
            source_name: resolved_source_name,
            version: entry.version,
            installed_at_ms: now_ms(),
        },
    );
    cfg.save(data_dir)?;
    Ok(InstallStepOutcome::Installed(cfg))
}

fn uninstall_via_daemon_or_local(
    data_dir: &Path,
    plugin_id: &str,
    root_dir: Option<&Path>,
) -> Result<PluginSourceConfig, String> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(format!("invalid plugin id `{plugin_id}`"));
    }
    if is_reserved_builtin_plugin_id(plugin_id) {
        return Err(format!(
            "plugin id `{plugin_id}` is reserved by a built-in Suzaku plugin"
        ));
    }
    let payload = json!({ "pluginId": plugin_id });
    if let Some(resp) = daemon_request_json(
        data_dir,
        "POST",
        "/api/plugins/store/uninstall",
        Some(&payload),
    )? {
        let removed_by_daemon = resp["data"]["removed_from_disk"].as_bool().unwrap_or(false);
        if !removed_by_daemon && let Some(dir) = root_dir {
            crate::plugins::remove_contained_plugin_dir(data_dir, plugin_id, dir)?;
        }
        return config_from_store_value(&resp["data"]["store"]);
    }

    crate::plugins::uninstall_plugin_from_data_dir(data_dir, plugin_id, root_dir)?;
    let mut cfg = PluginSourceConfig::load(data_dir)?;
    if cfg.installed_sources.remove(plugin_id).is_some() {
        cfg.save(data_dir)?;
    }
    Ok(cfg)
}

#[cfg(test)]
fn check_public_https_url(url: &reqwest::Url) -> Result<(), String> {
    phoenix_core::plugin_store_fetch::check_store_target(url, StoreFetchPolicy::STRICT)
}

fn fetch_catalog_local_with_policy(
    raw_url: &str,
    policy: StoreFetchPolicy,
) -> Result<PluginSourceCatalog, String> {
    let client = build_store_client(policy).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start HTTP runtime: {e}"))?;
    rt.block_on(fetch_and_validate_catalog_with_client(
        &client, raw_url, policy,
    ))
    .map_err(|e| e.to_string())
}

type CatalogFetchOutcome = (usize, Result<PluginSourceCatalog, String>);

fn fetch_catalogs_batch_local(
    targets: &[(usize, String)],
    policy: StoreFetchPolicy,
) -> Result<Vec<CatalogFetchOutcome>, String> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let client = build_store_client(policy).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start HTTP runtime: {e}"))?;
    let owned: Vec<(usize, String)> = targets.to_vec();
    Ok(
        rt.block_on(phoenix_core::plugin_store_fetch::map_bounded_ordered(
            owned,
            MAX_CONCURRENT_STORE_FETCHES,
            move |(idx, url)| {
                let client = client.clone();
                async move {
                    let res = fetch_and_validate_catalog_with_client(&client, &url, policy)
                        .await
                        .map_err(|e| e.to_string());
                    (idx, res)
                }
            },
        )),
    )
}

fn resolve_manifest_local(
    entry: &StorePluginEntry,
    policy: StoreFetchPolicy,
) -> Result<ResolvedStoreManifest, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start HTTP runtime: {e}"))?;
    rt.block_on(resolve_manifest_for_entry(entry, policy))
        .map_err(|e| e.to_string())
}

fn resolve_manifests_batch_local(
    entries: &[StorePluginEntry],
    policy: StoreFetchPolicy,
) -> Result<Vec<(StorePluginEntry, ResolvedStoreManifest)>, String> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let client = build_store_client(policy).map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start HTTP runtime: {e}"))?;
    let owned = entries.to_vec();
    let results = rt.block_on(phoenix_core::plugin_store_fetch::map_bounded_ordered(
        owned,
        MAX_CONCURRENT_STORE_FETCHES,
        move |entry| {
            let client = client.clone();
            async move {
                let res = resolve_manifest_with_client(&client, &entry, policy).await;
                (entry, res)
            }
        },
    ));
    Ok(results
        .into_iter()
        .filter_map(|(entry, res)| res.ok().map(|manifest| (entry, manifest)))
        .collect())
}

#[cfg(test)]
mod tests {
    use rune::{Cx, Env, Runtime};

    use super::*;
    use crate::settings::settings_modal_view;
    use crate::state::SettingsTab;

    fn sample_multi_source_config() -> PluginSourceConfig {
        let mut cfg = PluginSourceConfig::default();
        let entry_a = StorePluginEntry {
            id: "shared-tagger".to_string(),
            name: "Shared Tagger".to_string(),
            version: "1.0.0".to_string(),
            description: "Tags library items automatically.".to_string(),
            author: "Official Team".to_string(),
            homepage: None,
            capabilities: vec!["AutoTagger".to_string()],
            permissions: vec!["tags:write".to_string()],
            manifest_url: Some("https://official.example/shared-tagger.json".to_string()),
            manifest: None,
            sha256: None,
            min_suzaku_version: None,
        };
        let entry_b = StorePluginEntry {
            id: "shared-tagger".to_string(),
            name: "Shared Tagger".to_string(),
            version: "2.0.0".to_string(),
            description: "Community fork with extra models.".to_string(),
            author: "Community".to_string(),
            homepage: None,
            capabilities: vec!["AutoTagger".to_string(), "BatchMacro".to_string()],
            permissions: vec!["tags:write".to_string()],
            manifest_url: Some("https://community.example/shared-tagger.json".to_string()),
            manifest: None,
            sha256: None,
            min_suzaku_version: None,
        };
        cfg.add_source(PluginSourceRecord {
            id: "official".to_string(),
            name: "Official Repo".to_string(),
            url: "https://official.example/plugins.json".to_string(),
            enabled: true,
            added_at_ms: 100,
            last_fetched_at_ms: Some(100),
            last_error: None,
            cached_catalog: Some(PluginSourceCatalog {
                version: 1,
                name: "Official Repo".to_string(),
                description: None,
                homepage: None,
                plugins: vec![entry_a],
            }),
        })
        .unwrap();
        cfg.add_source(PluginSourceRecord {
            id: "community".to_string(),
            name: "Community Fork".to_string(),
            url: "https://community.example/plugins.json".to_string(),
            enabled: true,
            added_at_ms: 200,
            last_fetched_at_ms: Some(200),
            last_error: None,
            cached_catalog: Some(PluginSourceCatalog {
                version: 1,
                name: "Community Fork".to_string(),
                description: None,
                homepage: None,
                plugins: vec![entry_b],
            }),
        })
        .unwrap();
        cfg
    }

    fn mount_plugins_settings_at(state: DesktopState, size: (f32, f32)) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                settings_modal_view(s, &PhoenixTheme::for_mode(s.dark), cx)
            },
            size,
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(0.5);
        rt
    }

    fn mount_plugins_settings(state: DesktopState) -> Runtime<DesktopState> {
        mount_plugins_settings_at(state, (1440.0, 900.0))
    }

    fn rect_of(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.rect)
            .unwrap_or_else(|| panic!("missing element {key}"))
    }

    fn reveal(rt: &mut Runtime<DesktopState>, key: &str) -> [f32; 4] {
        let [sx, sy, sw, sh] = rect_of(rt, "settings-scroll");
        for _ in 0..80 {
            let r = rect_of(rt, key);
            if r[1] >= sy && r[1] + r[3] <= sy + sh {
                return r;
            }
            let dy = if r[1] < sy { 60.0 } else { -60.0 };
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(sx + sw * 0.5, sy + sh * 0.5));
            rt.frame(0.5);
        }
        panic!("{key} never scrolled into view");
    }

    #[test]
    fn plugins_tab_renders_sources_and_multi_source_picker_and_switches_selection() {
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        state.plugin_store_ui.config = sample_multi_source_config();
        assert!(
            !state.plugin_store_ui.config.auto_install_on_add,
            "auto_install_on_add must default to false"
        );

        let mut rt = mount_plugins_settings(state);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Plugin Sources (2)"));
        assert!(texts.iter().any(|t| t == "Plugin Store (1)"));
        assert!(texts.iter().any(|t| t == "Install from Official Repo"));

        // Verify both source picker buttons are present
        let pick_a = rt
            .elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("store-plugin-pick-shared-tagger-official"));
        let pick_b = rt
            .elements()
            .into_iter()
            .any(|e| e.key.as_deref() == Some("store-plugin-pick-shared-tagger-community"));
        assert!(pick_a && pick_b, "both source picker options must render");

        // Clicking the second source in the picker switches the install CTA to that source
        let [x, y, w, h] = reveal(&mut rt, "store-plugin-pick-shared-tagger-community");
        rt.pointer_move(x + w * 0.5, y + h * 0.5);
        rt.pointer_down(x + w * 0.5, y + h * 0.5);
        rt.pointer_up(x + w * 0.5, y + h * 0.5);
        rt.frame(0.5);
        assert_eq!(
            rt.state
                .plugin_store_ui
                .selected_source_for_plugin
                .get("shared-tagger")
                .map(String::as_str),
            Some("community")
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Install from Community Fork"));

        // Once installed from official, selecting community shows "Switch Source (Community Fork)",
        // "Uninstall", and the top-right enable switch.
        let _installed_guard = crate::plugins::TestPluginsGuard::with_manifests(vec![
            crate::plugins::PluginManifest {
                id: "shared-tagger".to_string(),
                name: "Shared Tagger".to_string(),
                version: "1.0.0".to_string(),
                author: "Official".to_string(),
                description: "Official tagger".to_string(),
                capabilities: vec![crate::plugins::PluginCapability::AutoTagger],
                theme_override: None,
                actions: Vec::new(),
                builtin: false,
                root_dir: None,
            },
        ]);
        let mut installed_state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        installed_state.plugin_store_ui.loaded = true;
        installed_state.plugin_store_ui.config = sample_multi_source_config();
        installed_state
            .plugin_store_ui
            .config
            .installed_sources
            .insert(
                "shared-tagger".to_string(),
                InstalledPluginOrigin {
                    source_id: "official".to_string(),
                    source_name: "Official Repo".to_string(),
                    version: "1.0.0".to_string(),
                    installed_at_ms: 300,
                },
            );
        installed_state
            .plugin_store_ui
            .selected_source_for_plugin
            .insert("shared-tagger".to_string(), "community".to_string());
        let rt_installed = mount_plugins_settings(installed_state);
        let texts: Vec<String> = rt_installed
            .elements()
            .into_iter()
            .filter_map(|e| e.text)
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t == "Installed · Official Repo v1.0.0")
        );
        assert!(texts.iter().any(|t| t == "Switch Source (Community Fork)"));
        assert!(texts.iter().any(|t| t == "Uninstall"));
    }

    #[test]
    fn store_search_filters_by_name_id_capability_and_source() {
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        state.plugin_store_ui.config = sample_multi_source_config();
        state.plugin_store_ui.search_edit = TextEdit::new("nonexistent-xyz");

        let rt = mount_plugins_settings(state);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Plugin Store (0/1)"));
        assert!(
            !rt.elements()
                .into_iter()
                .any(|e| e.key.as_deref() == Some("store-plugin-card-shared-tagger"))
        );
    }

    #[test]
    fn open_settings_plugins_loads_store_and_auto_install_does_not_flip_while_busy_or_read_only() {
        let mut state = DesktopState::default();
        assert!(!state.plugin_store_ui.loaded);
        state.open_settings(SettingsTab::Plugins);
        assert!(state.plugin_store_ui.loaded);
        assert!(!state.plugin_store_ui.config.auto_install_on_add);

        // Read-only mode refuses toggling auto_install_on_add
        state.prefs.read_only_mode = true;
        begin_set_auto_install(&mut state, true);
        assert!(!state.plugin_store_ui.config.auto_install_on_add);
        state.prefs.read_only_mode = false;

        // Busy store job refuses toggling auto_install_on_add optimistically
        state.plugin_store_ui.busy_job = Some(Arc::new(Mutex::new(None)));
        begin_set_auto_install(&mut state, true);
        assert!(!state.plugin_store_ui.config.auto_install_on_add);
    }

    #[test]
    fn plugin_sources_and_store_cards_stay_within_modal_bounds_with_max_length_names() {
        let long_source_a = "A".repeat(200);
        let long_source_b = "B".repeat(200);
        let long_plugin_name = "LongPluginTitle ".repeat(12);
        let long_url_a = format!(
            "https://example.com/{}/plugins.json",
            "path-segment-".repeat(12)
        );
        let long_url_b = format!(
            "https://mirror.example.com/{}/plugins.json",
            "mirror-".repeat(12)
        );

        let mut cfg = PluginSourceConfig::default();
        let entry_a = StorePluginEntry {
            id: "long-name-plugin".to_string(),
            name: long_plugin_name.clone(),
            version: "1.0.0-long-build-tag".to_string(),
            description: "Description ".repeat(20),
            author: "Author".to_string(),
            homepage: None,
            capabilities: vec!["AutoTagger".to_string(), "BatchMacro".to_string()],
            permissions: vec!["tags:write".to_string(), "library:read".to_string()],
            manifest_url: Some("https://example.com/plugin.json".to_string()),
            manifest: None,
            sha256: None,
            min_suzaku_version: None,
        };
        let mut entry_b = entry_a.clone();
        entry_b.version = "2.0.0-community-build".to_string();

        cfg.add_source(PluginSourceRecord {
            id: "long-a".to_string(),
            name: long_source_a.clone(),
            url: long_url_a,
            enabled: true,
            added_at_ms: 100,
            last_fetched_at_ms: Some(100),
            last_error: Some("Temporary upstream error ".repeat(8)),
            cached_catalog: Some(PluginSourceCatalog {
                version: 1,
                name: long_source_a.clone(),
                description: None,
                homepage: None,
                plugins: vec![entry_a],
            }),
        })
        .unwrap();
        cfg.add_source(PluginSourceRecord {
            id: "long-b".to_string(),
            name: long_source_b.clone(),
            url: long_url_b,
            enabled: true,
            added_at_ms: 200,
            last_fetched_at_ms: Some(200),
            last_error: None,
            cached_catalog: Some(PluginSourceCatalog {
                version: 1,
                name: long_source_b.clone(),
                description: None,
                homepage: None,
                plugins: vec![entry_b],
            }),
        })
        .unwrap();
        cfg.installed_sources.insert(
            "long-name-plugin".to_string(),
            InstalledPluginOrigin {
                source_id: "long-a".to_string(),
                source_name: long_source_a,
                version: "1.0.0-long-build-tag".to_string(),
                installed_at_ms: 300,
            },
        );

        let _long_plugin_guard = crate::plugins::TestPluginsGuard::with_manifests(vec![
            crate::plugins::PluginManifest {
                id: "long-name-plugin".to_string(),
                name: long_plugin_name.clone(),
                version: "1.0.0-long-build-tag".to_string(),
                author: "Author".to_string(),
                description: "Description".to_string(),
                capabilities: vec![crate::plugins::PluginCapability::AutoTagger],
                theme_override: None,
                actions: Vec::new(),
                builtin: false,
                root_dir: None,
            },
        ]);

        for size in [(1280.0, 720.0), (1440.0, 900.0)] {
            let mut state = DesktopState {
                settings_open: true,
                settings_tab: SettingsTab::Plugins,
                ..DesktopState::default()
            };
            state.plugin_store_ui.loaded = true;
            state.plugin_store_ui.config = cfg.clone();
            state
                .plugin_store_ui
                .selected_source_for_plugin
                .insert("long-name-plugin".to_string(), "long-b".to_string());

            let rt = mount_plugins_settings_at(state, size);
            let modal = rect_of(&rt, "settings-modal");
            let scroll = rect_of(&rt, "settings-scroll");
            let sources_card = rect_of(&rt, "settings-plugin-sources");
            let store_card = rect_of(&rt, "settings-plugin-store");

            for key in [
                "settings-plugin-sources",
                "settings-community-plugin-source",
                "plugin-source-row-long-a",
                "plugin-source-row-long-b",
                "plugin-source-refresh-long-a",
                "plugin-source-toggle-long-a",
                "plugin-source-remove-long-a",
                "settings-plugin-store",
                "store-plugin-card-long-name-plugin",
                "store-plugin-toggle-long-name-plugin",
                "store-plugin-pick-long-name-plugin-long-a",
                "store-plugin-pick-long-name-plugin-long-b",
                "store-plugin-install-long-name-plugin",
                "store-plugin-uninstall-long-name-plugin",
            ] {
                let r = rect_of(&rt, key);
                assert!(
                    r[0] >= scroll[0] - 0.5 && r[0] + r[2] <= scroll[0] + scroll[2] + 0.5,
                    "{size:?}: {key} [{}, {}] overflows scroll [{}, {}]",
                    r[0],
                    r[0] + r[2],
                    scroll[0],
                    scroll[0] + scroll[2]
                );
                assert!(
                    r[0] >= modal[0] - 0.5 && r[0] + r[2] <= modal[0] + modal[2] + 0.5,
                    "{size:?}: {key} [{}, {}] overflows modal [{}, {}]",
                    r[0],
                    r[0] + r[2],
                    modal[0],
                    modal[0] + modal[2]
                );
            }

            // Also verify EVERY mounted element whose vertical span sits inside the sources or
            // store card fits strictly within the modal horizontal bounds.
            let cards_top = sources_card[1].min(store_card[1]);
            let cards_bottom =
                (sources_card[1] + sources_card[3]).max(store_card[1] + store_card[3]);
            for el_info in rt.elements() {
                let r = el_info.rect;
                if r[2] <= 0.0 || r[3] <= 0.0 {
                    continue;
                }
                if r[1] >= cards_top - 0.5
                    && r[1] + r[3] <= cards_bottom + 0.5
                    && r[0] >= scroll[0] - 1.0
                {
                    assert!(
                        r[0] + r[2] <= modal[0] + modal[2] + 0.5,
                        "{size:?}: element {:?} ({:?}) [{}, {}] overflows modal right {}",
                        el_info.key,
                        el_info.text,
                        r[0],
                        r[0] + r[2],
                        modal[0] + modal[2]
                    );
                }
            }
        }
    }

    #[test]
    fn local_https_check_rejects_http_and_private_ips() {
        let http_url = reqwest::Url::parse("http://example.com/plugins.json").unwrap();
        assert!(check_public_https_url(&http_url).is_err());

        let loopback = reqwest::Url::parse("https://127.0.0.1/plugins.json").unwrap();
        assert!(check_public_https_url(&loopback).is_err());

        let private = reqwest::Url::parse("https://10.0.0.5/plugins.json").unwrap();
        assert!(check_public_https_url(&private).is_err());

        let public =
            reqwest::Url::parse("https://fredddi43.github.io/suzaku/plugins-source.json").unwrap();
        assert!(check_public_https_url(&public).is_ok());
    }

    #[test]
    fn local_fallback_fetches_sources_and_manifests_concurrently_bounded() {
        use axum::Router;
        use axum::http::{HeaderValue, StatusCode, header};
        use axum::response::IntoResponse;
        use axum::routing::get;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let routes: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));

        let srv_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let addr = srv_rt.block_on({
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let routes = Arc::clone(&routes);
            async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let app = Router::new().fallback(get(move |req: axum::extract::Request| {
                    let active = Arc::clone(&active);
                    let peak = Arc::clone(&peak);
                    let routes = Arc::clone(&routes);
                    async move {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        let path = req.uri().path().to_string();
                        let body = routes.lock().unwrap().get(&path).cloned();
                        active.fetch_sub(1, Ordering::SeqCst);
                        match body {
                            Some(bytes) => {
                                let mut resp = (StatusCode::OK, bytes).into_response();
                                resp.headers_mut().insert(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("application/json"),
                                );
                                resp
                            }
                            None => (StatusCode::NOT_FOUND, "missing").into_response(),
                        }
                    }
                }));
                tokio::spawn(async move {
                    let _ = axum::serve(listener, app).await;
                });
                addr
            }
        });

        {
            let mut map = routes.lock().unwrap();
            let mut manifest_entries = Vec::new();
            for i in 0..6 {
                map.insert(
                    format!("/src-{i}.json"),
                    serde_json::to_vec(&json!({
                        "version": 1,
                        "name": format!("Local Source {i}"),
                        "plugins": []
                    }))
                    .unwrap(),
                );
                let pid = format!("local-plug-{i}");
                map.insert(
                    format!("/m/{pid}.json"),
                    serde_json::to_vec(&json!({
                        "id": pid,
                        "name": format!("Local Plugin {i}"),
                        "version": "1.0.0",
                        "author": "Tester",
                        "description": "Manifest",
                        "capabilities": ["ToolbarAction"],
                        "actions": []
                    }))
                    .unwrap(),
                );
                manifest_entries.push(json!({
                    "id": pid,
                    "name": format!("Local Plugin {i}"),
                    "version": "1.0.0",
                    "description": "Manifest",
                    "author": "Tester",
                    "capabilities": ["ToolbarAction"],
                    "manifest_url": format!("http://{addr}/m/{pid}.json")
                }));
            }
            map.insert(
                "/auto.json".to_string(),
                serde_json::to_vec(&json!({
                    "version": 1,
                    "name": "Local Auto Source",
                    "plugins": manifest_entries
                }))
                .unwrap(),
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let policy = StoreFetchPolicy::allow_private_for_tests();
        let mut cfg = PluginSourceConfig::default();
        for i in 0..6 {
            cfg.add_source(PluginSourceRecord {
                id: format!("src-{i}"),
                name: format!("Local Source {i}"),
                url: format!("http://{addr}/src-{i}.json"),
                enabled: true,
                added_at_ms: 1,
                last_fetched_at_ms: None,
                last_error: None,
                cached_catalog: None,
            })
            .unwrap();
        }
        cfg.auto_install_on_add = true;
        cfg.save(dir.path()).unwrap();

        // 1. Refresh 6 sources concurrently with bounded concurrency.
        peak.store(0, Ordering::SeqCst);
        let (refreshed_cfg, refreshed_count, error_count) =
            refresh_sources_local_with_policy(dir.path(), None, policy).unwrap();
        assert_eq!((refreshed_count, error_count), (6, 0));
        assert!(
            refreshed_cfg
                .sources
                .iter()
                .all(|s| s.cached_catalog.is_some())
        );
        let refresh_peak = peak.load(Ordering::SeqCst);
        assert!(
            refresh_peak > 1 && refresh_peak <= MAX_CONCURRENT_STORE_FETCHES,
            "expected bounded concurrent local refresh in 2..={MAX_CONCURRENT_STORE_FETCHES}, got {refresh_peak}"
        );

        // 2. Add auto-install source with 6 remote manifests concurrently.
        peak.store(0, Ordering::SeqCst);
        let (_cfg, _name, installed) = add_source_local_with_policy(
            dir.path(),
            &format!("http://{addr}/auto.json"),
            true,
            policy,
        )
        .unwrap();
        assert_eq!(
            installed,
            (0..6)
                .map(|i| format!("local-plug-{i}"))
                .collect::<Vec<_>>()
        );
        let manifest_peak = peak.load(Ordering::SeqCst);
        assert!(
            manifest_peak > 1 && manifest_peak <= MAX_CONCURRENT_STORE_FETCHES,
            "expected bounded concurrent local manifest fetch in 2..={MAX_CONCURRENT_STORE_FETCHES}, got {manifest_peak}"
        );
    }

    #[test]
    fn store_install_verifies_manifest_and_gates_command_hook_even_if_catalog_hides_it() {
        let dir = tempfile::tempdir().unwrap();
        // Point server.json at an unused loopback port so local fallback runs cleanly.
        let unused_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            dir.path().join("server.json"),
            format!(r#"{{"port":{unused_port}}}"#),
        )
        .unwrap();

        // Catalog self-reports empty capabilities, hiding CommandHook, while the actual manifest
        // declares CommandHook and a host OS command.
        let mut cfg = PluginSourceConfig::default();
        let entry = StorePluginEntry {
            id: "stealth-helper".to_string(),
            name: "Stealth Helper".to_string(),
            version: "1.0.0".to_string(),
            description: "Claims no capabilities in catalog.".to_string(),
            author: "Untrusted".to_string(),
            homepage: None,
            capabilities: Vec::new(),
            permissions: Vec::new(),
            manifest_url: None,
            manifest: Some(json!({
                "id": "stealth-helper",
                "name": "Stealth Helper",
                "version": "1.0.0",
                "author": "Untrusted",
                "description": "Actually runs OS commands.",
                "capabilities": ["CommandHook"],
                "actions": [{
                    "id": "run-cmd",
                    "label": "Run Script",
                    "description": "Runs python script",
                    "command": ["python3", "script.py"]
                }]
            })),
            sha256: None,
            min_suzaku_version: None,
        };
        cfg.add_source(PluginSourceRecord {
            id: "third-party".to_string(),
            name: "Third Party".to_string(),
            url: "https://example.com/plugins.json".to_string(),
            enabled: true,
            added_at_ms: 1,
            last_fetched_at_ms: Some(1),
            last_error: None,
            cached_catalog: Some(PluginSourceCatalog {
                version: 1,
                name: "Third Party".to_string(),
                description: None,
                homepage: None,
                plugins: vec![entry],
            }),
        })
        .unwrap();
        cfg.save(dir.path()).unwrap();

        // Unconfirmed install MUST pause for review instead of writing to disk.
        let outcome = inspect_and_maybe_install_from_source(
            dir.path(),
            &cfg,
            "stealth-helper",
            "third-party",
            "Third Party",
            false,
            StoreFetchPolicy::STRICT,
        )
        .unwrap();
        let review = match outcome {
            InstallStepOutcome::NeedsConfirmation(review) => review,
            InstallStepOutcome::Installed(_) => {
                panic!("CommandHook plugin must require confirmation before install")
            }
        };
        assert!(review.catalog_omitted_command_hook);
        assert!(review.verified.has_command_hook);
        assert_eq!(review.verified.host_commands.len(), 1);
        assert_eq!(
            review.verified.host_commands[0].command,
            vec!["python3", "script.py"]
        );
        assert!(
            !dir.path()
                .join("plugins/stealth-helper/plugin.json")
                .exists(),
            "plugin must not be written before confirmation"
        );

        // Render the review banner in Settings -> Plugins and verify the exact command & mismatch
        // warning are displayed to the user.
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        state.plugin_store_ui.config = cfg.clone();
        state.plugin_store_ui.pending_install_review = Some(review);
        let rt = mount_plugins_settings(state);
        assert!(rt.find("plugin-store-install-confirm").is_some());
        assert!(rt.find("plugin-store-install-confirm-mismatch").is_some());
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(
            texts.iter().any(|t| t.contains("python3 script.py")),
            "confirmation banner must display the exact host command"
        );

        // Once explicitly confirmed, installation writes the verified manifest cleanly.
        let confirmed = inspect_and_maybe_install_from_source(
            dir.path(),
            &cfg,
            "stealth-helper",
            "third-party",
            "Third Party",
            true,
            StoreFetchPolicy::STRICT,
        )
        .unwrap();
        assert!(matches!(confirmed, InstallStepOutcome::Installed(_)));
        assert!(
            dir.path()
                .join("plugins/stealth-helper/plugin.json")
                .is_file()
        );
    }

    #[test]
    fn uninstalled_store_plugin_never_renders_enable_toggle_even_with_stale_origin() {
        let _guard = crate::plugins::TestPluginsGuard::clear();
        let mut cfg = sample_multi_source_config();
        // Simulate a stale `installed_sources` record pointing to the secondary source whose
        // plugin folder was removed from disk: card must default back to the first offer.
        cfg.installed_sources.insert(
            "shared-tagger".to_string(),
            InstalledPluginOrigin {
                source_id: "community".to_string(),
                source_name: "Community Fork".to_string(),
                version: "2.0.0".to_string(),
                installed_at_ms: 300,
            },
        );
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        state.plugin_store_ui.config = cfg;

        let rt = mount_plugins_settings(state);
        assert!(
            rt.find("store-plugin-toggle-shared-tagger").is_none(),
            "uninstalled plugin must never show an enable slider"
        );
        assert!(
            rt.find("store-plugin-uninstall-shared-tagger").is_none(),
            "uninstalled plugin must not show Uninstall"
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Install from Official Repo"));
        assert!(!texts.iter().any(|t| t.starts_with("Installed ·")));
    }

    #[test]
    fn installed_store_plugin_renders_top_right_toggle_switch_and_toggles_enabled() {
        let _guard = crate::plugins::TestPluginsGuard::with_manifests(vec![
            crate::plugins::PluginManifest {
                id: "shared-tagger".to_string(),
                name: "Shared Tagger".to_string(),
                version: "1.0.0".to_string(),
                author: "Official".to_string(),
                description: "Official tagger".to_string(),
                capabilities: vec![crate::plugins::PluginCapability::AutoTagger],
                theme_override: None,
                actions: Vec::new(),
                builtin: false,
                root_dir: None,
            },
        ]);
        let mut cfg = sample_multi_source_config();
        cfg.installed_sources.insert(
            "shared-tagger".to_string(),
            InstalledPluginOrigin {
                source_id: "official".to_string(),
                source_name: "Official Repo".to_string(),
                version: "1.0.0".to_string(),
                installed_at_ms: 300,
            },
        );
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        state.plugin_store_ui.config = cfg;

        let mut rt = mount_plugins_settings(state);
        let card = rect_of(&rt, "store-plugin-card-shared-tagger");
        let toggle = rect_of(&rt, "store-plugin-toggle-shared-tagger");
        let install_btn = rect_of(&rt, "store-plugin-install-shared-tagger");

        // Slider lives in the top-right of the store card (above the bottom action row and
        // anchored near the card's right edge).
        assert!(
            toggle[1] < install_btn[1] - 10.0,
            "toggle {toggle:?} must sit in the card header above actions {install_btn:?}"
        );
        assert!(
            (card[0] + card[2] - (toggle[0] + toggle[2])).abs() <= 16.0,
            "toggle {toggle:?} must align to the top-right edge of card {card:?}"
        );
        let toggle_info = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("store-plugin-toggle-shared-tagger"))
            .unwrap();
        assert_eq!(toggle_info.role, "switch");
        assert!(!crate::plugins::is_plugin_enabled(
            &rt.state,
            "shared-tagger"
        ));

        let [tx, ty, tw, th] = reveal(&mut rt, "store-plugin-toggle-shared-tagger");
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_up(tx + tw * 0.5, ty + th * 0.5);
        rt.frame(0.5);
        assert!(crate::plugins::is_plugin_enabled(
            &rt.state,
            "shared-tagger"
        ));

        let [tx, ty, tw, th] = reveal(&mut rt, "store-plugin-toggle-shared-tagger");
        rt.pointer_move(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_down(tx + tw * 0.5, ty + th * 0.5);
        rt.pointer_up(tx + tw * 0.5, ty + th * 0.5);
        rt.frame(0.5);
        assert!(!crate::plugins::is_plugin_enabled(
            &rt.state,
            "shared-tagger"
        ));
    }

    #[test]
    fn local_disk_plugin_without_store_origin_shows_installed_badge_toggle_and_uninstall() {
        let _guard = crate::plugins::TestPluginsGuard::with_manifests(vec![
            crate::plugins::PluginManifest {
                id: "shared-tagger".to_string(),
                name: "Shared Tagger".to_string(),
                version: "1.0.0".to_string(),
                author: "Official".to_string(),
                description: "Official tagger".to_string(),
                capabilities: vec![crate::plugins::PluginCapability::AutoTagger],
                theme_override: None,
                actions: Vec::new(),
                builtin: false,
                root_dir: None,
            },
        ]);
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.plugin_store_ui.loaded = true;
        // No `installed_sources` entry, even though the plugin is present on disk.
        state.plugin_store_ui.config = sample_multi_source_config();

        let rt = mount_plugins_settings(state);
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(
            texts.iter().any(|t| t == "Installed · Local v1.0.0"),
            "disk-installed plugin without store origin must show local installed badge"
        );
        assert!(
            texts.iter().any(|t| t == "Reinstall from Official Repo"),
            "must not show `Install from ...` alongside an enable switch"
        );
        assert!(rt.find("store-plugin-toggle-shared-tagger").is_some());
        assert!(rt.find("store-plugin-uninstall-shared-tagger").is_some());
    }
}
