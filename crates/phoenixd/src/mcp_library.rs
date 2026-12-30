//! MCP tools for library management (trash, media refresh, folders, tags and tag groups, Smart Folders),
//! on the same functions as the
//! HTTP routes. Every tool here writes, so each one needs Direct Control in Settings → MCP &
//! Sync ([`require_full_control`]) and is refused while Suzaku Desktop's Read-Only Mode is on.

use phoenix_protocol::{McpToolCall, McpToolResult};
use serde_json::{Value, json};

use crate::api::ApiError;
use crate::mcp::{require_full_control, tool_definition, tool_error};
use crate::state::DaemonState;

/// Actor stamped on change sets written over MCP (as for comments).
const MCP_ACTOR: &str = "mcp";

const TOOL_MOVE_TO_TRASH: &str = "suzaku_move_to_trash";
const TOOL_RESTORE_FROM_TRASH: &str = "suzaku_restore_from_trash";
const TOOL_DELETE_PERMANENTLY: &str = "suzaku_delete_permanently";
const TOOL_EMPTY_TRASH: &str = "suzaku_empty_trash";
const TOOL_REFRESH_ITEM: &str = "suzaku_refresh_item";
const TOOL_CREATE_FOLDER: &str = "suzaku_create_folder";
const TOOL_UPDATE_FOLDER: &str = "suzaku_update_folder";
const TOOL_DELETE_FOLDER: &str = "suzaku_delete_folder";
const TOOL_CREATE_TAG: &str = "suzaku_create_tag";
const TOOL_SET_TAG_PARENT: &str = "suzaku_set_tag_parent";
const TOOL_RENAME_TAG: &str = "suzaku_rename_tag";
const TOOL_MERGE_TAGS: &str = "suzaku_merge_tags";
const TOOL_CREATE_TAG_GROUP: &str = "suzaku_create_tag_group";
const TOOL_UPDATE_TAG_GROUP: &str = "suzaku_update_tag_group";
const TOOL_DELETE_TAG_GROUP: &str = "suzaku_delete_tag_group";
const TOOL_CREATE_SMART_FOLDER: &str = "suzaku_create_smart_folder";
const TOOL_UPDATE_SMART_FOLDER: &str = "suzaku_update_smart_folder";
const TOOL_DELETE_SMART_FOLDER: &str = "suzaku_delete_smart_folder";

fn item_ids_schema() -> Value {
    json!({
        "type": "array",
        "minItems": 1,
        "maxItems": crate::trash_api::MAX_TRASH_ITEMS,
        "items": { "type": ["integer", "string"] },
        "description": "Item ids: numeric ids or Eagle ids."
    })
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// The tools [`dispatch`] answers, appended to `tools/list`.
pub(crate) fn tool_definitions() -> Vec<Value> {
    vec![
        tool_definition(
            TOOL_MOVE_TO_TRASH,
            "Move items to the trash (needs Direct Control). Items already there are listed and \
             left alone. Undo with `suzaku_undo_change_set` and the returned `change_set_id`.",
            object_schema(json!({ "item_ids": item_ids_schema() }), &["item_ids"]),
        ),
        tool_definition(
            TOOL_RESTORE_FROM_TRASH,
            "Restore items from the trash (needs Direct Control). Undoable like \
             `suzaku_move_to_trash`.",
            object_schema(json!({ "item_ids": item_ids_schema() }), &["item_ids"]),
        ),
        tool_definition(
            TOOL_DELETE_PERMANENTLY,
            "Delete items that are already in the trash, for good (needs Direct Control). Not \
             undoable. Fails without deleting anything when one of them is not in the trash; \
             items still in Eagle's own trash are kept.",
            object_schema(json!({ "item_ids": item_ids_schema() }), &["item_ids"]),
        ),
        tool_definition(
            TOOL_EMPTY_TRASH,
            "Delete every item in the trash, for good (needs Direct Control). Not undoable. \
             `confirm` must be true. Items still in Eagle's own trash are kept.",
            object_schema(
                json!({ "confirm": { "type": "boolean", "const": true } }),
                &["confirm"],
            ),
        ),
        tool_definition(
            TOOL_REFRESH_ITEM,
            "Read an item's original again and store its colour palette, size and hash (needs \
             Direct Control). With `thumbnail`, also rewrite the thumbnail of an item whose \
             files Suzaku owns (never a file in an Eagle library).",
            object_schema(
                json!({
                    "item_id": { "type": ["integer", "string"] },
                    "thumbnail": { "type": "boolean" }
                }),
                &["item_id"],
            ),
        ),
        tool_definition(
            TOOL_CREATE_FOLDER,
            "Create a folder (needs Direct Control), last among its siblings. `parent` is a \
             folder id or unique name; leave it out for the top level. `color` is an Eagle \
             colour name (red, orange, yellow, green, aqua, blue, purple, pink) or #RRGGBB.",
            object_schema(
                json!({
                    "name": { "type": "string", "minLength": 1 },
                    "parent": folder_id_schema(),
                    "description": { "type": "string" },
                    "color": { "type": "string" }
                }),
                &["name"],
            ),
        ),
        tool_definition(
            TOOL_UPDATE_FOLDER,
            "Rename, describe, recolour or move a folder (needs Direct Control). `parent: null` \
             moves it to the top level, `index` places it among its new siblings, `color: \
             \"none\"` clears the colour. Not undoable over MCP.",
            object_schema(
                json!({
                    "folder_id": folder_id_schema(),
                    "name": { "type": "string", "minLength": 1 },
                    "description": { "type": "string" },
                    "color": { "type": "string" },
                    "parent": { "type": ["integer", "string", "null"] },
                    "index": { "type": "integer", "minimum": 0 }
                }),
                &["folder_id"],
            ),
        ),
        tool_definition(
            TOOL_DELETE_FOLDER,
            "Delete a folder (needs Direct Control). Items are never deleted, only filed out. \
             `mode`: `reparent` (default) moves its subfolders up, `cascade` removes them too. \
             Not undoable over MCP.",
            object_schema(
                json!({
                    "folder_id": folder_id_schema(),
                    "mode": { "type": "string", "enum": ["reparent", "cascade"] }
                }),
                &["folder_id"],
            ),
        ),
        tool_definition(
            TOOL_CREATE_TAG,
            "Create a tag, optionally assigning a tag group and/or parent tag (needs Direct \
             Control; refused in Read-Only Mode). Existing tags are left unchanged and reported \
             with `created: false`.",
            object_schema(
                json!({
                    "name": { "type": "string", "minLength": 1, "description": "Tag name to create." },
                    "group": group_schema(),
                    "parent": { "type": ["integer", "string"], "description": "Optional parent tag id or name." },
                    "create_group": { "type": "boolean", "description": "Create `group` if it does not exist." }
                }),
                &["name"],
            ),
        ),
        tool_definition(
            TOOL_SET_TAG_PARENT,
            "Set or clear the parent of a tag in the tag hierarchy (needs Direct Control; \
             refused in Read-Only Mode). Pass `parent: null` to promote to root. Rejects \
             self-parenting and cycles.",
            object_schema(
                json!({
                    "tag": { "type": ["integer", "string"], "description": "Tag id or name to reparent." },
                    "parent": { "type": ["integer", "string", "null"], "description": "New parent tag id or name, or null to move to root." }
                }),
                &["tag", "parent"],
            ),
        ),
        tool_definition(
            TOOL_RENAME_TAG,
            "Rename a tag on every item that carries it (needs Direct Control). A name another \
             tag already has is refused: merge them instead. Not undoable over MCP.",
            object_schema(
                json!({
                    "tag": { "type": "string", "minLength": 1, "description": "Current name." },
                    "new_name": { "type": "string", "minLength": 1 }
                }),
                &["tag", "new_name"],
            ),
        ),
        tool_definition(
            TOOL_MERGE_TAGS,
            "Merge tag `source` into `target` (needs Direct Control): items keep one `target` \
             tag and `source` is deleted. A `target` no tag has yet renames `source`. Not \
             undoable over MCP.",
            object_schema(
                json!({
                    "source": { "type": "string", "minLength": 1 },
                    "target": { "type": "string", "minLength": 1 }
                }),
                &["source", "target"],
            ),
        ),
        tool_definition(
            TOOL_CREATE_TAG_GROUP,
            "Create a tag group, optionally with a colour (Eagle name or #RRGGBB) and existing \
             tags moved into it (needs Direct Control).",
            object_schema(
                json!({
                    "name": { "type": "string", "minLength": 1 },
                    "color": { "type": "string" },
                    "tags": tag_names_schema()
                }),
                &["name"],
            ),
        ),
        tool_definition(
            TOOL_UPDATE_TAG_GROUP,
            "Rename or recolour a tag group, and move tags into it or out of it (needs Direct \
             Control).",
            object_schema(
                json!({
                    "group": group_schema(),
                    "name": { "type": "string", "minLength": 1 },
                    "color": { "type": "string" },
                    "add_tags": tag_names_schema(),
                    "remove_tags": tag_names_schema()
                }),
                &["group"],
            ),
        ),
        tool_definition(
            TOOL_DELETE_TAG_GROUP,
            "Delete a tag group (needs Direct Control). Its tags stay, ungrouped. Not undoable \
             over MCP.",
            object_schema(json!({ "group": group_schema() }), &["group"]),
        ),
        tool_definition(
            TOOL_CREATE_SMART_FOLDER,
            "Create a Smart Folder from Eagle-style rule groups (needs Direct Control). Rules \
             Suzaku cannot express are dropped and listed in `droppedRules`.",
            object_schema(
                json!({
                    "name": { "type": "string", "minLength": 1 },
                    "conditions": conditions_schema()
                }),
                &["name", "conditions"],
            ),
        ),
        tool_definition(
            TOOL_UPDATE_SMART_FOLDER,
            "Rename a Smart Folder or replace its rules (needs Direct Control).",
            object_schema(
                json!({
                    "id": smart_folder_schema(),
                    "name": { "type": "string", "minLength": 1 },
                    "conditions": conditions_schema()
                }),
                &["id"],
            ),
        ),
        tool_definition(
            TOOL_DELETE_SMART_FOLDER,
            "Delete a Smart Folder (needs Direct Control). Items are not touched. Not undoable \
             over MCP.",
            object_schema(json!({ "id": smart_folder_schema() }), &["id"]),
        ),
    ]
}

fn smart_folder_schema() -> Value {
    json!({ "type": "string", "minLength": 1, "description": "Smart Folder id or unique name." })
}

fn conditions_schema() -> Value {
    json!({
        "type": "array",
        "description": "Eagle rule groups: [{match: \"AND\"|\"OR\", boolean?: \"FALSE\" for an \
                        exclusion, rules: [{property, method, value}]}].",
        "items": { "type": "object" }
    })
}

/// Runs a Smart Folder write; the MCP arguments are the HTTP body's keys.
fn run_smart_folder(state: &DaemonState, call: &McpToolCall) -> Result<Value, McpToolResult> {
    let tool = call.name.as_str();
    let (route, allowed): (&str, &[&str]) = match tool {
        TOOL_CREATE_SMART_FOLDER => ("create", &["name", "conditions"]),
        TOOL_UPDATE_SMART_FOLDER => ("update", &["id", "name", "conditions"]),
        _ => ("delete", &["id"]),
    };
    let args = arguments(call, allowed)?;
    crate::smart_folder_api::run(state, route, &Value::Object(args.clone()))
        .map_err(|error| api_error(tool, error))
}

fn tag_names_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": crate::tag_manage_api::MAX_TAG_OPS,
        "items": { "type": "string", "minLength": 1 }
    })
}

fn group_schema() -> Value {
    json!({ "type": ["integer", "string"], "description": "Tag group name or id." })
}

fn run_create_tag(state: &DaemonState, call: &McpToolCall) -> Result<Value, McpToolResult> {
    let args = arguments(call, &["name", "group", "parent", "create_group"])?;
    let mut body = serde_json::Map::new();
    if let Some(name) = args.get("name") {
        body.insert("name".into(), name.clone());
    }
    if let Some(group) = args.get("group") {
        body.insert("group".into(), group.clone());
    }
    if let Some(parent) = args.get("parent") {
        body.insert("parentId".into(), parent.clone());
    }
    if let Some(create_group) = args.get("create_group") {
        body.insert("createGroup".into(), create_group.clone());
    }
    crate::tag_api::create_tags_impl(state, &Value::Object(body), None, true)
        .map_err(|error| api_error(&call.name, error))
}

fn run_set_tag_parent(state: &DaemonState, call: &McpToolCall) -> Result<Value, McpToolResult> {
    let args = arguments(call, &["tag", "parent"])?;
    let Some(tag) = args.get("tag") else {
        return Err(invalid(&call.name, "`tag` is required"));
    };
    let Some(parent) = args.get("parent") else {
        return Err(invalid(
            &call.name,
            "`parent` is required (or null for root)",
        ));
    };
    let mut body = serde_json::Map::new();
    if tag.is_u64() {
        body.insert("id".into(), tag.clone());
    } else {
        body.insert("name".into(), tag.clone());
    }
    body.insert("parentId".into(), parent.clone());
    crate::tag_api::set_tag_parent_impl(state, &Value::Object(body), None, true)
        .map_err(|error| api_error(&call.name, error))
}

/// Runs a tag or tag group write with the MCP arguments renamed to the HTTP body's keys.
fn run_tags(state: &DaemonState, call: &McpToolCall) -> Result<Value, McpToolResult> {
    let tool = call.name.as_str();
    let (route, keys): (&str, &[(&str, &str)]) = match tool {
        TOOL_RENAME_TAG => ("rename", &[("tag", "oldName"), ("new_name", "newName")]),
        TOOL_MERGE_TAGS => ("merge", &[("source", "source"), ("target", "target")]),
        TOOL_CREATE_TAG_GROUP => (
            "group/create",
            &[("name", "name"), ("color", "color"), ("tags", "tags")],
        ),
        TOOL_UPDATE_TAG_GROUP => (
            "group/update",
            &[
                ("group", "groupId"),
                ("name", "newName"),
                ("color", "color"),
                ("add_tags", "addTags"),
                ("remove_tags", "removeTags"),
            ],
        ),
        _ => ("group/delete", &[("group", "groupId")]),
    };
    let allowed: Vec<&str> = keys.iter().map(|(mcp, _)| *mcp).collect();
    let args = arguments(call, &allowed)?;
    let body: serde_json::Map<String, Value> = keys
        .iter()
        .filter_map(|(mcp, http)| Some((http.to_string(), args.get(*mcp)?.clone())))
        .collect();
    crate::tag_manage_api::run_for_session(state, route, &Value::Object(body), None)
        .map_err(|error| api_error(tool, error))
}

fn folder_id_schema() -> Value {
    json!({ "type": ["integer", "string"], "description": "Folder id, Eagle id or unique name." })
}

/// Runs a folder write with the MCP arguments renamed to the HTTP body's keys.
fn run_folder(state: &DaemonState, call: &McpToolCall) -> Result<Value, ApiError> {
    let tool = call.name.as_str();
    let args = call.arguments.as_object().cloned().unwrap_or_default();
    let get = |key: &str| args.get(key).cloned();
    let mut body = serde_json::Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            body.insert(key.to_string(), value);
        }
    };
    let (route, allowed): (&str, &[&str]) = match tool {
        TOOL_CREATE_FOLDER => {
            put("folderName", get("name"));
            put("parent", get("parent"));
            put("description", get("description"));
            put("color", get("color"));
            ("create", &["name", "parent", "description", "color"])
        }
        TOOL_UPDATE_FOLDER => {
            put("folderId", get("folder_id"));
            put("newName", get("name"));
            put("newDescription", get("description"));
            put("newColor", get("color"));
            put("parent", get("parent"));
            put("index", get("index"));
            (
                "update",
                &[
                    "folder_id",
                    "name",
                    "description",
                    "color",
                    "parent",
                    "index",
                ],
            )
        }
        _ => {
            put("folderId", get("folder_id"));
            put("mode", get("mode"));
            ("delete", &["folder_id", "mode"])
        }
    };
    if let Some(unknown) = args.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(ApiError::bad_request(format!(
            "unknown argument `{unknown}`"
        )));
    }
    let body = Value::Object(body);
    crate::folder_api::run(state, route, &body)
}

fn api_error(tool: &str, error: ApiError) -> McpToolResult {
    tool_error(tool, crate::comment_api::error_code(&error), error.message)
}

fn invalid(tool: &str, message: impl Into<String>) -> McpToolResult {
    tool_error(tool, "invalid_input", message)
}

/// The call's arguments as an object that names only `allowed` keys.
fn arguments<'a>(
    call: &'a McpToolCall,
    allowed: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, McpToolResult> {
    let empty = &EMPTY;
    let map = match &call.arguments {
        Value::Object(map) => map,
        Value::Null => empty,
        _ => return Err(invalid(&call.name, "arguments must be an object")),
    };
    if let Some(unknown) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid(&call.name, format!("unknown argument `{unknown}`")));
    }
    Ok(map)
}

static EMPTY: std::sync::LazyLock<serde_json::Map<String, Value>> =
    std::sync::LazyLock::new(serde_json::Map::new);

fn item_ids(call: &McpToolCall) -> Result<Vec<String>, McpToolResult> {
    let args = arguments(call, &["item_ids"])?;
    let body = json!({ "itemIds": args.get("item_ids").cloned().unwrap_or(Value::Null) });
    crate::trash_api::parse_item_ids(&body).map_err(|error| api_error(&call.name, error))
}

/// MCP payloads name the undo handle in snake_case, as `suzaku_apply_change_set` does.
fn snake_case_undo_handle(mut payload: Value) -> Value {
    if let Some(id) = payload
        .as_object_mut()
        .and_then(|map| map.remove("changeSetId"))
    {
        payload["change_set_id"] = id;
    }
    payload
}

fn run(state: &DaemonState, call: &McpToolCall) -> Result<Value, McpToolResult> {
    let tool = call.name.as_str();
    require_full_control(state, tool)?;
    crate::api::require_writable(state).map_err(|error| api_error(tool, error))?;
    crate::maintenance::maybe_create_pre_ai_backup(state);
    let outcome = match tool {
        TOOL_MOVE_TO_TRASH | TOOL_RESTORE_FROM_TRASH => {
            let ids = item_ids(call)?;
            crate::trash_api::set_trashed(state, MCP_ACTOR, &ids, tool == TOOL_MOVE_TO_TRASH)
                .map(snake_case_undo_handle)
        }
        TOOL_DELETE_PERMANENTLY => {
            let ids = item_ids(call)?;
            crate::trash_api::purge(state, Some(&ids))
        }
        TOOL_EMPTY_TRASH => {
            let args = arguments(call, &["confirm"])?;
            if args.get("confirm") != Some(&Value::Bool(true)) {
                return Err(invalid(tool, "`confirm` must be true to empty the trash"));
            }
            crate::trash_api::purge(state, None)
        }
        TOOL_REFRESH_ITEM => {
            let args = arguments(call, &["item_id", "thumbnail"])?;
            let raw = crate::api::item_id_from_json(&json!({ "id": args.get("item_id") }))
                .ok_or_else(|| invalid(tool, "`item_id` is required"))?;
            let thumbnail = match args.get("thumbnail") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return Err(invalid(tool, "`thumbnail` must be a boolean")),
            };
            crate::media_refresh::refresh(state, &raw, thumbnail)
        }
        TOOL_CREATE_FOLDER | TOOL_UPDATE_FOLDER | TOOL_DELETE_FOLDER => run_folder(state, call),
        TOOL_CREATE_TAG => return run_create_tag(state, call),
        TOOL_SET_TAG_PARENT => return run_set_tag_parent(state, call),
        TOOL_RENAME_TAG
        | TOOL_MERGE_TAGS
        | TOOL_CREATE_TAG_GROUP
        | TOOL_UPDATE_TAG_GROUP
        | TOOL_DELETE_TAG_GROUP => return run_tags(state, call),
        TOOL_CREATE_SMART_FOLDER | TOOL_UPDATE_SMART_FOLDER | TOOL_DELETE_SMART_FOLDER => {
            return run_smart_folder(state, call);
        }
        _ => unreachable!("dispatch only routes known tools"),
    };
    outcome.map_err(|error| api_error(tool, error))
}

/// Answers a library-management tool, or `None` when `call` names none of them.
pub(crate) fn dispatch(state: &DaemonState, call: &McpToolCall) -> Option<McpToolResult> {
    let known = [
        TOOL_MOVE_TO_TRASH,
        TOOL_RESTORE_FROM_TRASH,
        TOOL_DELETE_PERMANENTLY,
        TOOL_EMPTY_TRASH,
        TOOL_REFRESH_ITEM,
        TOOL_CREATE_FOLDER,
        TOOL_UPDATE_FOLDER,
        TOOL_DELETE_FOLDER,
        TOOL_CREATE_TAG,
        TOOL_SET_TAG_PARENT,
        TOOL_RENAME_TAG,
        TOOL_MERGE_TAGS,
        TOOL_CREATE_TAG_GROUP,
        TOOL_UPDATE_TAG_GROUP,
        TOOL_DELETE_TAG_GROUP,
        TOOL_CREATE_SMART_FOLDER,
        TOOL_UPDATE_SMART_FOLDER,
        TOOL_DELETE_SMART_FOLDER,
    ];
    if !known.contains(&call.name.as_str()) {
        return None;
    }
    Some(match run(state, call) {
        Ok(payload) => McpToolResult { ok: true, payload },
        Err(error) => error,
    })
}
