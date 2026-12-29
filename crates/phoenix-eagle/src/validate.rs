//! Structural checks of what Suzaku writes into an Eagle library, based on the on-disk JSON
//! schemas covered by the fixtures under `tests/fixtures/eagle4/`: required keys, JSON types, id
//! format. Unknown keys are fine (Eagle and its plugins add their own); wrong types or missing
//! required keys are not.

use serde_json::Value;

fn is_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

fn is_id(s: &str) -> bool {
    matches!(s.len(), 13 | 36) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn require<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    errors: &mut Vec<String>,
    ok: impl Fn(&Value) -> bool,
    want: &str,
) -> Option<&'a Value> {
    match obj.get(key) {
        None => {
            errors.push(format!("missing `{key}`"));
            None
        }
        Some(v) if !ok(v) => {
            errors.push(format!("`{key}` must be {want}, got {v}"));
            None
        }
        Some(v) => Some(v),
    }
}

fn optional(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    errors: &mut Vec<String>,
    ok: impl Fn(&Value) -> bool,
    want: &str,
) {
    if let Some(v) = obj.get(key)
        && !ok(v)
    {
        errors.push(format!("`{key}` must be {want}, got {v}"));
    }
}

fn string_array(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

/// Problems with one item's `metadata.json` (empty = fine).
pub fn validate_item_metadata(value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(obj) = value.as_object() else {
        return vec!["item metadata must be an object".to_string()];
    };
    if let Some(id) = require(
        obj,
        "id",
        &mut errors,
        |v| v.as_str().is_some_and(is_id),
        "a 13-character id",
    ) {
        let _ = id;
    }
    require(obj, "name", &mut errors, Value::is_string, "a string");
    require(
        obj,
        "size",
        &mut errors,
        |v| v.as_u64().is_some(),
        "a non-negative integer",
    );
    require(obj, "btime", &mut errors, is_int, "an integer (ms)");
    require(obj, "mtime", &mut errors, is_int, "an integer (ms)");
    require(
        obj,
        "ext",
        &mut errors,
        |v| v.as_str().is_some_and(|s| s == s.to_lowercase()),
        "a lower-case string",
    );
    require(
        obj,
        "tags",
        &mut errors,
        string_array,
        "an array of strings",
    );
    require(
        obj,
        "folders",
        &mut errors,
        string_array,
        "an array of strings",
    );
    require(
        obj,
        "isDeleted",
        &mut errors,
        Value::is_boolean,
        "a boolean",
    );
    require(obj, "url", &mut errors, Value::is_string, "a string");
    require(obj, "annotation", &mut errors, Value::is_string, "a string");
    require(
        obj,
        "modificationTime",
        &mut errors,
        is_int,
        "an integer (ms)",
    );
    require(obj, "lastModified", &mut errors, is_int, "an integer (ms)");
    optional(
        obj,
        "width",
        &mut errors,
        |v| v.as_u64().is_some(),
        "a non-negative integer",
    );
    optional(
        obj,
        "height",
        &mut errors,
        |v| v.as_u64().is_some(),
        "a non-negative integer",
    );
    optional(
        obj,
        "resolutionWidth",
        &mut errors,
        |v| v.as_u64().is_some(),
        "a non-negative integer",
    );
    optional(
        obj,
        "resolutionHeight",
        &mut errors,
        |v| v.as_u64().is_some(),
        "a non-negative integer",
    );
    optional(
        obj,
        "duration",
        &mut errors,
        Value::is_number,
        "a number (seconds)",
    );
    optional(obj, "deletedTime", &mut errors, is_int, "an integer (ms)");
    optional(
        obj,
        "star",
        &mut errors,
        |v| v.as_u64().is_some_and(|n| (1..=5).contains(&n)),
        "an integer 1-5 (written only when set)",
    );
    optional(
        obj,
        "noThumbnail",
        &mut errors,
        Value::is_boolean,
        "a boolean",
    );
    optional(
        obj,
        "noPreview",
        &mut errors,
        Value::is_boolean,
        "a boolean",
    );
    optional(
        obj,
        "processingPalette",
        &mut errors,
        Value::is_boolean,
        "a boolean",
    );
    optional(obj, "text", &mut errors, Value::is_string, "a string");
    optional(obj, "comments", &mut errors, Value::is_array, "an array");
    optional(
        obj,
        "palettes",
        &mut errors,
        |v| {
            v.as_array().is_some_and(|a| {
                a.iter().all(|p| {
                    p.get("color").and_then(Value::as_array).is_some_and(|c| {
                        c.len() == 3 && c.iter().all(|x| x.as_u64().is_some_and(|n| n <= 255))
                    }) && p.get("ratio").is_some_and(Value::is_number)
                })
            })
        },
        "an array of {color:[r,g,b], ratio}",
    );
    if obj.get("isDeleted").and_then(Value::as_bool) == Some(false)
        && obj.contains_key("deletedTime")
    {
        errors.push("`deletedTime` on an item that is not deleted".to_string());
    }
    errors
}

fn validate_folder_node(root: &Value, root_path: String, errors: &mut Vec<String>) {
    let mut stack: Vec<(&Value, String)> = vec![(root, root_path)];
    while let Some((node, path)) = stack.pop() {
        let Some(obj) = node.as_object() else {
            errors.push(format!("{path}: folder must be an object"));
            continue;
        };
        let mut local = Vec::new();
        require(
            obj,
            "id",
            &mut local,
            |v| v.as_str().is_some_and(is_id),
            "a 13-character id",
        );
        require(obj, "name", &mut local, Value::is_string, "a string");
        require(obj, "description", &mut local, Value::is_string, "a string");
        require(
            obj,
            "modificationTime",
            &mut local,
            is_int,
            "an integer (ms)",
        );
        require(obj, "tags", &mut local, string_array, "an array of strings");
        optional(obj, "password", &mut local, Value::is_string, "a string");
        optional(obj, "icon", &mut local, Value::is_string, "a string");
        optional(obj, "iconColor", &mut local, Value::is_string, "a string");
        errors.extend(local.into_iter().map(|e| format!("{path}: {e}")));
        match obj.get("children") {
            Some(Value::Array(children)) => {
                for (i, child) in children.iter().enumerate().rev() {
                    stack.push((child, format!("{path}/{i}")));
                }
            }
            _ => errors.push(format!("{path}: `children` must be an array")),
        }
    }
}

/// Problems with the root `metadata.json`.
pub fn validate_root_metadata(value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(obj) = value.as_object() else {
        return vec!["root metadata must be an object".to_string()];
    };
    match obj.get("folders") {
        Some(Value::Array(folders)) => {
            for (i, f) in folders.iter().enumerate() {
                validate_folder_node(f, format!("folders/{i}"), &mut errors);
            }
        }
        _ => errors.push("`folders` must be an array".to_string()),
    }
    require(
        obj,
        "smartFolders",
        &mut errors,
        Value::is_array,
        "an array",
    );
    require(obj, "quickAccess", &mut errors, Value::is_array, "an array");
    require(
        obj,
        "modificationTime",
        &mut errors,
        is_int,
        "an integer (ms)",
    );
    require(
        obj,
        "applicationVersion",
        &mut errors,
        |v| v.as_str().is_some_and(|s| !s.is_empty()),
        "a non-empty string",
    );
    match obj.get("tagsGroups") {
        Some(Value::Array(groups)) => {
            for (i, g) in groups.iter().enumerate() {
                let Some(g) = g.as_object() else {
                    errors.push(format!("tagsGroups/{i}: must be an object"));
                    continue;
                };
                let mut local = Vec::new();
                require(
                    g,
                    "id",
                    &mut local,
                    |v| v.as_str().is_some_and(is_id),
                    "a 13-character id",
                );
                require(g, "name", &mut local, Value::is_string, "a string");
                require(g, "tags", &mut local, string_array, "an array of strings");
                optional(g, "color", &mut local, Value::is_string, "a string");
                errors.extend(local.into_iter().map(|e| format!("tagsGroups/{i}: {e}")));
            }
        }
        _ => errors.push("`tagsGroups` must be an array".to_string()),
    }
    errors
}

/// Problems with `mtime.json`: item id → integer ms, plus the `all` count.
pub fn validate_mtime(value: &Value) -> Vec<String> {
    let Some(obj) = value.as_object() else {
        return vec!["mtime.json must be an object".to_string()];
    };
    let mut errors = Vec::new();
    if !obj.get("all").is_some_and(|v| v.as_u64().is_some()) {
        errors.push("`all` must be a non-negative integer".to_string());
    }
    for (k, v) in obj {
        if k != "all" && !is_int(v) {
            errors.push(format!("`{k}` must be an integer (ms)"));
        }
    }
    errors
}

/// The JSON type name of `v`, for schema comparisons.
pub fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
