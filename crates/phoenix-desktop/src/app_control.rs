//! Unified Full-App AI & MCP Control Engine (`AppAction`):
//! Drives literally anything in Suzaku Desktop from:
//! 1. The built-in AI Assistant (`assistant.rs` — natural language, slash commands, or LLM tool calls)
//! 2. The always-on `phoenixd` MCP server (via loopback desktop command queue `/api/desktop/poll`)
//! 3. Plugins (`plugins.rs` — declarative & script-returned actions)

use phoenix_core::{FolderId, ItemId, MediaKind, SortDir, SortKey, TagId, TagPredicate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::state::{
    ActiveView, ColorFilterBucket, DesktopState, LayoutMode, McpWriteMode, OrientationFilter,
    SettingsTab, ViewerWheelMode,
};

/// Origin of an [`AppAction`] invocation so MCP security policies and plugin execution bounds are
/// enforced without restricting local interactive user actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionOrigin {
    User,
    Mcp,
}

/// Maximum items an MCP call may trash via implicit selection (without explicit `item_ids`).
const MAX_IMPLICIT_MCP_TRASH: usize = 25;

/// Refusal message returned when an MCP desktop action targets a password-protected folder or item.
const FORBID_MCP_LOCKED_FOLDER: &str = "Folder is password-locked";

/// Declarative, JSON-serializable command able to control any surface, filter, viewer, setting,
/// plugin, or metadata operation in Suzaku Desktop.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppAction {
    /// Query live desktop state (active view, folder, filters, selection, viewer, plugins, counts).
    GetAppState,
    /// Navigate to a library view (`all`, `recent`, `unsorted`, `untagged`, `trash`, `duplicates`,
    /// `tags`, `back`, `forward`, `folder:<id|name>`, `smart:<id|name>`).
    Navigate { target: String },
    /// Set or clear the live search box text.
    SetSearch { query: String },
    /// Clear every active filter, search query, tag, extension, color, rating, and orientation.
    ClearFilters,
    /// Mutate any combination of filter criteria cleanly.
    SetFilter {
        #[serde(default)]
        add_tags: Vec<String>,
        #[serde(default)]
        remove_tags: Vec<String>,
        #[serde(default)]
        exclude_tags: Vec<String>,
        #[serde(default)]
        min_rating: Option<Option<u8>>,
        #[serde(default)]
        kinds: Option<Vec<String>>,
        #[serde(default)]
        extensions: Option<Vec<String>>,
        #[serde(default)]
        color: Option<Option<String>>,
        #[serde(default)]
        orientation: Option<Option<String>>,
        #[serde(default)]
        favourite_only: Option<bool>,
        #[serde(default)]
        unseen_only: Option<bool>,
        #[serde(default)]
        include_subfolders: Option<bool>,
    },
    /// Change active sort key (`created`, `modified`, `name`, `size`, `rating`, `random`) & dir.
    SetSort {
        key: String,
        #[serde(default)]
        dir: Option<String>,
    },
    /// Adjust gallery layout (`justified`, `grid`, `masonry`, `list`), column zoom, captions, subfolders.
    SetLayout {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        columns: Option<u32>,
        #[serde(default)]
        show_captions: Option<bool>,
        #[serde(default)]
        subfolders_expanded: Option<bool>,
    },
    /// Switch Dark / Light theme.
    SetTheme { dark: bool },
    /// Show or hide docked workspace panels.
    SetPanels {
        #[serde(default)]
        sidebar: Option<bool>,
        #[serde(default)]
        inspector: Option<bool>,
        #[serde(default)]
        assistant: Option<bool>,
        #[serde(default)]
        filter_bar: Option<bool>,
    },
    /// Drive item selection (`single`, `add`, `all`, `clear`, `next`, `prev`).
    Select {
        mode: String,
        #[serde(default)]
        item_ids: Vec<u32>,
    },
    /// Drive the full-bleed Viewer (`open`, `close`, `fullscreen`, `loupe`, `loupe_zoom`, `zoom`,
    /// `fit`, `rotate`, `flip`, `slideshow`, `compare`). `rotate` / `flip` edit the open image
    /// non-destructively (one Undo step each) and fail when it cannot be edited.
    Viewer {
        action: String,
        #[serde(default)]
        item_id: Option<u32>,
        #[serde(default)]
        compare_item_id: Option<u32>,
        #[serde(default)]
        value: Option<f32>,
    },
    /// Mutate metadata or folders on `item_ids` (defaults to current selection when `None`/empty).
    MutateItems {
        #[serde(default)]
        item_ids: Option<Vec<u32>>,
        #[serde(default)]
        rating: Option<u8>,
        #[serde(default)]
        favourite: Option<bool>,
        #[serde(default)]
        seen: Option<bool>,
        #[serde(default)]
        add_tags: Vec<String>,
        #[serde(default)]
        remove_tags: Vec<String>,
        #[serde(default)]
        rename: Option<String>,
        #[serde(default)]
        annotation: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        add_folder: Option<String>,
        #[serde(default)]
        trash: Option<bool>,
        #[serde(default)]
        restore: Option<bool>,
    },
    /// Prepare a review of local WD3 image predictions.
    AutoTag {
        #[serde(default)]
        item_ids: Option<Vec<u32>>,
    },
    /// Review positive generation prompt tags, independent of WD3.
    ExtractPromptTags {
        #[serde(default)]
        item_ids: Option<Vec<u32>>,
    },
    /// Open Settings modal to a specific tab (`general`, `appearance`, `viewer`, `auto_tagging`,
    /// `plugins`, `mcp`, `shortcuts`).
    OpenSettings {
        #[serde(default)]
        tab: Option<String>,
    },
    /// Update a persistent preference by key (`viewer_wheel_mode`, `viewer_preload_radius`,
    /// `viewer_loupe_zoom`, `sticky_multiselect`, `auto_tag_general_threshold`, etc.).
    UpdateSetting { key: String, value: Value },
    /// List, enable, disable, or run a plugin.
    ManagePlugin {
        #[serde(alias = "op")]
        action: String,
        #[serde(default)]
        plugin_id: Option<String>,
        #[serde(default)]
        action_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppActionResult {
    pub ok: bool,
    pub message: String,
    pub data: Value,
}

impl AppActionResult {
    pub fn ok(message: impl Into<String>, data: Value) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            data: Value::Null,
        }
    }
}

/// Captures a complete, JSON-serializable snapshot of Suzaku Desktop's live state.
pub fn snapshot_app_state(state: &DesktopState) -> Value {
    snapshot_app_state_for_origin(state, ActionOrigin::User)
}

/// Captures a JSON-serializable snapshot of Suzaku Desktop's live state, applying MCP-strict
/// folder-lock redaction when `origin == ActionOrigin::Mcp` (treating every password-protected
/// folder and its descendants as locked regardless of desktop's interactive `unlocked_folders`).
pub fn snapshot_app_state_for_origin(state: &DesktopState, origin: ActionOrigin) -> Value {
    let mcp_strict = origin == ActionOrigin::Mcp && state.any_protected_folders();
    let active_folder_protected = mcp_strict
        && state
            .active_folder
            .is_some_and(|id| state.is_folder_password_protected(id));
    let active_folder = state.active_folder.and_then(|id| {
        state.folder(id).map(|f| {
            let item_count = if active_folder_protected {
                0
            } else {
                f.item_count
            };
            json!({
                "id": f.id.0,
                "name": f.name,
                "item_count": item_count,
                "path": state.folder_ancestor_path(f.id),
            })
        })
    });
    let mut selected_item_ids: Vec<ItemId> = state.multi_selection.iter().copied().collect();
    selected_item_ids.sort_unstable_by_key(|id| id.0);
    let mut primary_selected = state.selected_item;
    let mut viewer_open = state.viewer_open;
    if mcp_strict {
        let mut to_check = selected_item_ids.clone();
        if let Some(sel) = primary_selected {
            to_check.push(sel);
        }
        if let Some(cmp) = state.viewer_compare_item {
            to_check.push(cmp);
        }
        let locked = state.mcp_locked_item_ids(&to_check);
        if !locked.is_empty() {
            selected_item_ids.retain(|id| !locked.contains(id));
            if primary_selected.is_some_and(|id| locked.contains(&id)) {
                primary_selected = None;
                viewer_open = false;
            }
            if state
                .viewer_compare_item
                .is_some_and(|id| locked.contains(&id))
            {
                viewer_open = false;
            }
        }
        if active_folder_protected {
            viewer_open = false;
        }
    }
    let selected_ids: Vec<u32> = selected_item_ids.into_iter().map(|id| id.0).collect();
    let plugins: Vec<Value> = crate::plugins::discover_plugins()
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "version": p.version,
                "enabled": crate::plugins::enabled(state, p),
                "actions": p.actions.iter().map(|a| json!({ "id": a.id, "label": a.label })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let matching_items =
        if mcp_strict && (active_folder_protected || state.has_valid_unlocked_folders()) {
            0
        } else {
            state.matching_items()
        };
    let total_items = if mcp_strict {
        let protected: Vec<FolderId> = state.all_protected_folder_ids().into_iter().collect();
        if let Some(ref lib) = state.live_library {
            lib.library_counts_excluding(&protected).total_items
        } else {
            let locked_in_store = state
                .store
                .resident()
                .filter(|it| it.folders.iter().any(|f| protected.contains(f)))
                .count() as u32;
            state.total_items.saturating_sub(locked_in_store)
        }
    } else {
        state.total_items
    };
    json!({
        "library_name": state.library_name,
        "total_items": total_items,
        "matching_items": matching_items,
        "active_view": format!("{:?}", state.active_view),
        "active_folder": active_folder,
        "search_query": state.search_query,
        "layout_mode": format!("{:?}", state.layout_mode),
        "grid_columns": state.grid_columns,
        "sort_key": format!("{:?}", state.sort_key),
        "sort_dir": format!("{:?}", state.sort_dir),
        "dark_theme": state.dark,
        "subfolders_expanded": state.subfolders_expanded,
        "selected_item": primary_selected.map(|id| id.0),
        "selected_count": selected_ids.len(),
        "selected_ids": selected_ids.into_iter().take(64).collect::<Vec<_>>(),
        "viewer": {
            "open": viewer_open,
            "fullscreen": viewer_open && state.viewer_fullscreen,
            "zoom": state.viewer_zoom,
            "loupe_active": viewer_open && state.viewer_loupe_active,
            "loupe_zoom": state.prefs.viewer_loupe_zoom,
            "wheel_mode": state.prefs.viewer_wheel_mode,
            "preload_radius": state.prefs.viewer_preload_radius,
        },
        "filters": {
            "untagged_only": state.untagged_only,
            "unsorted_only": state.unsorted_only,
            "trash_view": state.trash_view,
            "favourite_only": state.filter.favourite_only,
            "unseen_only": state.filter.unseen_only,
            "min_rating": state.filter.min_rating,
            "color": state.active_color_filter.map(|c| c.label()),
            "orientation": state.orientation_filter.map(|o| format!("{o:?}")),
            "extensions": state.filter.extensions,
            "tag_predicates": state.filter.tags.len(),
        },
        "panels": {
            "sidebar_open": !state.sidebar_collapsed,
            "inspector_open": state.inspector_open,
            "assistant_open": state.assistant_open,
            "filter_bar_open": state.filter_bar_open,
            "settings_open": state.settings_open,
        },
        "plugins": plugins,
    })
}

fn resolve_tag_id(state: &DesktopState, raw: &str) -> Option<TagId> {
    let needle = raw.trim().trim_start_matches('#').to_ascii_lowercase();
    state
        .tag_catalog
        .iter()
        .find(|(_, info)| info.name.to_ascii_lowercase() == needle)
        .or_else(|| {
            state
                .tag_catalog
                .iter()
                .find(|(_, info)| info.name.to_ascii_lowercase().starts_with(&needle))
        })
        .map(|(&id, _)| id)
}

fn resolve_folder_id(state: &DesktopState, raw: &str) -> Option<FolderId> {
    let trimmed = raw.trim();
    if let Ok(num) = trimmed.parse::<u32>() {
        let fid = FolderId(num);
        if state.folder(fid).is_some() {
            return Some(fid);
        }
    }
    let needle = trimmed.to_ascii_lowercase();
    state
        .folders
        .iter()
        .find(|f| f.name.to_ascii_lowercase() == needle)
        .or_else(|| {
            state
                .folders
                .iter()
                .find(|f| f.name.to_ascii_lowercase().contains(&needle))
        })
        .map(|f| f.id)
}

fn parse_color_bucket(raw: &str) -> Option<ColorFilterBucket> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "red" => Some(ColorFilterBucket::Red),
        "orange" => Some(ColorFilterBucket::Orange),
        "yellow" => Some(ColorFilterBucket::Yellow),
        "green" => Some(ColorFilterBucket::Green),
        "cyan" | "teal" => Some(ColorFilterBucket::Cyan),
        "blue" => Some(ColorFilterBucket::Blue),
        "purple" | "violet" => Some(ColorFilterBucket::Purple),
        "pink" | "magenta" => Some(ColorFilterBucket::Pink),
        "mono" | "monochrome" | "gray" | "grey" | "black" | "white" => {
            Some(ColorFilterBucket::Monochrome)
        }
        _ => None,
    }
}

fn parse_orientation(raw: &str) -> Option<OrientationFilter> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "portrait" | "vertical" => Some(OrientationFilter::Portrait),
        "landscape" | "horizontal" | "wide" => Some(OrientationFilter::Landscape),
        "square" => Some(OrientationFilter::Square),
        _ => None,
    }
}

fn parse_kind(raw: &str) -> Option<MediaKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image" | "images" | "photo" | "photos" => Some(MediaKind::Image),
        "video" | "videos" => Some(MediaKind::Video),
        "gif" | "gifs" | "animated" | "animated_image" => Some(MediaKind::AnimatedImage),
        "other" | "file" | "files" => Some(MediaKind::Other),
        _ => None,
    }
}

fn target_item_ids(state: &DesktopState, explicit: Option<&[u32]>) -> Vec<ItemId> {
    if let Some(ids) = explicit
        && !ids.is_empty()
    {
        return ids.iter().copied().map(ItemId).collect();
    }
    // A plugin step of an Action acts on the items the run captured, never on whatever the
    // selection moved to meanwhile (a Trash step before it, a click during a background run).
    if let Some(targets) = &state.actions.run_targets {
        return targets.clone();
    }
    let mut ids: Vec<ItemId> = state.multi_selection.iter().copied().collect();
    if ids.is_empty()
        && let Some(sel) = state.selected_item
    {
        ids.push(sel);
    }
    ids.sort_by_key(|id| id.0);
    ids
}

/// Viewer verbs that change only this session's view. Every other verb, including one this
/// build does not know, counts as a write under MCP: `rotate` / `flip` save an edit with the
/// item and `loupe_zoom` saves a preference.
const MCP_SESSION_VIEWER_ACTIONS: [&str; 8] = [
    "open",
    "close",
    "fullscreen",
    "loupe",
    "zoom",
    "fit",
    "slideshow",
    "compare",
];

/// Whether `action` run on `state` writes something that outlives the session (library items,
/// preferences, plugins), so MCP may run it only with Direct Control.
///
/// The match has no catch-all arm on purpose: a new [`AppAction`] does not compile until it is
/// classified here.
pub fn mcp_action_writes(state: &DesktopState, action: &AppAction) -> bool {
    match action {
        // Back / Forward restore the history entry's `include_subfolders`, a saved preference.
        AppAction::Navigate { target } => {
            let history = match target.trim().to_ascii_lowercase().as_str() {
                "back" => state.nav_back.last(),
                "forward" => state.nav_forward.last(),
                _ => None,
            };
            history.is_some_and(|snap| snap.include_subfolders != state.include_subfolders)
        }
        AppAction::GetAppState
        | AppAction::SetSearch { .. }
        | AppAction::ClearFilters
        | AppAction::SetPanels { .. }
        | AppAction::Select { .. }
        | AppAction::OpenSettings { .. } => false,
        // `include_subfolders` and `show_captions` are saved preferences
        // (`DesktopState::sync_ui_prefs` persists them on the next poll); the other fields only
        // change the current view.
        AppAction::SetFilter {
            include_subfolders, ..
        } => include_subfolders.is_some(),
        AppAction::SetLayout { show_captions, .. } => show_captions.is_some(),
        // In a folder with a remembered sort, a new sort is saved as that folder's sort
        // (`DesktopState::sync_folder_sort`); elsewhere it only changes the current view.
        AppAction::SetSort { .. } => state.sort_owner_folder.is_some(),
        AppAction::Viewer { action, .. } => {
            let verb = action.trim().to_ascii_lowercase();
            !MCP_SESSION_VIEWER_ACTIONS.contains(&verb.as_str())
        }
        AppAction::SetTheme { .. }
        | AppAction::MutateItems { .. }
        | AppAction::AutoTag { .. }
        | AppAction::ExtractPromptTags { .. }
        | AppAction::UpdateSetting { .. }
        | AppAction::ManagePlugin { .. } => true,
    }
}

/// Executes any [`AppAction`] directly against `DesktopState` as a local interactive user.
pub fn apply_app_action(state: &mut DesktopState, action: AppAction) -> AppActionResult {
    apply_app_action_with_origin(state, action, ActionOrigin::User)
}

/// Executes any [`AppAction`] while enforcing [`ActionOrigin`] policy (MCP enablement, write mode,
/// sensitive-setting protection, bulk trash cap, and plugin subprocess isolation).
pub fn apply_app_action_with_origin(
    state: &mut DesktopState,
    action: AppAction,
    origin: ActionOrigin,
) -> AppActionResult {
    // The password lock refuses every command (assistant, plugin and MCP alike).
    if state.is_locked() {
        return AppActionResult::err("Suzaku is locked: unlock it to continue");
    }
    // While the library opens (or failed to) the state is a placeholder: a command would act on
    // an empty library, report "ok" for a write that never happened, or be discarded when the
    // real library replaces the state.
    if state.library_is_opening() {
        return AppActionResult::err(DesktopState::LIBRARY_OPENING_REFUSAL);
    }
    if origin == ActionOrigin::Mcp {
        if !state.prefs.mcp_enabled {
            return AppActionResult::err(
                "MCP desktop control is disabled in Settings → MCP & Sync",
            );
        }
        if mcp_action_writes(state, &action) {
            match state.prefs.mcp_write_mode {
                McpWriteMode::ReadOnly => {
                    return AppActionResult::err(
                        "MCP is set to Read-Only in Settings → MCP & Sync",
                    );
                }
                McpWriteMode::ProposeChangeSet => {
                    return AppActionResult::err(
                        "MCP is set to Propose Only in Settings → MCP & Sync; switch to Direct Control or use `suzaku_propose_change_set`",
                    );
                }
                McpWriteMode::DirectControl => {}
            }
        }
    }
    match action {
        AppAction::GetAppState => AppActionResult::ok(
            "Captured live app state",
            snapshot_app_state_for_origin(state, origin),
        ),

        AppAction::Navigate { target } => {
            let t = target.trim();
            let lower = t.to_ascii_lowercase();
            match lower.as_str() {
                "all" | "all_items" | "all items" | "root" | "home" => {
                    state.open_library_root();
                    AppActionResult::ok(
                        "Opened All Items",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "recent" => {
                    state.clear_all_filters();
                    state.active_view = ActiveView::AllItems;
                    state.active_folder = None;
                    state.sort_key = SortKey::ModifiedAt;
                    state.sort_dir = SortDir::Desc;
                    state.refresh_live_query();
                    AppActionResult::ok(
                        "Opened Recent items",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "unsorted" => {
                    state.clear_all_filters();
                    state.active_view = ActiveView::AllItems;
                    state.active_folder = None;
                    state.unsorted_only = true;
                    state.refresh_live_query();
                    AppActionResult::ok(
                        "Opened Unsorted items",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "untagged" => {
                    state.clear_all_filters();
                    state.active_view = ActiveView::AllItems;
                    state.active_folder = None;
                    state.untagged_only = true;
                    state.refresh_live_query();
                    AppActionResult::ok(
                        "Opened Untagged items",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "trash" => {
                    state.clear_all_filters();
                    state.active_view = ActiveView::AllItems;
                    state.active_folder = None;
                    state.trash_view = true;
                    state.refresh_live_query();
                    AppActionResult::ok(
                        "Opened Trash",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "duplicates" => {
                    state.open_duplicates_view();
                    AppActionResult::ok(
                        "Opened Duplicate Finder",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "tags" | "all_tags" => {
                    state.tags_browser_open = true;
                    state.ensure_tags_browser_loaded();
                    AppActionResult::ok(
                        "Opened All Tags browser",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "back" => {
                    if origin == ActionOrigin::Mcp
                        && state
                            .nav_back
                            .last()
                            .and_then(|snap| snap.active_folder)
                            .is_some_and(|fid| state.is_folder_password_protected(fid))
                    {
                        return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                    }
                    crate::header::navigate_back(state);
                    AppActionResult::ok(
                        "Navigated back",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                "forward" => {
                    if origin == ActionOrigin::Mcp
                        && state
                            .nav_forward
                            .last()
                            .and_then(|snap| snap.active_folder)
                            .is_some_and(|fid| state.is_folder_password_protected(fid))
                    {
                        return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                    }
                    crate::header::navigate_forward(state);
                    AppActionResult::ok(
                        "Navigated forward",
                        snapshot_app_state_for_origin(state, origin),
                    )
                }
                _ => {
                    if let Some(rest) = t
                        .strip_prefix("smart:")
                        .or_else(|| t.strip_prefix("SMART:"))
                    {
                        let needle = rest.trim().to_ascii_lowercase();
                        if let Some(preset) = state
                            .smart_folders
                            .iter()
                            .find(|p| {
                                p.id.to_ascii_lowercase() == needle
                                    || p.name.to_ascii_lowercase().contains(&needle)
                            })
                            .cloned()
                        {
                            state.apply_smart_folder(&preset.id);
                            return AppActionResult::ok(
                                format!("Opened Smart Folder “{}”", preset.name),
                                snapshot_app_state_for_origin(state, origin),
                            );
                        }
                        return AppActionResult::err(format!("Smart folder `{rest}` not found"));
                    }
                    let folder_query = t
                        .strip_prefix("folder:")
                        .or_else(|| t.strip_prefix("FOLDER:"))
                        .unwrap_or(t);
                    if let Some(fid) = resolve_folder_id(state, folder_query) {
                        if origin == ActionOrigin::Mcp && state.is_folder_password_protected(fid) {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                        let name = state
                            .folder(fid)
                            .map(|f| f.name.clone())
                            .unwrap_or_else(|| format!("Folder {}", fid.0));
                        state.open_folder_generic(fid);
                        AppActionResult::ok(
                            format!("Opened folder “{name}”"),
                            snapshot_app_state_for_origin(state, origin),
                        )
                    } else {
                        AppActionResult::err(format!("Navigation target `{target}` not found"))
                    }
                }
            }
        }

        AppAction::SetSearch { query } => {
            if origin == ActionOrigin::Mcp
                && state.any_protected_folders()
                && state
                    .active_folder
                    .is_some_and(|fid| state.is_folder_password_protected(fid))
            {
                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
            }
            state.search_query = query.clone();
            state.search_edit = rune::TextEdit::new(&query);
            state.search_autocomplete_open = false;
            state.refresh_live_query();
            AppActionResult::ok(
                if query.trim().is_empty() {
                    "Cleared search".to_string()
                } else {
                    format!("Searching for “{query}”")
                },
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::ClearFilters => {
            state.clear_all_filters();
            state.status_toast = Some("Cleared all filters".to_string());
            AppActionResult::ok(
                "Cleared all filters",
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::SetFilter {
            add_tags,
            remove_tags,
            exclude_tags,
            min_rating,
            kinds,
            extensions,
            color,
            orientation,
            favourite_only,
            unseen_only,
            include_subfolders,
        } => {
            if origin == ActionOrigin::Mcp
                && state.any_protected_folders()
                && state
                    .active_folder
                    .is_some_and(|fid| state.is_folder_password_protected(fid))
            {
                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
            }
            for t in add_tags {
                if let Some(tid) = resolve_tag_id(state, &t) {
                    let pred = TagPredicate::Has(tid);
                    if !state.filter.tags.contains(&pred) {
                        state.filter.tags.push(pred);
                    }
                }
            }
            for t in remove_tags {
                if let Some(tid) = resolve_tag_id(state, &t) {
                    state.filter.tags.retain(|p| {
                        !matches!(
                            p,
                            TagPredicate::Has(id)
                                | TagPredicate::Not(id)
                                | TagPredicate::HasExact(id)
                                | TagPredicate::NotExact(id)
                                if *id == tid
                        )
                    });
                }
            }
            for t in exclude_tags {
                if let Some(tid) = resolve_tag_id(state, &t) {
                    let pred = TagPredicate::Not(tid);
                    if !state.filter.tags.contains(&pred) {
                        state.filter.tags.push(pred);
                    }
                }
            }
            if let Some(mr) = min_rating {
                state.filter.min_rating = mr.map(|r| r.clamp(1, 5));
            }
            if let Some(ks) = kinds {
                state.filter.kinds = ks.iter().filter_map(|k| parse_kind(k)).collect();
            }
            if let Some(exts) = extensions {
                state.filter.extensions = exts
                    .into_iter()
                    .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|e| !e.is_empty())
                    .collect();
            }
            if let Some(col_opt) = color {
                state.filter.oklab_bins.clear();
                state.active_color_filter = col_opt.as_deref().and_then(parse_color_bucket);
            }
            if let Some(ori_opt) = orientation {
                state.orientation_filter = ori_opt.as_deref().and_then(parse_orientation);
            }
            if let Some(fav) = favourite_only {
                state.filter.favourite_only = fav;
            }
            if let Some(unseen) = unseen_only {
                state.filter.unseen_only = unseen;
            }
            if let Some(inc) = include_subfolders {
                state.include_subfolders = inc;
            }
            state.refresh_live_query();
            let hide_matching_count = origin == ActionOrigin::Mcp
                && state.any_protected_folders()
                && (state
                    .active_folder
                    .is_some_and(|fid| state.is_folder_password_protected(fid))
                    || state.has_valid_unlocked_folders());
            let message = if hide_matching_count {
                "Updated filters".to_string()
            } else {
                format!(
                    "Updated filters ({} matching items)",
                    state.matching_items()
                )
            };
            AppActionResult::ok(message, snapshot_app_state_for_origin(state, origin))
        }

        AppAction::SetSort { key, dir } => {
            state.sort_key = match key.trim().to_ascii_lowercase().as_str() {
                "created" | "newest" | "oldest" | "date" => SortKey::CreatedAt,
                "modified" | "recent" => SortKey::ModifiedAt,
                "name" | "title" | "alpha" => SortKey::Name,
                "size" | "bytes" => SortKey::SizeBytes,
                "rating" | "stars" => SortKey::Rating,
                "random" | "shuffle" => SortKey::Random(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(42, |d| d.as_secs()),
                ),
                _ => return AppActionResult::err(format!("Unknown sort key `{key}`")),
            };
            if let Some(d) = dir {
                state.sort_dir = match d.trim().to_ascii_lowercase().as_str() {
                    "asc" | "ascending" | "oldest" => SortDir::Asc,
                    _ => SortDir::Desc,
                };
            } else if key.eq_ignore_ascii_case("oldest") || key.eq_ignore_ascii_case("name") {
                state.sort_dir = SortDir::Asc;
            } else {
                state.sort_dir = SortDir::Desc;
            }
            state.refresh_live_query();
            AppActionResult::ok(
                format!("Sorted by {:?} ({:?})", state.sort_key, state.sort_dir),
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::SetLayout {
            mode,
            columns,
            show_captions,
            subfolders_expanded,
        } => {
            if let Some(m) = mode {
                state.layout_mode = match m.trim().to_ascii_lowercase().as_str() {
                    "justified" => LayoutMode::Justified,
                    "grid" | "uniform" => LayoutMode::Grid,
                    "masonry" => LayoutMode::Masonry,
                    "list" | "details" => LayoutMode::List,
                    _ => return AppActionResult::err(format!("Unknown layout `{m}`")),
                };
            }
            if let Some(cols) = columns {
                state.grid_columns = cols.clamp(2, 10);
                state.grid_columns_manual = true;
            }
            if let Some(c) = show_captions {
                state.show_captions = c;
            }
            if let Some(exp) = subfolders_expanded {
                state.subfolders_expanded = exp;
            }
            AppActionResult::ok(
                "Updated layout",
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::SetTheme { dark } => {
            state.dark = dark;
            state.prefs.dark = dark;
            state.save_prefs();
            AppActionResult::ok(
                if dark {
                    "Switched to Dark theme"
                } else {
                    "Switched to Light theme"
                },
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::SetPanels {
            sidebar,
            inspector,
            assistant,
            filter_bar,
        } => {
            if let Some(s) = sidebar {
                state.sidebar_collapsed = !s;
            }
            if let Some(i) = inspector {
                state.inspector_open = i;
            }
            if let Some(a) = assistant {
                state.assistant_open = a;
            }
            if let Some(f) = filter_bar {
                state.filter_bar_open = f;
            }
            AppActionResult::ok(
                "Updated panel visibility",
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::Select { mode, item_ids } => {
            let mode_lower = mode.trim().to_ascii_lowercase();
            if origin == ActionOrigin::Mcp && state.any_protected_folders() {
                match mode_lower.as_str() {
                    "clear" | "none" => {}
                    "all" => {
                        if state
                            .active_folder
                            .is_some_and(|fid| state.is_folder_password_protected(fid))
                        {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                        if state.has_valid_unlocked_folders() {
                            let all_ids: Vec<ItemId> = state
                                .store
                                .snapshot()
                                .ids
                                .iter()
                                .copied()
                                .map(ItemId)
                                .collect();
                            if !state.mcp_locked_item_ids(&all_ids).is_empty() {
                                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                            }
                        }
                    }
                    "next" => {
                        if state
                            .active_folder
                            .is_some_and(|fid| state.is_folder_password_protected(fid))
                        {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                        let target = match state.selected_item_index() {
                            Some(idx) => state.store.id_at(idx + 1),
                            None => state.store.first_id(),
                        };
                        if let Some(id) = target
                            && !state.mcp_locked_item_ids(&[id]).is_empty()
                        {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                    }
                    "prev" | "previous" => {
                        if state
                            .active_folder
                            .is_some_and(|fid| state.is_folder_password_protected(fid))
                        {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                        let target = match state.selected_item_index() {
                            Some(idx) if idx > 0 => state.store.id_at(idx - 1),
                            Some(_) => None,
                            None => state.store.last_id(),
                        };
                        if let Some(id) = target
                            && !state.mcp_locked_item_ids(&[id]).is_empty()
                        {
                            return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                        }
                    }
                    _ => {
                        if !item_ids.is_empty() {
                            let requested: Vec<ItemId> =
                                item_ids.iter().copied().map(ItemId).collect();
                            if !state.mcp_locked_item_ids(&requested).is_empty() {
                                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                            }
                        } else {
                            if state
                                .active_folder
                                .is_some_and(|fid| state.is_folder_password_protected(fid))
                            {
                                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                            }
                            if let Some(first) = state.store.first_id()
                                && !state.mcp_locked_item_ids(&[first]).is_empty()
                            {
                                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                            }
                        }
                    }
                }
            }
            match mode_lower.as_str() {
                "clear" | "none" => state.clear_selection(),
                "all" => state.select_all_items(),
                "next" => state.select_next_item(),
                "prev" | "previous" => state.select_prev_item(),
                "add" => {
                    for id in item_ids {
                        state.toggle_select(ItemId(id));
                    }
                }
                _ => {
                    if let Some(&first) = item_ids.first() {
                        state.select_single(ItemId(first));
                        for &extra in item_ids.iter().skip(1) {
                            state.multi_selection.insert(ItemId(extra));
                        }
                    } else if let Some(first) = state.store.first_id() {
                        state.select_single(first);
                    }
                }
            }
            let snap = snapshot_app_state_for_origin(state, origin);
            let visible_selected = snap["selected_count"].as_u64().unwrap_or(0);
            AppActionResult::ok(
                format!("Selection updated ({visible_selected} selected)"),
                snap,
            )
        }

        AppAction::Viewer {
            action,
            item_id,
            compare_item_id,
            value,
        } => {
            let verb = action.trim().to_ascii_lowercase();
            if origin == ActionOrigin::Mcp && verb != "close" && state.any_protected_folders() {
                let mut candidates: Vec<ItemId> = Vec::new();
                if let Some(id) = item_id {
                    candidates.push(ItemId(id));
                }
                if let Some(id) = compare_item_id {
                    candidates.push(ItemId(id));
                }
                if item_id.is_none() {
                    if let Some(sel) = state.selected_item {
                        candidates.push(sel);
                    } else if verb == "open"
                        && let Some(first) = state.store.first_id()
                    {
                        candidates.push(first);
                    }
                }
                if state.viewer_open {
                    if let Some(sel) = state.selected_item {
                        candidates.push(sel);
                    }
                    if let Some(cmp) = state.viewer_compare_item {
                        candidates.push(cmp);
                    }
                }
                if !state.mcp_locked_item_ids(&candidates).is_empty() {
                    return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                }
                if item_id.is_none()
                    && state
                        .active_folder
                        .is_some_and(|fid| state.is_folder_password_protected(fid))
                {
                    return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                }
                if verb == "slideshow" && state.has_valid_unlocked_folders() {
                    let all_ids: Vec<ItemId> = state
                        .store
                        .snapshot()
                        .ids
                        .iter()
                        .copied()
                        .map(ItemId)
                        .collect();
                    if !state.mcp_locked_item_ids(&all_ids).is_empty() {
                        return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                    }
                }
            }
            match verb.as_str() {
                "open" => {
                    let target = item_id
                        .map(ItemId)
                        .or(state.selected_item)
                        .or_else(|| state.store.first_id());
                    if let Some(id) = target {
                        state.open_viewer(id);
                    } else {
                        return AppActionResult::err("No item available to open in Viewer");
                    }
                }
                "close" => state.close_viewer(),
                "fullscreen" => {
                    if !state.viewer_open
                        && let Some(id) = item_id.map(ItemId).or(state.selected_item)
                    {
                        state.open_viewer(id);
                    }
                    state.viewer_fullscreen = !state.viewer_fullscreen;
                    state.viewer_chrome_hidden = state.viewer_fullscreen;
                }
                "loupe" => {
                    if !state.viewer_open
                        && let Some(id) = item_id.map(ItemId).or(state.selected_item)
                    {
                        state.open_viewer(id);
                    }
                    state.viewer_loupe_active = !state.viewer_loupe_active;
                }
                "loupe_zoom" => {
                    if let Some(v) = value {
                        state.prefs.viewer_loupe_zoom = v.clamp(1.5, 8.0);
                        state.save_prefs();
                    }
                }
                "zoom" => {
                    if let Some(v) = value {
                        state.viewer_zoom = crate::viewer::clamp_zoom(v);
                    }
                }
                "fit" => {
                    state.viewer_zoom = 1.0;
                    state.viewer_pan = (0.0, 0.0);
                }
                // Rotate / flip are the viewer's non-destructive image edits (saved with the item,
                // undoable); they fail loudly when nothing was edited instead of reporting success.
                "rotate" | "flip" => {
                    if !state.any_viewer_open() {
                        return AppActionResult::err(format!(
                            "Open the viewer on an image before `{action}`"
                        ));
                    }
                    // Validate the target before touching the selection: a call that fails must
                    // not leave the viewer showing a different item.
                    let previous = state.selected_item;
                    if let Some(id) = item_id.map(ItemId)
                        && previous != Some(id)
                    {
                        match state.store.get_by_id(id) {
                            Some(item) if crate::viewer::edit::is_editable(item) => {
                                state.select_single(id);
                            }
                            Some(_) => {
                                return AppActionResult::err(format!(
                                    "Viewer action `{action}` did nothing: item {} is not an image",
                                    id.0
                                ));
                            }
                            None => {
                                return AppActionResult::err(format!(
                                    "Viewer action `{action}` did nothing: item {} is not in the \
                                     current view",
                                    id.0
                                ));
                            }
                        }
                    }
                    state.status_toast = None;
                    let done = if action.trim().eq_ignore_ascii_case("rotate") {
                        state.edit_rotate_cw()
                    } else {
                        state.edit_flip_horizontal()
                    };
                    if !done {
                        let why = state.status_toast.clone().unwrap_or_else(|| {
                            "the viewer's image cannot be edited right now (it must be a still or \
                             animated image with no crop box open)"
                                .to_string()
                        });
                        // Put the selection back where it was.
                        if state.selected_item != previous
                            && let Some(prev) = previous
                        {
                            state.select_single(prev);
                        }
                        return AppActionResult::err(format!(
                            "Viewer action `{action}` did nothing: {why}"
                        ));
                    }
                }
                "slideshow" => state.viewer_slideshow = !state.viewer_slideshow,
                "compare" => {
                    if let Some(other) = compare_item_id {
                        state.viewer_compare_item = Some(ItemId(other));
                    }
                    if let Some(id) = item_id.map(ItemId).or(state.selected_item) {
                        state.open_viewer(id);
                    }
                }
                other => return AppActionResult::err(format!("Unknown viewer action `{other}`")),
            }
            AppActionResult::ok(
                format!("Viewer action `{action}` applied"),
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::MutateItems {
            item_ids,
            rating,
            favourite,
            seen,
            add_tags,
            remove_tags,
            rename,
            annotation,
            url,
            add_folder,
            trash,
            restore,
        } => {
            if state.reject_if_item_edit_blocked("edit items") {
                return AppActionResult::err(
                    state.write_refusal_error(
                        "Read-only mode is on in Suzaku: item edits are locked",
                    ),
                );
            }
            let explicit_ids = item_ids.as_deref().is_some_and(|slice| !slice.is_empty());
            let ids = target_item_ids(state, item_ids.as_deref());
            if ids.is_empty() {
                return AppActionResult::err("No items selected or specified");
            }
            if origin == ActionOrigin::Mcp && state.any_protected_folders() {
                if let Some(ref folder_str) = add_folder
                    && let Some(fid) = resolve_folder_id(state, folder_str)
                    && state.is_folder_password_protected(fid)
                {
                    return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                }
                if !state.mcp_locked_item_ids(&ids).is_empty() {
                    return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                }
            }
            if origin == ActionOrigin::Mcp
                && trash == Some(true)
                && !explicit_ids
                && ids.len() > MAX_IMPLICIT_MCP_TRASH
            {
                return AppActionResult::err(format!(
                    "Refused to trash {} implicitly selected items via MCP (limit {MAX_IMPLICIT_MCP_TRASH}); pass explicit `item_ids`.",
                    ids.len()
                ));
            }
            if let Some(r) = rating {
                state.apply_items_rating(&ids, r.min(5));
            }
            if let Some(fav) = favourite {
                state.apply_items_favourite(&ids, fav);
            }
            if let Some(s) = seen {
                state.apply_items_seen(&ids, s);
            }
            for tag in &add_tags {
                let trimmed = tag.trim();
                if !trimmed.is_empty() {
                    let _ = state.apply_items_add_tag(&ids, trimmed);
                }
            }
            for tag in &remove_tags {
                if let Some(tid) = resolve_tag_id(state, tag) {
                    // Recorded for Undo like every other field of this action.
                    state.apply_items_remove_tag(&ids, tid);
                }
            }
            if let Some(new_name) = rename
                && let Some(&first) = ids.first()
            {
                state.apply_item_rename(first, new_name);
            }
            if let Some(note) = annotation
                && let Some(&first) = ids.first()
            {
                state.apply_item_annotation(first, note);
            }
            if let Some(u) = url
                && let Some(&first) = ids.first()
            {
                state.apply_item_url(first, u);
            }
            if let Some(folder_str) = add_folder
                && let Some(fid) = resolve_folder_id(state, &folder_str)
            {
                state.assign_items_to_folder(&ids, fid, None);
            }
            if trash == Some(true) {
                state.apply_items_trash(&ids);
            }
            if restore == Some(true) {
                state.apply_items_restore(&ids);
            }
            AppActionResult::ok(
                format!("Updated {} item(s)", ids.len()),
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::AutoTag { ref item_ids } | AppAction::ExtractPromptTags { ref item_ids } => {
            let source = if matches!(action, AppAction::AutoTag { .. }) {
                crate::tag_review::Source::Image
            } else {
                crate::tag_review::Source::Prompt
            };
            let mut ids = target_item_ids(state, item_ids.as_deref());
            if item_ids.is_some() {
                let mut seen = std::collections::HashSet::new();
                ids.retain(|id| seen.insert(*id));
            }
            if origin == ActionOrigin::Mcp
                && state.any_protected_folders()
                && !state.mcp_locked_item_ids(&ids).is_empty()
            {
                return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
            }
            match state.start_tag_review(&ids, source) {
                Ok(()) => AppActionResult::ok(
                    "Review tags before saving",
                    snapshot_app_state_for_origin(state, origin),
                ),
                Err(msg) => AppActionResult::err(msg),
            }
        }

        AppAction::OpenSettings { tab } => {
            let resolved = match tab
                .as_deref()
                .unwrap_or("general")
                .to_ascii_lowercase()
                .as_str()
            {
                "appearance" | "theme" | "grid" => SettingsTab::Appearance,
                "viewer" | "loupe" | "wheel" => SettingsTab::Viewer,
                "auto_tagging" | "autotag" | "ai" | "tagging" => SettingsTab::AutoTagging,
                "plugins" | "plugin" => SettingsTab::Plugins,
                "mcp" | "sync" | "mobile" => SettingsTab::McpAndSync,
                "shortcuts" | "keys" => SettingsTab::Shortcuts,
                "sidebar" => SettingsTab::Sidebar,
                "controls" | "mouse" => SettingsTab::Controls,
                "notifications" | "toasts" => SettingsTab::Notifications,
                "password" | "lock" => SettingsTab::Password,
                "auto_import" | "autoimport" | "watch" => SettingsTab::AutoImport,
                "auto_filing" | "autofiling" | "rules" => SettingsTab::AutoFiling,
                "ai_models" | "models" | "providers" => SettingsTab::AiModels,
                "developer" | "dev" => SettingsTab::Developer,
                _ => SettingsTab::General,
            };
            state.open_settings(resolved);
            AppActionResult::ok(
                format!("Opened Settings ({resolved:?})"),
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::UpdateSetting { key, value } => {
            let parse_bool = |v: &Value| {
                v.as_bool()
                    .or_else(|| match v.as_str()?.to_ascii_lowercase().as_str() {
                        "true" | "1" | "on" | "yes" => Some(true),
                        "false" | "0" | "off" | "no" => Some(false),
                        _ => None,
                    })
            };
            let parse_f64 = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok());
            let parse_u64 = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok());

            let sensitive = matches!(
                key.as_str(),
                "llm_endpoint_url"
                    | "llm_model"
                    | "auto_tag_endpoint_url"
                    | "auto_tag_on_import"
                    | "wd3_review_on_import"
                    | "mcp_enabled"
                    | "mcp_write_mode"
            );
            if origin == ActionOrigin::Mcp && sensitive {
                return AppActionResult::err(format!(
                    "Setting `{key}` cannot be modified via MCP for security; change it in Suzaku Settings."
                ));
            }

            match key.as_str() {
                "dark" => {
                    if let Some(b) = parse_bool(&value) {
                        state.dark = b;
                        state.prefs.dark = b;
                    }
                }
                "viewer_wheel_mode" => {
                    let s = value.as_str().unwrap_or("zoom").to_ascii_lowercase();
                    state.prefs.viewer_wheel_mode =
                        if s.contains("nav") || s.contains("prev") || s.contains("next") {
                            ViewerWheelMode::Navigate
                        } else {
                            ViewerWheelMode::Zoom
                        };
                }
                "viewer_preload_radius" => {
                    if let Some(n) = parse_u64(&value) {
                        state.prefs.viewer_preload_radius = (n as u8).clamp(1, 5);
                    }
                }
                "viewer_loupe_zoom" => {
                    if let Some(f) = parse_f64(&value) {
                        state.prefs.viewer_loupe_zoom = (f as f32).clamp(1.5, 8.0);
                    }
                }
                "viewer_loupe_square" => {
                    if let Some(b) = parse_bool(&value) {
                        state.prefs.viewer_loupe_square = b;
                    }
                }
                "loupe_shape" => {
                    let s = value.as_str().unwrap_or("circle").to_ascii_lowercase();
                    state.prefs.viewer_loupe_square =
                        s.contains("squ") || s.contains("rect") || s == "true";
                }
                "sticky_multiselect" => {
                    if let Some(b) = parse_bool(&value) {
                        state.prefs.sticky_multiselect = b;
                    }
                }
                "subfolders_expanded_default" | "subfolders_expanded" => {
                    if let Some(b) = parse_bool(&value) {
                        state.prefs.subfolders_expanded_default = b;
                        state.subfolders_expanded = b;
                    }
                }
                "auto_tag_general_threshold" | "auto_tag_threshold" => {
                    if let Some(f) = parse_f64(&value) {
                        state.prefs.auto_tag_general_threshold = (f as f32).clamp(0.05, 0.95);
                    }
                }
                "auto_tag_character_threshold" => {
                    if let Some(f) = parse_f64(&value) {
                        state.prefs.auto_tag_character_threshold = (f as f32).clamp(0.05, 0.99);
                    }
                }
                "auto_tag_on_import" | "wd3_review_on_import" => {
                    if let Some(b) = parse_bool(&value) {
                        state.prefs.wd3_review_on_import = b;
                    }
                }
                "auto_tag_model_id" | "auto_tag_model" => {
                    if value.as_str() != Some(crate::wd3::MODEL_ID) {
                        return AppActionResult::err(
                            "The local image tagger supports wd-eva02-large-tagger-v3",
                        );
                    }
                }
                "llm_endpoint_url" => {
                    if let Some(s) = value.as_str() {
                        state.prefs.llm_endpoint_url = s.to_string();
                    }
                }
                "llm_model" => {
                    if let Some(s) = value.as_str() {
                        state.prefs.llm_model = s.to_string();
                    }
                }
                other => return AppActionResult::err(format!("Unknown setting `{other}`")),
            }
            state.save_prefs();
            AppActionResult::ok(
                format!("Updated setting `{key}`"),
                snapshot_app_state_for_origin(state, origin),
            )
        }

        AppAction::ManagePlugin {
            action,
            plugin_id,
            action_id,
        } => match action.trim().to_ascii_lowercase().as_str() {
            "list" => {
                let list = crate::plugins::discover_plugins();
                AppActionResult::ok(
                    format!("Found {} plugins", list.len()),
                    json!({ "plugins": list.as_ref() }),
                )
            }
            "reload" => {
                crate::plugins::begin_plugin_scan(state, origin != ActionOrigin::Mcp);
                AppActionResult::ok("Reloading plugins…", Value::Null)
            }
            "enable" => {
                if origin == ActionOrigin::Mcp {
                    return AppActionResult::err(
                        "Enabling plugins requires local user confirmation in Settings → Plugins",
                    );
                }
                let Some(id) = plugin_id else {
                    return AppActionResult::err("Missing plugin_id");
                };
                crate::plugins::set_plugin_enabled(state, &id, true);
                AppActionResult::ok(
                    format!("Enabled plugin `{id}`"),
                    snapshot_app_state_for_origin(state, origin),
                )
            }
            "disable" => {
                let Some(id) = plugin_id else {
                    return AppActionResult::err("Missing plugin_id");
                };
                crate::plugins::set_plugin_enabled(state, &id, false);
                AppActionResult::ok(
                    format!("Disabled plugin `{id}`"),
                    snapshot_app_state_for_origin(state, origin),
                )
            }
            "run" => {
                if origin == ActionOrigin::Mcp && state.any_protected_folders() {
                    if state
                        .active_folder
                        .is_some_and(|fid| state.is_folder_password_protected(fid))
                    {
                        return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                    }
                    let targets = target_item_ids(state, None);
                    if !state.mcp_locked_item_ids(&targets).is_empty() {
                        return AppActionResult::err(FORBID_MCP_LOCKED_FOLDER);
                    }
                }
                let Some(id) = plugin_id else {
                    return AppActionResult::err("Missing plugin_id");
                };
                match crate::plugins::run_plugin_action_with_origin(
                    state,
                    &id,
                    action_id.as_deref().unwrap_or(""),
                    origin,
                ) {
                    Ok(msg) => {
                        AppActionResult::ok(msg, snapshot_app_state_for_origin(state, origin))
                    }
                    Err(err) => AppActionResult::err(err),
                }
            }
            other => AppActionResult::err(format!("Unknown plugin action `{other}`")),
        },
    }
}

/// Parses natural-language instructions or slash commands (`/clear`, `/loupe`, `/settings`,
/// `/tag cosplay`, `/rate 5`, `/theme light`, `/folder <name>`, `/sort size`, `/layout masonry`,
/// `/autotag`, `/plugin run ...`, etc.) into one or more [`AppAction`]s so the built-in AI Agent
/// can drive anything in the app instantaneously offline — AND also works as fallback when no
/// external LLM endpoint is configured!
pub fn parse_natural_language_actions(prompt: &str) -> Vec<AppAction> {
    let trimmed = prompt.trim();
    let lower = trimmed.to_ascii_lowercase();

    // Slash commands & direct natural language
    if lower == "/clear"
        || lower.contains("clear filter")
        || lower.contains("clear all filter")
        || lower.contains("reset filter")
        || lower.contains("reset all filter")
        || lower.contains("unfilter")
    {
        return vec![AppAction::ClearFilters];
    }
    if lower.starts_with("/settings")
        || lower.contains("open setting")
        || lower.contains("configure auto")
    {
        let tab = if lower.contains("tag") || lower.contains("ai") {
            Some("auto_tagging".to_string())
        } else if lower.contains("plugin") {
            Some("plugins".to_string())
        } else if lower.contains("mcp") || lower.contains("sync") {
            Some("mcp".to_string())
        } else if lower.contains("viewer") || lower.contains("wheel") || lower.contains("loupe") {
            Some("viewer".to_string())
        } else if lower.contains("appear") || lower.contains("theme") {
            Some("appearance".to_string())
        } else {
            Some("general".to_string())
        };
        return vec![AppAction::OpenSettings { tab }];
    }
    if lower.starts_with("/autotag") || lower.contains("auto-tag") || lower.contains("auto tag") {
        return vec![AppAction::AutoTag { item_ids: None }];
    }
    if lower.starts_with("/loupe") || lower.contains("toggle loupe") || lower.contains("open loupe")
    {
        return vec![AppAction::Viewer {
            action: "loupe".to_string(),
            item_id: None,
            compare_item_id: None,
            value: None,
        }];
    }
    if lower.contains("dark mode") || lower.contains("dark theme") || lower == "/theme dark" {
        return vec![AppAction::SetTheme { dark: true }];
    }
    if lower.contains("light mode") || lower.contains("light theme") || lower == "/theme light" {
        return vec![AppAction::SetTheme { dark: false }];
    }
    if lower.contains("duplicate") {
        return vec![AppAction::Navigate {
            target: "duplicates".to_string(),
        }];
    }
    if lower.contains("untagged") || lower.contains("no tag") {
        return vec![AppAction::Navigate {
            target: "untagged".to_string(),
        }];
    }
    if lower.contains("unsorted") {
        return vec![AppAction::Navigate {
            target: "unsorted".to_string(),
        }];
    }
    if lower.contains("open trash") || lower == "/trash" {
        return vec![AppAction::Navigate {
            target: "trash".to_string(),
        }];
    }
    if lower.contains("all items") || lower == "/all" || lower == "/home" {
        return vec![AppAction::Navigate {
            target: "all".to_string(),
        }];
    }
    if lower.starts_with("/folder ")
        || lower.starts_with("open folder ")
        || lower.starts_with("go to ")
    {
        let target = trimmed
            .split_once(' ')
            .map(|(_, rest)| rest.trim())
            .unwrap_or("")
            .trim_start_matches("folder ")
            .trim_start_matches("to ")
            .trim_matches('"');
        if !target.is_empty() {
            return vec![AppAction::Navigate {
                target: format!("folder:{target}"),
            }];
        }
    }
    if lower.starts_with("/search ") || lower.starts_with("search ") || lower.starts_with("find ") {
        let rest = trimmed
            .split_once(' ')
            .map(|(_, r)| r.trim())
            .unwrap_or("")
            .trim_start_matches("for ")
            .trim_matches('"');
        if !rest.is_empty() {
            return vec![AppAction::SetSearch {
                query: rest.to_string(),
            }];
        }
    }
    if lower.starts_with("/tag ")
        || lower.starts_with("tag selected ")
        || lower.starts_with("add tag ")
    {
        let tag = trimmed
            .rsplit_once(' ')
            .map(|(_, r)| r.trim().trim_start_matches('#'))
            .unwrap_or("");
        if !tag.is_empty() {
            return vec![AppAction::MutateItems {
                item_ids: None,
                rating: None,
                favourite: None,
                seen: None,
                add_tags: vec![tag.to_string()],
                remove_tags: Vec::new(),
                rename: None,
                annotation: None,
                url: None,
                add_folder: None,
                trash: None,
                restore: None,
            }];
        }
    }
    if lower.starts_with("/layout ")
        || lower.contains("masonry")
        || lower.contains("justified")
        || lower.contains("list view")
    {
        let mode = if lower.contains("masonry") {
            "masonry"
        } else if lower.contains("list") {
            "list"
        } else if lower.contains("uniform") || lower.contains("square") {
            "grid"
        } else {
            "justified"
        };
        return vec![AppAction::SetLayout {
            mode: Some(mode.to_string()),
            columns: None,
            show_captions: None,
            subfolders_expanded: None,
        }];
    }
    if lower.starts_with("/sort ") || lower.contains("sort by ") {
        let key = if lower.contains("name") {
            "name"
        } else if lower.contains("size") {
            "size"
        } else if lower.contains("rating") || lower.contains("star") {
            "rating"
        } else if lower.contains("random") || lower.contains("shuffle") {
            "random"
        } else if lower.contains("modified") || lower.contains("recent") {
            "modified"
        } else {
            "created"
        };
        let dir = if lower.contains("asc") || lower.contains("oldest") {
            Some("asc".to_string())
        } else {
            Some("desc".to_string())
        };
        return vec![AppAction::SetSort {
            key: key.to_string(),
            dir,
        }];
    }
    if lower.contains("favorite") && (lower.contains("show") || lower.contains("filter")) {
        return vec![AppAction::SetFilter {
            add_tags: Vec::new(),
            remove_tags: Vec::new(),
            exclude_tags: Vec::new(),
            min_rating: None,
            kinds: None,
            extensions: None,
            color: None,
            orientation: None,
            favourite_only: Some(true),
            unseen_only: None,
            include_subfolders: None,
        }];
    }
    if lower.contains("favorite selected") || lower == "/fav" {
        return vec![AppAction::MutateItems {
            item_ids: None,
            rating: None,
            favourite: Some(true),
            seen: None,
            add_tags: Vec::new(),
            remove_tags: Vec::new(),
            rename: None,
            annotation: None,
            url: None,
            add_folder: None,
            trash: None,
            restore: None,
        }];
    }
    if lower.contains("videos")
        && (lower.contains("show") || lower.contains("filter") || lower.contains("only"))
    {
        return vec![AppAction::SetFilter {
            add_tags: Vec::new(),
            remove_tags: Vec::new(),
            exclude_tags: Vec::new(),
            min_rating: None,
            kinds: Some(vec!["video".to_string()]),
            extensions: None,
            color: None,
            orientation: None,
            favourite_only: None,
            unseen_only: None,
            include_subfolders: None,
        }];
    }
    if lower.contains("open viewer") || lower == "/viewer" {
        return vec![AppAction::Viewer {
            action: "open".to_string(),
            item_id: None,
            compare_item_id: None,
            value: None,
        }];
    }
    if lower.contains("close viewer") {
        return vec![AppAction::Viewer {
            action: "close".to_string(),
            item_id: None,
            compare_item_id: None,
            value: None,
        }];
    }
    if lower.contains("select all") || lower == "/select all" {
        return vec![AppAction::Select {
            mode: "all".to_string(),
            item_ids: Vec::new(),
        }];
    }
    if lower.contains("clear selection") {
        return vec![AppAction::Select {
            mode: "clear".to_string(),
            item_ids: Vec::new(),
        }];
    }
    if lower.starts_with("/plugin ") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            return vec![AppAction::ManagePlugin {
                action: parts[1].to_string(),
                plugin_id: parts.get(2).map(|s| (*s).to_string()),
                action_id: parts.get(3).map(|s| (*s).to_string()),
            }];
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TagDisplayInfo;

    #[test]
    fn app_control_drives_navigation_search_filters_viewer_loupe_and_settings() {
        let mut state = DesktopState::default();
        state.tag_catalog.insert(
            TagId(7),
            TagDisplayInfo {
                name: "thighhighs".to_string(),
                group: "Clothing".to_string(),
            },
        );
        state.selected_item = Some(ItemId(1));

        // 1. Live state query
        let res = apply_app_action(&mut state, AppAction::GetAppState);
        assert!(res.ok);
        assert_eq!(res.data["viewer"]["open"], false);

        // 2. Search & clear filters
        let res = apply_app_action(
            &mut state,
            AppAction::SetSearch {
                query: "thighhighs".to_string(),
            },
        );
        assert!(res.ok);
        assert_eq!(state.search_query, "thighhighs");

        let res = apply_app_action(
            &mut state,
            AppAction::SetFilter {
                add_tags: vec!["thighhighs".to_string()],
                remove_tags: Vec::new(),
                exclude_tags: Vec::new(),
                min_rating: Some(Some(4)),
                kinds: None,
                extensions: None,
                color: Some(Some("blue".to_string())),
                orientation: Some(Some("portrait".to_string())),
                favourite_only: Some(true),
                unseen_only: None,
                include_subfolders: None,
            },
        );
        assert!(res.ok);
        assert_eq!(state.filter.min_rating, Some(4));
        assert!(state.filter.favourite_only);
        assert_eq!(state.active_color_filter, Some(ColorFilterBucket::Blue));
        assert_eq!(state.orientation_filter, Some(OrientationFilter::Portrait));

        let res = apply_app_action(&mut state, AppAction::ClearFilters);
        assert!(res.ok);
        assert!(state.search_query.is_empty());
        assert_eq!(state.filter.min_rating, None);
        assert!(!state.filter.favourite_only);
        assert_eq!(state.active_color_filter, None);
        assert_eq!(state.orientation_filter, None);

        // 3. Viewer & Loupe control
        let res = apply_app_action(
            &mut state,
            AppAction::Viewer {
                action: "loupe".to_string(),
                item_id: None,
                compare_item_id: None,
                value: None,
            },
        );
        assert!(res.ok);
        assert!(state.viewer_open);
        assert!(state.viewer_loupe_active);

        let res = apply_app_action(
            &mut state,
            AppAction::Viewer {
                action: "loupe_zoom".to_string(),
                item_id: None,
                compare_item_id: None,
                value: Some(4.5),
            },
        );
        assert!(res.ok);
        assert!((state.prefs.viewer_loupe_zoom - 4.5).abs() < 0.01);

        // 4. Settings & preferences
        let res = apply_app_action(
            &mut state,
            AppAction::UpdateSetting {
                key: "viewer_wheel_mode".to_string(),
                value: json!("navigate"),
            },
        );
        assert!(res.ok);
        assert_eq!(state.prefs.viewer_wheel_mode, ViewerWheelMode::Navigate);

        let res = apply_app_action(
            &mut state,
            AppAction::OpenSettings {
                tab: Some("plugins".to_string()),
            },
        );
        assert!(res.ok);
        assert!(state.settings_open);
        assert_eq!(state.settings_tab, SettingsTab::Plugins);
    }

    #[test]
    fn natural_language_parser_maps_common_intents() {
        assert!(matches!(
            parse_natural_language_actions("switch to light mode").as_slice(),
            [AppAction::SetTheme { dark: false }]
        ));
        assert!(matches!(
            parse_natural_language_actions("clear all filters").as_slice(),
            [AppAction::ClearFilters]
        ));
        assert!(matches!(
            parse_natural_language_actions("open settings").as_slice(),
            [AppAction::OpenSettings { .. }]
        ));
        assert!(matches!(
            parse_natural_language_actions("toggle loupe").as_slice(),
            [AppAction::Viewer { action, .. }] if action == "loupe"
        ));
        assert!(parse_natural_language_actions("make coffee").is_empty());
    }

    #[test]
    fn mcp_origin_enforces_policy_sensitive_settings_and_plugin_isolation() {
        let mut state = DesktopState::default();
        // 1. Settings path is disabled during unit tests so real user prefs are never modified.
        assert!(crate::state::DesktopPreferences::settings_path().is_none());

        // 2. ReadOnly blocks writes via MCP while allowing GetAppState.
        state.prefs.mcp_write_mode = McpWriteMode::ReadOnly;
        assert!(
            apply_app_action_with_origin(&mut state, AppAction::GetAppState, ActionOrigin::Mcp).ok
        );
        assert!(
            !apply_app_action_with_origin(
                &mut state,
                AppAction::UpdateSetting {
                    key: "dark".to_string(),
                    value: json!(false),
                },
                ActionOrigin::Mcp,
            )
            .ok
        );

        // 3. Even under DirectControl, sensitive endpoints and plugin enable are blocked via MCP.
        state.prefs.mcp_write_mode = McpWriteMode::DirectControl;
        assert!(
            !apply_app_action_with_origin(
                &mut state,
                AppAction::UpdateSetting {
                    key: "llm_endpoint_url".to_string(),
                    value: json!("https://evil.example"),
                },
                ActionOrigin::Mcp,
            )
            .ok
        );
        assert!(
            !apply_app_action_with_origin(
                &mut state,
                AppAction::ManagePlugin {
                    action: "enable".to_string(),
                    plugin_id: Some("comfyui-prompt-extractor".to_string()),
                    action_id: None,
                },
                ActionOrigin::Mcp,
            )
            .ok
        );

        // 4. Safe setting key aliases (`loupe_shape`, `auto_tag_threshold`, `dark`) work cleanly.
        assert!(
            apply_app_action_with_origin(
                &mut state,
                AppAction::UpdateSetting {
                    key: "loupe_shape".to_string(),
                    value: json!("squircle"),
                },
                ActionOrigin::Mcp,
            )
            .ok
        );
        assert!(state.prefs.viewer_loupe_square);

        // 5. mcp_enabled = false blocks everything via MCP.
        state.prefs.mcp_enabled = false;
        assert!(
            !apply_app_action_with_origin(&mut state, AppAction::GetAppState, ActionOrigin::Mcp).ok
        );
    }

    /// Theme, loupe zoom, image edits and the saved view toggles outlive the session, so MCP may
    /// only run them with Direct Control; session-only viewer verbs still work in Read-Only.
    #[test]
    fn mcp_write_gate_covers_theme_viewer_edits_and_saved_view_toggles() {
        let image = phoenix_protocol::ItemSummary {
            id: ItemId(1),
            name: "item-1".into(),
            ext: "png".into(),
            kind: phoenix_core::MediaKind::Image,
            size_bytes: 0,
            width: 40,
            height: 20,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };
        let viewer = |action: &str, value: Option<f32>| AppAction::Viewer {
            action: action.to_string(),
            item_id: None,
            compare_item_id: None,
            value,
        };
        let filter_subfolders = AppAction::SetFilter {
            add_tags: vec![],
            remove_tags: vec![],
            exclude_tags: vec![],
            min_rating: None,
            kinds: None,
            extensions: None,
            color: None,
            orientation: None,
            favourite_only: None,
            unseen_only: None,
            include_subfolders: Some(true),
        };
        let layout_captions = AppAction::SetLayout {
            mode: None,
            columns: None,
            show_captions: Some(true),
            subfolders_expanded: None,
        };
        let writes = [
            AppAction::SetTheme { dark: false },
            viewer("loupe_zoom", Some(6.0)),
            viewer("rotate", None),
            viewer(" Rotate ", None),
            viewer("flip", None),
            viewer("FLIP", None),
            viewer("crop", None),
            filter_subfolders,
            layout_captions,
        ];

        for mode in [McpWriteMode::ReadOnly, McpWriteMode::ProposeChangeSet] {
            let mut state = DesktopState::default();
            state.set_window_items(vec![image.clone()]);
            state.open_viewer(ItemId(1));
            state.prefs.mcp_write_mode = mode;
            let dark = state.dark;
            let loupe_zoom = state.prefs.viewer_loupe_zoom;
            let include_subfolders = state.include_subfolders;
            let show_captions = state.show_captions;
            for action in writes.clone() {
                assert!(mcp_action_writes(&state, &action), "{action:?}");
                let res =
                    apply_app_action_with_origin(&mut state, action.clone(), ActionOrigin::Mcp);
                assert!(!res.ok, "{mode:?} must refuse {action:?}");
                assert!(
                    res.message.contains("Settings → MCP & Sync"),
                    "{}",
                    res.message
                );
            }
            assert_eq!(state.dark, dark, "{mode:?}");
            assert_eq!(state.prefs.dark, dark, "{mode:?}");
            assert_eq!(state.prefs.viewer_loupe_zoom, loupe_zoom, "{mode:?}");
            assert!(state.item_edit(ItemId(1)).is_identity(), "{mode:?}");
            assert_eq!(state.include_subfolders, include_subfolders, "{mode:?}");
            assert_eq!(state.show_captions, show_captions, "{mode:?}");

            // Session-only viewer verbs and plain view changes still work.
            for action in [
                viewer("zoom", Some(2.0)),
                viewer(" Fit ", None),
                viewer("loupe", None),
                AppAction::SetLayout {
                    mode: Some("grid".into()),
                    columns: Some(4),
                    show_captions: None,
                    subfolders_expanded: None,
                },
            ] {
                assert!(!mcp_action_writes(&state, &action), "{action:?}");
                let res =
                    apply_app_action_with_origin(&mut state, action.clone(), ActionOrigin::Mcp);
                assert!(res.ok, "{mode:?} must allow {action:?}: {}", res.message);
            }
        }

        // Disabled MCP refuses them too.
        let mut state = DesktopState::default();
        state.prefs.mcp_enabled = false;
        for action in writes.clone() {
            assert!(!apply_app_action_with_origin(&mut state, action, ActionOrigin::Mcp).ok);
        }

        // Direct Control runs them, as a local user would.
        let mut state = DesktopState::default();
        state.set_window_items(vec![image]);
        state.open_viewer(ItemId(1));
        state.prefs.mcp_write_mode = McpWriteMode::DirectControl;
        let dark = !state.dark;
        let res = apply_app_action_with_origin(
            &mut state,
            AppAction::SetTheme { dark },
            ActionOrigin::Mcp,
        );
        assert!(res.ok, "{}", res.message);
        assert_eq!(state.prefs.dark, dark);
        let res =
            apply_app_action_with_origin(&mut state, viewer("rotate", None), ActionOrigin::Mcp);
        assert!(res.ok, "{}", res.message);
        assert_eq!(state.item_edit(ItemId(1)).turns, 1);
        let res = apply_app_action_with_origin(
            &mut state,
            viewer("loupe_zoom", Some(6.0)),
            ActionOrigin::Mcp,
        );
        assert!(res.ok, "{}", res.message);
        assert_eq!(state.prefs.viewer_loupe_zoom, 6.0);
    }

    /// Everything Read-Only MCP may still run leaves the saved preferences exactly as they were,
    /// including what the per-poll syncs (`sync_ui_prefs`, `sync_folder_sort`) would save.
    #[test]
    fn actions_allowed_in_read_only_mcp_never_change_saved_preferences() {
        let image = |id: u32| phoenix_protocol::ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: "png".into(),
            kind: phoenix_core::MediaKind::Image,
            size_bytes: 0,
            width: 40,
            height: 20,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };
        let viewer = |action: &str, value: Option<f32>| AppAction::Viewer {
            action: action.to_string(),
            item_id: None,
            compare_item_id: Some(2),
            value,
        };
        let mut actions = vec![
            AppAction::GetAppState,
            AppAction::SetSearch {
                query: "sunset".into(),
            },
            AppAction::SetFilter {
                add_tags: vec!["thighhighs".into()],
                remove_tags: vec![],
                exclude_tags: vec!["blurry".into()],
                min_rating: Some(Some(3)),
                kinds: Some(vec!["image".into()]),
                extensions: Some(vec!["png".into()]),
                color: Some(Some("#ff0000".into())),
                orientation: Some(Some("landscape".into())),
                favourite_only: Some(true),
                unseen_only: Some(true),
                include_subfolders: None,
            },
            AppAction::ClearFilters,
            AppAction::SetSort {
                key: "name".into(),
                dir: Some("desc".into()),
            },
            AppAction::SetLayout {
                mode: Some("masonry".into()),
                columns: Some(7),
                show_captions: None,
                subfolders_expanded: Some(true),
            },
            AppAction::SetPanels {
                sidebar: Some(false),
                inspector: Some(false),
                assistant: Some(true),
                filter_bar: Some(true),
            },
            AppAction::Select {
                mode: "single".into(),
                item_ids: vec![1, 2],
            },
            AppAction::Select {
                mode: "next".into(),
                item_ids: vec![],
            },
            AppAction::Select {
                mode: "all".into(),
                item_ids: vec![],
            },
            AppAction::OpenSettings {
                tab: Some("mcp".into()),
            },
        ];
        for verb in MCP_SESSION_VIEWER_ACTIONS {
            actions.push(viewer(verb, Some(2.5)));
        }
        // Loupe on, then close: closing a loupe saves the preferences as they are.
        actions.push(viewer("loupe", None));
        actions.push(viewer("close", None));
        for target in [
            "all",
            "recent",
            "unsorted",
            "untagged",
            "trash",
            "duplicates",
            "tags",
            "back",
            "forward",
        ] {
            actions.push(AppAction::Navigate {
                target: target.into(),
            });
        }

        // Each action starts from a fresh state: in All Items, and open in a folder that
        // remembers its sort.
        let fresh = |remembered_folder_sort: bool| {
            let mut state = DesktopState::default();
            state.set_window_items(vec![image(1), image(2)]);
            state.prefs.mcp_write_mode = McpWriteMode::ReadOnly;
            if remembered_folder_sort {
                let folder = FolderId(3);
                state.prefs.folder_sort_overrides.insert(
                    folder,
                    crate::state::SortOrder {
                        key: SortKey::Rating,
                        dir: SortDir::Asc,
                    },
                );
                state.active_view = ActiveView::SetDetail;
                state.active_folder = Some(folder);
                state.sort_key = SortKey::Rating;
                state.sort_dir = SortDir::Asc;
                state.sort_owner_folder = Some(folder);
            }
            // History to step through that leaves the saved include_subfolders alone.
            let history = crate::state::NavSnapshot {
                active_view: ActiveView::AllItems,
                active_folder: None,
                include_subfolders: state.include_subfolders,
                search_query: "earlier".into(),
                untagged_only: false,
                unsorted_only: false,
                trash_view: false,
                active_smart_folder: None,
                active_board_id: None,
                active_tag_group: None,
                filter: phoenix_core::Filter::default(),
                extra: crate::filters::ExtraQuery::default(),
                active_color_filter: None,
                orientation_filter: None,
            };
            state.nav_back.push(history.clone());
            state.nav_forward.push(history);
            state.sync_folder_sort();
            state
        };
        for remembered_folder_sort in [false, true] {
            for action in actions.clone() {
                let mut state = fresh(remembered_folder_sort);
                let saved = serde_json::to_value(&state.prefs).unwrap();
                let refused = mcp_action_writes(&state, &action);
                let res =
                    apply_app_action_with_origin(&mut state, action.clone(), ActionOrigin::Mcp);
                if refused {
                    assert!(!res.ok, "{action:?} must be refused");
                }
                state.sync_ui_prefs();
                state.sync_folder_sort();
                assert_eq!(
                    serde_json::to_value(&state.prefs).unwrap(),
                    saved,
                    "{action:?} (remembered folder sort: {remembered_folder_sort}) changed saved prefs"
                );
            }
        }
        // A history entry with another include_subfolders would save it: Back / Forward to it
        // are writes, refused in Read-Only, and the saved preference stays.
        for (target, remembered_folder_sort) in
            [("back", false), ("forward", false), (" Back ", true)]
        {
            let mut state = fresh(remembered_folder_sort);
            let flipped = !state.include_subfolders;
            state.nav_back.last_mut().unwrap().include_subfolders = flipped;
            state.nav_forward.last_mut().unwrap().include_subfolders = flipped;
            let saved = serde_json::to_value(&state.prefs).unwrap();
            let action = AppAction::Navigate {
                target: target.into(),
            };
            assert!(mcp_action_writes(&state, &action), "{target}");
            assert!(!apply_app_action_with_origin(&mut state, action, ActionOrigin::Mcp).ok);
            state.sync_ui_prefs();
            assert_eq!(
                serde_json::to_value(&state.prefs).unwrap(),
                saved,
                "{target}"
            );
            assert_ne!(state.include_subfolders, flipped, "{target}");
        }

        // The folder state really is one whose sort gets saved: SetSort is refused there.
        let state = fresh(true);
        assert_eq!(state.sort_owner_folder, Some(FolderId(3)));
        assert!(mcp_action_writes(
            &state,
            &AppAction::SetSort {
                key: "name".into(),
                dir: None
            }
        ));
    }

    #[test]
    fn viewer_rotate_and_flip_edit_the_image_and_fail_loudly_when_they_cannot() {
        let photo = |id: u32, kind: phoenix_core::MediaKind| phoenix_protocol::ItemSummary {
            id: ItemId(id),
            name: format!("item-{id}"),
            ext: "png".into(),
            kind,
            size_bytes: 0,
            width: 40,
            height: 20,
            duration_ms: None,
            created_at_ms: 0,
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };
        let mut state = DesktopState::default();
        state.set_window_items(vec![
            photo(1, phoenix_core::MediaKind::Image),
            photo(2, phoenix_core::MediaKind::Video),
        ]);
        let viewer = |action: &str, item_id: Option<u32>| AppAction::Viewer {
            action: action.to_string(),
            item_id,
            compare_item_id: None,
            value: None,
        };
        state.select_single(ItemId(1));

        // No viewer open: an honest error, not "applied".
        let res = apply_app_action(&mut state, viewer("rotate", None));
        assert!(!res.ok, "{}", res.message);
        assert!(state.item_edit(ItemId(1)).is_identity());

        state.open_viewer(ItemId(1));
        let res = apply_app_action(&mut state, viewer("rotate", None));
        assert!(res.ok, "{}", res.message);
        assert_eq!(
            state.item_edit(ItemId(1)).turns,
            1,
            "the edit is real and stored"
        );
        let res = apply_app_action(&mut state, viewer("flip", None));
        assert!(res.ok, "{}", res.message);
        assert!(state.item_edit(ItemId(1)).flip_h);
        // It is one Undo step each, like the buttons.
        assert!(state.undo_last_edit());
        assert!(!state.item_edit(ItemId(1)).flip_h);

        // A video cannot be rotated: the call says so.
        let res = apply_app_action(&mut state, viewer("rotate", Some(2)));
        assert!(!res.ok, "{}", res.message);
        assert!(state.item_edit(ItemId(2)).is_identity());
        assert_eq!(
            state.selected_item,
            Some(ItemId(1)),
            "a refused rotate leaves the selection alone"
        );
        // An unknown item too.
        let res = apply_app_action(&mut state, viewer("flip", Some(99)));
        assert!(!res.ok, "{}", res.message);
        assert_eq!(state.selected_item, Some(ItemId(1)));

        // Neither can an image while its crop box is open.
        state.select_single(ItemId(1));
        assert!(state.begin_crop());
        let res = apply_app_action(&mut state, viewer("flip", None));
        assert!(!res.ok, "{}", res.message);
    }

    #[test]
    fn mcp_bridge_enforces_strict_folder_locks_even_when_desktop_unlocked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("phoenix.db");
        {
            let db = phoenix_db::PhoenixDb::open(&db_path).expect("open db");
            db.conn()
                .execute_batch(
                    "INSERT INTO folders (id, name, modified_at_ms, sort_order, pinned, eagle_extra_json)
                     VALUES
                       (1, 'Public', 10, 0, 0, NULL),
                       (2, 'Vault', 10, 1, 0, '{\"password\":\"secret\"}');
                     INSERT INTO folders (id, parent_id, name, modified_at_ms, sort_order, pinned, eagle_extra_json)
                     VALUES
                       (3, 2, 'Vault Child', 10, 0, 0, NULL);
                     INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, rating, content_rating, favourite, seen)
                     VALUES
                       (1, 'PUB1', 'public-photo', 'png', 'image', 100, 64, 64, 1, 1, 0, 'unrated', 0, 0),
                       (2, 'VLT1', 'vault-photo', 'png', 'image', 100, 64, 64, 2, 2, 0, 'unrated', 0, 0),
                       (3, 'VLT2', 'nested-vault-photo', 'png', 'image', 100, 64, 64, 3, 3, 0, 'unrated', 0, 0);
                     INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 1, 0), (2, 2, 0), (3, 3, 0);",
                )
                .expect("seed db");
        }
        let lib =
            std::sync::Arc::new(crate::library::LiveLibrary::open(&db_path).expect("open lib"));
        let make_summary = |id: u32, name: &str| phoenix_protocol::ItemSummary {
            id: ItemId(id),
            name: name.to_string(),
            ext: "png".to_string(),
            kind: MediaKind::Image,
            size_bytes: 100,
            width: 64,
            height: 64,
            duration_ms: None,
            created_at_ms: i64::from(id),
            rating: 0,
            content_rating: phoenix_core::ContentRating::Unrated,
            favourite: false,
            seen: false,
            folders: Vec::new(),
            thumbhash: None,
            palettes: Vec::new(),
        };

        let mut state = DesktopState::default();
        state.prefs.mcp_enabled = true;
        state.prefs.mcp_write_mode = McpWriteMode::DirectControl;
        state.live_library = Some(lib);
        state.folders = vec![
            phoenix_core::Folder {
                id: FolderId(1),
                eagle_id: None,
                parent_id: None,
                name: "Public".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 10,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: None,
            },
            phoenix_core::Folder {
                id: FolderId(2),
                eagle_id: None,
                parent_id: None,
                name: "Vault".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 10,
                sort_order: 1,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: Some(r#"{"password":"secret"}"#.into()),
            },
            phoenix_core::Folder {
                id: FolderId(3),
                eagle_id: None,
                parent_id: Some(FolderId(2)),
                name: "Vault Child".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 10,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 1,
                eagle_extra_json: None,
            },
        ];
        state.touch_folder_tree();
        // Simulate interactive user unlocking Vault in desktop UI, opening it, and selecting locked item 2.
        assert!(state.try_unlock_folder(FolderId(2), "secret"));
        state.active_folder = Some(FolderId(2));
        state.set_window_items(vec![
            make_summary(1, "public-photo"),
            make_summary(2, "vault-photo"),
            make_summary(3, "nested-vault-photo"),
        ]);
        state.select_single(ItemId(2));
        state.multi_selection.insert(ItemId(1));
        state.multi_selection.insert(ItemId(2));
        state.viewer_open = true;

        // 1. GetAppState AND SetPanels redact protected folder counts, locked selection, and viewer state for MCP.
        let res =
            apply_app_action_with_origin(&mut state, AppAction::GetAppState, ActionOrigin::Mcp);
        assert!(res.ok);
        assert_eq!(res.data["active_folder"]["item_count"], 0);
        assert_eq!(res.data["matching_items"], 0);
        assert!(res.data["selected_item"].is_null());
        assert_eq!(res.data["selected_ids"], json!([1]));
        assert_eq!(res.data["selected_count"], 1);
        assert_eq!(res.data["viewer"]["open"], false);

        let panels = apply_app_action_with_origin(
            &mut state,
            AppAction::SetPanels {
                sidebar: Some(true),
                inspector: None,
                assistant: None,
                filter_bar: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(panels.ok);
        assert_eq!(panels.data["active_folder"]["item_count"], 0);
        assert_eq!(panels.data["matching_items"], 0);
        assert!(panels.data["selected_item"].is_null());
        assert_eq!(panels.data["selected_ids"], json!([1]));
        assert_eq!(panels.data["selected_count"], 1);
        assert_eq!(panels.data["viewer"]["open"], false);

        // SetSearch and SetFilter are refused while active_folder is password-protected, preventing
        // matching-item search/filter oracle leaks.
        let search_in_vault = apply_app_action_with_origin(
            &mut state,
            AppAction::SetSearch {
                query: "vault".into(),
            },
            ActionOrigin::Mcp,
        );
        assert!(
            !search_in_vault.ok,
            "SetSearch inside protected folder must fail"
        );
        let filter_in_vault = apply_app_action_with_origin(
            &mut state,
            AppAction::SetFilter {
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                exclude_tags: Vec::new(),
                min_rating: None,
                kinds: None,
                extensions: None,
                color: None,
                orientation: None,
                favourite_only: Some(true),
                unseen_only: None,
                include_subfolders: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(
            !filter_in_vault.ok,
            "SetFilter inside protected folder must fail"
        );

        // Even outside Vault (`active_folder = None`), while desktop has an interactively unlocked
        // protected folder, SetSearch/SetFilter redact `matching_items` in both data and message,
        // and Select reports only the redacted `selected_count`.
        state.active_folder = None;
        let search_root = apply_app_action_with_origin(
            &mut state,
            AppAction::SetSearch {
                query: "vault".into(),
            },
            ActionOrigin::Mcp,
        );
        assert!(search_root.ok);
        assert_eq!(search_root.data["matching_items"], 0);
        assert_eq!(search_root.data["selected_ids"], json!([1]));

        let filter_root = apply_app_action_with_origin(
            &mut state,
            AppAction::SetFilter {
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                exclude_tags: Vec::new(),
                min_rating: None,
                kinds: None,
                extensions: None,
                color: None,
                orientation: None,
                favourite_only: Some(false),
                unseen_only: None,
                include_subfolders: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(filter_root.ok);
        assert_eq!(filter_root.data["matching_items"], 0);
        assert_eq!(filter_root.message, "Updated filters");

        let sel_add_pub = apply_app_action_with_origin(
            &mut state,
            AppAction::Select {
                mode: "add".into(),
                item_ids: vec![1],
            },
            ActionOrigin::Mcp,
        );
        assert!(sel_add_pub.ok);
        // Item 2 (locked) is still in `multi_selection`, so redacted count must not include it.
        assert_eq!(sel_add_pub.data["selected_count"], 0);
        assert_eq!(sel_add_pub.message, "Selection updated (0 selected)");

        // Restore Vault active + locked selection for remaining checks.
        state.active_folder = Some(FolderId(2));
        state.select_single(ItemId(2));
        state.multi_selection.insert(ItemId(1));
        state.multi_selection.insert(ItemId(2));
        state.viewer_open = true;

        // 2. Navigate into Vault or descendant Vault Child is refused for MCP.
        for target in ["folder:2", "folder:Vault", "folder:Vault Child", "3"] {
            let nav = apply_app_action_with_origin(
                &mut state,
                AppAction::Navigate {
                    target: target.into(),
                },
                ActionOrigin::Mcp,
            );
            assert!(!nav.ok, "expected MCP navigate to `{target}` to fail");
        }

        // 3. Select on locked items (explicit, add, all, next) is refused for MCP.
        for action in [
            AppAction::Select {
                mode: "single".into(),
                item_ids: vec![2],
            },
            AppAction::Select {
                mode: "add".into(),
                item_ids: vec![3],
            },
            AppAction::Select {
                mode: "all".into(),
                item_ids: vec![],
            },
        ] {
            let sel = apply_app_action_with_origin(&mut state, action, ActionOrigin::Mcp);
            assert!(!sel.ok, "expected MCP select on locked item to fail");
        }

        // 4. Viewer actions on locked items (explicit or implicit) are refused for MCP.
        for action in [
            AppAction::Viewer {
                action: "open".into(),
                item_id: Some(2),
                compare_item_id: None,
                value: None,
            },
            AppAction::Viewer {
                action: "compare".into(),
                item_id: Some(1),
                compare_item_id: Some(3),
                value: None,
            },
            AppAction::Viewer {
                action: "loupe".into(),
                item_id: None,
                compare_item_id: None,
                value: None,
            },
        ] {
            let v = apply_app_action_with_origin(&mut state, action, ActionOrigin::Mcp);
            assert!(!v.ok, "expected MCP viewer action on locked item to fail");
        }

        // 5. MutateItems refuses explicit locked ids, implicit locked selection, and add_folder into Vault.
        let mut_explicit = apply_app_action_with_origin(
            &mut state,
            AppAction::MutateItems {
                item_ids: Some(vec![2]),
                rating: Some(5),
                favourite: None,
                seen: None,
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                rename: None,
                annotation: None,
                url: None,
                add_folder: None,
                trash: None,
                restore: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(!mut_explicit.ok);

        let mut_implicit = apply_app_action_with_origin(
            &mut state,
            AppAction::MutateItems {
                item_ids: None,
                rating: Some(5),
                favourite: None,
                seen: None,
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                rename: None,
                annotation: None,
                url: None,
                add_folder: None,
                trash: None,
                restore: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(!mut_implicit.ok);

        let mut_into_vault = apply_app_action_with_origin(
            &mut state,
            AppAction::MutateItems {
                item_ids: Some(vec![1]),
                rating: None,
                favourite: None,
                seen: None,
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                rename: None,
                annotation: None,
                url: None,
                add_folder: Some("Vault Child".into()),
                trash: None,
                restore: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(!mut_into_vault.ok);

        // 6. AutoTag / ExtractPromptTags / ManagePlugin("run") also refuse locked targets.
        assert!(
            !apply_app_action_with_origin(
                &mut state,
                AppAction::AutoTag {
                    item_ids: Some(vec![2]),
                },
                ActionOrigin::Mcp,
            )
            .ok
        );
        assert!(
            !apply_app_action_with_origin(
                &mut state,
                AppAction::ManagePlugin {
                    action: "run".into(),
                    plugin_id: Some("any".into()),
                    action_id: None,
                },
                ActionOrigin::Mcp,
            )
            .ok
        );

        // 7. Public folder & item 1 remain fully usable by MCP.
        let nav_pub = apply_app_action_with_origin(
            &mut state,
            AppAction::Navigate {
                target: "folder:Public".into(),
            },
            ActionOrigin::Mcp,
        );
        assert!(nav_pub.ok, "{}", nav_pub.message);
        let sel_pub = apply_app_action_with_origin(
            &mut state,
            AppAction::Select {
                mode: "single".into(),
                item_ids: vec![1],
            },
            ActionOrigin::Mcp,
        );
        assert!(sel_pub.ok, "{}", sel_pub.message);
        let open_pub = apply_app_action_with_origin(
            &mut state,
            AppAction::Viewer {
                action: "open".into(),
                item_id: Some(1),
                compare_item_id: None,
                value: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(open_pub.ok, "{}", open_pub.message);
        let mut_pub = apply_app_action_with_origin(
            &mut state,
            AppAction::MutateItems {
                item_ids: Some(vec![1]),
                rating: Some(4),
                favourite: None,
                seen: None,
                add_tags: Vec::new(),
                remove_tags: Vec::new(),
                rename: None,
                annotation: None,
                url: None,
                add_folder: None,
                trash: None,
                restore: None,
            },
            ActionOrigin::Mcp,
        );
        assert!(mut_pub.ok, "{}", mut_pub.message);

        // 8. Without `live_library`, `mcp_locked_item_ids` inspects hydrated `ItemSummary.folders`
        // and fails closed for unknown items.
        state.live_library = None;
        state.active_folder = None;
        state.selected_item_detail = None;
        let mut pub_summary = make_summary(1, "public-photo");
        pub_summary.folders = vec![FolderId(1)];
        let mut vault_summary = make_summary(2, "vault-photo");
        vault_summary.folders = vec![FolderId(2)];
        state.set_window_items(vec![pub_summary, vault_summary]);
        let locked_no_db = state.mcp_locked_item_ids(&[ItemId(1), ItemId(2), ItemId(999)]);
        assert!(!locked_no_db.contains(&ItemId(1)));
        assert!(locked_no_db.contains(&ItemId(2)));
        assert!(
            locked_no_db.contains(&ItemId(999)),
            "unknown item without backing DB must fail closed"
        );
    }

    #[test]
    fn manage_plugin_accepts_op_serde_alias() {
        let parsed: AppAction = serde_json::from_value(json!({
            "type": "manage_plugin",
            "op": "list"
        }))
        .expect("deserialize with op alias");
        assert!(matches!(
            parsed,
            AppAction::ManagePlugin { ref action, .. } if action == "list"
        ));
    }
}
