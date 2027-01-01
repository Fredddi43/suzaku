//! MCP server surface exposed by `phoenixd` for external agent workflows and full Suzaku Desktop
//! control.
//!
//! Three layers live here:
//! - [`list_mcp_tools`] publishes the JSON Schema catalogue an MCP client advertises (library read
//!   tools, ChangeSet proposal/apply/undo tools, and live Suzaku Desktop control tools).
//! - [`dispatch_mcp_tool_with_state`] executes every tool over [`DaemonState`] and the live
//!   loopback [`crate::state::DesktopControlBridge`].
//! - [`handle_mcp_jsonrpc`] implements the standard MCP JSON-RPC 2.0 protocol (`initialize`,
//!   `notifications/initialized`, `ping`, `tools/list`, `tools/call`, `resources/list`,
//!   `resources/read`) for both Streamable HTTP (`POST /mcp`) and `phoenixd --mcp-stdio`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use phoenix_ai::planner::{summarize_change_set, validate_change_set};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, Filter, FolderId, ItemId, MAX_RATING,
    MediaKind, ParsedQuery, Query, SortDir, SortKey, TagId, TagPredicate, normalize_ext,
};
use phoenix_protocol::{McpToolCall, McpToolResult, RpcRequest, RpcResponse, WindowRequest};
use serde_json::{Map, Value, json};

use crate::state::DaemonState;

/// Default `phoenix_search` window when the caller does not pass `limit`.
const DEFAULT_SEARCH_LIMIT: u32 = 50;

/// Hard cap on one `phoenix_search` window so a single call cannot materialize the library.
const MAX_SEARCH_LIMIT: u32 = 200;

const TOOL_STATS: &str = "suzaku_stats";
const TOOL_LIST_FOLDERS: &str = "suzaku_list_folders";
const TOOL_LIST_TAGS: &str = "suzaku_list_tags";
const TOOL_SEARCH: &str = "suzaku_query";
const TOOL_GET_ITEM: &str = "suzaku_get_item";
const TOOL_PROPOSE_CHANGE_SET: &str = "suzaku_propose_change_set";
const TOOL_APPLY_CHANGE_SET: &str = "suzaku_apply_change_set";
const TOOL_UNDO_CHANGE_SET: &str = "suzaku_undo_change_set";
const TOOL_SUZAKU_GET_APP_STATE: &str = "suzaku_get_app_state";
const TOOL_SUZAKU_NAVIGATE: &str = "suzaku_navigate";
const TOOL_SUZAKU_SEARCH: &str = "suzaku_search";
const TOOL_SUZAKU_SET_FILTER: &str = "suzaku_set_filter";
const TOOL_SUZAKU_CLEAR_FILTERS: &str = "suzaku_clear_filters";
const TOOL_SUZAKU_SET_SORT: &str = "suzaku_set_sort";
const TOOL_SUZAKU_SET_LAYOUT: &str = "suzaku_set_layout";
const TOOL_SUZAKU_SET_THEME: &str = "suzaku_set_theme";
const TOOL_SUZAKU_SET_PANELS: &str = "suzaku_set_panels";
const TOOL_SUZAKU_SELECT_ITEMS: &str = "suzaku_select_items";
const TOOL_SUZAKU_VIEWER_CONTROL: &str = "suzaku_viewer_control";
const TOOL_SUZAKU_MUTATE_ITEMS: &str = "suzaku_mutate_items";
const TOOL_SUZAKU_AUTO_TAG: &str = "suzaku_auto_tag";
const TOOL_SUZAKU_SETTINGS: &str = "suzaku_settings";
const TOOL_SUZAKU_PLUGINS: &str = "suzaku_plugins";
const TOOL_SUZAKU_RUN_ACTION: &str = "suzaku_run_action";
const TOOL_LIST_COMMENTS: &str = "suzaku_list_comments";
const TOOL_ADD_COMMENT: &str = "suzaku_add_comment";
const TOOL_UPDATE_COMMENT: &str = "suzaku_update_comment";
const TOOL_REMOVE_COMMENT: &str = "suzaku_remove_comment";
const TOOL_LIST_TOOLS: &str = "list_tools";

/// Standard MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Default timeout waiting for Suzaku Desktop to execute a bridged UI action.
const DESKTOP_BRIDGE_TIMEOUT: Duration = Duration::from_secs(8);

/// Monotonic counter ensuring `phoenix_apply_change_set` never collides on millisecond boundaries.
static NEXT_MCP_CHANGESET_ID: AtomicU64 = AtomicU64::new(1);

fn allocate_mcp_change_set_id(now_ms: i64) -> ChangeSetId {
    let base = (now_ms.max(1) as u64).saturating_mul(1_000);
    let seq = NEXT_MCP_CHANGESET_ID.fetch_add(1, Ordering::Relaxed);
    ChangeSetId(base.saturating_add(seq))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct McpPolicy {
    enabled: bool,
    full_control: bool,
}

impl McpPolicy {
    /// What MCP gets when the user's settings cannot be read or trusted: nothing.
    const CLOSED: Self = Self {
        enabled: false,
        full_control: false,
    };
}

/// Reads the per-user `desktop_settings.json` ([`DaemonState::mcp_settings`]) so the user's
/// Settings → MCP & Sync controls (`mcp_enabled`, `mcp_write_mode`) are strictly enforced.
///
/// Fails closed: no configured path, a missing or unreadable file, malformed JSON, a wrong-typed
/// field, or an unknown write mode all refuse every MCP call. Suzaku Desktop writes the file on
/// launch, so a missing file means the desktop has never run for this user.
fn read_mcp_policy(state: &DaemonState) -> McpPolicy {
    let Some(path) = state.mcp_settings.as_deref() else {
        return McpPolicy::CLOSED;
    };
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_mcp_policy(&raw),
        Err(_) => McpPolicy::CLOSED,
    }
}

/// Parses the MCP fields of `desktop_settings.json`. A field the file leaves out takes Suzaku
/// Desktop's own default (enabled, Direct Control), which is what its Settings screen shows; any
/// value the desktop would not have written closes MCP. Only the exact `McpWriteMode` variants
/// the desktop serializes count: the desktop loads any other string as its default (Direct
/// Control), so accepting an alias here would let the two disagree.
fn parse_mcp_policy(raw: &str) -> McpPolicy {
    // A BOM from a hand edit, as the desktop's own loader tolerates.
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(raw) else {
        return McpPolicy::CLOSED;
    };
    let enabled = match settings.get("mcp_enabled") {
        None => true,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => return McpPolicy::CLOSED,
    };
    let full_control = match settings.get("mcp_write_mode").map(Value::as_str) {
        None => true,
        Some(Some("DirectControl")) => true,
        Some(Some("ReadOnly" | "ProposeChangeSet")) => false,
        Some(_) => return McpPolicy::CLOSED,
    };
    McpPolicy {
        enabled,
        full_control,
    }
}

const SEARCH_ARGUMENTS: [&str; 25] = [
    "query",
    "dsl",
    "folder_id",
    "include_subfolders",
    "tags",
    "exclude_tags",
    "exact_tags",
    "exact_exclude_tags",
    "untagged_only",
    "unsorted_only",
    "kinds",
    "extensions",
    "min_rating",
    "max_rating",
    "shape",
    "after_ms",
    "before_ms",
    "has_gps",
    "gps_bbox",
    "favourite_only",
    "unseen_only",
    "include_trashed",
    "sort",
    "offset",
    "limit",
];

const PROPOSAL_ARGUMENTS: [&str; 5] = ["summary", "actor", "change_set_id", "created_at_ms", "ops"];

/// JSON Schema catalogue advertised to MCP clients.
///
/// Every tool except `phoenix_propose_change_set` is read-only; the proposal tool explicitly
/// accepts no field that would apply, commit, or otherwise mutate the library.
pub fn list_mcp_tools() -> Vec<Value> {
    let mut tools = vec![
        tool_definition(
            TOOL_STATS,
            "Report library totals (items, folders, tags, bytes, pending AI jobs) and the current \
             index epoch.",
            no_argument_schema(),
        ),
        tool_definition(
            TOOL_LIST_FOLDERS,
            "List folders with parent, pinned state, counts, and imported metadata. Optionally \
             filter by `parent_id` or case-insensitive `query`, or paginate with `offset` and `limit`.",
            json!({
                "type": "object",
                "properties": {
                    "parent_id": {
                        "type": ["integer", "null"],
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Filter to direct children of this folder id (pass `null` for top-level folders)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring match against folder name."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Folders to skip after filtering."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "description": "Maximum number of folders to return."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_LIST_TAGS,
            "List tags with optional tag-group membership and parent hierarchy. Optionally filter \
             by case-insensitive `query` or paginate with `offset` and `limit`.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring match against tag name."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Tags to skip after filtering."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "description": "Maximum number of tags to return."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SEARCH,
            "Search the library with free text and structured filters. Returns one window of item \
             summaries plus the total hit count; the temporary query handle is closed before the \
             call returns.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Free text matched against name, annotation, URL, comments, OCR text and tags."
                    },
                    "dsl": {
                        "type": "string",
                        "description": "Structured search DSL (e.g. `tag:anime -tag:draft exact_tag:ref has:gps bbox:35,139,36,140 shape:landscape rating:>=4 is:untagged is:unsorted ext:jpg kind:3d`)."
                    },
                    "folder_id": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Restrict results to this folder id."
                    },
                    "include_subfolders": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include items nested under `folder_id`."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                        "description": "Item must carry every listed tag id or its descendants (AND)."
                    },
                    "exclude_tags": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                        "description": "Exclude items carrying any listed tag id or its descendants."
                    },
                    "exact_tags": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                        "description": "Item must directly carry every listed tag id (without descendant expansion)."
                    },
                    "exact_exclude_tags": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                        "description": "Exclude items directly carrying any listed tag id (without descendant expansion)."
                    },
                    "untagged_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Only items with no confirmed tags."
                    },
                    "unsorted_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "Only items not filed in any folder."
                    },
                    "kinds": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["image", "animated_image", "video", "other"]
                        },
                        "description": "Accepted media kinds (OR)."
                    },
                    "extensions": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "description": "File extensions without a leading dot (OR; `jpg` matches `jpeg` too)."
                    },
                    "min_rating": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_RATING,
                        "description": "Inclusive minimum star rating."
                    },
                    "max_rating": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": MAX_RATING,
                        "description": "Inclusive maximum star rating."
                    },
                    "shape": {
                        "type": "string",
                        "enum": ["portrait", "landscape", "square", "panoramic"],
                        "description": "Aspect ratio orientation filter (`panoramic` matches width / height >= 2.0)."
                    },
                    "after_ms": {
                        "type": "integer",
                        "description": "Inclusive lower created_at_ms bound (Unix epoch ms)."
                    },
                    "before_ms": {
                        "type": "integer",
                        "description": "Exclusive upper created_at_ms bound (Unix epoch ms)."
                    },
                    "has_gps": {
                        "type": "boolean",
                        "description": "True to require indexed GPS coordinates; false to require none."
                    },
                    "gps_bbox": {
                        "type": "object",
                        "properties": {
                            "min_lat": { "type": "number", "minimum": -90, "maximum": 90 },
                            "min_lon": { "type": "number", "minimum": -180, "maximum": 180 },
                            "max_lat": { "type": "number", "minimum": -90, "maximum": 90 },
                            "max_lon": { "type": "number", "minimum": -180, "maximum": 180 }
                        },
                        "required": ["min_lat", "min_lon", "max_lat", "max_lon"],
                        "additionalProperties": false,
                        "description": "WGS-84 geographic bounding box filter."
                    },
                    "favourite_only": { "type": "boolean", "default": false },
                    "unseen_only": { "type": "boolean", "default": false },
                    "include_trashed": { "type": "boolean", "default": false },
                    "sort": {
                        "type": "string",
                        "enum": ["newest", "oldest", "name", "size", "rating", "random"],
                        "default": "newest",
                        "description": "Result ordering."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "default": 0,
                        "description": "Items to skip within the hit set."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": DEFAULT_SEARCH_LIMIT,
                        "description": "Window size to return."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_GET_ITEM,
            "Fetch one item by dense Suzaku id, including folders, tag assignments, palettes, and \
             the full metadata row.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Dense Suzaku item id."
                    }
                },
                "required": ["item_id"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_PROPOSE_CHANGE_SET,
            "Validate a ChangeSet proposal and return it in the `Proposed` state. This call never \
             writes to the database; the caller reviews the proposal and applies it separately.",
            proposal_schema(),
        ),
        tool_definition(
            TOOL_APPLY_CHANGE_SET,
            "Validate and atomically apply a reversible ChangeSet (tags, folders, ratings, \
             favourites, annotations, renames, trash/restore) directly to the library database.",
            proposal_schema(),
        ),
        tool_definition(
            TOOL_UNDO_CHANGE_SET,
            "Undo a previously applied ChangeSet by id.",
            json!({
                "type": "object",
                "properties": {
                    "change_set_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "ChangeSet id returned by suzaku_apply_change_set."
                    }
                },
                "required": ["change_set_id"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_LIST_COMMENTS,
            "List an item's comments: notes on the whole item, on a region of an image (`x`, `y`, \
             `width`, `height` in source-image pixels) or at a moment of a video (`duration`, in \
             seconds), in Eagle's comment shape.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "integer", "minimum": 0, "maximum": u32::MAX }
                },
                "required": ["item_id"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_ADD_COMMENT,
            "Add a comment to an item (needs Direct Control). Give a region (`x`, `y`, `width`, \
             `height` in source-image pixels), a time (`seconds`), or neither for a note on the \
             whole item. Undo with `suzaku_undo_change_set` and the returned `change_set_id`.",
            comment_schema(&["item_id", "annotation"], false),
        ),
        tool_definition(
            TOOL_UPDATE_COMMENT,
            "Change a comment's text and/or its region or time (needs Direct Control); fields left \
             out are kept. Undoable like `suzaku_add_comment`.",
            comment_schema(&["item_id", "comment_id"], true),
        ),
        tool_definition(
            TOOL_REMOVE_COMMENT,
            "Delete one comment from an item (needs Direct Control). Undoable like \
             `suzaku_add_comment`.",
            json!({
                "type": "object",
                "properties": {
                    "item_id": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                    "comment_id": { "type": "string" }
                },
                "required": ["item_id", "comment_id"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_GET_APP_STATE,
            "Inspect live Suzaku Desktop state (active view, folder, filters, selection, viewer, \
             loupe, theme, panels, settings, and loaded plugins) when Desktop is running, or \
             daemon library stats and MCP policy headlessly when Desktop is closed.",
            no_argument_schema(),
        ),
        tool_definition(
            TOOL_SUZAKU_NAVIGATE,
            "Navigate Suzaku Desktop to a view or folder (`all`, `recent`, `unsorted`, `untagged`, \
             `trash`, `duplicates`, `tags`, `back`, `forward`, `folder:<id|name>`, `smart:<id|name>`).",
            json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Navigation target such as `all`, `trash`, `back`, `folder:42`, or `folder:Cosplay`."
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SEARCH,
            "Set or clear the live search query in Suzaku Desktop when running, or execute the \
             DSL search directly against the daemon database when Desktop is closed. Supports the \
             search DSL: `tag:<name>` / `#<name>`, `-tag:<name>` / `-#<name>`, `ext:<fmt>`, \
             `kind:video|image|gif`, `rating:>=N|>N|<=N|<N|=N|N`, `is:fav|unseen|untagged|unsorted`, \
             `folder:<name>`, `sort:newest|oldest|size|rating|name|random`; everything else is \
             free text. The result echoes how the query was interpreted under `parsed`.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query text with optional DSL operators (empty string clears search)."
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SET_FILTER,
            "Mutate live Suzaku Desktop filter criteria (tags, exclusions, rating, kinds, extensions, \
             color bucket, orientation, favourites, unseen, include_subfolders).",
            json!({
                "type": "object",
                "properties": {
                    "add_tags": { "type": "array", "items": { "type": "string" } },
                    "remove_tags": { "type": "array", "items": { "type": "string" } },
                    "exclude_tags": { "type": "array", "items": { "type": "string" } },
                    "min_rating": { "type": ["integer", "null"], "minimum": 0, "maximum": MAX_RATING },
                    "kinds": { "type": "array", "items": { "type": "string" } },
                    "extensions": { "type": "array", "items": { "type": "string" } },
                    "color": { "type": ["string", "null"] },
                    "orientation": { "type": ["string", "null"] },
                    "favourite_only": { "type": "boolean" },
                    "unseen_only": { "type": "boolean" },
                    "include_subfolders": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_CLEAR_FILTERS,
            "Clear every active filter, search query, tag, color, orientation, and rating in Suzaku Desktop.",
            no_argument_schema(),
        ),
        tool_definition(
            TOOL_SUZAKU_SET_SORT,
            "Change Suzaku Desktop gallery sort key (`created`, `modified`, `name`, `size`, `rating`, `random`) and direction (`asc`/`desc`).",
            json!({
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "enum": ["created", "modified", "name", "size", "rating", "random"]
                    },
                    "dir": {
                        "type": "string",
                        "enum": ["asc", "desc"]
                    }
                },
                "required": ["key"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SET_LAYOUT,
            "Adjust Suzaku Desktop gallery layout (`justified`, `grid`, `masonry`, `list`), column zoom, captions, and subfolder expansion.",
            json!({
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["justified", "grid", "masonry", "list"] },
                    "columns": { "type": "integer", "minimum": 2, "maximum": 12 },
                    "show_captions": { "type": "boolean" },
                    "subfolders_expanded": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SET_THEME,
            "Switch Suzaku Desktop between Dark and Light themes.",
            json!({
                "type": "object",
                "properties": {
                    "dark": { "type": "boolean" }
                },
                "required": ["dark"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SET_PANELS,
            "Show or hide docked Suzaku Desktop workspace panels (sidebar, inspector, assistant, filter bar).",
            json!({
                "type": "object",
                "properties": {
                    "sidebar": { "type": "boolean" },
                    "inspector": { "type": "boolean" },
                    "assistant": { "type": "boolean" },
                    "filter_bar": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SELECT_ITEMS,
            "Drive item selection in Suzaku Desktop (`single`, `add`, `all`, `clear`, `next`, `prev`).",
            json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["single", "add", "all", "clear", "next", "prev"]
                    },
                    "item_ids": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX }
                    }
                },
                "required": ["mode"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_VIEWER_CONTROL,
            "Control Suzaku Desktop's full-bleed Viewer (`open`, `close`, `fullscreen`, `loupe`, \
             `loupe_zoom`, `zoom`, `fit`, `rotate`, `flip`, `slideshow`, `compare`). `rotate` and `flip` \
             edit the open image non-destructively (saved with the item, undoable) and report an \
             error when nothing could be edited.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["open", "close", "fullscreen", "loupe", "loupe_zoom", "zoom", "fit", "rotate", "flip", "slideshow", "compare"]
                    },
                    "item_id": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                    "compare_item_id": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
                    "value": { "type": "number" }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_MUTATE_ITEMS,
            "Mutate metadata, tags, folder membership, or trash state on selected or specified \
             items. Forwards to live Suzaku Desktop when running, or applies directly to the \
             library database via an undoable ChangeSet when Desktop is closed (explicit \
             `item_ids` is required when Desktop is not running).",
            json!({
                "type": "object",
                "properties": {
                    "item_ids": { "type": "array", "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX } },
                    "rating": { "type": "integer", "minimum": 0, "maximum": MAX_RATING },
                    "favourite": { "type": "boolean" },
                    "seen": { "type": "boolean" },
                    "add_tags": { "type": "array", "items": { "type": "string" } },
                    "remove_tags": { "type": "array", "items": { "type": "string" } },
                    "rename": { "type": "string" },
                    "annotation": { "type": "string" },
                    "url": { "type": "string" },
                    "add_folder": { "type": "string" },
                    "trash": { "type": "boolean" },
                    "restore": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_AUTO_TAG,
            "Prepare a local WD3 tag review in Suzaku Desktop for selected or specified images. Saving requires review in the app.",
            json!({
                "type": "object",
                "properties": {
                    "item_ids": { "type": "array", "items": { "type": "integer", "minimum": 0, "maximum": u32::MAX } }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_SETTINGS,
            "Open Suzaku Desktop Settings modal to a tab (or read safe settings headlessly when \
             Desktop is closed) or update a safe persistent setting (`viewer_wheel_mode`, \
             `viewer_preload_radius`, `loupe_shape`, `viewer_loupe_zoom`, `subfolders_expanded`, \
             `sticky_multiselect`, `auto_tag_character_threshold`, `auto_tag_threshold`, `dark`).",
            json!({
                "type": "object",
                "properties": {
                    "open_tab": {
                        "type": "string",
                        "enum": ["general", "appearance", "viewer", "auto_tagging", "plugins", "mcp", "shortcuts"]
                    },
                    "key": { "type": "string" },
                    "value": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_PLUGINS,
            "List, enable, disable, or run a Suzaku Desktop plugin or plugin action.",
            json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["list", "enable", "disable", "run"] },
                    "plugin_id": { "type": "string" },
                    "action_id": { "type": "string" }
                },
                "required": ["op"],
                "additionalProperties": false
            }),
        ),
        tool_definition(
            TOOL_SUZAKU_RUN_ACTION,
            "Execute any raw tagged Suzaku Desktop `AppAction` JSON payload directly.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "object",
                        "description": "Tagged AppAction JSON object (must include `type`)."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        ),
    ];
    tools.extend(crate::mcp_library::tool_definitions());
    tools
}

/// Executes an MCP tool against daemon state (and the live Suzaku Desktop bridge for `suzaku_*` tools).
pub fn dispatch_mcp_tool_with_state(state: &DaemonState, call: &McpToolCall) -> McpToolResult {
    if call.name != TOOL_LIST_TOOLS {
        let policy = read_mcp_policy(state);
        if !policy.enabled {
            return tool_error(
                &call.name,
                "disabled",
                "MCP access is disabled in Suzaku Settings → MCP & Sync",
            );
        }
    }
    match call.name.as_str() {
        TOOL_LIST_TOOLS => list_tools_result(),
        TOOL_STATS | "phoenix_stats" => ok_or_error(run_stats(state, call)),
        TOOL_LIST_FOLDERS | "phoenix_list_folders" => ok_or_error(run_list_folders(state, call)),
        TOOL_LIST_TAGS | "phoenix_list_tags" => ok_or_error(run_list_tags(state, call)),
        TOOL_SEARCH | "phoenix_search" => ok_or_error(run_search(state, call)),
        TOOL_GET_ITEM | "phoenix_get_item" => ok_or_error(run_get_item(state, call)),
        TOOL_PROPOSE_CHANGE_SET | "phoenix_propose_change_set" => {
            ok_or_error(run_propose_change_set(call))
        }
        TOOL_APPLY_CHANGE_SET | "phoenix_apply_change_set" => {
            ok_or_error(run_apply_change_set(state, call))
        }
        TOOL_UNDO_CHANGE_SET | "phoenix_undo_change_set" => {
            ok_or_error(run_undo_change_set(state, call))
        }
        TOOL_LIST_COMMENTS => ok_or_error(run_list_comments(state, call)),
        TOOL_ADD_COMMENT | TOOL_UPDATE_COMMENT | TOOL_REMOVE_COMMENT => ok_or_error(
            require_full_control(state, &call.name).and_then(|()| run_write_comment(state, call)),
        ),
        TOOL_SUZAKU_GET_APP_STATE => ok_or_error(run_suzaku_get_app_state(state, call)),
        TOOL_SUZAKU_NAVIGATE => ok_or_error(run_desktop_tagged(state, call, "navigate")),
        TOOL_SUZAKU_SEARCH => ok_or_error(run_suzaku_search(state, call)),
        TOOL_SUZAKU_SET_FILTER => ok_or_error(run_desktop_tagged(state, call, "set_filter")),
        TOOL_SUZAKU_CLEAR_FILTERS => ok_or_error(run_desktop_action(
            state,
            TOOL_SUZAKU_CLEAR_FILTERS,
            json!({ "type": "clear_filters" }),
        )),
        TOOL_SUZAKU_SET_SORT => ok_or_error(run_desktop_tagged(state, call, "set_sort")),
        TOOL_SUZAKU_SET_LAYOUT => ok_or_error(run_desktop_tagged(state, call, "set_layout")),
        TOOL_SUZAKU_SET_THEME => ok_or_error(
            require_full_control(state, &call.name)
                .and_then(|()| run_desktop_tagged(state, call, "set_theme")),
        ),
        TOOL_SUZAKU_SET_PANELS => ok_or_error(run_desktop_tagged(state, call, "set_panels")),
        TOOL_SUZAKU_SELECT_ITEMS => ok_or_error(run_desktop_tagged(state, call, "select")),
        TOOL_SUZAKU_VIEWER_CONTROL => ok_or_error(run_desktop_viewer(state, call)),
        TOOL_SUZAKU_MUTATE_ITEMS => {
            ok_or_error(require_full_control(state, &call.name).and_then(|()| {
                if !crate::api::read_only_mode(state) {
                    crate::maintenance::maybe_create_pre_ai_backup(state);
                }
                run_suzaku_mutate_items(state, call)
            }))
        }
        TOOL_SUZAKU_AUTO_TAG => {
            ok_or_error(require_full_control(state, &call.name).and_then(|()| {
                if !crate::api::read_only_mode(state) {
                    crate::maintenance::maybe_create_pre_ai_backup(state);
                }
                run_desktop_tagged(state, call, "auto_tag")
            }))
        }
        TOOL_SUZAKU_SETTINGS => ok_or_error(run_desktop_settings(state, call)),
        TOOL_SUZAKU_PLUGINS => ok_or_error(
            require_full_control(state, &call.name).and_then(|()| run_desktop_plugins(state, call)),
        ),
        TOOL_SUZAKU_RUN_ACTION => ok_or_error(run_desktop_raw_action(state, call)),
        other => crate::mcp_library::dispatch(state, call).unwrap_or_else(|| {
            tool_error(other, "unsupported", format!("unknown MCP tool `{other}`"))
        }),
    }
}

/// Handles one standard MCP JSON-RPC 2.0 request/notification over Streamable HTTP or stdio.
///
/// Returns `None` for notifications (no `id` field), or `Some(response)` for requests.
pub fn handle_mcp_jsonrpc(state: &DaemonState, request: &Value) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications carry no `id` and expect no JSON-RPC reply.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(jsonrpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "suzaku-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "Suzaku & live desktop MCP server. Use `suzaku_*` tools to search, inspect, and update the library database or drive the live Suzaku Desktop UI."
            }),
        )),
        "ping" => Some(jsonrpc_ok(id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(id, json!({ "tools": list_mcp_tools() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_err(id, -32602, "missing string `params.name`"));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let res = dispatch_mcp_tool_with_state(
                state,
                &McpToolCall {
                    name: name.to_string(),
                    arguments,
                },
            );
            let compact =
                serde_json::to_string(&res.payload).unwrap_or_else(|_| res.payload.to_string());
            let compact_len = compact.len();
            // Keep small responses pretty-printed for human readability, while compacting large
            // payloads (without cloning) and omitting the duplicate `structuredContent` copy above
            // 256 KiB so huge folder/tag lists never blow up stdio MCP clients.
            const PRETTY_LIMIT_BYTES: usize = 16 * 1024;
            const STRUCTURED_DUPLICATE_LIMIT_BYTES: usize = 256 * 1024;
            let text = if compact_len <= PRETTY_LIMIT_BYTES {
                serde_json::to_string_pretty(&res.payload).unwrap_or(compact)
            } else {
                compact
            };
            let mut result_obj = json!({
                "content": [{ "type": "text", "text": text }],
                "isError": !res.ok
            });
            if compact_len <= STRUCTURED_DUPLICATE_LIMIT_BYTES {
                result_obj["structuredContent"] = res.payload;
            }
            Some(jsonrpc_ok(id, result_obj))
        }
        "resources/list" => Some(jsonrpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "suzaku://stats",
                        "name": "Library Statistics",
                        "description": "Item, folder, tag, byte, and index epoch totals",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "suzaku://folders",
                        "name": "Folder Tree",
                        "description": "Every folder with parent id, counts, and pinned status",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "suzaku://tags",
                        "name": "Tag Catalogue",
                        "description": "Every tag and tag-group membership",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "suzaku://desktop/state",
                        "name": "Live Desktop State",
                        "description": "Live Suzaku Desktop view, filters, selection, viewer, and plugins",
                        "mimeType": "application/json"
                    }
                ]
            }),
        )),
        "resources/read" => {
            let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                return Some(jsonrpc_err(id, -32602, "missing string `params.uri`"));
            };
            let tool_name = match uri {
                "suzaku://stats" => TOOL_STATS,
                "suzaku://folders" => TOOL_LIST_FOLDERS,
                "suzaku://tags" => TOOL_LIST_TAGS,
                "suzaku://desktop/state" => TOOL_SUZAKU_GET_APP_STATE,
                _ => {
                    return Some(jsonrpc_err(
                        id,
                        -32002,
                        &format!("unknown resource URI `{uri}`"),
                    ));
                }
            };
            let res = dispatch_mcp_tool_with_state(
                state,
                &McpToolCall {
                    name: tool_name.to_string(),
                    arguments: json!({}),
                },
            );
            let compact =
                serde_json::to_string(&res.payload).unwrap_or_else(|_| res.payload.to_string());
            let text = if compact.len() <= 16 * 1024 {
                serde_json::to_string_pretty(&res.payload).unwrap_or(compact)
            } else {
                compact
            };
            Some(jsonrpc_ok(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "application/json",
                        "text": text
                    }]
                }),
            ))
        }
        other => Some(jsonrpc_err(
            id,
            -32601,
            &format!("unsupported MCP method `{other}`"),
        )),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_err(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

/// Stateless dispatch kept for callers that only need the catalogue.
///
/// `list_tools` works without daemon state; any library tool returns a structured `unsupported`
/// error pointing at [`dispatch_mcp_tool_with_state`].
pub fn dispatch_mcp_tool(call: &McpToolCall) -> McpToolResult {
    if call.name == TOOL_LIST_TOOLS {
        return list_tools_result();
    }
    McpToolResult {
        ok: false,
        payload: json!({
            "error": "unsupported",
            "tool": call.name,
            "detail": "tool requires daemon state; use dispatch_mcp_tool_with_state",
        }),
    }
}

fn list_tools_result() -> McpToolResult {
    McpToolResult {
        ok: true,
        payload: json!({ "tools": list_mcp_tools() }),
    }
}

fn run_stats(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_no_arguments()?;

    // MCP always runs strictly locked (`session_id = None`), excluding locked folders/items/tags.
    let stats = state
        .stats_for_session(None)
        .map_err(|err| tool_error(TOOL_STATS, "storage", err.to_string()))?;
    Ok(json!({ "stats": serialize(TOOL_STATS, "library stats", &stats)? }))
}

fn run_list_folders(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["parent_id", "query", "offset", "limit"])?;
    let has_parent_filter = args.map.contains_key("parent_id");
    let parent_filter = if has_parent_filter {
        Some(args.optional_u32("parent_id")?.map(FolderId))
    } else {
        None
    };
    let query_filter = args
        .optional_string("query")?
        .map(|q| q.trim().to_ascii_lowercase())
        .filter(|q| !q.is_empty());
    let offset = args.optional_u32("offset")?;
    let limit = match args.optional_u32("limit")? {
        Some(0) => {
            return Err(field_error(
                TOOL_LIST_FOLDERS,
                "limit",
                "`limit` must be between 1 and 5000",
            ));
        }
        Some(n) if n > 5000 => {
            return Err(field_error(
                TOOL_LIST_FOLDERS,
                "limit",
                "`limit` must be between 1 and 5000",
            ));
        }
        other => other,
    };

    let mut folders = match rpc_request(state, TOOL_LIST_FOLDERS, RpcRequest::ListFolders)? {
        RpcResponse::Folders(folders) => folders,
        _ => return Err(unexpected_response(TOOL_LIST_FOLDERS, "folder list")),
    };
    let locked_set = {
        let db =
            crate::api::read_db(state).map_err(|err| comment_api_error(TOOL_LIST_FOLDERS, err))?;
        let locked_ids = state
            .locked_folder_ids_for(&db, None)
            .map_err(|err| tool_error(TOOL_LIST_FOLDERS, "storage", err.to_string()))?;
        crate::api::adjust_folders_for_locked_items(&db, &mut folders, None, &locked_ids)
            .map_err(|err| comment_api_error(TOOL_LIST_FOLDERS, err))?;
        locked_ids
            .into_iter()
            .collect::<std::collections::HashSet<_>>()
    };
    for folder in &mut folders {
        if locked_set.contains(&folder.id) {
            folder.item_count = 0;
            folder.unseen_count = 0;
            folder.cover_item_id = None;
        }
        // Never expose raw `eagle_extra_json` (which stores Eagle password verifiers) over MCP.
        folder.eagle_extra_json = None;
    }
    if let Some(parent_id) = parent_filter {
        folders.retain(|f| f.parent_id == parent_id);
    }
    if let Some(ref needle) = query_filter {
        folders.retain(|f| f.name.to_ascii_lowercase().contains(needle));
    }
    let total_count = folders.len();
    let sliced = if offset.is_some() || limit.is_some() {
        let start = usize::try_from(offset.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(folders.len());
        let end = match limit {
            Some(lim) => start
                .saturating_add(usize::try_from(lim).unwrap_or(usize::MAX))
                .min(folders.len()),
            None => folders.len(),
        };
        folders[start..end].to_vec()
    } else {
        folders
    };
    let count = sliced.len();
    let mut payload = json!({
        "folders": serialize(TOOL_LIST_FOLDERS, "folder list", &sliced)?,
        "count": count,
    });
    if has_parent_filter || query_filter.is_some() || offset.is_some() || limit.is_some() {
        payload["total_count"] = json!(total_count);
    }
    Ok(payload)
}

fn run_list_tags(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["query", "offset", "limit"])?;
    let query_filter = args
        .optional_string("query")?
        .map(|q| q.trim().to_ascii_lowercase())
        .filter(|q| !q.is_empty());
    let offset = args.optional_u32("offset")?;
    let limit = match args.optional_u32("limit")? {
        Some(0) => {
            return Err(field_error(
                TOOL_LIST_TAGS,
                "limit",
                "`limit` must be between 1 and 5000",
            ));
        }
        Some(n) if n > 5000 => {
            return Err(field_error(
                TOOL_LIST_TAGS,
                "limit",
                "`limit` must be between 1 and 5000",
            ));
        }
        other => other,
    };

    let mut tags = {
        let db =
            crate::api::read_db(state).map_err(|err| comment_api_error(TOOL_LIST_TAGS, err))?;
        let locked_ids = state
            .locked_folder_ids_for(&db, None)
            .map_err(|err| tool_error(TOOL_LIST_TAGS, "storage", err.to_string()))?;
        crate::api::visible_tags(&db, &locked_ids)
            .map_err(|err| comment_api_error(TOOL_LIST_TAGS, err))?
    };
    if let Some(ref needle) = query_filter {
        tags.retain(|t| t.name.to_ascii_lowercase().contains(needle));
    }
    let total_count = tags.len();
    let sliced = if offset.is_some() || limit.is_some() {
        let start = usize::try_from(offset.unwrap_or(0))
            .unwrap_or(usize::MAX)
            .min(tags.len());
        let end = match limit {
            Some(lim) => start
                .saturating_add(usize::try_from(lim).unwrap_or(usize::MAX))
                .min(tags.len()),
            None => tags.len(),
        };
        tags[start..end].to_vec()
    } else {
        tags
    };
    let count = sliced.len();
    let mut payload = json!({
        "tags": serialize(TOOL_LIST_TAGS, "tag list", &sliced)?,
        "count": count,
    });
    if query_filter.is_some() || offset.is_some() || limit.is_some() {
        payload["total_count"] = json!(total_count);
    }
    Ok(payload)
}

fn run_search(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let parsed = parse_search_args(TOOL_SEARCH, &call.arguments)?;
    if parsed.needs_extended_sql() {
        return run_extended_search(state, TOOL_SEARCH, parsed);
    }

    let query = parsed.to_index_query();
    let offset = parsed.offset;
    let limit = parsed.limit;
    let handle = match rpc_request(state, TOOL_SEARCH, RpcRequest::OpenQuery { query })? {
        RpcResponse::QueryOpened { handle, .. } => handle,
        _ => return Err(unexpected_response(TOOL_SEARCH, "opened query")),
    };

    let window = rpc_request(
        state,
        TOOL_SEARCH,
        RpcRequest::FetchWindow(WindowRequest {
            handle,
            offset,
            limit,
        }),
    );
    // Read-only tools must not leak the bounded snapshot cache: close the temporary handle on
    // both the success and the error path, then surface the fetch result.
    state.handle_rpc(RpcRequest::CloseQuery { handle });

    let window = match window? {
        RpcResponse::Window(window) => window,
        _ => return Err(unexpected_response(TOOL_SEARCH, "query window")),
    };
    Ok(json!({
        "items": serialize(TOOL_SEARCH, "search window", &window.items)?,
        "total_count": window.total_count,
        "epoch": window.epoch,
        "offset": window.offset,
        "limit": limit,
    }))
}

fn run_get_item(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["item_id"])?;
    let item_id = args.required_u32("item_id")?;
    let (ocr_text, ocr_engine, exif) = {
        let db = crate::api::read_db(state).map_err(|err| comment_api_error(TOOL_GET_ITEM, err))?;
        crate::api::ensure_item_visible_or_not_found(
            state,
            &db,
            None,
            ItemId(item_id),
            &item_id.to_string(),
        )
        .map_err(|err| {
            if err.status == axum::http::StatusCode::NOT_FOUND {
                tool_error(
                    TOOL_GET_ITEM,
                    "not_found",
                    format!("not found: item {item_id}"),
                )
            } else {
                comment_api_error(TOOL_GET_ITEM, err)
            }
        })?;
        let ocr = phoenix_db::ocr::get_item_ocr(db.conn(), ItemId(item_id))
            .map_err(|err| tool_error(TOOL_GET_ITEM, "storage", err.to_string()))?;
        let (ocr_text, ocr_engine) = match ocr {
            Some(row) if row.has_text && !row.ocr_text.trim().is_empty() => {
                let engine = (!row.engine.is_empty()).then_some(row.engine);
                (Some(row.ocr_text), engine)
            }
            _ => (None, None),
        };
        let exif = crate::api::load_item_exif_for_info(state, &db, ItemId(item_id))
            .map_err(|err| comment_api_error(TOOL_GET_ITEM, err))?;
        (ocr_text, ocr_engine, exif)
    };

    let item = match rpc_request(
        state,
        TOOL_GET_ITEM,
        RpcRequest::GetItem {
            id: ItemId(item_id),
        },
    )? {
        RpcResponse::Item(item) => item,
        _ => return Err(unexpected_response(TOOL_GET_ITEM, "single item")),
    };
    let mut payload = json!({ "item": serialize(TOOL_GET_ITEM, "item", &item)? });
    if let Some(text) = ocr_text {
        payload["ocr_text"] = json!(text);
    }
    if let Some(engine) = ocr_engine {
        payload["ocr_engine"] = json!(engine);
    }
    if let Some(exif_val) = exif {
        payload["exif"] = exif_val;
    }
    Ok(payload)
}

fn run_propose_change_set(call: &McpToolCall) -> ToolOutcome {
    // Deliberately state-free: a proposal is data for the caller to review without mutating the DB.
    let change_set = proposal_from_call(&call.name, &call.arguments)?;
    let summary = summarize_change_set(&change_set);
    Ok(json!({
        "state": serialize(TOOL_PROPOSE_CHANGE_SET, "change set state", &change_set.state)?,
        "applied": false,
        "change_set": serialize(TOOL_PROPOSE_CHANGE_SET, "change set", &change_set)?,
        "summary": serialize(TOOL_PROPOSE_CHANGE_SET, "change set summary", &summary)?,
    }))
}

fn run_apply_change_set(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let policy = read_mcp_policy(state);
    if !policy.full_control {
        return Err(tool_error(
            TOOL_APPLY_CHANGE_SET,
            "forbidden",
            "Direct MCP writes require `Full Control` in Suzaku Settings → MCP & Sync; use `suzaku_propose_change_set` instead.",
        ));
    }
    crate::api::require_writable(state)
        .map_err(|err| comment_api_error(TOOL_APPLY_CHANGE_SET, err))?;
    let mut change_set = proposal_from_call(&call.name, &call.arguments)?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if change_set.id.0 == 0 {
        change_set.id = allocate_mcp_change_set_id(now_ms);
    }
    if change_set.created_at_ms == 0 {
        change_set.created_at_ms = now_ms;
    }
    let summary = summarize_change_set(&change_set);
    crate::maintenance::maybe_create_pre_ai_backup(state);
    let applied = match state.apply_change_set_guarded(change_set, |db, ops| {
        state.ensure_change_ops_unlocked(db, None, ops)
    }) {
        Ok(Some(RpcResponse::ChangeSetApplied {
            id,
            epoch,
            applied_ops,
        })) => json!({
            "applied": true,
            "change_set_id": id.0,
            "epoch": epoch,
            "applied_ops": applied_ops,
            "summary": serialize(TOOL_APPLY_CHANGE_SET, "change set summary", &summary)?,
        }),
        Ok(_) => {
            return Err(unexpected_response(
                TOOL_APPLY_CHANGE_SET,
                "change set applied",
            ));
        }
        Err(phoenix_core::PhoenixError::Unauthorized(detail)) => {
            return Err(tool_error(TOOL_APPLY_CHANGE_SET, "forbidden", detail));
        }
        Err(phoenix_core::PhoenixError::ReadOnly(detail)) => {
            return Err(tool_error(TOOL_APPLY_CHANGE_SET, "read_only", detail));
        }
        Err(phoenix_core::PhoenixError::NotFound(detail)) => {
            return Err(tool_error(TOOL_APPLY_CHANGE_SET, "not_found", detail));
        }
        Err(phoenix_core::PhoenixError::InvalidInput(detail)) => {
            return Err(tool_error(TOOL_APPLY_CHANGE_SET, "invalid_input", detail));
        }
        Err(err) => {
            return Err(tool_error(
                TOOL_APPLY_CHANGE_SET,
                "storage",
                err.to_string(),
            ));
        }
    };
    Ok(applied)
}

fn run_undo_change_set(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let policy = read_mcp_policy(state);
    if !policy.full_control {
        return Err(tool_error(
            TOOL_UNDO_CHANGE_SET,
            "forbidden",
            "Direct MCP undo requires `Full Control` in Suzaku Settings → MCP & Sync.",
        ));
    }
    crate::api::require_writable(state)
        .map_err(|err| comment_api_error(TOOL_UNDO_CHANGE_SET, err))?;
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["change_set_id"])?;
    let id = args.optional_u64("change_set_id")?.ok_or_else(|| {
        field_error(
            TOOL_UNDO_CHANGE_SET,
            "change_set_id",
            "`change_set_id` is required",
        )
    })?;
    if id == 0 {
        return Err(field_error(
            TOOL_UNDO_CHANGE_SET,
            "change_set_id",
            "`change_set_id` must be >= 1",
        ));
    }
    crate::maintenance::maybe_create_pre_ai_backup(state);
    match state.undo_change_set_for_session(ChangeSetId(id), None, None) {
        Ok(RpcResponse::ChangeSetUndone {
            id,
            epoch,
            undone_ops,
        }) => Ok(json!({
            "undone": true,
            "change_set_id": id.0,
            "epoch": epoch,
            "undone_ops": undone_ops,
        })),
        Ok(_) => Err(unexpected_response(
            TOOL_UNDO_CHANGE_SET,
            "change set undone",
        )),
        Err(phoenix_core::PhoenixError::Unauthorized(detail)) => {
            Err(tool_error(TOOL_UNDO_CHANGE_SET, "forbidden", detail))
        }
        Err(phoenix_core::PhoenixError::ReadOnly(detail)) => {
            Err(tool_error(TOOL_UNDO_CHANGE_SET, "read_only", detail))
        }
        Err(phoenix_core::PhoenixError::NotFound(detail)) => {
            Err(tool_error(TOOL_UNDO_CHANGE_SET, "not_found", detail))
        }
        Err(phoenix_core::PhoenixError::InvalidInput(detail)) => Err(tool_error(
            TOOL_UNDO_CHANGE_SET,
            "invalid_arguments",
            detail,
        )),
        Err(err) => Err(tool_error(TOOL_UNDO_CHANGE_SET, "storage", err.to_string())),
    }
}

fn comment_schema(required: &[&str], with_id: bool) -> Value {
    let mut properties = json!({
        "item_id": { "type": "integer", "minimum": 0, "maximum": u32::MAX },
        "annotation": { "type": "string", "description": "The comment text." },
        "kind": { "type": "string", "enum": ["item", "region", "time"] },
        "x": { "type": "number", "minimum": 0 },
        "y": { "type": "number", "minimum": 0 },
        "width": { "type": "number", "exclusiveMinimum": 0 },
        "height": { "type": "number", "exclusiveMinimum": 0 },
        "seconds": { "type": "number", "minimum": 0 }
    });
    if with_id {
        properties["comment_id"] = json!({ "type": "string" });
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

const COMMENT_ARGUMENTS: [&str; 9] = [
    "item_id",
    "comment_id",
    "annotation",
    "kind",
    "x",
    "y",
    "width",
    "height",
    "seconds",
];

/// Actor stamped on comment change sets written over MCP.
const MCP_COMMENT_ACTOR: &str = "mcp";

fn comment_api_error(tool: &str, error: crate::api::ApiError) -> McpToolResult {
    tool_error(tool, crate::comment_api::error_code(&error), error.message)
}

fn run_list_comments(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["item_id"])?;
    let item_id = args.required_u32("item_id")?;
    let mut listed = crate::comment_api::list_for_session(state, ItemId(item_id), None)
        .map_err(|error| comment_api_error(TOOL_LIST_COMMENTS, error))?;
    let count = listed["comments"].as_array().map_or(0, Vec::len);
    listed["count"] = json!(count);
    Ok(listed)
}

fn run_write_comment(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let tool = call.name.as_str();
    let mut args = ToolArgs::parse(tool, &call.arguments)?;
    let allowed = if tool == TOOL_REMOVE_COMMENT {
        &COMMENT_ARGUMENTS[..2]
    } else {
        &COMMENT_ARGUMENTS[..]
    };
    args.ensure_only(allowed)?;
    if tool == TOOL_ADD_COMMENT && args.map.contains_key("comment_id") {
        return Err(field_error(
            tool,
            "comment_id",
            "unknown argument `comment_id`: a new comment gets a fresh id",
        ));
    }
    let item_id = ItemId(args.required_u32("item_id")?);
    crate::api::require_writable(state).map_err(|err| comment_api_error(tool, err))?;
    crate::maintenance::maybe_create_pre_ai_backup(state);
    // The comment layer reads Eagle's field names.
    let mut body = std::mem::take(&mut args.map);
    if let Some(id) = body.remove("comment_id") {
        body.insert("commentId".into(), id);
    }
    let outcome = match tool {
        TOOL_ADD_COMMENT => {
            crate::comment_api::add_for_session(state, MCP_COMMENT_ACTOR, item_id, &body, None)
        }
        TOOL_UPDATE_COMMENT => {
            crate::comment_api::update_for_session(state, MCP_COMMENT_ACTOR, item_id, &body, None)
        }
        _ => crate::comment_api::remove_for_session(state, MCP_COMMENT_ACTOR, item_id, &body, None),
    };
    let mut payload = outcome.map_err(|error| comment_api_error(tool, error))?;
    // MCP payloads use snake_case for the undo handle, as `suzaku_apply_change_set` does.
    if let Some(id) = payload
        .as_object_mut()
        .and_then(|map| map.remove("changeSetId"))
    {
        payload["change_set_id"] = id;
    }
    Ok(payload)
}

enum FolderLookup {
    Found(FolderId),
    NotFound,
    Ambiguous(Vec<FolderId>),
}

/// Deterministic folder lookup by numeric/Eagle ID, exact case-insensitive name, or substring
/// (`ORDER BY id ASC`). Callers can decide whether ambiguous matches fail closed (lock checks) or
/// return an `invalid_input` error (headless mutation).
fn resolve_folder_ref(
    db: &phoenix_db::PhoenixDb,
    tool: &str,
    raw: &str,
) -> Result<FolderLookup, McpToolResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(FolderLookup::NotFound);
    }
    if let Some(id) =
        crate::api::resolve_folder_id(db, trimmed).map_err(|err| comment_api_error(tool, err))?
    {
        return Ok(FolderLookup::Found(FolderId(id)));
    }
    let needle = trimmed.to_ascii_lowercase();
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT id, name FROM folders ORDER BY id ASC")
        .map_err(|e| tool_error(tool, "storage", format!("scan folders: {e}")))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| tool_error(tool, "storage", format!("query folders: {e}")))?;
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    for row in rows {
        let (id, name) =
            row.map_err(|e| tool_error(tool, "storage", format!("read folder: {e}")))?;
        let lower = name.to_ascii_lowercase();
        if lower == needle {
            exact.push(FolderId(id));
        } else if lower.contains(&needle) {
            partial.push(FolderId(id));
        }
    }
    if exact.len() == 1 {
        Ok(FolderLookup::Found(exact[0]))
    } else if exact.len() > 1 {
        Ok(FolderLookup::Ambiguous(exact))
    } else if partial.len() == 1 {
        Ok(FolderLookup::Found(partial[0]))
    } else if partial.len() > 1 {
        Ok(FolderLookup::Ambiguous(partial))
    } else {
        Ok(FolderLookup::NotFound)
    }
}

fn folder_lookup_hits_locked(
    lookup: &FolderLookup,
    locked_folders: &std::collections::HashSet<FolderId>,
) -> bool {
    match lookup {
        FolderLookup::Found(fid) => locked_folders.contains(fid),
        FolderLookup::Ambiguous(ids) => ids.iter().any(|fid| locked_folders.contains(fid)),
        FolderLookup::NotFound => false,
    }
}

/// Defense-in-depth MCP-strict folder-lock check before forwarding a desktop bridge action:
/// rejects explicit locked item IDs and protected folder targets at the daemon boundary in
/// addition to Suzaku Desktop's own `app_control` enforcement.
fn enforce_mcp_desktop_action_locks(
    state: &DaemonState,
    tool: &str,
    action: &Value,
) -> Result<(), McpToolResult> {
    let Some(obj) = action.as_object() else {
        return Ok(());
    };
    let db = crate::api::read_db(state).map_err(|err| comment_api_error(tool, err))?;
    let locked_folders = state
        .locked_folder_set_for(&db, None)
        .map_err(|err| tool_error(tool, "storage", err.to_string()))?;
    if locked_folders.is_empty() {
        return Ok(());
    }

    let mut check_items: Vec<ItemId> = Vec::new();
    let collect_u32 = |val: &Value, out: &mut Vec<ItemId>| {
        if let Some(id) = val.as_u64().and_then(|n| u32::try_from(n).ok()) {
            out.push(ItemId(id));
        }
    };
    if let Some(arr) = obj.get("item_ids").and_then(Value::as_array) {
        for v in arr {
            collect_u32(v, &mut check_items);
        }
    }
    if let Some(v) = obj.get("item_id") {
        collect_u32(v, &mut check_items);
    }
    if let Some(v) = obj.get("compare_item_id") {
        collect_u32(v, &mut check_items);
    }
    if !check_items.is_empty() {
        crate::api::ensure_items_unlocked(state, &db, None, &check_items)
            .map_err(|err| comment_api_error(tool, err))?;
    }

    let action_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if action_type == "mutate_items"
        && let Some(folder_str) = obj.get("add_folder").and_then(Value::as_str)
        && folder_lookup_hits_locked(&resolve_folder_ref(&db, tool, folder_str)?, &locked_folders)
    {
        return Err(tool_error(
            tool,
            "forbidden",
            crate::api::FORBID_LOCKED_FOLDER,
        ));
    }
    if action_type == "navigate"
        && let Some(target) = obj.get("target").and_then(Value::as_str)
    {
        let t = target.trim();
        let lower = t.to_ascii_lowercase();
        let is_builtin = matches!(
            lower.as_str(),
            "all"
                | "all_items"
                | "all items"
                | "root"
                | "home"
                | "recent"
                | "unsorted"
                | "untagged"
                | "trash"
                | "duplicates"
                | "tags"
                | "all_tags"
                | "back"
                | "forward"
        ) || lower.starts_with("smart:");
        if !is_builtin {
            let folder_query = t
                .strip_prefix("folder:")
                .or_else(|| t.strip_prefix("FOLDER:"))
                .unwrap_or(t);
            if folder_lookup_hits_locked(
                &resolve_folder_ref(&db, tool, folder_query)?,
                &locked_folders,
            ) {
                return Err(tool_error(
                    tool,
                    "forbidden",
                    crate::api::FORBID_LOCKED_FOLDER,
                ));
            }
        }
    }
    Ok(())
}

enum DesktopActionError {
    NotConnected(McpToolResult),
    Failed(McpToolResult),
}

impl DesktopActionError {
    fn into_tool_error(self) -> McpToolResult {
        match self {
            Self::NotConnected(err) | Self::Failed(err) => err,
        }
    }
}

fn run_desktop_action_typed(
    state: &DaemonState,
    tool: &str,
    action: Value,
) -> Result<Value, DesktopActionError> {
    enforce_mcp_desktop_action_locks(state, tool, &action).map_err(DesktopActionError::Failed)?;
    match state
        .desktop_bridge
        .enqueue_and_wait_typed(action, DESKTOP_BRIDGE_TIMEOUT)
    {
        Ok(result) => Ok(result),
        Err(crate::state::DesktopBridgeError::NotConnected(detail)) => Err(
            DesktopActionError::NotConnected(tool_error(tool, "desktop_unavailable", detail)),
        ),
        Err(crate::state::DesktopBridgeError::Failed(detail)) => Err(DesktopActionError::Failed(
            tool_error(tool, "desktop_unavailable", detail),
        )),
    }
}

fn run_desktop_action(state: &DaemonState, tool: &str, action: Value) -> ToolOutcome {
    run_desktop_action_typed(state, tool, action).map_err(DesktopActionError::into_tool_error)
}

fn run_desktop_tagged(state: &DaemonState, call: &McpToolCall, action_type: &str) -> ToolOutcome {
    let mut obj = match &call.arguments {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        _ => {
            return Err(tool_error(
                &call.name,
                "invalid_arguments",
                "tool arguments must be a JSON object",
            ));
        }
    };
    obj.insert("type".to_string(), Value::String(action_type.to_string()));
    run_desktop_action(state, &call.name, Value::Object(obj))
}

/// `suzaku_get_app_state`: returns live Suzaku Desktop state when Desktop is connected, or a
/// daemon-backed headless library & policy summary when Desktop is closed.
fn run_suzaku_get_app_state(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_no_arguments()?;
    match run_desktop_action_typed(
        state,
        TOOL_SUZAKU_GET_APP_STATE,
        json!({ "type": "get_app_state" }),
    ) {
        Ok(result) => return Ok(result),
        Err(DesktopActionError::NotConnected(_)) => {}
        Err(DesktopActionError::Failed(err)) => return Err(err),
    }
    let stats = state
        .stats_for_session(None)
        .map_err(|err| tool_error(TOOL_SUZAKU_GET_APP_STATE, "storage", err.to_string()))?;
    let policy = read_mcp_policy(state);
    Ok(json!({
        "ok": true,
        "desktop_connected": false,
        "mode": "daemon",
        "daemon_version": env!("CARGO_PKG_VERSION"),
        "read_only_mode": crate::api::read_only_mode(state),
        "mcp_policy": {
            "enabled": policy.enabled,
            "full_control": policy.full_control,
        },
        "stats": serialize(TOOL_SUZAKU_GET_APP_STATE, "library stats", &stats)?,
        "message": "Suzaku Desktop is not running; suzakud is serving the library headlessly."
    }))
}

/// `suzaku_search`: interprets the query with the shared DSL parser (the same lenient parse
/// Suzaku Desktop applies to its search box). Forwards to the live Suzaku Desktop UI when
/// connected, and executes directly against `suzakud`'s SQLite library when Desktop is closed.
fn run_suzaku_search(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["query"])?;
    let query = args.required_string("query")?;
    let dsl = ParsedQuery::parse_lenient(&query);
    let parsed = parsed_query_json(&dsl);
    match run_desktop_action_typed(
        state,
        TOOL_SUZAKU_SEARCH,
        json!({ "type": "set_search", "query": query }),
    ) {
        Ok(result) => {
            return Ok(match result {
                Value::Object(mut map) => {
                    map.insert("parsed".to_string(), parsed);
                    Value::Object(map)
                }
                other => json!({ "result": other, "parsed": parsed }),
            });
        }
        Err(DesktopActionError::NotConnected(_)) => {}
        Err(DesktopActionError::Failed(err)) => return Err(err),
    }
    let trimmed = query.trim();
    let search_args = ParsedSearchArgs {
        text_query: None,
        dsl: (!trimmed.is_empty()).then_some(dsl),
        folder_id: None,
        include_subfolders: false,
        tags: Vec::new(),
        exclude_tags: Vec::new(),
        exact_tags: Vec::new(),
        exact_exclude_tags: Vec::new(),
        untagged_only: false,
        unsorted_only: false,
        kinds: Vec::new(),
        extensions: Vec::new(),
        min_rating: None,
        max_rating: None,
        shape: None,
        panoramic: false,
        after_ms: None,
        before_ms: None,
        has_gps: None,
        gps_bbox: None,
        favourite_only: false,
        unseen_only: false,
        include_trashed: false,
        explicit_sort: None,
        sort_key: SortKey::CreatedAt,
        sort_dir: SortDir::Desc,
        offset: 0,
        limit: DEFAULT_SEARCH_LIMIT,
    };
    let mut window = run_extended_search(state, TOOL_SUZAKU_SEARCH, search_args)?;
    if let Value::Object(ref mut map) = window {
        map.insert("ok".to_string(), json!(true));
        map.insert("desktop_connected".to_string(), json!(false));
        map.insert("mode".to_string(), json!("daemon"));
        map.insert("query".to_string(), json!(query));
        map.insert("parsed".to_string(), parsed);
    }
    Ok(window)
}

/// `suzaku_mutate_items`: forwards to Suzaku Desktop when connected so live UI state updates
/// immediately; when Desktop is closed, executes directly against `suzakud` via an atomic
/// reversible `ChangeSet` (requiring explicit `item_ids` and enforcing Direct Control,
/// Read-Only Mode, and locked-folder guards).
fn run_suzaku_mutate_items(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    if state.desktop_bridge.is_desktop_connected() {
        let mut obj = match &call.arguments {
            Value::Object(map) => map.clone(),
            Value::Null => Map::new(),
            _ => {
                return Err(tool_error(
                    &call.name,
                    "invalid_arguments",
                    "tool arguments must be a JSON object",
                ));
            }
        };
        obj.insert(
            "type".to_string(),
            Value::String("mutate_items".to_string()),
        );
        match run_desktop_action_typed(state, &call.name, Value::Object(obj)) {
            Ok(result) => return Ok(result),
            Err(DesktopActionError::NotConnected(_)) => {}
            Err(DesktopActionError::Failed(err)) => return Err(err),
        }
    }
    crate::api::require_writable(state)
        .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;

    let mut args = ToolArgs::parse(TOOL_SUZAKU_MUTATE_ITEMS, &call.arguments)?;
    args.ensure_only(&[
        "item_ids",
        "rating",
        "favourite",
        "seen",
        "add_tags",
        "remove_tags",
        "rename",
        "annotation",
        "url",
        "add_folder",
        "trash",
        "restore",
    ])?;

    let raw_ids = args.optional_u32_array("item_ids")?.unwrap_or_default();
    if raw_ids.is_empty() {
        return Err(field_error(
            TOOL_SUZAKU_MUTATE_ITEMS,
            "item_ids",
            "`item_ids` is required when Suzaku Desktop is not running",
        ));
    }
    let mut item_ids: Vec<ItemId> = Vec::with_capacity(raw_ids.len());
    for id in raw_ids {
        let item_id = ItemId(id);
        if !item_ids.contains(&item_id) {
            item_ids.push(item_id);
        }
    }

    let rating = match args.optional_u32("rating")? {
        Some(r) if r > u32::from(MAX_RATING) => {
            return Err(field_error(
                TOOL_SUZAKU_MUTATE_ITEMS,
                "rating",
                format!("`rating` must be between 0 and {MAX_RATING}"),
            ));
        }
        r => r.map(|v| v as u8),
    };
    let favourite = args.optional_bool("favourite")?;
    let seen = args.optional_bool("seen")?;
    let raw_add_tags = args.optional_string_array("add_tags")?.unwrap_or_default();
    let raw_remove_tags = args
        .optional_string_array("remove_tags")?
        .unwrap_or_default();
    let rename = match args.optional_string("rename")? {
        Some(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(field_error(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "rename",
                    "`rename` must not be empty",
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let annotation = args.optional_string("annotation")?;
    let url = args.optional_string("url")?;
    let add_folder = args.optional_string("add_folder")?;
    let trash = args.optional_bool("trash")?;
    let restore = args.optional_bool("restore")?;

    if trash == Some(true) && restore == Some(true) {
        return Err(tool_error(
            TOOL_SUZAKU_MUTATE_ITEMS,
            "invalid_input",
            "`trash: true` and `restore: true` cannot be combined in the same call",
        ));
    }

    // Deduplicate tag names case-insensitively and reject add/remove overlap before any DB write.
    let mut add_tags: Vec<String> = Vec::new();
    let mut add_tags_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in raw_add_tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if add_tags_lower.insert(lower) {
            add_tags.push(trimmed.to_string());
        }
    }
    let mut remove_tags: Vec<String> = Vec::new();
    let mut remove_tags_lower: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in raw_remove_tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if add_tags_lower.contains(&lower) {
            return Err(tool_error(
                TOOL_SUZAKU_MUTATE_ITEMS,
                "invalid_input",
                format!("tag `{trimmed}` cannot appear in both `add_tags` and `remove_tags`"),
            ));
        }
        if remove_tags_lower.insert(lower) {
            remove_tags.push(trimmed.to_string());
        }
    }

    // Validate locks, item existence, folder resolution, and existing remove_tags BEFORE creating
    // any tags or writing to SQLite so invalid calls leave zero partial state or orphan tags.
    let (resolved_folder_id, remove_tag_ids) = {
        let db = crate::api::read_db(state)
            .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        let locked_folders = state
            .locked_folder_set_for(&db, None)
            .map_err(|err| tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "storage", err.to_string()))?;
        if !locked_folders.is_empty() {
            crate::api::ensure_items_unlocked(state, &db, None, &item_ids)
                .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        }
        for &item_id in &item_ids {
            let exists: bool = db
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)",
                    [i64::from(item_id.0)],
                    |row| row.get(0),
                )
                .map_err(|e| tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "storage", e.to_string()))?;
            if !exists {
                return Err(tool_error(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "not_found",
                    format!("item {} not found", item_id.0),
                ));
            }
        }
        let resolved_folder = if let Some(ref folder_str) = add_folder {
            let trimmed = folder_str.trim();
            if trimmed.is_empty() {
                None
            } else {
                let lookup = resolve_folder_ref(&db, TOOL_SUZAKU_MUTATE_ITEMS, trimmed)?;
                if folder_lookup_hits_locked(&lookup, &locked_folders) {
                    return Err(tool_error(
                        TOOL_SUZAKU_MUTATE_ITEMS,
                        "forbidden",
                        crate::api::FORBID_LOCKED_FOLDER,
                    ));
                }
                match lookup {
                    FolderLookup::Found(fid) => Some(fid),
                    FolderLookup::NotFound => {
                        return Err(tool_error(
                            TOOL_SUZAKU_MUTATE_ITEMS,
                            "not_found",
                            format!("folder not found: `{trimmed}`"),
                        ));
                    }
                    FolderLookup::Ambiguous(_) => {
                        return Err(field_error(
                            TOOL_SUZAKU_MUTATE_ITEMS,
                            "add_folder",
                            format!(
                                "folder `{trimmed}` matches multiple folders; pass a numeric folder id or unique name"
                            ),
                        ));
                    }
                }
            }
        } else {
            None
        };
        let mut remove_ids = Vec::new();
        if !remove_tags.is_empty() {
            let locked_ids: Vec<FolderId> = locked_folders.iter().copied().collect();
            let visible = crate::api::visible_tags(&db, &locked_ids)
                .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
            for raw in &remove_tags {
                if let Some(tag) = visible.iter().find(|t| t.name.eq_ignore_ascii_case(raw))
                    && !remove_ids.contains(&tag.id)
                {
                    remove_ids.push(tag.id);
                }
            }
        }
        (resolved_folder, remove_ids)
    };

    // Create all `add_tags` in a single atomic transaction so a conflict on any hidden vault tag
    // rolls back the whole batch instead of leaving orphan tags behind.
    let mut add_tag_ids: Vec<TagId> = Vec::new();
    if !add_tags.is_empty() {
        let entries: Vec<Value> = add_tags
            .iter()
            .map(|name| json!({ "name": name }))
            .collect();
        let created =
            crate::tag_api::create_tags_impl(state, &json!({ "tags": entries }), None, true)
                .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        if let Some(arr) = created["tags"].as_array() {
            for entry in arr {
                if let Some(id) = entry["id"].as_u64().and_then(|v| u32::try_from(v).ok()) {
                    let tid = TagId(id);
                    if !add_tag_ids.contains(&tid) {
                        add_tag_ids.push(tid);
                    }
                }
            }
        }
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut ops: Vec<ChangeOp> = Vec::new();
    for &item_id in &item_ids {
        if let Some(r) = rating {
            ops.push(ChangeOp::SetRating { item_id, rating: r });
        }
        if let Some(fav) = favourite {
            ops.push(ChangeOp::SetFavourite {
                item_id,
                favourite: fav,
            });
        }
        if let Some(s) = seen {
            ops.push(ChangeOp::SetSeen { item_id, seen: s });
        }
        for &tag_id in &add_tag_ids {
            ops.push(ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested: false,
                provenance: phoenix_core::Provenance {
                    source: "mcp".to_string(),
                    updated_at_ms: now_ms,
                    confidence_bps: None,
                },
            });
        }
        for &tag_id in &remove_tag_ids {
            ops.push(ChangeOp::RemoveTag { item_id, tag_id });
        }
        if let Some(folder_id) = resolved_folder_id {
            ops.push(ChangeOp::AddToFolder { item_id, folder_id });
        }
        if trash == Some(true) {
            ops.push(ChangeOp::MoveToTrash { item_id });
        }
        if restore == Some(true) {
            ops.push(ChangeOp::RestoreFromTrash { item_id });
        }
    }
    if let Some(first) = item_ids.first().copied() {
        if let Some(new_name) = rename {
            ops.push(ChangeOp::RenameItem {
                item_id: first,
                name: new_name,
            });
        }
        if let Some(note) = annotation {
            let trimmed = note.trim();
            ops.push(ChangeOp::SetAnnotation {
                item_id: first,
                annotation: (!trimmed.is_empty()).then(|| trimmed.to_string()),
            });
        }
    }

    // Apply the reversible ChangeSet FIRST (validated before any write), then apply any `url`
    // update so a rejected ChangeSet never leaves a partial `url` mutation committed.
    let change_set_result = if !ops.is_empty() {
        let change_set = ChangeSet {
            id: allocate_mcp_change_set_id(now_ms),
            summary: format!("MCP mutate {} item(s)", item_ids.len()),
            actor: "mcp".to_string(),
            created_at_ms: now_ms,
            state: ChangeSetState::Proposed,
            ops,
        };
        validate_change_set(&change_set).map_err(|error| {
            tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "invalid_input", error.to_string())
        })?;
        match state.apply_change_set_guarded(change_set, |db, ops| {
            state.ensure_change_ops_unlocked(db, None, ops)
        }) {
            Ok(Some(RpcResponse::ChangeSetApplied {
                id,
                epoch,
                applied_ops,
            })) => Some((id, epoch, applied_ops)),
            Ok(_) => {
                return Err(unexpected_response(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "change set applied",
                ));
            }
            Err(phoenix_core::PhoenixError::Unauthorized(detail)) => {
                return Err(tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "forbidden", detail));
            }
            Err(phoenix_core::PhoenixError::ReadOnly(detail)) => {
                return Err(tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "read_only", detail));
            }
            Err(phoenix_core::PhoenixError::NotFound(detail)) => {
                return Err(tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "not_found", detail));
            }
            Err(phoenix_core::PhoenixError::InvalidInput(detail)) => {
                return Err(tool_error(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "invalid_input",
                    detail,
                ));
            }
            Err(err) => {
                return Err(tool_error(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "storage",
                    err.to_string(),
                ));
            }
        }
    } else {
        None
    };

    let mut url_updated = false;
    if let Some(u) = url
        && let Some(first) = item_ids.first().copied()
    {
        let db = crate::api::lock_db_writable(state)
            .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        crate::api::ensure_items_unlocked(state, &db, None, &item_ids)
            .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        let tx = crate::api::begin_item_update(&db)
            .map_err(|err| comment_api_error(TOOL_SUZAKU_MUTATE_ITEMS, err))?;
        let mut item = phoenix_db::items::ItemRepository::get_item(&*db, first)
            .map_err(|e| tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "storage", e.to_string()))?
            .ok_or_else(|| {
                tool_error(
                    TOOL_SUZAKU_MUTATE_ITEMS,
                    "not_found",
                    format!("item {} not found", first.0),
                )
            })?;
        let previous_tags = item.tags.clone();
        let trimmed = u.trim();
        let next_url = (!trimmed.is_empty()).then(|| trimmed.to_string());
        if item.url != next_url {
            item.url = next_url;
            item.modified_at_ms = now_ms;
            phoenix_db::items::update_metadata_in_tx(&tx, &item, &previous_tags)
                .map_err(|e| tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "storage", e.to_string()))?;
            tx.commit()
                .map_err(|e| tool_error(TOOL_SUZAKU_MUTATE_ITEMS, "storage", e.to_string()))?;
            let _ = crate::api::finish_write(state, db);
            url_updated = true;
        }
    }

    match change_set_result {
        Some((id, _epoch, applied_ops)) => Ok(json!({
            "ok": true,
            "desktop_connected": false,
            "mode": "daemon",
            "applied": true,
            "change_set_id": id.0,
            "epoch": state.current_epoch(),
            "applied_ops": applied_ops + u32::from(url_updated),
            "url_updated": url_updated,
            "item_ids": item_ids.iter().map(|i| i.0).collect::<Vec<_>>(),
            "message": format!("Updated {} item(s) directly in library database", item_ids.len()),
        })),
        None => Ok(json!({
            "ok": true,
            "desktop_connected": false,
            "mode": "daemon",
            "applied": url_updated,
            "applied_ops": usize::from(url_updated),
            "epoch": state.current_epoch(),
            "url_updated": url_updated,
            "item_ids": item_ids.iter().map(|i| i.0).collect::<Vec<_>>(),
            "message": if url_updated {
                format!("Updated {} item(s) directly in library database", item_ids.len())
            } else {
                "No changes specified".to_string()
            }
        })),
    }
}

/// JSON echo of a parsed search string: the operators applied structurally and the residual
/// free text sent to full-text search.
fn parsed_query_json(parsed: &ParsedQuery) -> Value {
    let sort = parsed.sort.map(|(key, dir)| {
        let key = match key {
            SortKey::CreatedAt => "created",
            SortKey::ModifiedAt => "modified",
            SortKey::Name => "name",
            SortKey::SizeBytes => "size",
            SortKey::Rating => "rating",
            SortKey::Random(_) => "random",
            SortKey::ManualFolderOrder => "manual",
        };
        let dir = match dir {
            SortDir::Asc => "asc",
            SortDir::Desc => "desc",
        };
        json!({ "key": key, "dir": dir })
    });
    json!({
        "include_tags": parsed.include_tags,
        "exclude_tags": parsed.exclude_tags,
        "exact_include_tags": parsed.exact_include_tags,
        "exact_exclude_tags": parsed.exact_exclude_tags,
        "extensions": parsed.extensions,
        "kinds": parsed.kinds.iter().map(|kind| kind.as_str()).collect::<Vec<_>>(),
        "min_rating": parsed.min_rating,
        "max_rating": parsed.max_rating,
        "favourite_only": parsed.favourite_only,
        "unseen_only": parsed.unseen_only,
        "untagged_only": parsed.untagged_only,
        "unsorted_only": parsed.unsorted_only,
        "shape": parsed.shape,
        "panoramic": parsed.panoramic,
        "after_ms": parsed.effective_after_ms(),
        "before_ms": parsed.before_ms,
        "has_gps": parsed.has_gps,
        "gps_bbox": parsed.gps_bbox,
        "folder": parsed.folder,
        "sort": sort,
        "text": parsed.text,
    })
}

/// Refuses a desktop tool that always writes (items, theme, settings, plugins, tag reviews)
/// unless the user's settings allow Direct Control. Suzaku Desktop enforces the same policy; this
/// answers at once (even with the desktop closed) and follows the file as it is now.
pub(crate) fn require_full_control(state: &DaemonState, tool: &str) -> Result<(), McpToolResult> {
    if read_mcp_policy(state).full_control {
        return Ok(());
    }
    Err(tool_error(
        tool,
        "forbidden",
        "This tool changes Suzaku and requires `Direct Control` in Settings → MCP & Sync.",
    ))
}

/// Serializes headless read-modify-write updates to `desktop_settings.json` so concurrent MCP
/// calls cannot clobber each other's changes.
static HEADLESS_SETTINGS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_desktop_settings(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut args = ToolArgs::parse(TOOL_SUZAKU_SETTINGS, &call.arguments)?;
    args.ensure_only(&["open_tab", "key", "value"])?;
    let key = args.optional_string("key")?;
    let value = args.optional_string("value")?;
    let tab = args.optional_string("open_tab")?;
    match (key, value) {
        (Some(key), Some(value)) => {
            require_full_control(state, TOOL_SUZAKU_SETTINGS)?;
            match run_desktop_action_typed(
                state,
                TOOL_SUZAKU_SETTINGS,
                json!({
                    "type": "update_setting",
                    "key": key,
                    "value": value,
                }),
            ) {
                Ok(result) => Ok(result),
                Err(DesktopActionError::NotConnected(_)) => {
                    run_headless_update_setting(state, &key, &value)
                }
                Err(DesktopActionError::Failed(err)) => Err(err),
            }
        }
        (Some(_), None) => Err(field_error(
            TOOL_SUZAKU_SETTINGS,
            "value",
            "`value` is required when `key` is provided",
        )),
        (None, Some(_)) => Err(field_error(
            TOOL_SUZAKU_SETTINGS,
            "key",
            "`key` is required when `value` is provided",
        )),
        (None, None) => match run_desktop_action_typed(
            state,
            TOOL_SUZAKU_SETTINGS,
            json!({
                "type": "open_settings",
                "tab": tab,
            }),
        ) {
            Ok(result) => Ok(result),
            Err(DesktopActionError::NotConnected(_)) => {
                run_headless_read_settings(state, tab.as_deref())
            }
            Err(DesktopActionError::Failed(err)) => Err(err),
        },
    }
}

const HEADLESS_SAFE_READ_SETTINGS: [&str; 15] = [
    "dark",
    "mcp_enabled",
    "mcp_write_mode",
    "read_only_mode",
    "viewer_wheel_mode",
    "viewer_preload_radius",
    "viewer_loupe_zoom",
    "viewer_loupe_square",
    "subfolders_expanded_default",
    "sticky_multiselect",
    "auto_tag_character_threshold",
    "auto_tag_general_threshold",
    "keep_running_in_background",
    "start_at_boot",
    "start_minimized",
];

fn run_headless_read_settings(state: &DaemonState, tab: Option<&str>) -> ToolOutcome {
    let Some(path) = state.mcp_settings.as_deref() else {
        return Err(tool_error(
            TOOL_SUZAKU_SETTINGS,
            "unavailable",
            "Desktop settings file path is not configured",
        ));
    };
    let _settings_guard = HEADLESS_SETTINGS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let raw = std::fs::read_to_string(path).map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            format!("could not read desktop settings: {err}"),
        )
    })?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            format!("malformed desktop settings JSON: {err}"),
        )
    })?;
    let mut safe = Map::new();
    if let Some(map) = parsed.as_object() {
        for key in HEADLESS_SAFE_READ_SETTINGS {
            if let Some(v) = map.get(key) {
                safe.insert(key.to_string(), v.clone());
            }
        }
    }
    Ok(json!({
        "ok": true,
        "desktop_connected": false,
        "mode": "daemon",
        "requested_tab": tab,
        "settings": Value::Object(safe),
    }))
}

fn run_headless_update_setting(state: &DaemonState, key: &str, raw_value: &str) -> ToolOutcome {
    let sensitive = matches!(
        key,
        "llm_endpoint_url"
            | "llm_model"
            | "llm_api_key_env"
            | "llm_allow_direct_actions"
            | "auto_tag_endpoint_url"
            | "auto_tag_on_import"
            | "wd3_review_on_import"
            | "mcp_enabled"
            | "mcp_write_mode"
            | "mcp_port"
            | "read_only_mode"
            | "enabled_plugins"
            | "disabled_plugins"
            | "lock"
    );
    if sensitive {
        return Err(tool_error(
            TOOL_SUZAKU_SETTINGS,
            "forbidden",
            format!(
                "Setting `{key}` cannot be modified via MCP for security; change it in Suzaku Settings."
            ),
        ));
    }
    let parse_bool = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    };
    let (disk_key, disk_val): (&str, Value) = match key {
        "dark" => {
            let b = parse_bool(raw_value).ok_or_else(|| {
                field_error(TOOL_SUZAKU_SETTINGS, "value", "`dark` must be a boolean")
            })?;
            ("dark", json!(b))
        }
        "viewer_wheel_mode" => {
            let lower = raw_value.trim().to_ascii_lowercase();
            let mode = if lower.contains("nav") || lower.contains("prev") || lower.contains("next")
            {
                "Navigate"
            } else {
                "Zoom"
            };
            ("viewer_wheel_mode", json!(mode))
        }
        "viewer_preload_radius" => {
            let n = raw_value.trim().parse::<u64>().map_err(|_| {
                field_error(
                    TOOL_SUZAKU_SETTINGS,
                    "value",
                    "`viewer_preload_radius` must be an integer between 1 and 5",
                )
            })?;
            ("viewer_preload_radius", json!(n.clamp(1, 5)))
        }
        "viewer_loupe_zoom" => {
            let f = raw_value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    field_error(
                        TOOL_SUZAKU_SETTINGS,
                        "value",
                        "`viewer_loupe_zoom` must be a finite number between 1.5 and 8.0",
                    )
                })?;
            ("viewer_loupe_zoom", json!(f.clamp(1.5, 8.0)))
        }
        "viewer_loupe_square" => {
            let b = parse_bool(raw_value).ok_or_else(|| {
                field_error(
                    TOOL_SUZAKU_SETTINGS,
                    "value",
                    "`viewer_loupe_square` must be a boolean",
                )
            })?;
            ("viewer_loupe_square", json!(b))
        }
        "loupe_shape" => {
            let lower = raw_value.trim().to_ascii_lowercase();
            let square = lower.contains("squ") || lower.contains("rect") || lower == "true";
            ("viewer_loupe_square", json!(square))
        }
        "subfolders_expanded" | "subfolders_expanded_default" => {
            let b = parse_bool(raw_value).ok_or_else(|| {
                field_error(
                    TOOL_SUZAKU_SETTINGS,
                    "value",
                    "`subfolders_expanded` must be a boolean",
                )
            })?;
            ("subfolders_expanded_default", json!(b))
        }
        "sticky_multiselect" => {
            let b = parse_bool(raw_value).ok_or_else(|| {
                field_error(
                    TOOL_SUZAKU_SETTINGS,
                    "value",
                    "`sticky_multiselect` must be a boolean",
                )
            })?;
            ("sticky_multiselect", json!(b))
        }
        "auto_tag_character_threshold" => {
            let f = raw_value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    field_error(
                        TOOL_SUZAKU_SETTINGS,
                        "value",
                        "`auto_tag_character_threshold` must be a finite number between 0.05 and 0.99",
                    )
                })?;
            ("auto_tag_character_threshold", json!(f.clamp(0.05, 0.99)))
        }
        "auto_tag_threshold" | "auto_tag_general_threshold" => {
            let f = raw_value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    field_error(
                        TOOL_SUZAKU_SETTINGS,
                        "value",
                        "`auto_tag_threshold` must be a finite number between 0.05 and 0.95",
                    )
                })?;
            ("auto_tag_general_threshold", json!(f.clamp(0.05, 0.95)))
        }
        other => {
            return Err(field_error(
                TOOL_SUZAKU_SETTINGS,
                "key",
                format!("setting `{other}` cannot be updated headlessly"),
            ));
        }
    };

    let Some(path) = state.mcp_settings.as_deref() else {
        return Err(tool_error(
            TOOL_SUZAKU_SETTINGS,
            "unavailable",
            "Desktop settings file path is not configured",
        ));
    };
    let _settings_guard = HEADLESS_SETTINGS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let raw = std::fs::read_to_string(path).map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            format!("could not read desktop settings: {err}"),
        )
    })?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut doc: Value = serde_json::from_str(trimmed).map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            format!("malformed desktop settings JSON: {err}"),
        )
    })?;
    let Some(map) = doc.as_object_mut() else {
        return Err(tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            "desktop settings file is not a JSON object",
        ));
    };
    map.insert(disk_key.to_string(), disk_val.clone());
    let serialized = serde_json::to_vec_pretty(&doc).map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "internal",
            format!("encode desktop settings: {err}"),
        )
    })?;
    phoenix_core::atomic_fs::write(
        path,
        &serialized,
        phoenix_core::atomic_fs::WriteOptions::DURABLE
            .private()
            .create_parent(),
    )
    .map_err(|err| {
        tool_error(
            TOOL_SUZAKU_SETTINGS,
            "storage",
            format!("could not save desktop settings: {err}"),
        )
    })?;
    Ok(json!({
        "ok": true,
        "desktop_connected": false,
        "mode": "daemon",
        "key": disk_key,
        "value": disk_val,
        "persisted": true,
    }))
}

/// Builds the Desktop `AppAction::ManagePlugin` payload for `suzaku_plugins`, remapping the
/// MCP schema's `"op"` argument to Desktop's `"action"` field.
fn build_desktop_plugin_action(call: &McpToolCall) -> Result<Value, McpToolResult> {
    let mut args = ToolArgs::parse(&call.name, &call.arguments)?;
    args.ensure_only(&["op", "plugin_id", "action_id"])?;
    let op = args.required_string("op")?;
    if !matches!(op.as_str(), "list" | "enable" | "disable" | "run") {
        return Err(field_error(
            &call.name,
            "op",
            format!("unknown plugin op `{op}`; expected list, enable, disable, or run"),
        ));
    }
    let plugin_id = args.optional_string("plugin_id")?;
    let action_id = args.optional_string("action_id")?;
    let mut payload = Map::new();
    payload.insert(
        "type".to_string(),
        Value::String("manage_plugin".to_string()),
    );
    payload.insert("action".to_string(), Value::String(op));
    if let Some(pid) = plugin_id {
        payload.insert("plugin_id".to_string(), Value::String(pid));
    }
    if let Some(aid) = action_id {
        payload.insert("action_id".to_string(), Value::String(aid));
    }
    Ok(Value::Object(payload))
}

/// Returns `true` when a desktop bridge `AppAction` JSON payload can mutate library data or item
/// metadata/edits and therefore qualifies for a daily pre-AI backup checkpoint.
fn is_mutating_desktop_action(action: &Value) -> bool {
    let Some(kind) = action.get("type").and_then(Value::as_str) else {
        return false;
    };
    match kind {
        "mutate_items" | "auto_tag" | "extract_prompt_tags" => true,
        "viewer" => matches!(
            action.get("action").and_then(Value::as_str),
            Some("rotate" | "flip" | "crop" | "reset_edits")
        ),
        "manage_plugin" => action.get("action").and_then(Value::as_str) == Some("run"),
        _ => false,
    }
}

fn maybe_pre_ai_backup_for_desktop_action(state: &DaemonState, action: &Value) {
    if is_mutating_desktop_action(action)
        && read_mcp_policy(state).full_control
        && !crate::api::read_only_mode(state)
    {
        crate::maintenance::maybe_create_pre_ai_backup(state);
    }
}

fn run_desktop_viewer(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let mut obj = match &call.arguments {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        _ => {
            return Err(tool_error(
                &call.name,
                "invalid_arguments",
                "tool arguments must be a JSON object",
            ));
        }
    };
    obj.insert("type".to_string(), Value::String("viewer".to_string()));
    let payload = Value::Object(obj);
    maybe_pre_ai_backup_for_desktop_action(state, &payload);
    run_desktop_action(state, &call.name, payload)
}

fn run_desktop_plugins(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let payload = build_desktop_plugin_action(call)?;
    maybe_pre_ai_backup_for_desktop_action(state, &payload);
    run_desktop_action(state, TOOL_SUZAKU_PLUGINS, payload)
}

fn run_desktop_raw_action(state: &DaemonState, call: &McpToolCall) -> ToolOutcome {
    let Some(action) = call.arguments.get("action").filter(|v| v.is_object()) else {
        return Err(field_error(
            TOOL_SUZAKU_RUN_ACTION,
            "action",
            "`action` must be a tagged AppAction JSON object",
        ));
    };
    maybe_pre_ai_backup_for_desktop_action(state, action);
    run_desktop_action(state, TOOL_SUZAKU_RUN_ACTION, action.clone())
}

struct ParsedSearchArgs {
    text_query: Option<String>,
    dsl: Option<ParsedQuery>,
    folder_id: Option<FolderId>,
    include_subfolders: bool,
    tags: Vec<TagId>,
    exclude_tags: Vec<TagId>,
    exact_tags: Vec<TagId>,
    exact_exclude_tags: Vec<TagId>,
    untagged_only: bool,
    unsorted_only: bool,
    kinds: Vec<MediaKind>,
    extensions: Vec<String>,
    min_rating: Option<u8>,
    max_rating: Option<u8>,
    shape: Option<phoenix_core::query::Shape>,
    panoramic: bool,
    after_ms: Option<i64>,
    before_ms: Option<i64>,
    has_gps: Option<bool>,
    gps_bbox: Option<phoenix_core::GeoBbox>,
    favourite_only: bool,
    unseen_only: bool,
    include_trashed: bool,
    explicit_sort: Option<(SortKey, SortDir)>,
    sort_key: SortKey,
    sort_dir: SortDir,
    offset: u32,
    limit: u32,
}

impl ParsedSearchArgs {
    fn needs_extended_sql(&self) -> bool {
        self.dsl.is_some()
            || self.unsorted_only
            || self.max_rating.is_some()
            || self.shape.is_some()
            || self.panoramic
            || self.after_ms.is_some()
            || self.before_ms.is_some()
            || self.has_gps.is_some()
            || self.gps_bbox.is_some()
    }

    fn to_index_query(&self) -> Query {
        let mut tag_preds = Vec::with_capacity(
            self.tags.len()
                + self.exclude_tags.len()
                + self.exact_tags.len()
                + self.exact_exclude_tags.len()
                + usize::from(self.untagged_only),
        );
        for &id in &self.tags {
            tag_preds.push(TagPredicate::Has(id));
        }
        for &id in &self.exclude_tags {
            tag_preds.push(TagPredicate::Not(id));
        }
        for &id in &self.exact_tags {
            tag_preds.push(TagPredicate::HasExact(id));
        }
        for &id in &self.exact_exclude_tags {
            tag_preds.push(TagPredicate::NotExact(id));
        }
        if self.untagged_only {
            tag_preds.push(TagPredicate::Untagged);
        }
        Query {
            filter: Filter {
                folder_id: self.folder_id,
                include_subfolders: self.include_subfolders,
                tags: tag_preds,
                kinds: self.kinds.clone(),
                extensions: self.extensions.clone(),
                min_rating: self.min_rating,
                favourite_only: self.favourite_only,
                unseen_only: self.unseen_only,
                include_trashed: self.include_trashed,
                text_query: self.text_query.clone(),
                ..Filter::default()
            },
            sort_key: self.sort_key,
            sort_dir: self.sort_dir,
        }
    }
}

/// Parses and validates `suzaku_query` arguments.
fn parse_search_args(tool: &str, arguments: &Value) -> Result<ParsedSearchArgs, McpToolResult> {
    let mut args = ToolArgs::parse(tool, arguments)?;
    args.ensure_only(&SEARCH_ARGUMENTS)?;

    let text_query = match args.optional_string("query")? {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(field_error(tool, "query", "`query` must not be empty"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let dsl = match args.optional_string("dsl")? {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(ParsedQuery::parse_lenient(trimmed))
            }
        }
        None => None,
    };
    let folder_id = args.optional_u32("folder_id")?.map(FolderId);
    let include_subfolders = args.optional_bool("include_subfolders")?.unwrap_or(false);

    let tags: Vec<TagId> = args
        .optional_u32_array("tags")?
        .unwrap_or_default()
        .into_iter()
        .map(TagId)
        .collect();
    let exclude_tags: Vec<TagId> = args
        .optional_u32_array("exclude_tags")?
        .unwrap_or_default()
        .into_iter()
        .map(TagId)
        .collect();
    let exact_tags: Vec<TagId> = args
        .optional_u32_array("exact_tags")?
        .unwrap_or_default()
        .into_iter()
        .map(TagId)
        .collect();
    let exact_exclude_tags: Vec<TagId> = args
        .optional_u32_array("exact_exclude_tags")?
        .unwrap_or_default()
        .into_iter()
        .map(TagId)
        .collect();
    let untagged_only = args.optional_bool("untagged_only")?.unwrap_or(false);
    let unsorted_only = args.optional_bool("unsorted_only")?.unwrap_or(false);

    let kinds_raw = args.optional_string_array("kinds")?.unwrap_or_default();
    let mut kinds = Vec::with_capacity(kinds_raw.len());
    for (index, raw) in kinds_raw.iter().enumerate() {
        let kind = MediaKind::from_canonical_str(raw).ok_or_else(|| {
            field_error(
                tool,
                format!("kinds[{index}]"),
                format!("unknown media kind `{raw}`"),
            )
        })?;
        kinds.push(kind);
    }

    let extensions_raw = args
        .optional_string_array("extensions")?
        .unwrap_or_default();
    let mut extensions = Vec::with_capacity(extensions_raw.len());
    for (index, raw) in extensions_raw.iter().enumerate() {
        let ext = normalize_ext(raw);
        if ext.is_empty() {
            return Err(field_error(
                tool,
                format!("extensions[{index}]"),
                "extension must not be empty",
            ));
        }
        if ext == "jpg" || ext == "jpeg" {
            for twin in ["jpg", "jpeg"] {
                if !extensions.iter().any(|e| e == twin) {
                    extensions.push(twin.to_string());
                }
            }
        } else if !extensions.contains(&ext) {
            extensions.push(ext);
        }
    }

    let min_rating = match args.optional_u32("min_rating")? {
        Some(rating) if rating > u32::from(MAX_RATING) => {
            return Err(field_error(
                tool,
                "min_rating",
                format!("`min_rating` must be between 0 and {MAX_RATING}"),
            ));
        }
        rating => rating.map(|rating| rating as u8),
    };
    let max_rating = match args.optional_u32("max_rating")? {
        Some(rating) if rating > u32::from(MAX_RATING) => {
            return Err(field_error(
                tool,
                "max_rating",
                format!("`max_rating` must be between 0 and {MAX_RATING}"),
            ));
        }
        rating => rating.map(|rating| rating as u8),
    };

    let (shape, panoramic) = match args.optional_string("shape")? {
        None => (None, false),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "portrait" => (Some(phoenix_core::query::Shape::Portrait), false),
            "landscape" => (Some(phoenix_core::query::Shape::Landscape), false),
            "square" => (Some(phoenix_core::query::Shape::Square), false),
            "panoramic" | "panorama" | "pano" => {
                (Some(phoenix_core::query::Shape::Landscape), true)
            }
            other => {
                return Err(field_error(
                    tool,
                    "shape",
                    format!(
                        "unknown shape `{other}`; expected portrait, landscape, square, or panoramic"
                    ),
                ));
            }
        },
    };
    let after_ms = args.optional_i64("after_ms")?;
    let before_ms = args.optional_i64("before_ms")?;
    let has_gps = args.optional_bool("has_gps")?;
    let gps_bbox = match args.optional_object("gps_bbox")? {
        None => None,
        Some(map) => {
            for k in map.keys() {
                if !matches!(k.as_str(), "min_lat" | "min_lon" | "max_lat" | "max_lon") {
                    return Err(field_error(
                        tool,
                        format!("gps_bbox.{k}"),
                        format!("unknown field `{k}` in gps_bbox"),
                    ));
                }
            }
            let coord = |field: &str| -> Result<f64, McpToolResult> {
                map.get(field)
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| {
                        field_error(
                            tool,
                            format!("gps_bbox.{field}"),
                            format!("`gps_bbox.{field}` must be a finite number"),
                        )
                    })
            };
            let min_lat = coord("min_lat")?;
            let min_lon = coord("min_lon")?;
            let max_lat = coord("max_lat")?;
            let max_lon = coord("max_lon")?;
            let bbox = phoenix_core::GeoBbox::new(min_lat, min_lon, max_lat, max_lon).ok_or_else(
                || {
                    field_error(
                        tool,
                        "gps_bbox",
                        "`gps_bbox` has out-of-range or inverted WGS-84 coordinates",
                    )
                },
            )?;
            Some(bbox)
        }
    };

    let favourite_only = args.optional_bool("favourite_only")?.unwrap_or(false);
    let unseen_only = args.optional_bool("unseen_only")?.unwrap_or(false);
    let include_trashed = args.optional_bool("include_trashed")?.unwrap_or(false);

    let explicit_sort = match args.optional_string("sort")? {
        Some(raw) => Some(
            sort_from_arg(&raw, text_query.as_deref())
                .ok_or_else(|| field_error(tool, "sort", format!("unknown sort order `{raw}`")))?,
        ),
        None => None,
    };
    let (sort_key, sort_dir) = explicit_sort.unwrap_or((SortKey::CreatedAt, SortDir::Desc));

    let offset = args.optional_u32("offset")?.unwrap_or(0);
    let limit = args.optional_u32("limit")?.unwrap_or(DEFAULT_SEARCH_LIMIT);
    if limit == 0 || limit > MAX_SEARCH_LIMIT {
        return Err(field_error(
            tool,
            "limit",
            format!("`limit` must be between 1 and {MAX_SEARCH_LIMIT}"),
        ));
    }

    Ok(ParsedSearchArgs {
        text_query,
        dsl,
        folder_id,
        include_subfolders,
        tags,
        exclude_tags,
        exact_tags,
        exact_exclude_tags,
        untagged_only,
        unsorted_only,
        kinds,
        extensions,
        min_rating,
        max_rating,
        shape,
        panoramic,
        after_ms,
        before_ms,
        has_gps,
        gps_bbox,
        favourite_only,
        unseen_only,
        include_trashed,
        explicit_sort,
        sort_key,
        sort_dir,
        offset,
        limit,
    })
}

/// Runs extended `suzaku_query` filters (`dsl`, `unsorted_only`, `max_rating`, `shape`,
/// `after_ms`/`before_ms`, `has_gps`, `gps_bbox`) directly against SQLite with strict MCP
/// locked-folder exclusion (`session_id = None`).
fn run_extended_search(state: &DaemonState, tool: &str, p: ParsedSearchArgs) -> ToolOutcome {
    use rusqlite::types::Value as SqlValue;
    let epoch = state.current_epoch();
    let empty_window = || {
        Ok(json!({
            "items": [],
            "total_count": 0,
            "epoch": epoch,
            "offset": p.offset,
            "limit": p.limit,
        }))
    };

    let db = crate::api::read_db(state).map_err(|err| comment_api_error(tool, err))?;
    let locked_ids = state
        .locked_folder_ids_for(&db, None)
        .map_err(|err| tool_error(tool, "storage", err.to_string()))?;

    let mut sql = String::from("FROM items i WHERE 1 = 1");
    let mut args: Vec<SqlValue> = Vec::new();

    if !p.include_trashed {
        sql.push_str(" AND i.trashed_at_ms IS NULL");
    }
    crate::api::append_excluded_folders_clause(&mut sql, &mut args, "i.id", &locked_ids);

    // Resolve case-insensitive tag/folder names from SQLite for DSL terms.
    let lookup_tag_ids = |name: &str| -> Result<Vec<i64>, McpToolResult> {
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id FROM tags WHERE lower(name) = lower(?1)")
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
        let rows = stmt
            .query_map([name], |r| r.get::<_, i64>(0))
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| tool_error(tool, "storage", e.to_string()))
    };

    // Explicit folder_id filter
    if let Some(fid) = p.folder_id {
        if locked_ids.contains(&fid) {
            return empty_window();
        }
        let idx = args.len() + 1;
        args.push(SqlValue::Integer(i64::from(fid.0)));
        if p.include_subfolders {
            sql.push_str(&format!(
                " AND i.id IN (WITH RECURSIVE tree(id) AS (
                    SELECT ?{idx}
                    UNION SELECT f.id FROM folders f JOIN tree t ON f.parent_id = t.id
                ) SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM tree))"
            ));
        } else {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM item_folders f WHERE f.item_id = i.id AND f.folder_id = ?{idx})"
            ));
        }
    }

    // DSL folder:<name>
    if let Some(folder_name) = p.dsl.as_ref().and_then(|d| d.folder.as_deref()) {
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT id FROM folders WHERE lower(name) = lower(?1)")
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
        let ids: Vec<i64> = stmt
            .query_map([folder_name], |r| r.get::<_, i64>(0))
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
        if ids.is_empty() {
            return empty_window();
        }
        let marks: Vec<String> = (0..ids.len())
            .map(|i| format!("?{}", args.len() + i + 1))
            .collect();
        args.extend(ids.into_iter().map(SqlValue::Integer));
        sql.push_str(&format!(
            " AND i.id IN (WITH RECURSIVE tree(id) AS (
                SELECT id FROM folders WHERE id IN ({})
                UNION SELECT f.id FROM folders f JOIN tree t ON f.parent_id = t.id
            ) SELECT item_id FROM item_folders WHERE folder_id IN (SELECT id FROM tree))",
            marks.join(",")
        ));
    }

    // Tag filters (explicit IDs + DSL names)
    let mut include_groups: Vec<Vec<i64>> = Vec::new();
    for tid in &p.tags {
        let ids =
            phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &[i64::from(tid.0)])
                .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
        if ids.is_empty() {
            return empty_window();
        }
        include_groups.push(ids);
    }
    for tid in &p.exact_tags {
        include_groups.push(vec![i64::from(tid.0)]);
    }
    let mut excluded_tag_ids: Vec<i64> = Vec::new();
    for tid in &p.exclude_tags {
        excluded_tag_ids.extend(
            phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &[i64::from(tid.0)])
                .map_err(|e| tool_error(tool, "storage", e.to_string()))?,
        );
    }
    for tid in &p.exact_exclude_tags {
        excluded_tag_ids.push(i64::from(tid.0));
    }
    if let Some(d) = &p.dsl {
        for tag in &d.include_tags {
            let roots = lookup_tag_ids(tag)?;
            if roots.is_empty() {
                return empty_window();
            }
            let ids = phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &roots)
                .map_err(|e| tool_error(tool, "storage", e.to_string()))?;
            if ids.is_empty() {
                return empty_window();
            }
            include_groups.push(ids);
        }
        for tag in &d.exact_include_tags {
            let ids = lookup_tag_ids(tag)?;
            if ids.is_empty() {
                return empty_window();
            }
            include_groups.push(ids);
        }
        for tag in &d.exclude_tags {
            let roots = lookup_tag_ids(tag)?;
            if !roots.is_empty() {
                excluded_tag_ids.extend(
                    phoenix_db::tags::list_descendant_tag_ids_for_roots(db.conn(), &roots)
                        .map_err(|e| tool_error(tool, "storage", e.to_string()))?,
                );
            }
        }
        for tag in &d.exact_exclude_tags {
            excluded_tag_ids.extend(lookup_tag_ids(tag)?);
        }
    }
    for group in include_groups {
        let marks: Vec<String> = (0..group.len())
            .map(|i| format!("?{}", args.len() + i + 1))
            .collect();
        args.extend(group.into_iter().map(SqlValue::Integer));
        sql.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM item_tags it \
             WHERE it.item_id = i.id AND it.suggested = 0 AND it.tag_id IN ({}))",
            marks.join(",")
        ));
    }
    excluded_tag_ids.sort_unstable();
    excluded_tag_ids.dedup();
    if !excluded_tag_ids.is_empty() {
        let marks: Vec<String> = (0..excluded_tag_ids.len())
            .map(|i| format!("?{}", args.len() + i + 1))
            .collect();
        args.extend(excluded_tag_ids.into_iter().map(SqlValue::Integer));
        sql.push_str(&format!(
            " AND NOT EXISTS (SELECT 1 FROM item_tags it \
             WHERE it.item_id = i.id AND it.suggested = 0 AND it.tag_id IN ({}))",
            marks.join(",")
        ));
    }

    // Kinds & Extensions (intersect explicit args with parsed DSL filters so contradictory
    // filters yield an empty result instead of unioning or silently overriding).
    let kinds = match (p.kinds.is_empty(), p.dsl.as_ref().map(|d| &d.kinds)) {
        (false, Some(dk)) if !dk.is_empty() => {
            let intersected: Vec<MediaKind> =
                p.kinds.iter().copied().filter(|k| dk.contains(k)).collect();
            if intersected.is_empty() {
                return empty_window();
            }
            intersected
        }
        (false, _) => p.kinds.clone(),
        (true, Some(dk)) => dk.clone(),
        (true, None) => Vec::new(),
    };
    let dsl_exts = p
        .dsl
        .as_ref()
        .map(ParsedQuery::extension_matches)
        .unwrap_or_default();
    let extensions = match (p.extensions.is_empty(), dsl_exts.is_empty()) {
        (false, false) => {
            let intersected: Vec<String> = p
                .extensions
                .iter()
                .filter(|ext| dsl_exts.contains(*ext))
                .cloned()
                .collect();
            if intersected.is_empty() {
                return empty_window();
            }
            intersected
        }
        (false, true) => p.extensions.clone(),
        (true, false) => dsl_exts,
        (true, true) => Vec::new(),
    };
    if !kinds.is_empty() {
        let marks: Vec<String> = (0..kinds.len())
            .map(|i| format!("?{}", args.len() + i + 1))
            .collect();
        args.extend(kinds.iter().map(|k| SqlValue::Text(k.as_str().to_string())));
        sql.push_str(&format!(" AND i.kind IN ({})", marks.join(",")));
    }
    if !extensions.is_empty() {
        let marks: Vec<String> = (0..extensions.len())
            .map(|i| format!("?{}", args.len() + i + 1))
            .collect();
        args.extend(extensions.into_iter().map(SqlValue::Text));
        sql.push_str(&format!(" AND i.ext IN ({})", marks.join(",")));
    }

    // Ratings, flags, shape, dates, GPS
    let min_rating = match (p.min_rating, p.dsl.as_ref().and_then(|d| d.min_rating)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let max_rating = match (p.max_rating, p.dsl.as_ref().and_then(|d| d.max_rating)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(v) = min_rating {
        sql.push_str(&format!(" AND i.rating >= {v}"));
    }
    if let Some(v) = max_rating {
        sql.push_str(&format!(" AND i.rating <= {v}"));
    }
    if p.favourite_only || p.dsl.as_ref().is_some_and(|d| d.favourite_only) {
        sql.push_str(" AND i.favourite = 1");
    }
    if p.unseen_only || p.dsl.as_ref().is_some_and(|d| d.unseen_only) {
        sql.push_str(" AND i.seen = 0");
    }
    if p.untagged_only || p.dsl.as_ref().is_some_and(|d| d.untagged_only) {
        sql.push_str(" AND NOT EXISTS (SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.suggested = 0)");
    }
    if p.unsorted_only || p.dsl.as_ref().is_some_and(|d| d.unsorted_only) {
        sql.push_str(" AND NOT EXISTS (SELECT 1 FROM item_folders f WHERE f.item_id = i.id)");
    }
    let wants_panoramic = p.panoramic || p.dsl.as_ref().is_some_and(|d| d.panoramic);
    if wants_panoramic {
        sql.push_str(
            " AND i.width > 0 AND i.height > 0 AND CAST(i.width AS INTEGER) >= CAST(i.height AS INTEGER) * 2",
        );
    }
    for shape in [
        (!p.panoramic).then_some(p.shape).flatten(),
        p.dsl
            .as_ref()
            .filter(|d| !d.panoramic)
            .and_then(|d| d.shape),
    ]
    .into_iter()
    .flatten()
    {
        let op = match shape {
            phoenix_core::query::Shape::Portrait => "<",
            phoenix_core::query::Shape::Landscape => ">",
            phoenix_core::query::Shape::Square => "=",
        };
        sql.push_str(&format!(
            " AND i.width > 0 AND i.height > 0 AND i.width {op} i.height"
        ));
    }
    let after_ms = match (
        p.after_ms,
        p.dsl.as_ref().and_then(|d| d.effective_after_ms()),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let before_ms = match (p.before_ms, p.dsl.as_ref().and_then(|d| d.before_ms)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if let Some(v) = after_ms {
        args.push(SqlValue::Integer(v));
        sql.push_str(&format!(" AND i.created_at_ms >= ?{}", args.len()));
    }
    if let Some(v) = before_ms {
        args.push(SqlValue::Integer(v));
        sql.push_str(&format!(" AND i.created_at_ms < ?{}", args.len()));
    }

    let has_gps = match (p.has_gps, p.dsl.as_ref().and_then(|d| d.has_gps)) {
        (Some(a), Some(b)) if a != b => return empty_window(),
        (a, b) => a.or(b),
    };
    let gps_bbox = match (p.gps_bbox, p.dsl.as_ref().and_then(|d| d.gps_bbox)) {
        (Some(a), Some(b)) => {
            let Some(intersected) = phoenix_core::GeoBbox::new(
                a.min_lat.max(b.min_lat),
                a.min_lon.max(b.min_lon),
                a.max_lat.min(b.max_lat),
                a.max_lon.min(b.max_lon),
            ) else {
                return empty_window();
            };
            Some(intersected)
        }
        (a, b) => a.or(b),
    };
    if has_gps == Some(false) && gps_bbox.is_some() {
        return empty_window();
    }
    if has_gps.is_some() || gps_bbox.is_some() {
        let exif_filter = phoenix_db::exif::ExifSqlFilter {
            has_gps,
            gps_bbox,
            ..phoenix_db::exif::ExifSqlFilter::default()
        };
        let mut gps_wheres = Vec::new();
        exif_filter.push_item_subquery_sql("i", &mut gps_wheres, &mut args);
        for clause in gps_wheres {
            sql.push_str(" AND ");
            sql.push_str(&clause);
        }
    }

    // Free text (combining `query` and residual `dsl.text`)
    let mut text_parts = Vec::new();
    if let Some(t) = p.text_query.as_deref() {
        text_parts.push(t);
    }
    if let Some(t) = p.dsl.as_ref().and_then(|d| d.text.as_deref()) {
        text_parts.push(t);
    }
    let combined_text = text_parts.join(" ");
    let trimmed_text = combined_text.trim();
    if !trimmed_text.is_empty() {
        let (fts_tokens, like_tokens): (Vec<&str>, Vec<&str>) = trimmed_text
            .split_whitespace()
            .partition(|tok| tok.chars().count() >= 3);
        if !fts_tokens.is_empty() {
            let expr = fts_tokens
                .iter()
                .map(|tok| phoenix_db::search::fts_phrase(tok))
                .collect::<Vec<_>>()
                .join(" ");
            let idx = args.len() + 1;
            args.push(SqlValue::Text(expr));
            let items_sub = format!("SELECT rowid FROM items_fts WHERE items_fts MATCH ?{idx}");
            let comments_sub = phoenix_db::comments::search_subquery(idx, false);
            let ocr_sub = phoenix_db::ocr::search_subquery(idx, false);
            sql.push_str(&format!(
                " AND (i.id IN ({items_sub}) OR i.id IN ({comments_sub}) OR i.id IN ({ocr_sub}))"
            ));
        }
        for tok in like_tokens {
            let idx = args.len() + 1;
            args.push(SqlValue::Text(phoenix_db::search::like_pattern(tok)));
            sql.push_str(&format!(
                " AND (i.name LIKE ?{idx} ESCAPE '\\' \
                   OR COALESCE(i.annotation, '') LIKE ?{idx} ESCAPE '\\' \
                   OR COALESCE(i.url, '') LIKE ?{idx} ESCAPE '\\' \
                   OR i.tags_text LIKE ?{idx} ESCAPE '\\' \
                   OR i.id IN ({}) \
                   OR i.id IN ({}))",
                phoenix_db::comments::search_subquery(idx, true),
                phoenix_db::ocr::search_subquery(idx, true),
            ));
        }
    }

    let total_count: u64 = {
        let count_sql = format!("SELECT COUNT(*) {sql}");
        let count: i64 = db
            .conn()
            .query_row(&count_sql, rusqlite::params_from_iter(args.clone()), |r| {
                r.get(0)
            })
            .map_err(|e| tool_error(tool, "storage", format!("count query: {e}")))?;
        u64::try_from(count).unwrap_or(0)
    };

    if total_count == 0 || u64::from(p.offset) >= total_count {
        return Ok(json!({
            "items": [],
            "total_count": total_count,
            "epoch": epoch,
            "offset": p.offset,
            "limit": p.limit,
        }));
    }

    let (sort_key, sort_dir) = p
        .explicit_sort
        .or_else(|| p.dsl.as_ref().and_then(|d| d.sort))
        .unwrap_or((SortKey::CreatedAt, SortDir::Desc));
    let dir_sql = match sort_dir {
        SortDir::Asc => "ASC",
        SortDir::Desc => "DESC",
    };
    let order_sql = match sort_key {
        SortKey::CreatedAt => format!("ORDER BY i.created_at_ms {dir_sql}, i.id {dir_sql}"),
        SortKey::ModifiedAt => format!("ORDER BY i.modified_at_ms {dir_sql}, i.id {dir_sql}"),
        SortKey::Name => format!("ORDER BY i.name COLLATE NOCASE {dir_sql}, i.id {dir_sql}"),
        SortKey::SizeBytes => format!("ORDER BY i.size_bytes {dir_sql}, i.id {dir_sql}"),
        SortKey::Rating => format!("ORDER BY i.rating {dir_sql}, i.created_at_ms DESC, i.id DESC"),
        SortKey::Random(seed) => {
            // SQLite has no `^` operator; emulate bitwise XOR with `(a | b) - (a & b)` and mask
            // the seed to 30 bits so `i.id * s` stays strictly within signed 64-bit range.
            let s = ((seed & 0x3FFF_FFFF) as i64) | 1;
            format!(
                "ORDER BY (((i.id * {s}) | (i.id * 1103515245)) - ((i.id * {s}) & (i.id * 1103515245))) ASC, i.id ASC"
            )
        }
        SortKey::ManualFolderOrder => format!("ORDER BY i.created_at_ms {dir_sql}, i.id {dir_sql}"),
    };

    let limit_idx = args.len() + 1;
    let offset_idx = args.len() + 2;
    args.push(SqlValue::Integer(i64::from(p.limit)));
    args.push(SqlValue::Integer(i64::from(p.offset)));
    let page_sql = format!("SELECT i.id {sql} {order_sql} LIMIT ?{limit_idx} OFFSET ?{offset_idx}");
    let mut stmt = db
        .conn()
        .prepare(&page_sql)
        .map_err(|e| tool_error(tool, "storage", format!("prepare query page: {e}")))?;
    let page_ids: Vec<ItemId> = stmt
        .query_map(rusqlite::params_from_iter(args), |r| {
            r.get::<_, u32>(0).map(ItemId)
        })
        .map_err(|e| tool_error(tool, "storage", format!("query page: {e}")))?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| tool_error(tool, "storage", format!("read page row: {e}")))?;

    let items: Vec<phoenix_protocol::ItemSummary> = if page_ids.is_empty() {
        Vec::new()
    } else {
        db.get_item_summaries(&page_ids)
            .map_err(|e| tool_error(tool, "storage", e.to_string()))?
            .into_iter()
            .map(crate::state::summary_from_row)
            .collect()
    };

    Ok(json!({
        "items": serialize(tool, "search window", &items)?,
        "total_count": total_count,
        "epoch": epoch,
        "offset": p.offset,
        "limit": p.limit,
    }))
}

/// Parses and validates `phoenix_propose_change_set` arguments into an unapplied proposal.
fn proposal_from_call(tool: &str, arguments: &Value) -> Result<ChangeSet, McpToolResult> {
    let mut args = ToolArgs::parse(tool, arguments)?;
    args.ensure_only(&PROPOSAL_ARGUMENTS)?;

    let summary = args.required_string("summary")?;
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(field_error(tool, "summary", "`summary` must not be empty"));
    }

    let actor = match args.optional_string("actor")? {
        Some(actor) => {
            let actor = actor.trim();
            if actor.is_empty() {
                return Err(field_error(tool, "actor", "`actor` must not be empty"));
            }
            actor.to_string()
        }
        None => "mcp".to_string(),
    };
    let id = args.optional_u64("change_set_id")?.unwrap_or(0);
    let created_at_ms = args.optional_i64("created_at_ms")?.unwrap_or(0);

    let ops_value = args.required_array("ops")?;
    if ops_value.is_empty() {
        return Err(field_error(
            tool,
            "ops",
            "`ops` must contain at least one operation",
        ));
    }
    let ops: Vec<ChangeOp> = serde_json::from_value(Value::Array(ops_value))
        .map_err(|error| field_error(tool, "ops", format!("invalid change operation: {error}")))?;

    let change_set = ChangeSet {
        id: ChangeSetId(id),
        summary: summary.to_string(),
        actor,
        created_at_ms,
        state: ChangeSetState::Proposed,
        ops,
    };
    validate_change_set(&change_set)
        .map_err(|error| field_error(tool, "ops", error.to_string()))?;
    Ok(change_set)
}

/// Maps the `sort` enum onto `(SortKey, SortDir)`; `random` seeds from the query text so the same
/// call keeps a stable order.
fn sort_from_arg(raw: &str, seed_source: Option<&str>) -> Option<(SortKey, SortDir)> {
    let order = match raw {
        "newest" => (SortKey::CreatedAt, SortDir::Desc),
        "oldest" => (SortKey::CreatedAt, SortDir::Asc),
        "name" => (SortKey::Name, SortDir::Asc),
        "size" => (SortKey::SizeBytes, SortDir::Desc),
        "rating" => (SortKey::Rating, SortDir::Desc),
        "random" => {
            let mut hasher = DefaultHasher::new();
            seed_source.unwrap_or_default().hash(&mut hasher);
            (SortKey::Random(hasher.finish()), SortDir::Desc)
        }
        _ => return None,
    };
    Some(order)
}

/// Outcome of a tool handler: a successful payload or a fully-formed MCP error.
type ToolOutcome = Result<Value, McpToolResult>;

fn ok_or_error(outcome: ToolOutcome) -> McpToolResult {
    match outcome {
        Ok(payload) => McpToolResult { ok: true, payload },
        Err(error) => error,
    }
}

fn rpc_request(
    state: &DaemonState,
    tool: &str,
    request: RpcRequest,
) -> Result<RpcResponse, McpToolResult> {
    match state.handle_rpc(request) {
        RpcResponse::Error { code, message } => Err(tool_error(tool, &code, message)),
        response => Ok(response),
    }
}

fn serialize<T: serde::Serialize>(
    tool: &str,
    what: &str,
    value: &T,
) -> Result<Value, McpToolResult> {
    serde_json::to_value(value)
        .map_err(|error| tool_error(tool, "internal", format!("serialize {what}: {error}")))
}

fn unexpected_response(tool: &str, expected: &str) -> McpToolResult {
    tool_error(
        tool,
        "internal",
        format!("daemon returned an unexpected response; expected {expected}"),
    )
}

pub(crate) fn tool_error(tool: &str, code: &str, message: impl Into<String>) -> McpToolResult {
    McpToolResult {
        ok: false,
        payload: json!({
            "error": code,
            "tool": tool,
            "message": message.into(),
        }),
    }
}

fn field_error(tool: &str, field: impl Into<String>, message: impl Into<String>) -> McpToolResult {
    McpToolResult {
        ok: false,
        payload: json!({
            "error": "invalid_input",
            "tool": tool,
            "field": field.into(),
            "message": message.into(),
        }),
    }
}

/// Strict, typed view over one tool call's arguments.
///
/// Unknown keys are rejected by [`Self::ensure_only`], getters reject wrong JSON types, and every
/// failure carries the offending field name in the MCP error payload.
struct ToolArgs {
    tool: String,
    map: Map<String, Value>,
}

impl ToolArgs {
    fn parse(tool: &str, arguments: &Value) -> Result<Self, McpToolResult> {
        match arguments {
            Value::Object(map) => Ok(Self {
                tool: tool.to_string(),
                map: map.clone(),
            }),
            Value::Null => Ok(Self {
                tool: tool.to_string(),
                map: Map::new(),
            }),
            _ => Err(tool_error(
                tool,
                "invalid_input",
                "arguments must be a JSON object",
            )),
        }
    }

    fn ensure_no_arguments(mut self) -> Result<(), McpToolResult> {
        self.ensure_only(&[])
    }

    fn ensure_only(&mut self, allowed: &[&str]) -> Result<(), McpToolResult> {
        if let Some(unknown) = self
            .map
            .keys()
            .find(|key| !allowed.contains(&key.as_str()))
            .cloned()
        {
            return Err(field_error(
                &self.tool,
                unknown.clone(),
                format!("unknown argument `{unknown}`"),
            ));
        }
        Ok(())
    }

    fn optional_string(&mut self, key: &str) -> Result<Option<String>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::String(value)) => Ok(Some(value)),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be a string"),
            )),
        }
    }

    fn required_string(&mut self, key: &str) -> Result<String, McpToolResult> {
        self.optional_string(key)?.ok_or_else(|| {
            field_error(
                &self.tool,
                key,
                format!("missing required argument `{key}`"),
            )
        })
    }

    fn optional_bool(&mut self, key: &str) -> Result<Option<bool>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Bool(value)) => Ok(Some(value)),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be a boolean"),
            )),
        }
    }

    fn optional_u32(&mut self, key: &str) -> Result<Option<u32>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Number(number)) => number
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .map(Some)
                .ok_or_else(|| {
                    field_error(
                        &self.tool,
                        key,
                        format!("argument `{key}` must be a non-negative integer that fits in u32"),
                    )
                }),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be a non-negative integer that fits in u32"),
            )),
        }
    }

    fn required_u32(&mut self, key: &str) -> Result<u32, McpToolResult> {
        self.optional_u32(key)?.ok_or_else(|| {
            field_error(
                &self.tool,
                key,
                format!("missing required argument `{key}`"),
            )
        })
    }

    fn optional_u64(&mut self, key: &str) -> Result<Option<u64>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(|| {
                field_error(
                    &self.tool,
                    key,
                    format!("argument `{key}` must be a non-negative integer"),
                )
            }),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be a non-negative integer"),
            )),
        }
    }

    fn optional_i64(&mut self, key: &str) -> Result<Option<i64>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| {
                field_error(
                    &self.tool,
                    key,
                    format!("argument `{key}` must be an integer"),
                )
            }),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be an integer"),
            )),
        }
    }

    fn optional_object(&mut self, key: &str) -> Result<Option<Map<String, Value>>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Object(map)) => Ok(Some(map)),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be an object"),
            )),
        }
    }

    fn optional_array(&mut self, key: &str) -> Result<Option<Vec<Value>>, McpToolResult> {
        match self.map.remove(key) {
            Some(Value::Array(values)) => Ok(Some(values)),
            Some(Value::Null) | None => Ok(None),
            Some(_) => Err(field_error(
                &self.tool,
                key,
                format!("argument `{key}` must be an array"),
            )),
        }
    }

    fn required_array(&mut self, key: &str) -> Result<Vec<Value>, McpToolResult> {
        self.optional_array(key)?.ok_or_else(|| {
            field_error(
                &self.tool,
                key,
                format!("missing required argument `{key}`"),
            )
        })
    }

    fn optional_u32_array(&mut self, key: &str) -> Result<Option<Vec<u32>>, McpToolResult> {
        let Some(values) = self.optional_array(key)? else {
            return Ok(None);
        };
        let mut parsed = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            let parsed_value = value
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .ok_or_else(|| {
                    field_error(
                        &self.tool,
                        format!("{key}[{index}]"),
                        "must be a non-negative integer that fits in u32",
                    )
                })?;
            parsed.push(parsed_value);
        }
        Ok(Some(parsed))
    }

    fn optional_string_array(&mut self, key: &str) -> Result<Option<Vec<String>>, McpToolResult> {
        let Some(values) = self.optional_array(key)? else {
            return Ok(None);
        };
        let mut parsed = Vec::with_capacity(values.len());
        for (index, value) in values.into_iter().enumerate() {
            match value {
                Value::String(text) => parsed.push(text),
                _ => {
                    return Err(field_error(
                        &self.tool,
                        format!("{key}[{index}]"),
                        "must be a string",
                    ));
                }
            }
        }
        Ok(Some(parsed))
    }
}

fn no_argument_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn proposal_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "summary": {
                "type": "string",
                "minLength": 1,
                "description": "Short description shown on the review card."
            },
            "actor": {
                "type": "string",
                "minLength": 1,
                "default": "mcp",
                "description": "Producer recorded on the proposal."
            },
            "change_set_id": {
                "type": "integer",
                "minimum": 0,
                "description": "Proposal id recorded on the ChangeSet; defaults to 0. A caller that \
                                later applies it must pass a unique id."
            },
            "created_at_ms": {
                "type": "integer",
                "description": "Unix timestamp in milliseconds; defaults to 0."
            },
            "ops": {
                "type": "array",
                "minItems": 1,
                "items": change_op_schema(),
                "description": "Operations to validate. Nothing is applied by this tool."
            }
        },
        "required": ["summary", "ops"],
        "additionalProperties": false
    })
}

fn change_op_schema() -> Value {
    let item_id = |description: &str| {
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": u32::MAX,
            "description": description
        })
    };
    let variants = vec![
        op_variant(
            "AddTag",
            json!({
                "item_id": item_id("Affected item id."),
                "tag_id": item_id("Tag id to assign."),
                "suggested": { "type": "boolean" },
                "provenance": provenance_schema()
            }),
            &["item_id", "tag_id", "suggested", "provenance"],
        ),
        op_variant(
            "RemoveTag",
            json!({
                "item_id": item_id("Affected item id."),
                "tag_id": item_id("Tag id to unassign.")
            }),
            &["item_id", "tag_id"],
        ),
        op_variant(
            "AcceptSuggestedTag",
            json!({
                "item_id": item_id("Affected item id."),
                "tag_id": item_id("Suggested tag id to accept.")
            }),
            &["item_id", "tag_id"],
        ),
        op_variant(
            "AddToFolder",
            json!({
                "item_id": item_id("Affected item id."),
                "folder_id": item_id("Destination folder id.")
            }),
            &["item_id", "folder_id"],
        ),
        op_variant(
            "RemoveFromFolder",
            json!({
                "item_id": item_id("Affected item id."),
                "folder_id": item_id("Folder id to leave.")
            }),
            &["item_id", "folder_id"],
        ),
        op_variant(
            "SetRating",
            json!({
                "item_id": item_id("Affected item id."),
                "rating": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_RATING
                }
            }),
            &["item_id", "rating"],
        ),
        op_variant(
            "SetContentRating",
            json!({
                "item_id": item_id("Affected item id."),
                "rating": {
                    "type": "string",
                    "enum": ["Unrated", "Safe", "Suggestive", "Explicit"]
                }
            }),
            &["item_id", "rating"],
        ),
        op_variant(
            "SetFavourite",
            json!({
                "item_id": item_id("Affected item id."),
                "favourite": { "type": "boolean" }
            }),
            &["item_id", "favourite"],
        ),
        op_variant(
            "SetSeen",
            json!({
                "item_id": item_id("Affected item id."),
                "seen": { "type": "boolean" }
            }),
            &["item_id", "seen"],
        ),
        op_variant(
            "SetAnnotation",
            json!({
                "item_id": item_id("Affected item id."),
                "annotation": { "type": ["string", "null"] }
            }),
            &["item_id", "annotation"],
        ),
        op_variant(
            "RenameItem",
            json!({
                "item_id": item_id("Affected item id."),
                "name": { "type": "string", "minLength": 1 }
            }),
            &["item_id", "name"],
        ),
        op_variant(
            "MoveToTrash",
            json!({
                "item_id": item_id("Item id to move to the trash.")
            }),
            &["item_id"],
        ),
        op_variant(
            "RestoreFromTrash",
            json!({
                "item_id": item_id("Item id to restore from the trash.")
            }),
            &["item_id"],
        ),
    ];
    json!({
        "type": "object",
        "description": "One ChangeOp in its canonical externally-tagged serde form, e.g. \
                        {\"SetRating\": {\"item_id\": 3, \"rating\": 5}}.",
        "oneOf": variants
    })
}

fn op_variant(name: &str, properties: Value, required: &[&str]) -> Value {
    let body = json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    });
    let mut wrapper = Map::new();
    wrapper.insert(name.to_string(), body);
    json!({
        "type": "object",
        "properties": wrapper,
        "required": [name],
        "additionalProperties": false
    })
}

fn provenance_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "source": { "type": "string", "minLength": 1 },
            "updated_at_ms": { "type": "integer" },
            "confidence_bps": {
                "type": ["integer", "null"],
                "minimum": 0,
                "maximum": 10000
            }
        },
        "required": ["source", "updated_at_ms"],
        "additionalProperties": false
    })
}

pub(crate) fn tool_definition(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoenix_db::items::ItemRepository;
    use phoenix_db::op_log::OpLogRepository;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn write_file(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(path, body).expect("write fixture file");
    }

    /// Synthetic Eagle library: two nested folders, one tag group, two valid items.
    fn synthetic_library() -> TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();

        write_file(
            &root.join("metadata.json"),
            r##"{
                "folders": [
                    {
                        "id": "FOLDERROOT01",
                        "name": "Root",
                        "children": [{ "id": "FOLDERSUB002", "name": "Sub" }]
                    }
                ],
                "tagsGroups": [
                    { "id": "GROUPGRP0001", "name": "Genre", "tags": ["cat", "dog"], "color": "#FF0000" }
                ],
                "modificationTime": 1234,
                "applicationVersion": "4.0.0"
            }"##,
        );

        write_file(
            &root.join("images/A1.info/metadata.json"),
            r##"{
                "id": "A1",
                "name": "白猫メイド",
                "ext": "jpg",
                "size": 2048,
                "width": 800,
                "height": 600,
                "btime": 1000,
                "mtime": 2000,
                "star": 3,
                "tags": ["cat"],
                "folders": ["FOLDERROOT01"],
                "palettes": [{ "color": [255, 0, 0], "ratio": 0.6 }]
            }"##,
        );
        fs::write(root.join("images/A1.info/白猫メイド.jpg"), b"jpeg-bytes")
            .expect("write item asset");

        write_file(
            &root.join("images/A2.info/metadata.json"),
            r##"{
                "id": "A2",
                "name": "sunset",
                "ext": "png",
                "size": 1024,
                "width": 1024,
                "height": 512,
                "btime": 500,
                "mtime": 500,
                "tags": ["dog"],
                "folders": ["FOLDERSUB002"]
            }"##,
        );
        fs::write(root.join("images/A2.info/sunset.png"), b"png-bytes").expect("write item asset");

        dir
    }

    fn adopted_state() -> (TempDir, DaemonState) {
        let library = synthetic_library();
        let state = DaemonState::open_in_memory().expect("open state");
        state
            .adopt_eagle_library(library.path())
            .expect("adopt library");
        // MCP fails closed without the user's settings file: grant Direct Control explicitly.
        let settings = library.path().join("desktop_settings.json");
        fs::write(
            &settings,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        )
        .expect("write settings");
        (library, state.with_mcp_settings(settings))
    }

    fn call(name: &str, arguments: Value) -> McpToolCall {
        McpToolCall {
            name: name.to_string(),
            arguments,
        }
    }

    fn cached_queries(state: &DaemonState) -> usize {
        state.queries.read().expect("query cache lock").len()
    }

    fn item_row(state: &DaemonState, id: ItemId) -> phoenix_core::Item {
        let db = state.db.lock().expect("db lock");
        db.get_item(id)
            .expect("read item")
            .unwrap_or_else(|| panic!("item {} missing", id.0))
    }

    fn op_log_is_empty(state: &DaemonState) -> bool {
        let db = state.db.lock().expect("db lock");
        db.list_op_log_since(0, 10).expect("op log").is_empty()
    }

    fn assert_ok(result: &McpToolResult) -> &Value {
        assert!(result.ok, "expected success, got {:?}", result.payload);
        &result.payload
    }

    fn assert_tool_error<'a>(result: &'a McpToolResult, code: &str) -> &'a Value {
        assert!(!result.ok, "expected failure, got {:?}", result.payload);
        assert_eq!(result.payload["error"], code, "{}", result.payload);
        &result.payload
    }

    /// Recursively checks that every declared property carries a type (or a nested schema shape).
    fn assert_typed_schema(schema: &Value) {
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, property) in properties {
                assert!(
                    property.get("type").is_some()
                        || property.get("oneOf").is_some()
                        || property.get("properties").is_some(),
                    "property `{name}` is missing a type: {property}"
                );
                assert_typed_schema(property);
            }
        }
        if let Some(items) = schema.get("items") {
            assert_typed_schema(items);
        }
        if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
            for variant in variants {
                assert_typed_schema(variant);
            }
        }
    }

    #[test]
    fn list_mcp_tools_publishes_clean_json_schemas() {
        let tools = list_mcp_tools();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(
            &names[..6],
            &[
                TOOL_STATS,
                TOOL_LIST_FOLDERS,
                TOOL_LIST_TAGS,
                TOOL_SEARCH,
                TOOL_GET_ITEM,
                TOOL_PROPOSE_CHANGE_SET,
            ]
        );
        assert!(names.contains(&TOOL_APPLY_CHANGE_SET));
        assert!(names.contains(&TOOL_UNDO_CHANGE_SET));
        assert!(names.contains(&TOOL_SUZAKU_GET_APP_STATE));
        assert!(names.contains(&TOOL_SUZAKU_NAVIGATE));
        assert!(names.contains(&TOOL_SUZAKU_VIEWER_CONTROL));
        assert!(names.contains(&TOOL_SUZAKU_SETTINGS));
        assert!(names.contains(&TOOL_SUZAKU_PLUGINS));
        assert!(names.contains(&TOOL_SUZAKU_RUN_ACTION));

        for tool in &tools {
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|description| !description.is_empty())
            );
            let schema = &tool["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            if let Some(required) = schema["required"].as_array() {
                let properties = schema["properties"].as_object().expect("properties object");
                for field in required {
                    let field = field.as_str().expect("required field name");
                    assert!(
                        properties.contains_key(field),
                        "required arg `{field}` is not declared"
                    );
                }
            }
            assert_typed_schema(schema);
        }

        let search = &tools[3]["inputSchema"];
        assert_eq!(search["properties"]["limit"]["maximum"], MAX_SEARCH_LIMIT);
        assert_eq!(search["properties"]["limit"]["minimum"], 1);
        assert_eq!(
            search["properties"]["limit"]["default"],
            DEFAULT_SEARCH_LIMIT
        );
        let sort_enum = search["properties"]["sort"]["enum"]
            .as_array()
            .expect("sort enum");
        assert!(sort_enum.contains(&json!("newest")));

        let get_item = &tools[4]["inputSchema"];
        assert_eq!(get_item["required"], json!(["item_id"]));
        assert_eq!(get_item["properties"]["item_id"]["type"], "integer");

        let proposal = &tools[5]["inputSchema"];
        assert_eq!(proposal["required"], json!(["summary", "ops"]));
        assert_eq!(proposal["properties"]["ops"]["minItems"], 1);
        let variants = proposal["properties"]["ops"]["items"]["oneOf"]
            .as_array()
            .expect("operation variants");
        assert_eq!(variants.len(), 13);
        for variant in variants {
            let required = variant["required"].as_array().expect("variant tag");
            assert_eq!(required.len(), 1);
            let tag = required[0].as_str().expect("variant name");
            assert_eq!(variant["additionalProperties"], false);
            assert!(variant["properties"][tag].is_object());
        }
    }

    #[test]
    fn stats_tool_reports_library_counts() {
        let (_library, state) = adopted_state();
        let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_STATS, json!({})));
        let payload = assert_ok(&result);
        let stats = &payload["stats"];
        assert_eq!(stats["epoch"], state.current_epoch());
        assert_eq!(stats["total_items"], 2);
        assert_eq!(stats["total_folders"], 2);
        assert_eq!(stats["total_tags"], 2);
        assert_eq!(stats["total_bytes"], 2048 + 1024);
        assert_eq!(stats["pending_ai_jobs"], 0);
    }

    #[test]
    fn list_folders_and_tags_tools_return_metadata() {
        let (_library, state) = adopted_state();

        let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_LIST_FOLDERS, json!({})));
        let payload = assert_ok(&result);
        assert_eq!(payload["count"], 2);
        let folders = payload["folders"].as_array().expect("folder array");
        assert!(folders.iter().any(|folder| folder["name"] == "Root"));
        let sub = folders
            .iter()
            .find(|folder| folder["name"] == "Sub")
            .expect("sub folder");
        assert_eq!(sub["parent_id"], 1);
        assert_eq!(sub["item_count"], 1);

        let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_LIST_TAGS, json!({})));
        let payload = assert_ok(&result);
        assert_eq!(payload["count"], 2);
        let tags = payload["tags"].as_array().expect("tag array");
        assert!(tags.iter().all(|tag| tag["group_id"] == 1));
        assert!(tags.iter().any(|tag| tag["name"] == "cat"));
        assert!(tags.iter().any(|tag| tag["name"] == "dog"));
    }

    #[test]
    fn search_returns_window_and_releases_query_handles() {
        let (_library, state) = adopted_state();
        assert_eq!(cached_queries(&state), 0);

        let result =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SEARCH, json!({ "query": "白猫" })));
        let payload = assert_ok(&result);
        assert_eq!(payload["total_count"], 1);
        assert_eq!(payload["offset"], 0);
        assert_eq!(payload["limit"], DEFAULT_SEARCH_LIMIT);
        assert_eq!(payload["epoch"], state.current_epoch());
        let items = payload["items"].as_array().expect("item array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "白猫メイド");
        assert_eq!(items[0]["rating"], 3);
        assert_eq!(cached_queries(&state), 0);

        // Structured filters and sorting still release their temporary snapshots.
        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "tags": [1],
                    "kinds": ["image"],
                    "extensions": [".JPG"],
                    "min_rating": 3,
                    "favourite_only": false,
                    "include_trashed": false,
                    "sort": "name"
                }),
            ),
        );
        let payload = assert_ok(&result);
        assert_eq!(payload["total_count"], 1);
        assert_eq!(payload["items"][0]["name"], "白猫メイド");
        assert_eq!(cached_queries(&state), 0);

        // A filter with no hits returns an empty window, not an error.
        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SEARCH, json!({ "min_rating": 4, "sort": "rating" })),
        );
        let payload = assert_ok(&result);
        assert_eq!(payload["total_count"], 0);
        assert!(payload["items"].as_array().expect("items").is_empty());
        assert_eq!(cached_queries(&state), 0);

        // Paging past the first item keeps the reported total and releases the handle.
        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({ "offset": 1, "limit": 1, "sort": "name", "query": "白猫" }),
            ),
        );
        let payload = assert_ok(&result);
        assert_eq!(payload["total_count"], 1);
        assert_eq!(payload["offset"], 1);
        assert_eq!(payload["limit"], 1);
        assert!(payload["items"].as_array().expect("items").is_empty());
        assert_eq!(cached_queries(&state), 0);
    }

    #[test]
    fn invalid_search_arguments_return_structured_errors() {
        let (_library, state) = adopted_state();
        let cases = [
            (json!({ "limit": 0 }), "limit"),
            (json!({ "limit": 201 }), "limit"),
            (json!({ "limit": "10" }), "limit"),
            (json!({ "offset": -1 }), "offset"),
            (json!({ "kinds": ["document"] }), "kinds[0]"),
            (json!({ "tags": ["1"] }), "tags[0]"),
            (json!({ "extensions": ["."] }), "extensions[0]"),
            (json!({ "min_rating": 9 }), "min_rating"),
            (json!({ "sort": "hot" }), "sort"),
            (json!({ "query": "   " }), "query"),
            (json!({ "folder": "Root" }), "folder"),
        ];
        for (arguments, field) in cases {
            let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_SEARCH, arguments));
            let payload = assert_tool_error(&result, "invalid_input");
            assert_eq!(payload["field"], field, "{}", payload);
            assert_eq!(payload["tool"], TOOL_SEARCH);
        }
        assert_eq!(cached_queries(&state), 0);
    }

    #[test]
    fn get_item_tool_returns_item_or_structured_not_found() {
        let (_library, state) = adopted_state();

        let result =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_GET_ITEM, json!({ "item_id": 1 })));
        let payload = assert_ok(&result);
        assert_eq!(payload["item"]["id"], 1);
        assert_eq!(payload["item"]["name"], "白猫メイド");
        assert_eq!(payload["item"]["rating"], 3);
        assert_eq!(payload["item"]["ext"], "jpg");
        assert_eq!(payload["item"]["folders"], json!([1]));

        let result =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_GET_ITEM, json!({ "item_id": 404 })));
        let payload = assert_tool_error(&result, "not_found");
        assert_eq!(payload["tool"], TOOL_GET_ITEM);

        for arguments in [
            json!({}),
            json!({ "item_id": "1" }),
            json!({ "item_id": 1.5 }),
            json!({ "item_id": -1 }),
            json!({ "id": 1 }),
        ] {
            let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_GET_ITEM, arguments));
            let payload = assert_tool_error(&result, "invalid_input");
            assert!(payload["field"].is_string(), "{}", payload);
        }
    }

    #[test]
    fn malformed_argument_envelopes_are_rejected() {
        let (_library, state) = adopted_state();
        for arguments in [json!([1, 2]), json!("stats"), json!(true), json!(7)] {
            let result = dispatch_mcp_tool_with_state(&state, &call(TOOL_STATS, arguments));
            assert_tool_error(&result, "invalid_input");
        }

        // Unknown arguments are rejected even on the no-argument tools.
        for tool in [TOOL_STATS, TOOL_LIST_FOLDERS, TOOL_LIST_TAGS] {
            let result =
                dispatch_mcp_tool_with_state(&state, &call(tool, json!({ "verbose": true })));
            let payload = assert_tool_error(&result, "invalid_input");
            assert_eq!(payload["field"], "verbose");
            assert_eq!(payload["tool"], tool);
        }
    }

    #[test]
    fn propose_change_set_returns_proposal_without_mutating_library() {
        let (_library, state) = adopted_state();
        let epoch_before = state.current_epoch();
        let before = item_row(&state, ItemId(1));
        assert_eq!(before.rating, 3);
        assert_eq!(before.name, "白猫メイド");

        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_PROPOSE_CHANGE_SET,
                json!({
                    "summary": "rate and rename",
                    "ops": [
                        { "SetRating": { "item_id": 1, "rating": 5 } },
                        { "RenameItem": { "item_id": 1, "name": "pretty cat" } }
                    ]
                }),
            ),
        );
        let payload = assert_ok(&result);
        assert_eq!(payload["state"], "Proposed");
        assert_eq!(payload["applied"], false);
        assert_eq!(payload["change_set"]["state"], "Proposed");
        assert_eq!(payload["change_set"]["id"], 0);
        assert_eq!(payload["change_set"]["actor"], "mcp");
        assert_eq!(payload["change_set"]["summary"], "rate and rename");
        assert_eq!(payload["change_set"]["created_at_ms"], 0);
        assert_eq!(
            payload["change_set"]["ops"]
                .as_array()
                .expect("ops array")
                .len(),
            2
        );
        assert_eq!(payload["summary"]["total_ops"], 2);
        assert_eq!(payload["summary"]["affected_items"], 1);
        assert_eq!(payload["summary"]["has_destructive_ops"], false);

        // Proposal-only: epoch, item row, and op log are untouched.
        assert_eq!(state.current_epoch(), epoch_before);
        let after = item_row(&state, ItemId(1));
        assert_eq!(after.rating, 3);
        assert_eq!(after.name, "白猫メイド");
        assert!(op_log_is_empty(&state));
    }

    #[test]
    fn propose_change_set_honours_explicit_metadata_and_destructive_ops() {
        let (_library, state) = adopted_state();
        let epoch_before = state.current_epoch();

        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_PROPOSE_CHANGE_SET,
                json!({
                    "summary": "trash duplicate",
                    "actor": "ai:assistant",
                    "change_set_id": 42,
                    "created_at_ms": 1234,
                    "ops": [{ "MoveToTrash": { "item_id": 2 } }]
                }),
            ),
        );
        let payload = assert_ok(&result);
        assert_eq!(payload["state"], "Proposed");
        assert_eq!(payload["change_set"]["id"], 42);
        assert_eq!(payload["change_set"]["actor"], "ai:assistant");
        assert_eq!(payload["change_set"]["created_at_ms"], 1234);
        assert_eq!(payload["summary"]["has_destructive_ops"], true);

        assert_eq!(state.current_epoch(), epoch_before);
        assert_eq!(item_row(&state, ItemId(2)).trashed_at_ms, None);
        assert!(op_log_is_empty(&state));
    }

    #[test]
    fn propose_change_set_rejects_invalid_operations() {
        let (_library, state) = adopted_state();
        let epoch_before = state.current_epoch();
        let cases = [
            json!({ "summary": "x", "ops": [] }),
            json!({ "summary": "   ", "ops": [{ "SetRating": { "item_id": 1, "rating": 3 } }] }),
            json!({ "ops": [{ "SetRating": { "item_id": 1, "rating": 3 } }] }),
            json!({ "summary": "x" }),
            json!({ "summary": "x", "ops": [{ "SetRating": { "item_id": 1, "rating": 9 } }] }),
            json!({
                "summary": "x",
                "ops": [
                    { "SetRating": { "item_id": 1, "rating": 3 } },
                    { "SetRating": { "item_id": 1, "rating": 4 } }
                ]
            }),
            json!({ "summary": "x", "ops": [{ "RenameItem": { "item_id": 1, "name": "   " } }] }),
            json!({ "summary": "x", "ops": [{ "Nope": { "item_id": 1 } }] }),
            json!({ "summary": "x", "ops": [{ "SetRating": { "item_id": "1", "rating": 3 } }] }),
            json!({
                "summary": "x",
                "ops": [{ "SetRating": { "item_id": 1, "rating": 3 } }],
                "unknown": true
            }),
        ];
        for arguments in cases {
            let result =
                dispatch_mcp_tool_with_state(&state, &call(TOOL_PROPOSE_CHANGE_SET, arguments));
            assert_tool_error(&result, "invalid_input");
        }
        assert_eq!(state.current_epoch(), epoch_before);
        assert_eq!(item_row(&state, ItemId(1)).rating, 3);
        assert!(op_log_is_empty(&state));
    }

    #[test]
    fn stateless_dispatch_lists_tools_and_rejects_stateful_calls() {
        let expected_count = list_mcp_tools().len();
        assert!(expected_count >= 20);

        let listed = dispatch_mcp_tool(&call(TOOL_LIST_TOOLS, json!({})));
        let payload = assert_ok(&listed);
        assert_eq!(
            payload["tools"].as_array().expect("tools").len(),
            expected_count
        );

        let stateful = dispatch_mcp_tool(&call(TOOL_STATS, json!({})));
        let payload = assert_tool_error(&stateful, "unsupported");
        assert_eq!(payload["tool"], TOOL_STATS);
        assert!(
            payload["detail"]
                .as_str()
                .expect("detail")
                .contains("dispatch_mcp_tool_with_state")
        );

        let state = DaemonState::open_in_memory().expect("open state");
        let listed =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_LIST_TOOLS, json!({ "ignored": 1 })));
        let payload = assert_ok(&listed);
        assert_eq!(
            payload["tools"].as_array().expect("tools").len(),
            expected_count
        );
    }

    #[test]
    fn mcp_jsonrpc_initialize_list_call_and_resources_work() {
        let (_library, state) = adopted_state();
        let init = handle_mcp_jsonrpc(
            &state,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        )
        .expect("init response");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "suzaku-mcp");

        // Notifications must return None.
        assert!(
            handle_mcp_jsonrpc(
                &state,
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
            )
            .is_none()
        );

        // tools/list returns full catalogue.
        let list = handle_mcp_jsonrpc(
            &state,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .expect("list response");
        assert_eq!(
            list["result"]["tools"].as_array().expect("tools").len(),
            list_mcp_tools().len()
        );

        // tools/call dispatches phoenix_stats.
        let stats = handle_mcp_jsonrpc(
            &state,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "phoenix_stats", "arguments": {} }
            }),
        )
        .expect("stats response");
        assert_eq!(stats["result"]["isError"], false);
        assert_eq!(
            stats["result"]["structuredContent"]["stats"]["total_items"],
            2
        );

        // resources/read returns JSON stats.
        let res = handle_mcp_jsonrpc(
            &state,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "resources/read",
                "params": { "uri": "suzaku://stats" }
            }),
        )
        .expect("resource response");
        let text = res["result"]["contents"][0]["text"]
            .as_str()
            .expect("resource text");
        assert!(text.contains("\"total_items\": 2"));
    }

    #[test]
    fn desktop_control_bridge_round_trips_commands() {
        let (_library, state) = adopted_state();
        let bridge = state.desktop_bridge.clone();
        // Prime the bridge as connected before enqueueing (fail-fast when no desktop polls).
        assert!(bridge.drain_pending().is_empty());
        let worker = std::thread::spawn(move || {
            let mut waited = 0;
            while waited < 200 {
                let cmds = bridge.drain_pending();
                if let Some((id, action)) = cmds.into_iter().next() {
                    bridge.complete(
                        &id,
                        json!({
                            "ok": true,
                            "summary": format!("handled {}", action["type"].as_str().unwrap_or("?")),
                            "data": action,
                        }),
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
                waited += 1;
            }
        });
        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_NAVIGATE, json!({ "target": "trash" })),
        );
        worker.join().expect("bridge worker");
        let payload = assert_ok(&result);
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["data"]["type"], "navigate");
        assert_eq!(payload["data"]["target"], "trash");
    }

    #[test]
    fn suzaku_search_forwards_the_query_and_echoes_the_shared_dsl_parse() {
        let (_library, state) = adopted_state();
        let bridge = state.desktop_bridge.clone();
        assert!(bridge.drain_pending().is_empty());
        let worker = std::thread::spawn(move || {
            for _ in 0..200 {
                if let Some((id, action)) = bridge.drain_pending().into_iter().next() {
                    bridge.complete(&id, json!({ "ok": true, "data": action }));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let query = "tag:vermilion -#blur ext:WEBP rating:<=4 is:fav sort:name 白猫";
        let result = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_SEARCH, json!({ "query": query })),
        );
        worker.join().expect("bridge worker");
        let payload = assert_ok(&result);
        assert_eq!(payload["data"]["type"], "set_search");
        assert_eq!(
            payload["data"]["query"], query,
            "the raw query reaches the desktop"
        );
        let parsed = &payload["parsed"];
        assert_eq!(parsed["include_tags"], json!(["vermilion"]));
        assert_eq!(parsed["exclude_tags"], json!(["blur"]));
        assert_eq!(parsed["extensions"], json!(["webp"]));
        assert_eq!(parsed["max_rating"], 4);
        assert_eq!(parsed["min_rating"], Value::Null);
        assert_eq!(parsed["favourite_only"], true);
        assert_eq!(parsed["sort"], json!({ "key": "name", "dir": "asc" }));
        assert_eq!(parsed["text"], "白猫");

        // An empty query still forwards (it clears the desktop search).
        let bridge = state.desktop_bridge.clone();
        let worker = std::thread::spawn(move || {
            for _ in 0..200 {
                if let Some((id, action)) = bridge.drain_pending().into_iter().next() {
                    bridge.complete(&id, json!({ "ok": true, "data": action }));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let cleared =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SUZAKU_SEARCH, json!({ "query": "" })));
        worker.join().expect("bridge worker");
        let payload = assert_ok(&cleared);
        assert_eq!(payload["data"]["query"], "");
        assert_eq!(payload["parsed"]["text"], Value::Null);

        // Arguments are validated before anything is forwarded.
        let bad =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SUZAKU_SEARCH, json!({ "query": 3 })));
        assert!(!bad.ok);
        let extra = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_SEARCH, json!({ "query": "x", "nope": 1 })),
        );
        assert!(!extra.ok);
    }

    #[test]
    fn mcp_policy_enforces_disabled_and_read_only_settings() {
        let (_library, state) = adopted_state();
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings = data_dir.path().join("desktop_settings.json");
        let state = state.with_mcp_settings(settings.clone());

        // ProposeChangeSet blocks direct phoenix_apply_change_set while allowing phoenix_stats.
        fs::write(
            &settings,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "ProposeChangeSet" }"#,
        )
        .expect("write settings");
        let stats = dispatch_mcp_tool_with_state(&state, &call(TOOL_STATS, json!({})));
        assert!(stats.ok);
        let apply = dispatch_mcp_tool_with_state(&state, &call(TOOL_APPLY_CHANGE_SET, rate_one()));
        assert_tool_error(&apply, "forbidden");
        let undo = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_UNDO_CHANGE_SET, json!({ "change_set_id": 1 })),
        );
        assert_tool_error(&undo, "forbidden");

        // ReadOnly blocks direct writes too.
        fs::write(
            &settings,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "ReadOnly" }"#,
        )
        .expect("write settings");
        let apply = dispatch_mcp_tool_with_state(&state, &call(TOOL_APPLY_CHANGE_SET, rate_one()));
        assert_tool_error(&apply, "forbidden");

        // mcp_enabled: false blocks tools outright.
        fs::write(
            &settings,
            r#"{ "mcp_enabled": false, "mcp_write_mode": "DirectControl" }"#,
        )
        .expect("write settings");
        let stats_disabled = dispatch_mcp_tool_with_state(&state, &call(TOOL_STATS, json!({})));
        assert_tool_error(&stats_disabled, "disabled");
        assert_eq!(item_row(&state, ItemId(1)).rating, 3);
    }

    fn rate_one() -> Value {
        json!({
            "summary": "rate",
            "ops": [{ "SetRating": { "item_id": 1, "rating": 5 } }]
        })
    }

    /// Settings that are absent or cannot be trusted refuse every MCP call: reads, resources and
    /// writes. Only `list_tools` (the static catalogue) still answers.
    #[test]
    fn mcp_policy_fails_closed_on_missing_or_untrusted_settings() {
        let (_library, state) = adopted_state();
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings = data_dir.path().join("desktop_settings.json");

        let assert_closed = |state: &DaemonState, case: &str| {
            let stats = dispatch_mcp_tool_with_state(state, &call(TOOL_STATS, json!({})));
            assert!(!stats.ok, "{case}: stats must be refused");
            assert_eq!(stats.payload["error"], "disabled", "{case}");
            let apply =
                dispatch_mcp_tool_with_state(state, &call(TOOL_APPLY_CHANGE_SET, rate_one()));
            assert!(!apply.ok, "{case}: apply must be refused");
            let resource = handle_mcp_jsonrpc(
                state,
                &json!({
                    "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                    "params": { "uri": "suzaku://stats" }
                }),
            )
            .expect("reply");
            assert!(
                resource.to_string().contains("disabled"),
                "{case}: resource read must be refused: {resource}"
            );
            let listed = dispatch_mcp_tool_with_state(state, &call(TOOL_LIST_TOOLS, json!({})));
            assert!(listed.ok, "{case}: the catalogue stays readable");
            assert_eq!(item_row(state, ItemId(1)).rating, 3, "{case}");
        };

        // No settings path configured at all.
        let mut unconfigured = state.clone();
        unconfigured.mcp_settings = None;
        assert_closed(&unconfigured, "no path");

        let state = state.with_mcp_settings(settings.clone());
        // Missing file (also: a daemon whose runtime dir moved with an explicit --db).
        assert_closed(&state, "missing file");

        // Unreadable: a directory where the file should be.
        fs::create_dir(&settings).expect("dir in place of file");
        assert_closed(&state, "unreadable");
        fs::remove_dir(&settings).expect("remove dir");

        for (case, body) in [
            ("malformed", "{ not json"),
            ("empty", ""),
            ("not an object", "[]"),
            ("enabled wrong type", r#"{ "mcp_enabled": "yes" }"#),
            ("enabled null", r#"{ "mcp_enabled": null }"#),
            (
                "unknown write mode",
                r#"{ "mcp_enabled": true, "mcp_write_mode": "Everything" }"#,
            ),
            (
                "write mode wrong type",
                r#"{ "mcp_enabled": true, "mcp_write_mode": 2 }"#,
            ),
            // Aliases the desktop does not know: it would load them as Direct Control.
            (
                "alias FullControl",
                r#"{ "mcp_enabled": true, "mcp_write_mode": "FullControl" }"#,
            ),
            (
                "alias ProposeOnly",
                r#"{ "mcp_enabled": true, "mcp_write_mode": "ProposeOnly" }"#,
            ),
            (
                "lowercase variant",
                r#"{ "mcp_enabled": true, "mcp_write_mode": "readonly" }"#,
            ),
        ] {
            fs::write(&settings, body).expect("write settings");
            assert_closed(&state, case);
        }
    }

    /// Fields the file leaves out take the desktop's defaults (enabled, Direct Control): that is
    /// what Suzaku Desktop itself loads and shows for them.
    #[test]
    fn mcp_policy_parser_uses_desktop_defaults_for_absent_fields() {
        let open = McpPolicy {
            enabled: true,
            full_control: true,
        };
        assert_eq!(parse_mcp_policy("{}"), open);
        assert_eq!(parse_mcp_policy(r#"{ "dark": true }"#), open);
        assert_eq!(
            parse_mcp_policy(r#"{ "mcp_write_mode": "ReadOnly" }"#),
            McpPolicy {
                enabled: true,
                full_control: false,
            }
        );
        assert_eq!(
            parse_mcp_policy(r#"{ "mcp_enabled": false }"#),
            McpPolicy {
                enabled: false,
                full_control: true,
            }
        );
        assert_eq!(parse_mcp_policy("null"), McpPolicy::CLOSED);
        // A BOM from a hand edit is tolerated, like the desktop's loader does.
        assert_eq!(
            parse_mcp_policy("\u{feff}{ \"mcp_write_mode\": \"ProposeChangeSet\" }"),
            McpPolicy {
                enabled: true,
                full_control: false,
            }
        );
    }

    /// Desktop tools that always write are refused by the daemon itself outside Direct Control,
    /// at once and without the desktop; view tools still go to the desktop, which applies the
    /// same policy per action.
    #[test]
    fn always_writing_desktop_tools_need_direct_control_in_the_daemon_too() {
        let (_library, state) = adopted_state();
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings = data_dir.path().join("desktop_settings.json");
        let state = state.with_mcp_settings(settings.clone());
        let writes = [
            call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({ "item_ids": [1], "rating": 5 }),
            ),
            call(TOOL_SUZAKU_SET_THEME, json!({ "dark": true })),
            call(TOOL_SUZAKU_AUTO_TAG, json!({ "item_ids": [1] })),
            call(TOOL_SUZAKU_PLUGINS, json!({ "action": "list" })),
            call(
                TOOL_SUZAKU_SETTINGS,
                json!({ "key": "dark", "value": "true" }),
            ),
            call(
                TOOL_ADD_COMMENT,
                json!({ "item_id": 1, "annotation": "no" }),
            ),
            call(
                TOOL_UPDATE_COMMENT,
                json!({ "item_id": 1, "comment_id": "X", "annotation": "no" }),
            ),
            call(
                TOOL_REMOVE_COMMENT,
                json!({ "item_id": 1, "comment_id": "X" }),
            ),
        ];
        for mode in ["ReadOnly", "ProposeChangeSet"] {
            fs::write(
                &settings,
                format!(r#"{{ "mcp_enabled": true, "mcp_write_mode": "{mode}" }}"#),
            )
            .expect("write settings");
            for write in &writes {
                let res = dispatch_mcp_tool_with_state(&state, write);
                let payload = assert_tool_error(&res, "forbidden");
                assert_eq!(payload["tool"], write.name.as_str(), "{mode}");
            }
            // Nothing reached the desktop queue.
            assert!(state.desktop_bridge.drain_pending().is_empty(), "{mode}");
        }
    }

    #[test]
    fn comment_tools_write_undoable_change_sets_and_reads_stay_open_read_only() {
        let (_library, state) = adopted_state();
        let added = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_ADD_COMMENT,
                json!({ "item_id": 1, "annotation": "collar", "x": 1, "y": 2, "width": 3, "height": 4 }),
            ),
        );
        let payload = assert_ok(&added).clone();
        assert_eq!(payload["comment"]["kind"], "region");
        let comment_id = payload["comment"]["id"].as_str().expect("id").to_string();
        let change_set_id = payload["change_set_id"].as_u64().expect("change set id");

        let updated = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_UPDATE_COMMENT,
                json!({ "item_id": 1, "comment_id": comment_id, "seconds": 3.5, "kind": "time" }),
            ),
        );
        assert_eq!(assert_ok(&updated)["comment"]["duration"], 3.5);

        // Bad input and unknown ids are reported, not written.
        let bad = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_ADD_COMMENT,
                json!({ "item_id": 1, "annotation": "x", "x": 1 }),
            ),
        );
        assert_tool_error(&bad, "invalid_input");
        let missing = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_REMOVE_COMMENT,
                json!({ "item_id": 1, "comment_id": "NOPE" }),
            ),
        );
        assert_tool_error(&missing, "not_found");
        let fixed_id = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_ADD_COMMENT,
                json!({ "item_id": 1, "annotation": "x", "comment_id": "MINE" }),
            ),
        );
        assert_tool_error(&fixed_id, "invalid_input");

        // ReadOnly still lists, but refuses writes.
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings = data_dir.path().join("desktop_settings.json");
        fs::write(&settings, r#"{ "mcp_write_mode": "ReadOnly" }"#).expect("settings");
        let read_only = state.clone().with_mcp_settings(settings);
        let listed = dispatch_mcp_tool_with_state(
            &read_only,
            &call(TOOL_LIST_COMMENTS, json!({ "item_id": 1 })),
        );
        let listed = assert_ok(&listed);
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["comments"][0]["kind"], "time");
        let refused = dispatch_mcp_tool_with_state(
            &read_only,
            &call(
                TOOL_REMOVE_COMMENT,
                json!({ "item_id": 1, "comment_id": comment_id }),
            ),
        );
        assert_tool_error(&refused, "forbidden");

        // Undo the remove, then the update: the region comment is back as it was added.
        let update_id = assert_ok(&updated)["change_set_id"].as_u64().expect("id");
        let removed = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_REMOVE_COMMENT,
                json!({ "item_id": 1, "comment_id": comment_id }),
            ),
        );
        let removed_id = assert_ok(&removed)["change_set_id"].as_u64().expect("id");
        for id in [removed_id, update_id] {
            let undo = dispatch_mcp_tool_with_state(
                &state,
                &call(TOOL_UNDO_CHANGE_SET, json!({ "change_set_id": id })),
            );
            assert_ok(&undo);
        }
        let listed = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_COMMENTS, json!({ "item_id": 1 })),
        );
        let listed = assert_ok(&listed);
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["comments"][0]["kind"], "region");
        assert_eq!(listed["comments"][0]["annotation"], "collar");

        // Undoing the add removes it.
        let undo = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_UNDO_CHANGE_SET,
                json!({ "change_set_id": change_set_id }),
            ),
        );
        assert_ok(&undo);
        let listed = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_COMMENTS, json!({ "item_id": 1 })),
        );
        assert_eq!(assert_ok(&listed)["count"], 0);
    }

    #[test]
    fn suzaku_plugins_remaps_op_to_action_for_desktop_manage_plugin() {
        let payload = build_desktop_plugin_action(&call(
            TOOL_SUZAKU_PLUGINS,
            json!({ "op": "run", "plugin_id": "demo-plugin", "action_id": "export" }),
        ))
        .expect("valid plugin action");
        assert_eq!(
            payload,
            json!({
                "type": "manage_plugin",
                "action": "run",
                "plugin_id": "demo-plugin",
                "action_id": "export"
            })
        );
        assert!(payload.get("op").is_none());

        // Invalid op is rejected.
        let bad =
            build_desktop_plugin_action(&call(TOOL_SUZAKU_PLUGINS, json!({ "op": "uninstall" })))
                .expect_err("invalid op");
        assert_tool_error(&bad, "invalid_input");

        // End-to-end through the live desktop bridge verifies Desktop receives `"action"` not `"op"`.
        let (_library, state) = adopted_state();
        let bridge = state.desktop_bridge.clone();
        // Register desktop as connected.
        let _ = bridge.drain_pending();
        let worker_bridge = bridge.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..100 {
                let pending = worker_bridge.drain_pending();
                if let Some((cmd_id, action)) = pending.into_iter().next() {
                    assert_eq!(action["type"], json!("manage_plugin"));
                    assert_eq!(action["action"], json!("list"));
                    assert!(action.get("op").is_none());
                    worker_bridge.complete(&cmd_id, json!({ "plugins": [] }));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("desktop bridge never received manage_plugin action");
        });
        let res = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_PLUGINS, json!({ "op": "list" })),
        );
        assert_eq!(assert_ok(&res)["plugins"], json!([]));
        handle.join().expect("bridge worker");
    }

    #[test]
    fn mcp_comment_writes_and_apply_change_set_reject_locked_items() {
        let (_library, state) = adopted_state();
        // Lock folder 1 (which owns item 1 in adopted_state).
        {
            let db = state.db.lock().expect("lock db");
            db.conn()
                .execute(
                    "UPDATE folders SET eagle_extra_json = '{\"password\":\"mcp-lock\"}' WHERE id = 1",
                    [],
                )
                .expect("lock folder 1");
            // Seed a comment directly on item 1 to verify update/remove cannot probe or mutate it.
            phoenix_db::comments::upsert_comment(
                db.conn(),
                &phoenix_core::ItemComment {
                    id: "c-locked".into(),
                    item_id: ItemId(1),
                    anchor: phoenix_core::CommentAnchor::Item,
                    text: "secret note".into(),
                    created_at_ms: 100,
                    modified_at_ms: 100,
                    eagle_extra_json: None,
                },
            )
            .expect("seed comment");
        }

        let add = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_ADD_COMMENT,
                json!({ "item_id": 1, "annotation": "probe" }),
            ),
        );
        assert_tool_error(&add, "forbidden");

        let upd = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_UPDATE_COMMENT,
                json!({ "item_id": 1, "comment_id": "c-locked", "annotation": "tamper" }),
            ),
        );
        assert_tool_error(&upd, "forbidden");

        let rem = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_REMOVE_COMMENT,
                json!({ "item_id": 1, "comment_id": "c-locked" }),
            ),
        );
        assert_tool_error(&rem, "forbidden");

        // Guarded `suzaku_apply_change_set` also rejects ops touching locked items.
        let apply = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_APPLY_CHANGE_SET,
                json!({
                    "summary": "rate locked item",
                    "ops": [{ "SetRating": { "item_id": 1, "rating": 5 } }]
                }),
            ),
        );
        assert_tool_error(&apply, "forbidden");
    }

    #[test]
    fn mcp_get_item_exposes_ocr_and_exif_and_query_and_tag_tools_work() {
        let (_library, state) = adopted_state();
        // Seed OCR text and GPS EXIF on item 1.
        {
            let db = state.db.lock().expect("lock db");
            phoenix_db::ocr::upsert_item_ocr(
                db.conn(),
                &phoenix_db::ocr::ItemOcrRow::from_extracted(
                    ItemId(1),
                    10,
                    20,
                    "Suzaku MCP OCR Receipt",
                    "tesseract",
                    500,
                ),
            )
            .expect("seed ocr");
            phoenix_db::exif::upsert_item_exif(
                db.conn(),
                &phoenix_db::exif::ItemExifRow {
                    item_id: ItemId(1),
                    file_mtime_ns: 10,
                    file_size: 20,
                    has_exif: true,
                    camera_make: Some("Sony".into()),
                    camera_model: Some("A7RV".into()),
                    camera_label: Some("Sony A7RV".into()),
                    lens_model: Some("FE 35mm F1.4 GM".into()),
                    iso: Some(200),
                    aperture: Some(1.4),
                    focal_length_mm: Some(35.0),
                    focal_length_35mm: Some(35),
                    exposure_secs: Some(0.004),
                    exposure_label: Some("1/250s".into()),
                    taken_at: Some("2026:01:01 12:00:00".into()),
                    gps_lat: Some(35.6812),
                    gps_lon: Some(139.7671),
                    gps_alt_m: Some(12.0),
                    gps_probed: true,
                    indexed_at_ms: 500,
                },
            )
            .expect("seed exif");
        }

        // 1. `suzaku_get_item` returns `ocr_text`, `ocr_engine`, and `exif` (incl. GPS).
        let got =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_GET_ITEM, json!({ "item_id": 1 })));
        let got = assert_ok(&got);
        assert_eq!(got["ocr_text"], json!("Suzaku MCP OCR Receipt"));
        assert_eq!(got["ocr_engine"], json!("tesseract"));
        assert_eq!(got["exif"]["camera"], json!("Sony A7RV"));
        assert_eq!(got["exif"]["gpsLatitude"], json!(35.6812));
        assert_eq!(got["exif"]["gpsLongitude"], json!(139.7671));

        // 2. `suzaku_create_tag` & `suzaku_set_tag_parent` create & reparent tags cleanly.
        let parent = dispatch_mcp_tool_with_state(
            &state,
            &call("suzaku_create_tag", json!({ "name": "mcp_parent" })),
        );
        let parent_id = assert_ok(&parent)["tags"][0]["id"]
            .as_u64()
            .expect("parent id");

        let child = dispatch_mcp_tool_with_state(
            &state,
            &call(
                "suzaku_create_tag",
                json!({ "name": "mcp_child", "parent": parent_id }),
            ),
        );
        assert_eq!(assert_ok(&child)["tags"][0]["parentId"], json!(parent_id));

        let promoted = dispatch_mcp_tool_with_state(
            &state,
            &call(
                "suzaku_set_tag_parent",
                json!({ "tag": "mcp_child", "parent": null }),
            ),
        );
        assert_eq!(assert_ok(&promoted)["tags"][0]["parentId"], Value::Null);

        let reparented = dispatch_mcp_tool_with_state(
            &state,
            &call(
                "suzaku_set_tag_parent",
                json!({ "tag": "mcp_child", "parent": "mcp_parent" }),
            ),
        );
        assert_eq!(
            assert_ok(&reparented)["tags"][0]["parentId"],
            json!(parent_id)
        );

        // 3. `suzaku_query` extended filters: has_gps, gps_bbox, dsl, max_rating, shape, after_ms/before_ms,
        //    untagged_only, unsorted_only, exact_tags, exclude_tags.
        let gps_hit = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "has_gps": true,
                    "gps_bbox": {
                        "min_lat": 35.0,
                        "min_lon": 139.0,
                        "max_lat": 36.0,
                        "max_lon": 140.0
                    }
                }),
            ),
        );
        let gps_hit = assert_ok(&gps_hit);
        assert_eq!(gps_hit["total_count"], json!(1));
        assert_eq!(gps_hit["items"][0]["id"], json!(1));

        let gps_miss =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SEARCH, json!({ "has_gps": false })));
        let gps_miss_ids: Vec<u64> = assert_ok(&gps_miss)["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["id"].as_u64())
            .collect();
        assert!(!gps_miss_ids.contains(&1));

        let dsl_hit = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "dsl": "has:gps Receipt",
                    "max_rating": 5,
                    "after_ms": 0
                }),
            ),
        );
        assert_eq!(assert_ok(&dsl_hit)["total_count"], json!(1));

        let unsorted = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SEARCH, json!({ "unsorted_only": true })),
        );
        assert!(assert_ok(&unsorted)["total_count"].is_u64());
    }

    #[test]
    fn suzaku_query_random_sort_and_dsl_filter_intersection() {
        let (_library, state) = adopted_state();
        {
            let db = state.db.lock().expect("lock db");
            let exif = phoenix_db::exif::ItemExifRow {
                item_id: ItemId(1),
                file_mtime_ns: 100,
                file_size: 200,
                has_exif: true,
                camera_make: Some("Canon".into()),
                camera_model: Some("R5".into()),
                camera_label: Some("Canon R5".into()),
                lens_model: None,
                iso: None,
                aperture: None,
                focal_length_mm: None,
                focal_length_35mm: None,
                exposure_secs: None,
                exposure_label: None,
                taken_at: None,
                gps_lat: Some(35.6762),
                gps_lon: Some(139.6503),
                gps_alt_m: None,
                gps_probed: true,
                indexed_at_ms: 500,
            };
            phoenix_db::exif::upsert_item_exif(db.conn(), &exif).expect("upsert exif");
        }

        // M2: `sort: "random"` with extended filters AND `dsl: "sort:random"` both succeed cleanly
        // without SQLite `^` operator syntax errors.
        let random_ext = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "sort": "random",
                    "has_gps": true,
                    "max_rating": 5
                }),
            ),
        );
        let random_ext = assert_ok(&random_ext);
        assert_eq!(random_ext["total_count"], json!(1));
        assert_eq!(random_ext["items"][0]["id"], json!(1));

        let random_dsl = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "dsl": "sort:random has:gps"
                }),
            ),
        );
        let random_dsl = assert_ok(&random_dsl);
        assert_eq!(random_dsl["total_count"], json!(1));

        // L4: Contradictory explicit params + DSL filters intersect to an empty result rather than
        // one silently overriding the other.
        let kind_conflict = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "kinds": ["video"],
                    "dsl": "kind:image"
                }),
            ),
        );
        assert_eq!(assert_ok(&kind_conflict)["total_count"], json!(0));
        assert_eq!(assert_ok(&kind_conflict)["items"], json!([]));

        let gps_conflict = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "has_gps": false,
                    "dsl": "has:gps"
                }),
            ),
        );
        assert_eq!(assert_ok(&gps_conflict)["total_count"], json!(0));
        assert_eq!(assert_ok(&gps_conflict)["items"], json!([]));

        let bbox_conflict = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SEARCH,
                json!({
                    "has_gps": false,
                    "gps_bbox": {
                        "min_lat": 35.0,
                        "min_lon": 139.0,
                        "max_lat": 36.0,
                        "max_lon": 140.0
                    }
                }),
            ),
        );
        assert_eq!(assert_ok(&bbox_conflict)["total_count"], json!(0));
    }

    #[test]
    fn unknown_tools_are_reported_as_unsupported() {
        let (_library, state) = adopted_state();
        let result = dispatch_mcp_tool_with_state(&state, &call("phoenix_nope", json!({})));
        let payload = assert_tool_error(&result, "unsupported");
        assert_eq!(payload["tool"], "phoenix_nope");
        assert!(
            payload["message"]
                .as_str()
                .expect("message")
                .contains("phoenix_nope")
        );
    }

    #[test]
    fn mcp_parse_query_and_search_enforce_panoramic_ratio() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("desktop_settings.json");
        fs::write(
            &settings,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl" }"#,
        )
        .unwrap();
        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_mcp_settings(settings);
        {
            let db = state.lock_db().unwrap();
            for (id, name, w, h) in [
                (1u32, "hd_16_9", 1920u32, 1080u32),
                (2, "photo_4_3", 1200, 900),
                (3, "pano_exact", 2000, 1000),
                (4, "pano_wide", 3600, 1200),
                (5, "portrait", 1000, 2200),
            ] {
                db.conn()
                    .execute(
                        "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms)
                         VALUES (?1, ?2, ?3, 'jpg', 'image', 100, ?4, ?5, ?1, ?1)",
                        rusqlite::params![id, format!("MCPPANO{id:05}"), name, w, h],
                    )
                    .unwrap();
            }
        }

        // `parsed_query_json` surfaces `panoramic: true` for panoramic aliases and `false` for landscape.
        for expr in ["shape:panoramic", "shape:panorama", "shape:pano"] {
            let parsed = parsed_query_json(&ParsedQuery::parse_lenient(expr));
            assert_eq!(parsed["panoramic"], json!(true), "{expr}");
            assert_eq!(parsed["shape"], json!("landscape"), "{expr}");
        }
        let landscape = parsed_query_json(&ParsedQuery::parse_lenient("shape:landscape"));
        assert_eq!(landscape["panoramic"], json!(false));
        assert_eq!(landscape["shape"], json!("landscape"));

        let ids_of = |v: &Value| -> Vec<String> {
            let mut out: Vec<String> = v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["name"].as_str().unwrap().to_string())
                .collect();
            out.sort();
            out
        };

        // Both DSL (`shape:panoramic` / `panorama` / `pano`) and explicit `shape: "panoramic"` match >= 2:1 only.
        for args in [
            json!({ "dsl": "shape:panoramic" }),
            json!({ "dsl": "shape:panorama" }),
            json!({ "dsl": "shape:pano" }),
            json!({ "shape": "panoramic" }),
        ] {
            let outcome = dispatch_mcp_tool_with_state(&state, &call(TOOL_SEARCH, args.clone()));
            let res = assert_ok(&outcome);
            assert_eq!(
                ids_of(res),
                vec!["pano_exact".to_string(), "pano_wide".to_string()],
                "args={args}"
            );
        }

        // Explicit `shape: "landscape"` still includes 16:9 and 4:3 alongside panoramic.
        let land_outcome = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SEARCH, json!({ "shape": "landscape" })),
        );
        let land_res = assert_ok(&land_outcome);
        assert_eq!(land_res["total_count"], json!(4));
    }

    #[test]
    fn suzaku_mcp_tools_work_headlessly_without_desktop_open() {
        let (_library, state) = adopted_state();
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings_path = data_dir.path().join("desktop_settings.json");
        fs::write(
            &settings_path,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl", "dark": true, "custom_keep": 42 }"#,
        )
        .expect("write settings");
        let state = state.with_mcp_settings(settings_path.clone());
        assert!(!state.desktop_bridge.is_desktop_connected());

        // 1. suzaku_get_app_state succeeds headlessly with daemon stats and policy.
        let app_state =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SUZAKU_GET_APP_STATE, json!({})));
        let app_payload = assert_ok(&app_state);
        assert_eq!(app_payload["desktop_connected"], json!(false));
        assert_eq!(app_payload["mode"], json!("daemon"));
        assert_eq!(app_payload["stats"]["total_items"], json!(2));

        // 2. suzaku_search runs DSL directly against SQLite when Desktop is closed.
        let search = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_SEARCH, json!({ "query": "rating:>=3" })),
        );
        let search_payload = assert_ok(&search);
        assert_eq!(search_payload["desktop_connected"], json!(false));
        assert_eq!(search_payload["mode"], json!("daemon"));
        assert_eq!(search_payload["parsed"]["min_rating"], json!(3));
        assert!(search_payload["total_count"].as_u64().unwrap_or(0) >= 1);

        // 3. suzaku_mutate_items requires explicit item_ids headlessly and rejects missing items
        //    without creating orphan tags.
        let missing_ids = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_SUZAKU_MUTATE_ITEMS, json!({ "rating": 5 })),
        );
        assert_tool_error(&missing_ids, "invalid_input");

        let bad_item = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({ "item_ids": [999999], "add_tags": ["should_not_exist"] }),
            ),
        );
        assert_tool_error(&bad_item, "not_found");
        let tags_after_bad = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_TAGS, json!({ "query": "should_not_exist" })),
        );
        assert_eq!(assert_ok(&tags_after_bad)["count"], json!(0));

        // 4. suzaku_mutate_items applies an undoable ChangeSet directly in daemon mode.
        let mutated = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({
                    "item_ids": [1],
                    "rating": 5,
                    "favourite": true,
                    "add_tags": ["headless_tag"]
                }),
            ),
        );
        let mutated_payload = assert_ok(&mutated);
        assert_eq!(mutated_payload["desktop_connected"], json!(false));
        assert_eq!(mutated_payload["applied"], json!(true));
        let cs_id = mutated_payload["change_set_id"]
            .as_u64()
            .expect("change_set_id");
        let updated_item = item_row(&state, ItemId(1));
        assert_eq!(updated_item.rating, 5);
        assert!(updated_item.favourite);

        // Undo works cleanly on the headless mutation.
        let undone = dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_UNDO_CHANGE_SET, json!({ "change_set_id": cs_id })),
        );
        assert_eq!(assert_ok(&undone)["undone"], json!(true));
        assert_eq!(item_row(&state, ItemId(1)).rating, 3);

        // 5. suzaku_settings reads and updates safe keys atomically while preserving unrelated keys
        //    and blocking security-sensitive keys.
        let read_settings =
            dispatch_mcp_tool_with_state(&state, &call(TOOL_SUZAKU_SETTINGS, json!({})));
        let read_payload = assert_ok(&read_settings);
        assert_eq!(read_payload["desktop_connected"], json!(false));
        assert_eq!(read_payload["settings"]["dark"], json!(true));

        let blocked = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_SETTINGS,
                json!({ "key": "mcp_enabled", "value": "false" }),
            ),
        );
        assert_tool_error(&blocked, "forbidden");

        let updated = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_SETTINGS,
                json!({ "key": "subfolders_expanded", "value": "false" }),
            ),
        );
        let updated_payload = assert_ok(&updated);
        assert_eq!(updated_payload["key"], json!("subfolders_expanded_default"));
        assert_eq!(updated_payload["value"], json!(false));
        let persisted: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).expect("read settings"))
                .expect("parse settings");
        assert_eq!(persisted["subfolders_expanded_default"], json!(false));
        assert_eq!(persisted["custom_keep"], json!(42));
    }

    #[test]
    fn list_folders_and_tags_support_filtering_and_pagination() {
        let (_library, state) = adopted_state();
        let all = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_FOLDERS, json!({})),
        ))
        .clone();
        let total = all["count"].as_u64().unwrap_or(0);
        assert!(total >= 1);

        let paged = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_FOLDERS, json!({ "offset": 0, "limit": 1 })),
        ))
        .clone();
        assert_eq!(paged["count"], json!(1));
        assert_eq!(paged["total_count"], json!(total));

        let tags_paged = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_TAGS, json!({ "offset": 0, "limit": 1 })),
        ))
        .clone();
        assert_eq!(tags_paged["count"], json!(1));
        assert!(tags_paged["total_count"].as_u64().unwrap_or(0) >= 1);
    }

    #[test]
    fn headless_mutate_validates_atomically_trims_and_rejects_bad_settings_args() {
        let (_library, state) = adopted_state();
        let data_dir = tempfile::tempdir().expect("data dir");
        let settings_path = data_dir.path().join("desktop_settings.json");
        fs::write(
            &settings_path,
            r#"{ "mcp_enabled": true, "mcp_write_mode": "DirectControl", "dark": true }"#,
        )
        .expect("write settings");
        let state = state.with_mcp_settings(settings_path);

        // Blank rename + url + add_tags must reject BEFORE mutating url or creating tags.
        let before_url = item_row(&state, ItemId(1)).url.clone();
        let bad = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({
                    "item_ids": [1],
                    "rename": "   ",
                    "url": "https://should-not-commit.example",
                    "add_tags": ["should_not_be_created"]
                }),
            ),
        );
        assert_tool_error(&bad, "invalid_input");
        assert_eq!(item_row(&state, ItemId(1)).url, before_url);
        let orphan_tags = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(TOOL_LIST_TAGS, json!({ "query": "should_not_be_created" })),
        ))
        .clone();
        assert_eq!(orphan_tags["count"], json!(0));

        // trash + restore conflict and overlapping add_tags/remove_tags are rejected cleanly.
        let conflict = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({ "item_ids": [1], "trash": true, "restore": true }),
            ),
        );
        assert_tool_error(&conflict, "invalid_input");
        let tag_overlap = dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({ "item_ids": [1], "add_tags": ["Foo"], "remove_tags": ["foo"] }),
            ),
        );
        assert_tool_error(&tag_overlap, "invalid_input");

        // Case-insensitive duplicate add_tags deduplicate cleanly; whitespace annotation & url
        // clear to None (matching Desktop).
        let ok = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_MUTATE_ITEMS,
                json!({
                    "item_ids": [1],
                    "add_tags": ["DupTag", "duptag"],
                    "annotation": "   ",
                    "url": "   "
                }),
            ),
        ))
        .clone();
        assert_eq!(ok["applied"], json!(true));
        let after = item_row(&state, ItemId(1));
        assert_eq!(after.annotation, None);
        assert_eq!(after.url, None);

        // suzaku_settings rejects missing value / non-string value / sensitive keys, and clamps
        // auto_tag_character_threshold to Desktop's 0.05..=0.99 range.
        assert_tool_error(
            &dispatch_mcp_tool_with_state(
                &state,
                &call(TOOL_SUZAKU_SETTINGS, json!({ "key": "dark" })),
            ),
            "invalid_input",
        );
        assert_tool_error(
            &dispatch_mcp_tool_with_state(
                &state,
                &call(
                    TOOL_SUZAKU_SETTINGS,
                    json!({ "key": "dark", "value": true }),
                ),
            ),
            "invalid_input",
        );
        assert_tool_error(
            &dispatch_mcp_tool_with_state(
                &state,
                &call(
                    TOOL_SUZAKU_SETTINGS,
                    json!({ "key": "read_only_mode", "value": "false" }),
                ),
            ),
            "forbidden",
        );
        let clamped = assert_ok(&dispatch_mcp_tool_with_state(
            &state,
            &call(
                TOOL_SUZAKU_SETTINGS,
                json!({ "key": "auto_tag_character_threshold", "value": "0.98" }),
            ),
        ))
        .clone();
        assert_eq!(clamped["value"], json!(0.98));
    }
}
