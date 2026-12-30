//! Smart Folder presets: list, create, update and delete.
//!
//! * `GET /api/smartFolder/list` — the presets as Suzaku stores them.
//! * `POST /api/smartFolder/create` — `{name, conditions}` with Eagle's rule groups, or a native
//!   Suzaku preset payload (`preset` / `smartFolder` / `query` / top-level preset fields).
//! * `POST /api/smartFolder/update` — `{id, name?, conditions?}` or native preset fields.
//! * `POST /api/smartFolder/delete` — `{id}`.
//!
//! Presets live as one JSON array in `schema_meta` (the format Suzaku Desktop saves). Eagle
//! `conditions` are translated by the same code as the Eagle import
//! ([`phoenix_eagle::smart_folders::translate_folder`]): a rule Suzaku cannot express is
//! dropped (the preset then shows a superset) and reported under `droppedRules`. Native Suzaku
//! payloads round-trip directly with `droppedRules: []`. Any authenticated caller (local daemon
//! token or paired mobile device) may write while not in Read-Only Mode (`423`); none of the
//! writes is undoable.

use std::collections::HashMap;

use axum::{Json, extract::State, response::Response};
use phoenix_core::MediaKind;
use phoenix_eagle::smart_folders::{self as presets, EagleSmartFolder};
use serde_json::{Map, Value, json};

use crate::api::{
    ApiError, begin_item_update, json_string_non_empty, lock_db_writable, now_ms, read_db,
    require_writable, run_json, snapshot, sql_err, storage,
};
use crate::state::DaemonState;

/// Prefix of the id of a preset made through this API.
const API_ID_PREFIX: &str = "api-";

/// Maximum HTTP request body size for `/api/smartFolder/{create,update,delete}` (64 KiB).
pub(crate) const MAX_SMART_FOLDER_BODY_BYTES: usize = 64 * 1024;
const MAX_NAME_CHARS: usize = 200;
const MAX_TEXT_CHARS: usize = 1024;
const MAX_LIST_ITEMS: usize = 256;
const MAX_PRESETS: usize = 200;

/// Top-level keys that identify a native Suzaku `SmartFolderPreset` body.
const NATIVE_PRESET_FIELDS: &[&str] = &[
    "min_rating",
    "unseen_only",
    "favourites_only",
    "kinds",
    "orientation",
    "color",
    "extensions",
    "tags",
    "excluded_tags",
    "exact_tags",
    "exact_excluded_tags",
    "tags_any",
    "tag_untagged",
    "oklab_bins",
    "search_query",
    "untagged_only",
    "unsorted_only",
    "extra",
];

const QUERY_WRAPPER_FIELDS: &[&str] = &[
    "base",
    "searchText",
    "searchFields",
    "tagFilter",
    "colorFamily",
    "shape",
    "rating",
    "kinds",
    "extensions",
    "unseenOnly",
    "favoritesOnly",
    "dateFromMs",
    "dateToMs",
    "sort",
];

const SCOPE_FIELDS: &[&str] = &[
    "name",
    "folder_name",
    "folder_description",
    "extension",
    "tags",
    "url",
    "notes",
    "ocr_text",
];

const TIME_PRESETS: &[&str] = &[
    "Today",
    "Yesterday",
    "Last7Days",
    "Last30Days",
    "Last90Days",
    "LastYear",
    "Custom",
];

fn preset_id(preset: &Value) -> Option<&str> {
    preset.get("id").and_then(Value::as_str)
}

/// The index of the preset `key` names: its id, else its one name (without regard to case).
fn find(list: &[Value], key: &str) -> Result<usize, ApiError> {
    if let Some(index) = list.iter().position(|p| preset_id(p) == Some(key)) {
        return Ok(index);
    }
    let by_name: Vec<usize> = list
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(key))
        })
        .map(|(index, _)| index)
        .collect();
    match by_name.as_slice() {
        [index] => Ok(*index),
        [] => Err(ApiError::not_found(format!("smart folder {key} not found"))),
        _ => Err(ApiError::bad_request(format!(
            "smart folder name {key} is ambiguous; use its id"
        ))),
    }
}

/// Eagle `conditions` translated into a preset body, with the rules that were dropped.
fn translate(
    conditions: &Value,
    name: &str,
    folders: &HashMap<String, u32>,
) -> Result<(Value, Vec<String>), ApiError> {
    let Value::Array(conditions) = conditions else {
        return Err(ApiError::bad_request(
            "conditions must be an array of Eagle rule groups",
        ));
    };
    let folder = EagleSmartFolder {
        id: String::new(),
        name: name.to_string(),
        conditions: conditions.clone(),
        children: Vec::new(),
    };
    let translated = presets::translate_folder(&folder, name, folders);
    let dropped: Vec<String> = translated
        .issues
        .iter()
        .map(|issue| {
            if issue.rule.is_empty() {
                issue.reason.clone()
            } else {
                format!("{} ({})", issue.rule, issue.reason)
            }
        })
        .collect();
    match translated.preset {
        Some(preset) => Ok((preset, dropped)),
        None => Err(ApiError::bad_request(format!(
            "no rule could be translated into a Smart Folder: {}",
            dropped.join("; ")
        ))),
    }
}

fn push_unique<T: PartialEq>(into: &mut Vec<T>, item: T) {
    if !into.contains(&item) {
        into.push(item);
    }
}

fn check_allowed_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
    context: &str,
) -> Result<(), ApiError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::bad_request(format!(
                "unknown field `{key}` in {context}"
            )));
        }
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), ApiError> {
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ApiError::bad_request(format!(
            "name must be at most {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(())
}

fn validate_text(text: &str, key: &str) -> Result<(), ApiError> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(ApiError::bad_request(format!(
            "{key} must be at most {MAX_TEXT_CHARS} characters"
        )));
    }
    Ok(())
}

fn opt_bool(obj: &Map<String, Value>, key: &str) -> Result<bool, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a boolean"))),
    }
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a string"))),
    }
}

enum ParsedKind {
    Media(&'static str),
    FontCategory,
    Model3dCategory,
}

fn parse_kind(raw: &str) -> Result<ParsedKind, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image" => Ok(ParsedKind::Media(MediaKind::Image.as_str())),
        "animated_image" | "animated" | "gif" => {
            Ok(ParsedKind::Media(MediaKind::AnimatedImage.as_str()))
        }
        "video" => Ok(ParsedKind::Media(MediaKind::Video.as_str())),
        "other" => Ok(ParsedKind::Media(MediaKind::Other.as_str())),
        "font" | "fonts" => Ok(ParsedKind::FontCategory),
        "3d" | "model" | "models" => Ok(ParsedKind::Model3dCategory),
        other => Err(ApiError::bad_request(format!(
            "unknown media kind `{other}`"
        ))),
    }
}

fn parse_kinds_and_extensions(
    kinds_val: Option<&Value>,
    exts_val: Option<&Value>,
) -> Result<(Vec<&'static str>, Vec<String>), ApiError> {
    let mut extensions = parse_string_list(exts_val, "extensions", true)?;
    let Some(value) = kinds_val.filter(|v| !v.is_null()) else {
        return Ok((Vec::new(), extensions));
    };
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request("kinds must be an array of strings"));
    };
    let mut out_kinds = Vec::with_capacity(items.len());
    let mut saw_font = false;
    let mut saw_3d = false;
    for entry in items {
        let Some(raw) = entry.as_str() else {
            return Err(ApiError::bad_request("kinds must contain strings"));
        };
        match parse_kind(raw)? {
            ParsedKind::Media(kind) => push_unique(&mut out_kinds, kind),
            ParsedKind::FontCategory => saw_font = true,
            ParsedKind::Model3dCategory => saw_3d = true,
        }
    }
    if saw_font && saw_3d {
        return Err(ApiError::bad_request(
            "cannot combine `font` and `3d` kinds; filter by extensions instead",
        ));
    }
    if saw_font {
        if !out_kinds.is_empty() {
            return Err(ApiError::bad_request(
                "cannot combine `font` with other media kinds; filter by extensions instead",
            ));
        }
        if extensions.is_empty() {
            for ext in phoenix_core::ingest::FONT_EXTENSIONS {
                push_unique(&mut extensions, (*ext).to_string());
            }
        } else {
            extensions.retain(|ext| phoenix_core::ingest::is_font_ext(ext));
            if extensions.is_empty() {
                return Err(ApiError::bad_request(
                    "`font` kind conflicts with non-font extensions",
                ));
            }
        }
    }
    if saw_3d {
        if !out_kinds.is_empty() {
            return Err(ApiError::bad_request(
                "cannot combine `3d` with other media kinds; filter by extensions instead",
            ));
        }
        if extensions.is_empty() {
            for ext in phoenix_core::ingest::MODEL_3D_EXTENSIONS {
                push_unique(&mut extensions, (*ext).to_string());
            }
        } else {
            extensions.retain(|ext| phoenix_core::ingest::is_3d_model_ext(ext));
            if extensions.is_empty() {
                return Err(ApiError::bad_request(
                    "`3d` kind conflicts with non-3D extensions",
                ));
            }
        }
    }
    Ok((out_kinds, extensions))
}

fn parse_orientation(value: Option<&Value>) -> Result<Option<&'static str>, ApiError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(raw) = value.as_str() else {
        return Err(ApiError::bad_request("orientation must be a string"));
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "portrait" => Ok(Some("portrait")),
        "landscape" => Ok(Some("landscape")),
        "square" => Ok(Some("square")),
        other => Err(ApiError::bad_request(format!(
            "unknown orientation `{other}`"
        ))),
    }
}

fn parse_color(value: Option<&Value>) -> Result<Option<&'static str>, ApiError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(raw) = value.as_str() else {
        return Err(ApiError::bad_request("color must be a string"));
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "monochrome" | "neutral" => Ok(Some("monochrome")),
        "red" => Ok(Some("red")),
        "orange" => Ok(Some("orange")),
        "yellow" => Ok(Some("yellow")),
        "green" => Ok(Some("green")),
        "cyan" => Ok(Some("cyan")),
        "blue" => Ok(Some("blue")),
        "purple" => Ok(Some("purple")),
        "pink" => Ok(Some("pink")),
        other => Err(ApiError::bad_request(format!("unknown color `{other}`"))),
    }
}

fn parse_string_list(
    value: Option<&Value>,
    key: &str,
    normalize_ext: bool,
) -> Result<Vec<String>, ApiError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(ApiError::bad_request(format!(
            "{key} must be an array of strings"
        )));
    };
    if items.len() > MAX_LIST_ITEMS {
        return Err(ApiError::bad_request(format!(
            "{key} must have at most {MAX_LIST_ITEMS} entries"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for entry in items {
        let Some(raw) = entry.as_str() else {
            return Err(ApiError::bad_request(format!("{key} must contain strings")));
        };
        let cleaned = if normalize_ext {
            raw.trim().trim_start_matches('.').to_ascii_lowercase()
        } else {
            raw.trim().to_string()
        };
        if cleaned.is_empty() {
            return Err(ApiError::bad_request(format!(
                "{key} entries must be non-empty"
            )));
        }
        push_unique(&mut out, cleaned);
    }
    Ok(out)
}

fn parse_u64_span(value: &Value, key: &str, max_allowed: u64) -> Result<Option<Value>, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request(format!(
            "extra.{key} must be an object"
        )));
    };
    check_allowed_keys(map, &["min", "max"], &format!("extra.{key}"))?;
    let parse_bound = |field: &str| -> Result<Option<u64>, ApiError> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => {
                let v = n
                    .as_u64()
                    .filter(|&v| v <= max_allowed)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid extra.{key}.{field}")))?;
                Ok(Some(v))
            }
            Some(_) => Err(ApiError::bad_request(format!(
                "extra.{key}.{field} must be a non-negative integer"
            ))),
        }
    };
    let min = parse_bound("min")?;
    let max = parse_bound("max")?;
    if min.is_none() && max.is_none() {
        return Ok(None);
    }
    Ok(Some(json!({ "min": min, "max": max })))
}

fn parse_ratio(value: &Value) -> Result<Option<Value>, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request("extra.ratio must be an object"));
    };
    check_allowed_keys(map, &["min", "max"], "extra.ratio")?;
    let parse_bound = |field: &str| -> Result<Option<f64>, ApiError> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => {
                let v = n
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid extra.ratio.{field}")))?;
                Ok(Some(v))
            }
            Some(_) => Err(ApiError::bad_request(format!(
                "extra.ratio.{field} must be a number"
            ))),
        }
    };
    let min = parse_bound("min")?;
    let max = parse_bound("max")?;
    if min.is_none() && max.is_none() {
        return Ok(None);
    }
    Ok(Some(json!({ "min": min, "max": max })))
}

fn parse_time_filter(value: &Value, key: &str) -> Result<Value, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request(format!(
            "extra.{key} must be an object"
        )));
    };
    check_allowed_keys(
        map,
        &["preset", "from_ms", "to_ms"],
        &format!("extra.{key}"),
    )?;
    let preset = map
        .get("preset")
        .and_then(Value::as_str)
        .filter(|p| TIME_PRESETS.contains(p))
        .ok_or_else(|| ApiError::bad_request(format!("invalid extra.{key}.preset")))?;
    let parse_ms = |field: &str| -> Result<Option<i64>, ApiError> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => n
                .as_i64()
                .ok_or_else(|| ApiError::bad_request(format!("invalid extra.{key}.{field}")))
                .map(Some),
            Some(_) => Err(ApiError::bad_request(format!(
                "extra.{key}.{field} must be an integer"
            ))),
        }
    };
    Ok(json!({
        "preset": preset,
        "from_ms": parse_ms("from_ms")?,
        "to_ms": parse_ms("to_ms")?,
    }))
}

fn parse_scope(value: &Value) -> Result<Option<Value>, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request("extra.scope must be an object"));
    };
    for (k, v) in map {
        if !SCOPE_FIELDS.contains(&k.as_str()) {
            return Err(ApiError::bad_request(format!("unknown extra.scope.{k}")));
        }
        if !v.is_boolean() {
            return Err(ApiError::bad_request(format!(
                "extra.scope.{k} must be a boolean"
            )));
        }
    }
    let get = |k: &str, default: bool| map.get(k).and_then(Value::as_bool).unwrap_or(default);
    let scope = json!({
        "name": get("name", true),
        "folder_name": get("folder_name", false),
        "folder_description": get("folder_description", false),
        "extension": get("extension", false),
        "tags": get("tags", true),
        "url": get("url", true),
        "notes": get("notes", true),
        "ocr_text": get("ocr_text", true),
    });
    let is_default = scope["name"] == true
        && scope["folder_name"] == false
        && scope["folder_description"] == false
        && scope["extension"] == false
        && scope["tags"] == true
        && scope["url"] == true
        && scope["notes"] == true
        && scope["ocr_text"] == true;
    Ok((!is_default).then_some(scope))
}

fn resolve_folder_ref(raw: &Value, folders: &HashMap<String, u32>) -> Result<u32, ApiError> {
    let key = match raw {
        Value::Number(n) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(|v| v.to_string())
            .ok_or_else(|| ApiError::bad_request("invalid folder id"))?,
        Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Err(ApiError::bad_request(
                "folder id must be a string or integer",
            ));
        }
    };
    folders
        .get(&key)
        .copied()
        .ok_or_else(|| ApiError::bad_request(format!("folder {key} is not in this library")))
}

fn parse_f64_span(
    value: &Value,
    key: &str,
    min_exclusive: f64,
    max_allowed: f64,
) -> Result<Option<Value>, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request(format!(
            "extra.{key} must be an object"
        )));
    };
    check_allowed_keys(map, &["min", "max"], &format!("extra.{key}"))?;
    let parse_bound = |field: &str| -> Result<Option<f64>, ApiError> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(n)) => {
                let v = n
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > min_exclusive && *v <= max_allowed)
                    .ok_or_else(|| ApiError::bad_request(format!("invalid extra.{key}.{field}")))?;
                Ok(Some(v))
            }
            Some(_) => Err(ApiError::bad_request(format!(
                "extra.{key}.{field} must be a number"
            ))),
        }
    };
    let min = parse_bound("min")?;
    let max = parse_bound("max")?;
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return Err(ApiError::bad_request(format!(
            "extra.{key}.min must not exceed extra.{key}.max"
        )));
    }
    if min.is_none() && max.is_none() {
        return Ok(None);
    }
    Ok(Some(json!({ "min": min, "max": max })))
}

fn parse_exif_filter(value: &Value) -> Result<Option<Value>, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request("extra.exif must be an object"));
    };
    check_allowed_keys(
        map,
        &[
            "camera_text",
            "lens_text",
            "iso",
            "aperture",
            "focal_length_mm",
            "exposure_secs",
            "has_gps",
            "gps_bbox",
        ],
        "extra.exif",
    )?;
    let mut out = Map::new();
    for text_key in ["camera_text", "lens_text"] {
        match map.get(text_key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                validate_text(s, &format!("extra.exif.{text_key}"))?;
                if !s.trim().is_empty() {
                    out.insert(text_key.into(), json!(s));
                }
            }
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "extra.exif.{text_key} must be a string"
                )));
            }
        }
    }
    if let Some(iso_val) = map.get("iso").filter(|v| !v.is_null())
        && let Some(span) = parse_u64_span(iso_val, "exif.iso", u64::from(u32::MAX))?
    {
        let lo = span.get("min").and_then(Value::as_u64);
        let hi = span.get("max").and_then(Value::as_u64);
        if lo == Some(0) || hi == Some(0) {
            return Err(ApiError::bad_request(
                "extra.exif.iso bounds must be greater than 0",
            ));
        }
        if let (Some(a), Some(b)) = (lo, hi)
            && a > b
        {
            return Err(ApiError::bad_request(
                "extra.exif.iso.min must not exceed extra.exif.iso.max",
            ));
        }
        out.insert("iso".into(), span);
    }
    if let Some(ap_val) = map.get("aperture").filter(|v| !v.is_null())
        && let Some(span) = parse_f64_span(ap_val, "exif.aperture", 0.0, 1_000.0)?
    {
        out.insert("aperture".into(), span);
    }
    if let Some(fl_val) = map.get("focal_length_mm").filter(|v| !v.is_null())
        && let Some(span) = parse_f64_span(fl_val, "exif.focal_length_mm", 0.0, 100_000.0)?
    {
        out.insert("focal_length_mm".into(), span);
    }
    if let Some(exp_val) = map.get("exposure_secs").filter(|v| !v.is_null())
        && let Some(span) = parse_f64_span(exp_val, "exif.exposure_secs", 0.0, 86_400.0)?
    {
        out.insert("exposure_secs".into(), span);
    }
    match map.get("has_gps") {
        None | Some(Value::Null) => {}
        Some(Value::Bool(b)) => {
            out.insert("has_gps".into(), json!(b));
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "extra.exif.has_gps must be a boolean",
            ));
        }
    }
    if let Some(bbox_val) = map.get("gps_bbox").filter(|v| !v.is_null()) {
        let Value::Object(bbox_map) = bbox_val else {
            return Err(ApiError::bad_request(
                "extra.exif.gps_bbox must be an object",
            ));
        };
        check_allowed_keys(
            bbox_map,
            &["min_lat", "min_lon", "max_lat", "max_lon"],
            "extra.exif.gps_bbox",
        )?;
        let coord = |field: &str| -> Result<f64, ApiError> {
            bbox_map
                .get(field)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "extra.exif.gps_bbox.{field} must be a finite number"
                    ))
                })
        };
        let min_lat = coord("min_lat")?;
        let min_lon = coord("min_lon")?;
        let max_lat = coord("max_lat")?;
        let max_lon = coord("max_lon")?;
        let bbox =
            phoenix_core::GeoBbox::new(min_lat, min_lon, max_lat, max_lon).ok_or_else(|| {
                ApiError::bad_request("extra.exif.gps_bbox has out-of-range or inverted bounds")
            })?;
        out.insert(
            "gps_bbox".into(),
            json!({
                "min_lat": bbox.min_lat,
                "min_lon": bbox.min_lon,
                "max_lat": bbox.max_lat,
                "max_lon": bbox.max_lon,
            }),
        );
    }
    Ok((!out.is_empty()).then_some(Value::Object(out)))
}

fn parse_custom_color(value: &Value) -> Result<Value, ApiError> {
    let Value::Object(map) = value else {
        return Err(ApiError::bad_request(
            "extra.custom_color must be an object",
        ));
    };
    check_allowed_keys(map, &["r", "g", "b", "tolerance"], "extra.custom_color")?;
    let parse_channel = |field: &str, max: u64| -> Result<u8, ApiError> {
        map.get(field)
            .and_then(Value::as_u64)
            .filter(|&v| v <= max)
            .map(|v| v as u8)
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "extra.custom_color.{field} must be an integer 0..={max}"
                ))
            })
    };
    let r = parse_channel("r", 255)?;
    let g = parse_channel("g", 255)?;
    let b = parse_channel("b", 255)?;
    let tolerance = parse_channel("tolerance", 100)?;
    Ok(json!({ "r": r, "g": g, "b": b, "tolerance": tolerance }))
}

fn normalize_extra(
    raw: &Map<String, Value>,
    folders: &HashMap<String, u32>,
) -> Result<Map<String, Value>, ApiError> {
    let mut out = Map::new();
    for (key, value) in raw {
        if value.is_null() {
            continue;
        }
        match key.as_str() {
            "scope" => {
                if let Some(scope) = parse_scope(value)? {
                    out.insert("scope".into(), scope);
                }
            }
            "added" | "modified" => {
                out.insert(key.clone(), parse_time_filter(value, key)?);
            }
            "size_bytes" | "duration_ms" => {
                if let Some(span) = parse_u64_span(value, key, i64::MAX as u64)? {
                    out.insert(key.clone(), span);
                }
            }
            "width" | "height" => {
                if let Some(span) = parse_u64_span(value, key, u64::from(u32::MAX))? {
                    out.insert(key.clone(), span);
                }
            }
            "ratio" => {
                if let Some(ratio) = parse_ratio(value)? {
                    out.insert("ratio".into(), ratio);
                }
            }
            "rating_set" => {
                let bits = value
                    .as_u64()
                    .filter(|&v| v <= 63)
                    .ok_or_else(|| ApiError::bad_request("extra.rating_set must be 0..=63"))?;
                if bits != 0 {
                    out.insert("rating_set".into(), json!(bits));
                }
            }
            "custom_color" => {
                out.insert("custom_color".into(), parse_custom_color(value)?);
            }
            "folders" => {
                let Value::Array(items) = value else {
                    return Err(ApiError::bad_request("extra.folders must be an array"));
                };
                if items.len() > MAX_LIST_ITEMS {
                    return Err(ApiError::bad_request(format!(
                        "extra.folders must have at most {MAX_LIST_ITEMS} entries"
                    )));
                }
                let mut resolved = Vec::with_capacity(items.len());
                for entry in items {
                    push_unique(&mut resolved, resolve_folder_ref(entry, folders)?);
                }
                if !resolved.is_empty() {
                    out.insert("folders".into(), json!(resolved));
                }
            }
            "has_url" | "has_note" => {
                if let Some(b) = value.as_bool() {
                    out.insert(key.clone(), json!(b));
                } else {
                    return Err(ApiError::bad_request(format!(
                        "extra.{key} must be a boolean"
                    )));
                }
            }
            "url_text" | "note_text" => {
                let Some(s) = value.as_str() else {
                    return Err(ApiError::bad_request(format!(
                        "extra.{key} must be a string"
                    )));
                };
                validate_text(s, &format!("extra.{key}"))?;
                if !s.is_empty() {
                    out.insert(key.clone(), json!(s));
                }
            }
            "exif" => {
                if let Some(exif) = parse_exif_filter(value)? {
                    out.insert("exif".into(), exif);
                }
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown extra field `{other}`"
                )));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_preset_json(
    name: &str,
    min_rating: Option<u8>,
    unseen_only: bool,
    favourites_only: bool,
    kinds: Vec<&'static str>,
    orientation: Option<&'static str>,
    color: Option<&'static str>,
    extensions: Vec<String>,
    tags: Vec<String>,
    excluded_tags: Vec<String>,
    exact_tags: Vec<String>,
    exact_excluded_tags: Vec<String>,
    tags_any: bool,
    tag_untagged: bool,
    oklab_bins: Vec<u8>,
    search_query: String,
    untagged_only: bool,
    unsorted_only: bool,
    extra: Map<String, Value>,
) -> Value {
    json!({
        "id": "",
        "name": name,
        "min_rating": min_rating,
        "unseen_only": unseen_only,
        "favourites_only": favourites_only,
        "kinds": kinds,
        "orientation": orientation,
        "color": color,
        "extensions": extensions,
        "tags": tags,
        "excluded_tags": excluded_tags,
        "exact_tags": exact_tags,
        "exact_excluded_tags": exact_excluded_tags,
        "tags_any": tags_any,
        "tag_untagged": tag_untagged,
        "oklab_bins": oklab_bins,
        "search_query": search_query,
        "untagged_only": untagged_only,
        "unsorted_only": unsorted_only,
        "extra": Value::Object(extra),
    })
}

/// Validates and normalizes a native Suzaku `SmartFolderPreset` JSON object.
fn normalize_suzaku_preset(
    obj: &Map<String, Value>,
    name: &str,
    folders: &HashMap<String, u32>,
) -> Result<Value, ApiError> {
    let min_rating = match obj.get("min_rating") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let r = n
                .as_u64()
                .filter(|&v| v <= 5)
                .ok_or_else(|| ApiError::bad_request("min_rating must be an integer 0..=5"))?;
            Some(r as u8)
        }
        Some(_) => {
            return Err(ApiError::bad_request("min_rating must be an integer 0..=5"));
        }
    };
    let oklab_bins = match obj.get("oklab_bins") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_LIST_ITEMS {
                return Err(ApiError::bad_request(format!(
                    "oklab_bins must have at most {MAX_LIST_ITEMS} entries"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for entry in items {
                let bin = entry
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| {
                        ApiError::bad_request("oklab_bins must contain integers 0..=255")
                    })?;
                push_unique(&mut out, bin);
            }
            out
        }
        Some(_) => return Err(ApiError::bad_request("oklab_bins must be an array")),
    };
    let search_query = opt_string(obj, "search_query")?;
    validate_text(&search_query, "search_query")?;
    let extra = match obj.get("extra") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => normalize_extra(map, folders)?,
        Some(_) => return Err(ApiError::bad_request("extra must be an object")),
    };
    let (kinds, extensions) = parse_kinds_and_extensions(obj.get("kinds"), obj.get("extensions"))?;
    Ok(build_preset_json(
        name,
        min_rating,
        opt_bool(obj, "unseen_only")?,
        opt_bool(obj, "favourites_only")?,
        kinds,
        parse_orientation(obj.get("orientation"))?,
        parse_color(obj.get("color"))?,
        extensions,
        parse_string_list(obj.get("tags"), "tags", false)?,
        parse_string_list(obj.get("excluded_tags"), "excluded_tags", false)?,
        parse_string_list(obj.get("exact_tags"), "exact_tags", false)?,
        parse_string_list(obj.get("exact_excluded_tags"), "exact_excluded_tags", false)?,
        opt_bool(obj, "tags_any")?,
        opt_bool(obj, "tag_untagged")?,
        oklab_bins,
        search_query,
        opt_bool(obj, "untagged_only")?,
        opt_bool(obj, "unsorted_only")?,
        extra,
    ))
}

/// Validates and converts a mobile `CollectionQuery` JSON object into a canonical Suzaku preset.
fn normalize_collection_query(
    obj: &Map<String, Value>,
    name: &str,
    folders: &HashMap<String, u32>,
) -> Result<Value, ApiError> {
    check_allowed_keys(obj, QUERY_WRAPPER_FIELDS, "query")?;
    let mut extra = Map::new();
    let mut untagged_only = false;
    let mut unsorted_only = false;
    let mut favourites_only = opt_bool(obj, "favoritesOnly")?;
    let unseen_only = opt_bool(obj, "unseenOnly")?;
    let mut search_parts: Vec<String> = Vec::new();

    let Some(Value::Object(base_map)) = obj.get("base") else {
        return Err(ApiError::bad_request("query.base must be an object"));
    };
    check_allowed_keys(
        base_map,
        &["kind", "folderId", "recursive", "query"],
        "query.base",
    )?;
    let kind = base_map
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("query.base.kind must be a string"))?;
    match kind {
        "all" => {}
        "unsorted" => unsorted_only = true,
        "untagged" => untagged_only = true,
        "favorites" => favourites_only = true,
        "folder" => {
            if base_map.get("recursive").and_then(Value::as_bool) == Some(false) {
                return Err(ApiError::bad_request(
                    "non-recursive folder smart folders are not supported on desktop",
                ));
            }
            let raw_id = base_map
                .get("folderId")
                .ok_or_else(|| ApiError::bad_request("query.base.folderId is required"))?;
            let id = resolve_folder_ref(raw_id, folders)?;
            extra.insert("folders".into(), json!([id]));
        }
        "search" => {
            if let Some(raw_id) = base_map.get("folderId").filter(|v| !v.is_null()) {
                if base_map.get("recursive").and_then(Value::as_bool) == Some(false) {
                    return Err(ApiError::bad_request(
                        "non-recursive folder smart folders are not supported on desktop",
                    ));
                }
                let id = resolve_folder_ref(raw_id, folders)?;
                extra.insert("folders".into(), json!([id]));
            }
            let raw_q = opt_string(base_map, "query")?;
            for token in raw_q.split_whitespace() {
                match token.to_ascii_lowercase().as_str() {
                    "is:unsorted" => unsorted_only = true,
                    "is:untagged" => untagged_only = true,
                    "is:favorites" | "is:fav" | "is:favourite" => favourites_only = true,
                    _ => search_parts.push(token.to_string()),
                }
            }
        }
        other => {
            return Err(ApiError::bad_request(format!(
                "query.base.kind `{other}` cannot be saved as a desktop Smart Folder"
            )));
        }
    }

    let search_text = opt_string(obj, "searchText")?;
    if !search_text.trim().is_empty() {
        search_parts.push(search_text.trim().to_string());
    }
    let search_query = search_parts.join(" ");
    validate_text(&search_query, "query.searchText")?;

    if let Some(fields) = obj.get("searchFields").filter(|v| !v.is_null()) {
        let Value::Array(items) = fields else {
            return Err(ApiError::bad_request("query.searchFields must be an array"));
        };
        if !items.is_empty() {
            let mut scope = Map::new();
            for field in SCOPE_FIELDS {
                scope.insert((*field).into(), json!(false));
            }
            for entry in items {
                let Some(raw) = entry.as_str() else {
                    return Err(ApiError::bad_request(
                        "query.searchFields must contain strings",
                    ));
                };
                let mapped = match raw {
                    "name" => "name",
                    "tags" => "tags",
                    "notes" => "notes",
                    "url" => "url",
                    "extension" => "extension",
                    "folderName" | "folder_name" => "folder_name",
                    "folderDescription" | "folder_description" => "folder_description",
                    "ocrText" | "ocr_text" => "ocr_text",
                    other => {
                        return Err(ApiError::bad_request(format!(
                            "unknown search field `{other}`"
                        )));
                    }
                };
                scope.insert(mapped.into(), json!(true));
            }
            if let Some(normalized_scope) = parse_scope(&Value::Object(scope))? {
                extra.insert("scope".into(), normalized_scope);
            }
        }
    }

    let mut tags = Vec::new();
    let mut excluded_tags = Vec::new();
    let mut tags_any = false;
    if let Some(tf) = obj.get("tagFilter").filter(|v| !v.is_null()) {
        let Value::Object(tf_map) = tf else {
            return Err(ApiError::bad_request("query.tagFilter must be an object"));
        };
        check_allowed_keys(
            tf_map,
            &["include", "exclude", "required", "rule"],
            "query.tagFilter",
        )?;
        let include = parse_string_list(tf_map.get("include"), "tagFilter.include", false)?;
        let required = parse_string_list(tf_map.get("required"), "tagFilter.required", false)?;
        excluded_tags = parse_string_list(tf_map.get("exclude"), "tagFilter.exclude", false)?;
        let rule = tf_map.get("rule").and_then(Value::as_str).unwrap_or("and");
        if rule == "or" && !required.is_empty() {
            return Err(ApiError::bad_request(
                "cannot combine required tags with OR tag matching in a desktop Smart Folder",
            ));
        }
        if rule != "and" && rule != "or" {
            return Err(ApiError::bad_request(
                "query.tagFilter.rule must be `and` or `or`",
            ));
        }
        tags_any = rule == "or";
        for tag in required.into_iter().chain(include) {
            push_unique(&mut tags, tag);
        }
        if tags.len() > MAX_LIST_ITEMS {
            return Err(ApiError::bad_request(format!(
                "tags must have at most {MAX_LIST_ITEMS} entries"
            )));
        }
    }

    let color = parse_color(obj.get("colorFamily"))?;
    let orientation = match obj.get("shape").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("panoramic") => {
            extra.insert("ratio".into(), json!({ "min": 2.0, "max": null }));
            None
        }
        other => parse_orientation(other)?,
    };

    let mut min_rating = None;
    if let Some(rating) = obj.get("rating").filter(|v| !v.is_null()) {
        let Value::Object(r_map) = rating else {
            return Err(ApiError::bad_request("query.rating must be an object"));
        };
        check_allowed_keys(r_map, &["mode", "stars"], "query.rating")?;
        let mode = r_map
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request("query.rating.mode must be a string"))?;
        match mode {
            "any" => {}
            "min" => {
                let stars = r_map
                    .get("stars")
                    .and_then(Value::as_u64)
                    .filter(|&v| (1..=5).contains(&v))
                    .ok_or_else(|| {
                        ApiError::bad_request("query.rating.stars must be 1..=5 for min")
                    })?;
                min_rating = Some(stars as u8);
            }
            "exact" => {
                let stars = r_map
                    .get("stars")
                    .and_then(Value::as_u64)
                    .filter(|&v| v <= 5)
                    .ok_or_else(|| {
                        ApiError::bad_request("query.rating.stars must be 0..=5 for exact")
                    })?;
                extra.insert("rating_set".into(), json!(1u8 << stars));
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown rating mode `{other}`"
                )));
            }
        }
    }

    let date_from = match obj.get("dateFromMs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_i64()
                .ok_or_else(|| ApiError::bad_request("invalid dateFromMs"))?,
        ),
        Some(_) => return Err(ApiError::bad_request("dateFromMs must be an integer")),
    };
    let date_to = match obj.get("dateToMs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_i64()
                .ok_or_else(|| ApiError::bad_request("invalid dateToMs"))?,
        ),
        Some(_) => return Err(ApiError::bad_request("dateToMs must be an integer")),
    };
    if let (Some(from), Some(to)) = (date_from, date_to)
        && from > to
    {
        return Err(ApiError::bad_request(
            "dateFromMs must not be greater than dateToMs",
        ));
    }
    if date_from.is_some() || date_to.is_some() {
        let to_exclusive = match date_to {
            Some(ms) => Some(
                ms.checked_add(1)
                    .ok_or_else(|| ApiError::bad_request("dateToMs overflow"))?,
            ),
            None => None,
        };
        extra.insert(
            "added".into(),
            json!({
                "preset": "Custom",
                "from_ms": date_from,
                "to_ms": to_exclusive,
            }),
        );
    }

    let (kinds, extensions) = parse_kinds_and_extensions(obj.get("kinds"), obj.get("extensions"))?;
    Ok(build_preset_json(
        name,
        min_rating,
        unseen_only,
        favourites_only,
        kinds,
        orientation,
        color,
        extensions,
        tags,
        excluded_tags,
        Vec::new(),
        Vec::new(),
        tags_any,
        false,
        Vec::new(),
        search_query,
        untagged_only,
        unsorted_only,
        extra,
    ))
}

enum NativeSource<'a> {
    PresetWrapper(&'a Map<String, Value>),
    QueryWrapper(&'a Map<String, Value>),
    TopLevel(&'a Map<String, Value>),
}

impl<'a> NativeSource<'a> {
    fn has_rule_fields(&self) -> bool {
        match self {
            Self::QueryWrapper(_) => true,
            Self::PresetWrapper(map) | Self::TopLevel(map) => NATIVE_PRESET_FIELDS
                .iter()
                .any(|key| map.contains_key(*key)),
        }
    }

    fn wrapper_name(&self) -> Result<Option<String>, ApiError> {
        let Self::PresetWrapper(map) = self else {
            return Ok(None);
        };
        match map.get("name") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(raw)) if !raw.trim().is_empty() => Ok(Some(raw.trim().to_string())),
            Some(_) => Err(ApiError::bad_request("name must be a non-empty string")),
        }
    }
}

fn validate_top_level_keys(body: &Value, is_update: bool) -> Result<&Map<String, Value>, ApiError> {
    let Value::Object(map) = body else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    for key in map.keys() {
        let allowed_envelope = matches!(
            key.as_str(),
            "name" | "conditions" | "preset" | "smartFolder" | "query"
        ) || (is_update && key == "id");
        if !allowed_envelope && !NATIVE_PRESET_FIELDS.contains(&key.as_str()) {
            return Err(ApiError::bad_request(format!("unknown field `{key}`")));
        }
    }
    Ok(map)
}

fn extract_native_source<'a>(
    map: &'a Map<String, Value>,
) -> Result<Option<NativeSource<'a>>, ApiError> {
    let wrappers: Vec<(&str, &Value)> = ["preset", "smartFolder", "query"]
        .into_iter()
        .filter_map(|key| map.get(key).filter(|v| !v.is_null()).map(|v| (key, v)))
        .collect();
    if wrappers.len() > 1 {
        return Err(ApiError::bad_request(
            "give only one of preset, smartFolder, or query",
        ));
    }
    let has_top_level_native = NATIVE_PRESET_FIELDS
        .iter()
        .any(|key| map.contains_key(*key));
    if let Some((key, value)) = wrappers.first() {
        if has_top_level_native {
            return Err(ApiError::bad_request(format!(
                "do not mix `{key}` with top-level preset fields"
            )));
        }
        let Value::Object(inner) = value else {
            return Err(ApiError::bad_request(format!("{key} must be an object")));
        };
        if *key == "query" {
            return Ok(Some(NativeSource::QueryWrapper(inner)));
        }
        for inner_key in inner.keys() {
            if inner_key != "id"
                && inner_key != "name"
                && !NATIVE_PRESET_FIELDS.contains(&inner_key.as_str())
            {
                return Err(ApiError::bad_request(format!(
                    "unknown field `{inner_key}` in {key}"
                )));
            }
        }
        return Ok(Some(NativeSource::PresetWrapper(inner)));
    }
    if has_top_level_native {
        return Ok(Some(NativeSource::TopLevel(map)));
    }
    Ok(None)
}

fn normalize_native(
    source: &NativeSource<'_>,
    name: &str,
    folders: &HashMap<String, u32>,
) -> Result<Value, ApiError> {
    match source {
        NativeSource::QueryWrapper(map) => normalize_collection_query(map, name, folders),
        NativeSource::PresetWrapper(map) | NativeSource::TopLevel(map) => {
            normalize_suzaku_preset(map, name, folders)
        }
    }
}

fn fresh_id(list: &[Value]) -> String {
    let stamp = now_ms();
    (0u32..)
        .map(|n| format!("{API_ID_PREFIX}{stamp:x}-{n}"))
        .find(|id| list.iter().all(|p| preset_id(p) != Some(id)))
        .expect("an unused id")
}

/// Reads the preset list, lets `change` edit it, and saves it in one write transaction.
fn write_presets<F>(state: &DaemonState, change: F) -> Result<Value, ApiError>
where
    F: FnOnce(&rusqlite::Connection, &mut Vec<Value>) -> Result<Value, ApiError>,
{
    require_writable(state)?;
    let db = lock_db_writable(state)?;
    let tx = begin_item_update(&db)?;
    let mut list = presets::read_presets(&tx).map_err(storage)?;
    let reply = change(&tx, &mut list)?;
    presets::write_presets(&tx, &list).map_err(storage)?;
    tx.commit().map_err(sql_err("commit smart folders"))?;
    state.bump_epoch();
    drop(db);
    Ok(reply)
}

fn create(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let map = validate_top_level_keys(body, false)?;
    let conditions = map.get("conditions").filter(|v| !v.is_null());
    let native = extract_native_source(map)?;
    if conditions.is_some() && native.is_some() {
        return Err(ApiError::bad_request(
            "give either conditions or native preset fields, not both",
        ));
    }
    let name = match json_string_non_empty(body, &["name"], false)? {
        Some(name) => name,
        None => native
            .as_ref()
            .map(NativeSource::wrapper_name)
            .transpose()?
            .flatten()
            .ok_or_else(|| ApiError::bad_request("missing name"))?,
    };
    validate_name(&name)?;
    if conditions.is_none() && native.is_none() {
        return Err(ApiError::bad_request("missing conditions or preset"));
    }
    write_presets(state, |conn, list| {
        if list.len() >= MAX_PRESETS {
            return Err(ApiError::bad_request(format!(
                "smart folder limit ({MAX_PRESETS}) reached"
            )));
        }
        let folders = presets::folder_references(conn).map_err(storage)?;
        let (mut preset, dropped) = match (conditions, native.as_ref()) {
            (Some(conditions), None) => translate(conditions, &name, &folders)?,
            (None, Some(native)) => (normalize_native(native, &name, &folders)?, Vec::new()),
            _ => unreachable!("validated above"),
        };
        preset["id"] = json!(fresh_id(list));
        preset["name"] = json!(name);
        list.push(preset.clone());
        Ok(json!({"smartFolder": preset, "droppedRules": dropped}))
    })
}

fn update(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let map = validate_top_level_keys(body, true)?;
    let key = json_string_non_empty(body, &["id"], false)?
        .ok_or_else(|| ApiError::bad_request("missing id"))?;
    let conditions = map.get("conditions").filter(|v| !v.is_null());
    let native = extract_native_source(map)?;
    if conditions.is_some() && native.is_some() {
        return Err(ApiError::bad_request(
            "give either conditions or native preset fields, not both",
        ));
    }
    let name = match json_string_non_empty(body, &["name"], false)? {
        Some(name) => Some(name),
        None => native
            .as_ref()
            .map(NativeSource::wrapper_name)
            .transpose()?
            .flatten(),
    };
    if let Some(ref name) = name {
        validate_name(name)?;
    }
    let native_rules = native.as_ref().filter(|src| src.has_rule_fields());
    if name.is_none() && conditions.is_none() && native_rules.is_none() {
        return Err(ApiError::bad_request(
            "nothing to update: give name, conditions, or preset",
        ));
    }
    write_presets(state, |conn, list| {
        let index = find(list, &key)?;
        let current = list[index].clone();
        let name = name.unwrap_or_else(|| {
            current
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        });
        let mut dropped = Vec::new();
        let mut preset = match (conditions, native_rules) {
            (Some(conditions), None) => {
                let folders = presets::folder_references(conn).map_err(storage)?;
                let (preset, issues) = translate(conditions, &name, &folders)?;
                dropped = issues;
                preset
            }
            (None, Some(native)) => {
                let folders = presets::folder_references(conn).map_err(storage)?;
                normalize_native(native, &name, &folders)?
            }
            (None, None) => current.clone(),
            _ => unreachable!("validated above"),
        };
        preset["id"] = current["id"].clone();
        preset["name"] = json!(name);
        list[index] = preset.clone();
        Ok(json!({"smartFolder": preset, "droppedRules": dropped}))
    })
}

fn delete(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let key = json_string_non_empty(body, &["id"], false)?
        .ok_or_else(|| ApiError::bad_request("missing id"))?;
    write_presets(state, |_, list| {
        let removed = list.remove(find(list, &key)?);
        Ok(json!({"deleted": removed, "undoable": false}))
    })
}

fn list(state: &DaemonState) -> Result<Value, ApiError> {
    let db = read_db(state)?;
    let _view = snapshot(&db)?;
    let list = presets::read_presets(db.conn()).map_err(storage)?;
    Ok(Value::Array(list))
}

/// The Smart Folder write behind `route` (`create`, `update`, `delete`), for HTTP and MCP.
pub(crate) fn run(state: &DaemonState, route: &str, body: &Value) -> Result<Value, ApiError> {
    match route {
        "create" => create(state, body),
        "update" => update(state, body),
        "delete" => delete(state, body),
        other => Err(ApiError::not_found(format!(
            "no smart folder route {other}"
        ))),
    }
}

/// `POST /api/smartFolder/create` (any authenticated caller; refuses in Read-Only Mode).
pub async fn smart_folder_create(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || run(&state, "create", &body)).await
}

/// `POST /api/smartFolder/update` (any authenticated caller; refuses in Read-Only Mode).
pub async fn smart_folder_update(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || run(&state, "update", &body)).await
}

/// `POST /api/smartFolder/delete` (any authenticated caller; refuses in Read-Only Mode).
pub async fn smart_folder_delete(
    State(state): State<DaemonState>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || run(&state, "delete", &body)).await
}

/// `GET /api/smartFolder/list` (any paired caller).
pub async fn smart_folder_list(State(state): State<DaemonState>) -> Response {
    run_json(move || list(&state)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_exif_filter_accepts_gps_rules_and_nulls_and_rejects_bad_bboxes() {
        // Plain camera EXIF with explicit null GPS keys (older desktop serialization) succeeds.
        let plain = parse_exif_filter(&json!({
            "camera_text": "SONY",
            "has_gps": null,
            "gps_bbox": null,
        }))
        .expect("plain exif with null gps")
        .expect("non-empty");
        assert_eq!(plain, json!({ "camera_text": "SONY" }));

        // GPS-only & combined GPS + bbox round-trip cleanly.
        let gps = parse_exif_filter(&json!({
            "has_gps": true,
            "gps_bbox": { "min_lat": 35.0, "min_lon": 139.0, "max_lat": 36.0, "max_lon": 140.0 }
        }))
        .expect("valid gps exif")
        .expect("non-empty");
        assert_eq!(gps["has_gps"], json!(true));
        assert_eq!(gps["gps_bbox"]["min_lat"], json!(35.0));
        assert_eq!(gps["gps_bbox"]["max_lon"], json!(140.0));

        // Negated GPS works too.
        let neg = parse_exif_filter(&json!({ "has_gps": false }))
            .expect("negated gps")
            .expect("non-empty");
        assert_eq!(neg, json!({ "has_gps": false }));

        // Invalid types and out-of-range / inverted bboxes fail cleanly.
        for bad in [
            json!({ "has_gps": "yes" }),
            json!({ "gps_bbox": "35,139,36,140" }),
            json!({ "gps_bbox": { "min_lat": 91.0, "min_lon": 0.0, "max_lat": 92.0, "max_lon": 1.0 } }),
            json!({ "gps_bbox": { "min_lat": 36.0, "min_lon": 139.0, "max_lat": 35.0, "max_lon": 140.0 } }),
            json!({ "gps_bbox": { "min_lat": 35.0, "min_lon": 140.0, "max_lat": 36.0, "max_lon": 139.0 } }),
            json!({ "gps_bbox": { "min_lat": 35.0, "min_lon": 139.0, "max_lat": 36.0 } }),
        ] {
            assert!(
                parse_exif_filter(&bad).is_err(),
                "expected invalid exif payload to be rejected: {bad}"
            );
        }
    }
}
