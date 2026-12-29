//! Eagle Smart Folders → Suzaku Smart Folder presets.
//!
//! Eagle keeps its smart folders in the root `metadata.json` (`smartFolders`). The exporter
//! still round-trips that array as opaque JSON ([`crate::root_meta::EagleLibraryMetadata`]);
//! this module reads a typed view of it and translates each folder, best effort, into the
//! preset JSON Suzaku stores in `schema_meta` (the format of the desktop's
//! `SmartFolderPreset::to_json`). Both the CLI adopter and the desktop's incremental Eagle sync
//! write through [`import_smart_folders`], so the preset store and its defaults live here.
//!
//! **Rule shape**: `conditions` is a list of groups `{match: "AND"|"OR", boolean: "TRUE"|"FALSE",
//! rules: [{property, method, value, unit?}]}`. Groups are combined with AND and `boolean: FALSE`
//! makes a group an exclusion.
//!
//! **Best effort, never broader by accident.** A Suzaku preset is one AND of predicates, so a
//! rule that cannot be expressed is *dropped* and reported. Dropping one rule of an AND group,
//! a whole OR group or a whole exclusion group only widens the result, so the preset shows a
//! superset of the Eagle folder, never a different set. A rule of an OR group is never dropped
//! on its own (that would narrow the group); the whole group goes instead. A folder with no
//! translatable rule at all is not imported, since it would match every item.
//!
//! **Nested folders** are flattened depth first and named `Parent / Child`. Eagle does not
//! document whether a child also applies its parent's conditions; each preset only uses the
//! folder's own conditions, which is the superset of both readings.
//!
//! **Idempotency.** Imported presets get the id `eagle-<Eagle id>`. Next to the preset list,
//! `schema_meta` records per Eagle folder a fingerprint of its translation and its Eagle name
//! ([`IMPORTED_META_KEY`]). A pass only writes when a fingerprint or name changed: a new Eagle
//! folder is added, a changed one updates its preset's filter (and its name only when Eagle
//! renamed it, so a rename made in Suzaku survives), and a preset the user deleted is not
//! brought back. Presets of folders deleted in Eagle are left alone.

use std::collections::{BTreeMap, HashMap};

use phoenix_core::{PhoenixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The `schema_meta` key holding Suzaku's Smart Folder presets (a JSON array).
pub const PRESETS_META_KEY: &str = "suzaku_smart_folders";
/// The `schema_meta` key recording which Eagle smart folders were imported, and how.
pub const IMPORTED_META_KEY: &str = "eagle_smart_folders_imported";
/// Prefix of the preset id of an imported Eagle smart folder.
pub const PRESET_ID_PREFIX: &str = "eagle-";

/// The preset id an Eagle smart folder is imported under.
pub fn preset_id_for(eagle_id: &str) -> String {
    format!("{PRESET_ID_PREFIX}{eagle_id}")
}

/// Suzaku's built-in presets, shown while a library has no saved list. The first import into
/// such a library starts from them, so importing Eagle folders never hides them.
pub fn default_presets() -> Vec<Value> {
    vec![
        preset_json("top-rated", "Top Rated (4★+)", |p| {
            p.insert("min_rating".into(), json!(4));
        }),
        preset_json("unseen-videos", "Unseen Videos", |p| {
            p.insert("unseen_only".into(), json!(true));
            p.insert("kinds".into(), json!(["video"]));
        }),
        preset_json("portrait-shots", "Portraits", |p| {
            p.insert("kinds".into(), json!(["image"]));
            p.insert("orientation".into(), json!("portrait"));
        }),
    ]
}

fn preset_json(id: &str, name: &str, fill: impl FnOnce(&mut Map<String, Value>)) -> Value {
    let mut body = Map::new();
    body.insert("id".into(), json!(id));
    body.insert("name".into(), json!(name));
    fill(&mut body);
    Value::Object(body)
}

// ── Typed view ────────────────────────────────────────────────────────────────────────────

/// One Eagle smart folder (typed view of a `smartFolders` entry).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EagleSmartFolder {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub conditions: Vec<Value>,
    #[serde(default)]
    pub children: Vec<Value>,
}

/// One condition group of a smart folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EagleConditionGroup {
    /// `"AND"` (default) or `"OR"`.
    #[serde(default, rename = "match")]
    pub match_mode: Option<String>,
    /// `"FALSE"` makes the group an exclusion.
    #[serde(default)]
    pub boolean: Option<Value>,
    /// Required: a group without it (another tool's shape) is reported, not read as empty.
    pub rules: Vec<Value>,
}

impl EagleConditionGroup {
    fn is_or(&self) -> bool {
        self.match_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("or"))
    }

    fn is_exclusion(&self) -> bool {
        match &self.boolean {
            Some(Value::Bool(b)) => !b,
            Some(Value::String(s)) => s.eq_ignore_ascii_case("false"),
            _ => false,
        }
    }
}

/// One rule of a condition group.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EagleRule {
    pub property: String,
    pub method: String,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub unit: Option<String>,
}

impl EagleRule {
    /// `tags union [a, b]`: a short human form for reports.
    fn describe(&self) -> String {
        let value = match &self.value {
            Value::Null => String::new(),
            Value::String(s) => format!(" \"{s}\""),
            other => format!(" {other}"),
        };
        let unit = self
            .unit
            .as_deref()
            .map(|u| format!(" {u}"))
            .unwrap_or_default();
        format!("{} {}{value}{unit}", self.property, self.method)
    }
}

// ── Translation ───────────────────────────────────────────────────────────────────────────

/// A rule (or folder) that could not be carried over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartFolderIssue {
    /// The folder's display name (`Parent / Child` when nested).
    pub folder: String,
    /// The rule in short form; empty when the issue is about the whole folder.
    pub rule: String,
    pub reason: String,
}

impl std::fmt::Display for SmartFolderIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.rule.is_empty() {
            write!(f, "{}: {}", self.folder, self.reason)
        } else {
            write!(f, "{}: {} ({})", self.folder, self.rule, self.reason)
        }
    }
}

/// One Eagle smart folder translated into a Suzaku preset.
#[derive(Debug, Clone, PartialEq)]
pub struct TranslatedSmartFolder {
    pub eagle_id: String,
    /// `Parent / Child` for nested folders.
    pub name: String,
    /// The preset JSON (with `id` and `name`), or `None` when no rule could be translated.
    pub preset: Option<Value>,
    /// Rules that were dropped, or why the folder was not imported.
    pub issues: Vec<SmartFolderIssue>,
}

impl TranslatedSmartFolder {
    /// Stable digest of what the import would write (the filter and whether it imports at
    /// all, not the name), so a re-sync can tell an unchanged folder from an edited one.
    fn fingerprint(&self) -> String {
        let body = self.preset.as_ref().map(|p| {
            let mut p = p.clone();
            if let Some(obj) = p.as_object_mut() {
                obj.remove("id");
                obj.remove("name");
            }
            p
        });
        let mut hasher = blake3::Hasher::new();
        hasher.update(serde_json::to_string(&body).unwrap_or_default().as_bytes());
        hasher.finalize().to_hex().to_string()
    }
}

/// Translates every smart folder (children included, depth first) of a root
/// `metadata.json`'s `smartFolders` array. `folder_ids` maps Eagle folder ids to the Suzaku
/// folder row ids, for `folders` rules.
pub fn translate_smart_folders(
    raw: &[Value],
    folder_ids: &HashMap<String, u32>,
) -> Vec<TranslatedSmartFolder> {
    let mut out = Vec::new();
    let mut stack: Vec<(Value, Option<String>, usize)> = raw
        .iter()
        .enumerate()
        .rev()
        .map(|(index, entry)| (entry.clone(), None, index))
        .collect();
    while let Some((entry, parent, index)) = stack.pop() {
        let fallback_name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("(unnamed)")
            .to_owned();
        let display = |name: &str| match parent.as_deref() {
            Some(p) => format!("{p} / {name}"),
            None => name.to_string(),
        };
        let folder = match serde_json::from_value::<EagleSmartFolder>(entry) {
            Ok(f) if !f.id.is_empty() => f,
            Ok(_) | Err(_) => {
                // Without an id there is nothing to key the preset on: report it, import nothing.
                out.push(TranslatedSmartFolder {
                    eagle_id: String::new(),
                    name: display(&fallback_name),
                    preset: None,
                    issues: vec![SmartFolderIssue {
                        folder: display(&fallback_name),
                        rule: String::new(),
                        reason: format!("smart folder #{} is unreadable", index + 1),
                    }],
                });
                continue;
            }
        };
        let name = display(if folder.name.trim().is_empty() {
            "(unnamed)"
        } else {
            folder.name.trim()
        });
        out.push(translate_folder(&folder, &name, folder_ids));
        for (i, child) in folder.children.into_iter().enumerate().rev() {
            stack.push((child, Some(name.clone()), i));
        }
    }
    out
}

/// Translates one folder's own conditions (children are separate presets).
pub fn translate_folder(
    folder: &EagleSmartFolder,
    display_name: &str,
    folder_ids: &HashMap<String, u32>,
) -> TranslatedSmartFolder {
    let mut draft = Draft::default();
    let mut issues = Vec::new();
    let mut issue = |rule: String, reason: String| {
        issues.push(SmartFolderIssue {
            folder: display_name.to_string(),
            rule,
            reason,
        });
    };
    for (gi, raw_group) in folder.conditions.iter().enumerate() {
        let group: EagleConditionGroup = match serde_json::from_value(raw_group.clone()) {
            Ok(g) => g,
            Err(_) => {
                issue(
                    format!("condition group #{}", gi + 1),
                    "unreadable condition group".into(),
                );
                continue;
            }
        };
        let mut rules = Vec::with_capacity(group.rules.len());
        let mut unreadable = Vec::new();
        for raw_rule in &group.rules {
            match serde_json::from_value::<EagleRule>(raw_rule.clone()) {
                Ok(r) => rules.push(r),
                Err(_) => unreadable.push(raw_rule.to_string()),
            }
        }
        let or_like = group.is_or() && group.rules.len() > 1;
        if group.is_exclusion() || or_like {
            // All-or-nothing: a partial OR / exclusion would narrow the result.
            if !unreadable.is_empty() {
                for raw in unreadable {
                    issue(raw, "unrecognised rule format".into());
                }
                for r in &rules {
                    issue(r.describe(), "dropped with its group".into());
                }
                continue;
            }
            let result = if group.is_exclusion() {
                draft.apply_exclusion(&rules, group.is_or() || rules.len() == 1)
            } else {
                draft.apply_any_of(&rules, folder_ids)
            };
            if let Err(reason) = result {
                for r in &rules {
                    issue(r.describe(), reason.clone());
                }
            }
            continue;
        }
        for raw in unreadable {
            issue(raw, "unrecognised rule format".into());
        }
        for rule in &rules {
            if let Err(reason) = draft.apply_rule(rule, folder_ids) {
                issue(rule.describe(), reason);
            }
        }
    }

    let preset_id = preset_id_for(&folder.id);
    let preset = if draft.has_predicates() {
        Some(draft.into_json(&preset_id, display_name))
    } else {
        issues.push(SmartFolderIssue {
            folder: display_name.to_string(),
            rule: String::new(),
            reason: "no rule could be translated, so it was not imported".into(),
        });
        None
    };
    TranslatedSmartFolder {
        eagle_id: folder.id.clone(),
        name: display_name.to_string(),
        preset,
        issues,
    }
}

/// An inclusive range with optional ends.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Range {
    min: Option<u64>,
    max: Option<u64>,
}

impl Range {
    fn is_set(&self) -> bool {
        self.min.is_some() || self.max.is_some()
    }

    /// AND of two ranges.
    fn intersect(&mut self, other: Range) {
        self.min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    fn to_json(self) -> Value {
        json!({ "min": self.min, "max": self.max })
    }

    /// Width and height are `u32` in Suzaku: a bound past that would fail to parse and drop
    /// every other extra predicate with it.
    fn clamped_u32(self) -> Range {
        let clamp = |v: Option<u64>| v.map(|v| v.min(u64::from(u32::MAX)));
        Range {
            min: clamp(self.min),
            max: clamp(self.max),
        }
    }
}

/// An inclusive floating-point range with optional ends (for EXIF aperture, focal length, shutter).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct FloatRange {
    min: Option<f64>,
    max: Option<f64>,
}

impl FloatRange {
    fn is_set(&self) -> bool {
        self.min.is_some() || self.max.is_some()
    }

    fn intersect(&mut self, other: FloatRange) {
        self.min = match (self.min, other.min) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.max = match (self.max, other.max) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    fn to_json(self) -> Value {
        json!({ "min": self.min, "max": self.max })
    }
}

/// EXIF camera predicates collected for `extra.exif`.
#[derive(Debug, Default)]
struct ExifDraft {
    camera_text: String,
    lens_text: String,
    iso: Range,
    aperture: FloatRange,
    focal_length_mm: FloatRange,
    exposure_secs: FloatRange,
}

impl ExifDraft {
    fn is_set(&self) -> bool {
        !self.camera_text.is_empty()
            || !self.lens_text.is_empty()
            || self.iso.is_set()
            || self.aperture.is_set()
            || self.focal_length_mm.is_set()
            || self.exposure_secs.is_set()
    }

    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if !self.camera_text.is_empty() {
            obj.insert("camera_text".into(), json!(self.camera_text));
        }
        if !self.lens_text.is_empty() {
            obj.insert("lens_text".into(), json!(self.lens_text));
        }
        if self.iso.is_set() {
            obj.insert("iso".into(), self.iso.clamped_u32().to_json());
        }
        if self.aperture.is_set() {
            obj.insert("aperture".into(), self.aperture.to_json());
        }
        if self.focal_length_mm.is_set() {
            obj.insert("focal_length_mm".into(), self.focal_length_mm.to_json());
        }
        if self.exposure_secs.is_set() {
            obj.insert("exposure_secs".into(), self.exposure_secs.to_json());
        }
        Value::Object(obj)
    }
}

/// The preset being built: one AND of predicates.
#[derive(Debug, Default)]
struct Draft {
    tags: Vec<String>,
    tags_any: bool,
    excluded_tags: Vec<String>,
    untagged_only: bool,
    unsorted_only: bool,
    extensions: Vec<String>,
    kinds: Vec<&'static str>,
    rating_set: u8,
    size_bytes: Range,
    width: Range,
    height: Range,
    duration_ms: Range,
    added: Option<&'static str>,
    modified: Option<&'static str>,
    folders: Vec<u32>,
    has_url: Option<bool>,
    url_text: String,
    has_note: Option<bool>,
    note_text: String,
    exif: ExifDraft,
}

type Rule = std::result::Result<(), String>;

impl Draft {
    fn has_predicates(&self) -> bool {
        !self.tags.is_empty()
            || !self.excluded_tags.is_empty()
            || self.untagged_only
            || self.unsorted_only
            || !self.extensions.is_empty()
            || !self.kinds.is_empty()
            || self.rating_set != 0
            || self.size_bytes.is_set()
            || self.width.is_set()
            || self.height.is_set()
            || self.duration_ms.is_set()
            || self.added.is_some()
            || self.modified.is_some()
            || !self.folders.is_empty()
            || self.has_url.is_some()
            || !self.url_text.is_empty()
            || self.has_note.is_some()
            || !self.note_text.is_empty()
            || self.exif.is_set()
    }

    /// One rule of an AND group.
    fn apply_rule(&mut self, rule: &EagleRule, folder_ids: &HashMap<String, u32>) -> Rule {
        let method = rule.method.as_str();
        match rule.property.as_str() {
            "tags" => match method {
                "union" | "intersection" => {
                    let tags = strings(&rule.value)?;
                    let any = method == "union" && tags.len() > 1;
                    self.add_tags(tags, any)
                }
                "empty" => {
                    self.untagged_only = true;
                    Ok(())
                }
                "equal" | "identity" => Err("exact tag sets have no Suzaku filter".into()),
                _ => Err(unsupported_method(rule)),
            },
            "folders" => match method {
                "union" | "intersection" => {
                    let ids = resolve_folders(&rule.value, folder_ids)?;
                    if method == "intersection" && ids.len() > 1 {
                        return Err("“in all of these folders” has no Suzaku filter".into());
                    }
                    self.add_folders(ids)
                }
                "empty" => {
                    self.unsorted_only = true;
                    Ok(())
                }
                "equal" | "identity" => Err("exact folder sets have no Suzaku filter".into()),
                _ => Err(unsupported_method(rule)),
            },
            "type" => match method {
                "equal" => {
                    let (exts, kinds) = file_type(&rule.value)?;
                    self.add_types(exts, kinds)
                }
                _ => Err(unsupported_method(rule)),
            },
            "rating" => match method {
                "equal" => {
                    let bit = rating_bit(&rule.value)?;
                    self.add_ratings(bit)
                }
                _ => Err(unsupported_method(rule)),
            },
            "width" => {
                let r = numeric_range(rule, 1.0)?;
                self.width.intersect(r);
                Ok(())
            }
            "height" => {
                let r = numeric_range(rule, 1.0)?;
                self.height.intersect(r);
                Ok(())
            }
            "fileSize" => {
                let scale = match rule.unit.as_deref().map(str::to_ascii_lowercase).as_deref() {
                    Some("kb") => 1024.0,
                    Some("mb") => 1024.0 * 1024.0,
                    Some("b") => 1.0,
                    Some("gb") => 1024.0 * 1024.0 * 1024.0,
                    _ => return Err("file size rule without a known unit".into()),
                };
                let r = numeric_range(rule, scale)?;
                self.size_bytes.intersect(r);
                Ok(())
            }
            "duration" => {
                let scale = match rule.unit.as_deref().map(str::to_ascii_lowercase).as_deref() {
                    Some("s") => 1_000.0,
                    Some("m") => 60_000.0,
                    Some("h") => 3_600_000.0,
                    _ => return Err("duration rule without a known unit".into()),
                };
                let r = numeric_range(rule, scale)?;
                self.duration_ms.intersect(r);
                Ok(())
            }
            // `btime` is the date the item was added (Suzaku's `created_at_ms`), `mtime` the
            // file's modification date. Only the rolling windows Suzaku has presets for are
            // carried over: an absolute date would need Eagle's (undocumented) time zone.
            "btime" | "mtime" => {
                if method != "within" {
                    return Err("only “within the last N days” date rules are translated".into());
                }
                let days = first_number(&rule.value)
                    .ok_or_else(|| "date rule without a day count".to_string())?;
                if days.fract() != 0.0 {
                    return Err(format!("“within {days} days” has no Suzaku date preset"));
                }
                let preset = match days as i64 {
                    7 => "Last7Days",
                    30 => "Last30Days",
                    90 => "Last90Days",
                    365 => "LastYear",
                    _ => {
                        return Err(format!(
                            "Suzaku's date presets are 7, 30, 90 or 365 days, not {days}"
                        ));
                    }
                };
                let slot = if rule.property == "btime" {
                    &mut self.added
                } else {
                    &mut self.modified
                };
                if slot.is_some_and(|p| p != preset) {
                    return Err("a second date window on the same date".into());
                }
                *slot = Some(preset);
                Ok(())
            }
            "url" => text_rule(rule, &mut self.has_url, &mut self.url_text),
            "annotation" => text_rule(rule, &mut self.has_note, &mut self.note_text),
            // Suzaku's note keyword searches the note and the item's comments together, so a
            // comment keyword becomes it (also matching notes only widens the preset). Whether an
            // item has comments at all has no Suzaku filter.
            "comments" => {
                if rule.method != "contain" {
                    return Err("Suzaku has no filter for whether an item has comments".into());
                }
                let mut has_comments = None;
                text_rule(rule, &mut has_comments, &mut self.note_text)
            }
            "camera" | "cameraModel" | "cameraMake" | "exifCamera" => {
                exif_text_rule(rule, &mut self.exif.camera_text)
            }
            "lens" | "lensModel" | "exifLens" => exif_text_rule(rule, &mut self.exif.lens_text),
            "iso" | "exifIso" => {
                let r = numeric_range(rule, 1.0)?;
                self.exif.iso.intersect(r);
                Ok(())
            }
            "aperture" | "fNumber" | "exifAperture" => {
                let r = float_range(rule, parse_exif_number)?;
                self.exif.aperture.intersect(r);
                Ok(())
            }
            "focalLength" | "exifFocalLength" => {
                let r = float_range(rule, parse_exif_number)?;
                self.exif.focal_length_mm.intersect(r);
                Ok(())
            }
            "shutterSpeed" | "exposureTime" | "exifShutter" => {
                let r = float_range(rule, parse_shutter_number)?;
                self.exif.exposure_secs.intersect(r);
                Ok(())
            }
            other => Err(format!("Suzaku has no filter for “{other}”")),
        }
    }

    /// An OR group of several rules: they must all be the same kind of union-able rule.
    fn apply_any_of(&mut self, rules: &[EagleRule], folder_ids: &HashMap<String, u32>) -> Rule {
        let property = rules[0].property.as_str();
        if rules.iter().any(|r| r.property != property) {
            return Err("“any of” across different properties has no Suzaku filter".into());
        }
        match property {
            "tags" => {
                let mut tags = Vec::new();
                for r in rules {
                    if !matches!(r.method.as_str(), "union" | "intersection") {
                        return Err("dropped with its “any of” group".into());
                    }
                    let these = strings(&r.value)?;
                    if r.method == "intersection" && these.len() > 1 {
                        return Err("“any of” all-tag sets has no Suzaku filter".into());
                    }
                    push_unique(&mut tags, these);
                }
                let any = tags.len() > 1;
                self.add_tags(tags, any)
            }
            "folders" => {
                let mut ids = Vec::new();
                for r in rules {
                    if !matches!(r.method.as_str(), "union" | "intersection") {
                        return Err("dropped with its “any of” group".into());
                    }
                    let these = resolve_folders(&r.value, folder_ids)?;
                    if r.method == "intersection" && these.len() > 1 {
                        return Err("“any of” all-folder sets has no Suzaku filter".into());
                    }
                    push_unique(&mut ids, these);
                }
                self.add_folders(ids)
            }
            "type" => {
                let (mut exts, mut kinds) = (Vec::new(), Vec::new());
                for r in rules {
                    if r.method != "equal" {
                        return Err("dropped with its “any of” group".into());
                    }
                    let (e, k) = file_type(&r.value)?;
                    push_unique(&mut exts, e);
                    push_unique(&mut kinds, k);
                }
                self.add_types(exts, kinds)
            }
            "rating" => {
                let mut bits = 0u8;
                for r in rules {
                    if r.method != "equal" {
                        return Err("dropped with its “any of” group".into());
                    }
                    bits |= rating_bit(&r.value)?;
                }
                self.add_ratings(bits)
            }
            _ => Err("this “any of” group has no Suzaku filter".into()),
        }
    }

    /// An exclusion group (`boolean: FALSE`). Only tags can be excluded: `NOT (a OR b)` is
    /// "exclude a and b"; `NOT (a AND b)` (`any_of == false` with several rules) is not
    /// expressible.
    fn apply_exclusion(&mut self, rules: &[EagleRule], any_of: bool) -> Rule {
        let mut tags = Vec::new();
        for r in rules {
            if r.property != "tags" {
                return Err("only tags can be excluded in Suzaku".into());
            }
            let these = strings(&r.value)?;
            match r.method.as_str() {
                "union" => {}
                "intersection" if these.len() == 1 => {}
                _ => return Err("only “has any of these tags” can be excluded".into()),
            }
            push_unique(&mut tags, these);
        }
        if !any_of && rules.len() > 1 {
            return Err(
                "excluding items matching all of several rules has no Suzaku filter".into(),
            );
        }
        push_unique(&mut self.excluded_tags, tags);
        Ok(())
    }

    fn add_tags(&mut self, tags: Vec<String>, any: bool) -> Rule {
        if tags.is_empty() {
            return Err("tag rule without tags".into());
        }
        if self.tags.is_empty() {
            self.tags = tags;
            self.tags_any = any;
            return Ok(());
        }
        // A second tag rule only merges when both mean "has all of these".
        if self.tags_any || any {
            return Err("Suzaku keeps one “any of” tag list per Smart Folder".into());
        }
        push_unique(&mut self.tags, tags);
        Ok(())
    }

    fn add_folders(&mut self, ids: Vec<u32>) -> Rule {
        if !self.folders.is_empty() && self.folders != ids {
            return Err("Suzaku keeps one folder list per Smart Folder".into());
        }
        self.folders = ids;
        Ok(())
    }

    fn add_types(&mut self, exts: Vec<String>, kinds: Vec<&'static str>) -> Rule {
        if !exts.is_empty() && !kinds.is_empty() {
            return Err("mixing a media kind and file formats has no Suzaku filter".into());
        }
        if !self.extensions.is_empty() || !self.kinds.is_empty() {
            if self.extensions == exts && self.kinds == kinds {
                return Ok(());
            }
            return Err("a second file type rule (an item has one type)".into());
        }
        self.extensions = exts;
        self.kinds = kinds;
        Ok(())
    }

    fn add_ratings(&mut self, bits: u8) -> Rule {
        if self.rating_set != 0 && self.rating_set != bits {
            return Err("a second rating rule".into());
        }
        self.rating_set = bits;
        Ok(())
    }

    /// The preset in the persisted form of the desktop's `SmartFolderPreset::to_json`.
    fn into_json(self, id: &str, name: &str) -> Value {
        let mut extra = Map::new();
        let time = |preset: &str| json!({ "preset": preset, "from_ms": null, "to_ms": null });
        if let Some(p) = self.added {
            extra.insert("added".into(), time(p));
        }
        if let Some(p) = self.modified {
            extra.insert("modified".into(), time(p));
        }
        for (key, range) in [
            ("size_bytes", self.size_bytes),
            ("width", self.width.clamped_u32()),
            ("height", self.height.clamped_u32()),
            ("duration_ms", self.duration_ms),
        ] {
            if range.is_set() {
                extra.insert(key.into(), range.to_json());
            }
        }
        if self.rating_set != 0 {
            extra.insert("rating_set".into(), json!(self.rating_set));
        }
        if !self.folders.is_empty() {
            extra.insert("folders".into(), json!(self.folders));
        }
        if let Some(b) = self.has_url {
            extra.insert("has_url".into(), json!(b));
        }
        if !self.url_text.is_empty() {
            extra.insert("url_text".into(), json!(self.url_text));
        }
        if let Some(b) = self.has_note {
            extra.insert("has_note".into(), json!(b));
        }
        if !self.note_text.is_empty() {
            extra.insert("note_text".into(), json!(self.note_text));
        }
        if self.exif.is_set() {
            extra.insert("exif".into(), self.exif.to_json());
        }
        json!({
            "id": id,
            "name": name,
            "min_rating": null,
            "unseen_only": false,
            "favourites_only": false,
            "kinds": self.kinds,
            "orientation": null,
            "color": null,
            "extensions": self.extensions,
            "tags": self.tags,
            "excluded_tags": self.excluded_tags,
            "tags_any": self.tags_any,
            "tag_untagged": false,
            "oklab_bins": [],
            "search_query": "",
            "untagged_only": self.untagged_only,
            "unsorted_only": self.unsorted_only,
            "extra": Value::Object(extra),
        })
    }
}

fn unsupported_method(rule: &EagleRule) -> String {
    format!("“{} {}” has no Suzaku filter", rule.property, rule.method)
}

fn push_unique<T: PartialEq>(into: &mut Vec<T>, items: Vec<T>) {
    for item in items {
        if !into.contains(&item) {
            into.push(item);
        }
    }
}

/// A string or an array of strings.
fn strings(value: &Value) -> std::result::Result<Vec<String>, String> {
    let out: Vec<String> = match value {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let out: Vec<String> = out
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        Err("rule without a value".into())
    } else {
        Ok(out)
    }
}

fn resolve_folders(
    value: &Value,
    folder_ids: &HashMap<String, u32>,
) -> std::result::Result<Vec<u32>, String> {
    let mut ids = Vec::new();
    for eagle_id in strings(value)? {
        match folder_ids.get(&eagle_id) {
            Some(id) => push_unique(&mut ids, vec![*id]),
            None => return Err(format!("folder {eagle_id} is not in this library")),
        }
    }
    Ok(ids)
}

/// Eagle's `type` value → (extensions, media kinds).
fn file_type(value: &Value) -> std::result::Result<(Vec<String>, Vec<&'static str>), String> {
    let raw = single(value)?
        .as_str()
        .ok_or_else(|| "file type rule without a type".to_string())?
        .to_ascii_lowercase();
    let exts: &[&str] = match raw.as_str() {
        "video" => return Ok((Vec::new(), vec!["video"])),
        "font" => phoenix_core::ingest::FONT_EXTENSIONS,
        "raw" => phoenix_core::ingest::RAW_EXTENSIONS,
        "3d" | "model" | "3dmodel" => phoenix_core::ingest::MODEL_3D_EXTENSIONS,
        // The catalog treats jpg and jpeg as one format.
        "jpg" | "jpeg" => &["jpg"],
        "tif" | "tiff" => &["tif", "tiff"],
        "png" | "gif" | "svg" | "psd" | "ai" | "pdf" | "bmp" | "ico" | "webp" | "avif" | "heic"
        | "heif" | "ttf" | "otf" | "woff" | "woff2" | "ttc" => {
            return Ok((vec![raw], Vec::new()));
        }
        other if phoenix_core::ingest::is_raw_ext(other) => {
            return Ok((vec![raw], Vec::new()));
        }
        other if phoenix_core::ingest::is_3d_model_ext(other) => {
            return Ok((vec![raw], Vec::new()));
        }
        other => return Err(format!("the “{other}” file category has no Suzaku filter")),
    };
    Ok((exts.iter().map(|e| e.to_string()).collect(), Vec::new()))
}

/// The one value of a rule that takes one: a scalar or a one-element array. Using only the
/// first of several would silently narrow the rule, so more than one is refused.
fn single(value: &Value) -> std::result::Result<&Value, String> {
    match value {
        Value::Array(a) if a.len() == 1 => Ok(&a[0]),
        Value::Array(a) if a.is_empty() => Err("rule without a value".into()),
        Value::Array(_) => Err("several values in one rule have no Suzaku filter".into()),
        v => Ok(v),
    }
}

/// Eagle's rating value (`none`, `1`–`5`, as string or number) → the `rating_set` bit.
fn rating_bit(value: &Value) -> std::result::Result<u8, String> {
    let n = match single(value)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if s.eq_ignore_ascii_case("none") => Some(0),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    match n {
        Some(n @ 0..=5) => Ok(1 << n),
        _ => Err("rating rule without a rating from none to 5".into()),
    }
}

fn numbers(value: &Value) -> Vec<f64> {
    match value {
        Value::Array(a) => a.iter().filter_map(number).collect(),
        v => number(v).into_iter().collect(),
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|f: &f64| f.is_finite())
}

fn first_number(value: &Value) -> Option<f64> {
    numbers(value).first().copied()
}

/// A numeric comparison → an inclusive integer range in the base unit (`value * scale`).
fn numeric_range(rule: &EagleRule, scale: f64) -> std::result::Result<Range, String> {
    // Size and duration bounds are bound to SQLite as `i64`; nothing real gets near this.
    // (`CAP` as `f64` rounds up to 2^63, so results are clamped to `MAX` as integers.)
    const MAX: u64 = i64::MAX as u64;
    const CAP: f64 = i64::MAX as f64;
    let nums = numbers(&rule.value);
    let scaled = |x: f64| {
        let v = x * scale;
        if v.is_finite() {
            Ok(v)
        } else {
            Err("a number too large to compare".to_string())
        }
    };
    let a = scaled(
        *nums
            .first()
            .ok_or_else(|| "numeric rule without a number".to_string())?,
    )?;
    // Lower bounds round up, upper bounds round down; negatives mean "no lower bound".
    let low = |x: f64| -> std::result::Result<u64, String> {
        if x >= CAP {
            Err("a lower bound beyond any real value matches nothing".into())
        } else {
            Ok(x.max(0.0).ceil() as u64)
        }
    };
    let high = |x: f64| -> std::result::Result<u64, String> {
        if x < 0.0 {
            Err("a negative upper bound matches nothing".into())
        } else {
            Ok((x.floor() as u64).min(MAX))
        }
    };
    let range = match rule.method.as_str() {
        // Eagle compares a size or duration in its display unit; an exact byte or millisecond
        // match would list almost nothing, so it is not carried over.
        "=" | "equal" if scale != 1.0 => {
            return Err("an exact file size or duration has no Suzaku filter".into());
        }
        "=" | "equal" => {
            if a < 0.0 {
                return Err("a negative value matches nothing".into());
            }
            Range {
                min: Some(low(a)?),
                max: Some(high(a)?),
            }
        }
        ">=" => Range {
            min: Some(low(a)?),
            max: None,
        },
        ">" => {
            // The next whole number above `a` (0 for any negative bound).
            let min = if a < 0.0 {
                0
            } else if a >= CAP {
                return Err("a lower bound beyond any real value matches nothing".into());
            } else {
                (a.floor() as u64)
                    .checked_add(1)
                    .ok_or_else(|| "a lower bound beyond any real value".to_string())?
            };
            Range {
                min: Some(min),
                max: None,
            }
        }
        "<=" => Range {
            min: None,
            max: Some(high(a)?),
        },
        "<" => {
            if a <= 0.0 {
                return Err("“less than 0” matches nothing".into());
            }
            // The last whole number below `a`.
            let max = (a.ceil() as u64 - 1).min(MAX);
            Range {
                min: None,
                max: Some(max),
            }
        }
        "between" => {
            let b = scaled(
                *nums
                    .get(1)
                    .ok_or_else(|| "“between” without two numbers".to_string())?,
            )?;
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            Range {
                min: Some(low(lo)?),
                max: Some(high(hi)?),
            }
        }
        _ => return Err(unsupported_method(rule)),
    };
    Ok(range)
}

/// `contain` / `empty` / `not-empty` on the URL or the annotation (Suzaku's keyword search
/// over that field).
fn text_rule(rule: &EagleRule, has: &mut Option<bool>, text: &mut String) -> Rule {
    match rule.method.as_str() {
        "contain" => {
            let words = strings(&rule.value)?.join(" ");
            if !text.is_empty() && *text != words {
                return Err(format!("a second “{}” keyword rule", rule.property));
            }
            *text = words;
            Ok(())
        }
        "empty" | "not-empty" => {
            let want = rule.method == "not-empty";
            if has.is_some_and(|h| h != want) {
                return Err("contradicts another rule".into());
            }
            *has = Some(want);
            Ok(())
        }
        _ => Err(unsupported_method(rule)),
    }
}

/// `contain` / `equal` on EXIF camera or lens strings.
fn exif_text_rule(rule: &EagleRule, slot: &mut String) -> Rule {
    if !matches!(rule.method.as_str(), "contain" | "equal" | "=") {
        return Err(unsupported_method(rule));
    }
    let text = strings(&rule.value)?.join(" ");
    if !slot.is_empty() && !slot.eq_ignore_ascii_case(&text) {
        return Err(format!("a second “{}” rule", rule.property));
    }
    *slot = text;
    Ok(())
}

/// Parses an EXIF numeric value, stripping optional `f/` or `mm` prefixes/suffixes.
fn parse_exif_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = s.trim();
            let stripped = trimmed
                .strip_prefix("f/")
                .or_else(|| trimmed.strip_prefix("F/"))
                .unwrap_or(trimmed);
            let stripped = stripped
                .strip_suffix("mm")
                .or_else(|| stripped.strip_suffix("MM"))
                .unwrap_or(stripped)
                .trim();
            stripped.parse::<f64>().ok()
        }
        _ => None,
    }
    .filter(|f| f.is_finite() && *f >= 0.0)
}

/// Parses an EXIF shutter speed (seconds or `"1/250"` / `"1/250 s"`).
fn parse_shutter_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let cleaned = s.trim().trim_end_matches(['s', 'S']).trim();
            if let Some((num, den)) = cleaned.split_once('/') {
                let n: f64 = num.trim().parse().ok()?;
                let d: f64 = den.trim().parse().ok()?;
                (d > 0.0).then_some(n / d)
            } else {
                cleaned.parse::<f64>().ok()
            }
        }
        _ => None,
    }
    .filter(|f| f.is_finite() && *f >= 0.0)
}

fn float_range(
    rule: &EagleRule,
    parse: fn(&Value) -> Option<f64>,
) -> std::result::Result<FloatRange, String> {
    let vals: Vec<f64> = match &rule.value {
        Value::Array(a) => a.iter().filter_map(parse).collect(),
        v => parse(v).into_iter().collect(),
    };
    let a = *vals
        .first()
        .ok_or_else(|| "numeric rule without a number".to_string())?;
    let range = match rule.method.as_str() {
        "=" | "equal" => FloatRange {
            min: Some(a),
            max: Some(a),
        },
        ">=" | ">" => FloatRange {
            min: Some(a),
            max: None,
        },
        "<=" | "<" => FloatRange {
            min: None,
            max: Some(a),
        },
        "between" => {
            let b = *vals
                .get(1)
                .ok_or_else(|| "“between” without two numbers".to_string())?;
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            FloatRange {
                min: Some(lo),
                max: Some(hi),
            }
        }
        _ => return Err(unsupported_method(rule)),
    };
    Ok(range)
}

// ── Import into the preset store ──────────────────────────────────────────────────────────

/// What [`import_smart_folders`] recorded about one Eagle smart folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportedSmartFolder {
    pub fingerprint: String,
    /// The Eagle name last imported (a Suzaku rename sticks until Eagle renames it).
    pub name: String,
    /// The folder was imported as a preset (not skipped as untranslatable).
    pub imported: bool,
    /// The rules that were not carried over, for the sidebar and reports.
    #[serde(default)]
    pub issues: Vec<SmartFolderIssue>,
}

/// What one import pass changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SmartFolderImport {
    /// Presets created.
    pub added: usize,
    /// Presets whose filter (or Eagle name) changed.
    pub updated: usize,
    /// Eagle folders that could not be imported at all.
    pub skipped: usize,
    /// Issues of the folders added, updated or skipped in this pass (unchanged folders were
    /// reported when they were first imported).
    pub issues: Vec<SmartFolderIssue>,
}

impl SmartFolderImport {
    pub fn changed(&self) -> bool {
        self.added > 0 || self.updated > 0
    }
}

fn storage(context: &str) -> impl Fn(rusqlite::Error) -> PhoenixError + '_ {
    move |e| PhoenixError::Storage(format!("{context}: {e}"))
}

fn read_meta(conn: &rusqlite::Connection, key: &str) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    conn.query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .map_err(storage("read Smart Folders"))
}

fn write_meta(conn: &rusqlite::Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, value],
    )
    .map_err(storage("save Smart Folders"))?;
    Ok(())
}

/// The bookkeeping of imported Eagle smart folders, keyed by Eagle id.
pub fn read_imported(conn: &rusqlite::Connection) -> BTreeMap<String, ImportedSmartFolder> {
    read_meta(conn, IMPORTED_META_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// The ids of a `smartFolders` entry and all its descendants.
fn all_ids(entry: &Value) -> Vec<&str> {
    let mut out = Vec::new();
    let mut stack = vec![entry];
    while let Some(node) = stack.pop() {
        if let Some(id) = node.get("id").and_then(Value::as_str) {
            out.push(id);
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children.iter().rev() {
                stack.push(child);
            }
        }
    }
    out
}

/// Eagle folder id → Suzaku folder row id, for `folders` rules.
fn folder_map(conn: &rusqlite::Connection) -> Result<HashMap<String, u32>> {
    let mut stmt = conn
        .prepare("SELECT eagle_id, id FROM folders WHERE eagle_id IS NOT NULL")
        .map_err(storage("read folders"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))
        .map_err(storage("read folders"))?;
    rows.collect::<std::result::Result<_, _>>()
        .map_err(storage("read folders"))
}

/// Folder references a `folders` rule may name outside an Eagle import: every Eagle folder id
/// and every folder's numeric id (as a string), each mapped to the folder row id.
pub fn folder_references(conn: &rusqlite::Connection) -> Result<HashMap<String, u32>> {
    let mut map = folder_map(conn)?;
    let mut stmt = conn
        .prepare("SELECT id FROM folders")
        .map_err(storage("read folders"))?;
    let ids = stmt
        .query_map([], |r| r.get::<_, u32>(0))
        .map_err(storage("read folders"))?;
    for id in ids {
        let id = id.map_err(storage("read folders"))?;
        map.entry(id.to_string()).or_insert(id);
    }
    Ok(map)
}

/// The library's Smart Folder presets: the saved list, or [`default_presets`] while none was
/// ever saved (what Suzaku Desktop shows then).
pub fn read_presets(conn: &rusqlite::Connection) -> Result<Vec<Value>> {
    Ok(read_meta(conn, PRESETS_META_KEY)?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_else(default_presets))
}

/// Saves the whole preset list (the format Suzaku Desktop stores).
pub fn write_presets(conn: &rusqlite::Connection, presets: &[Value]) -> Result<()> {
    write_meta(
        conn,
        PRESETS_META_KEY,
        &Value::Array(presets.to_vec()).to_string(),
    )
}

/// Translates the root `metadata.json`'s smart folders and merges them into the preset list
/// in `schema_meta` (see the module docs for the rules). Run it after the folder rows are
/// written, so `folders` rules resolve. Writes nothing when nothing changed.
pub fn import_smart_folders(
    conn: &rusqlite::Connection,
    root: &crate::root_meta::EagleLibraryMetadata,
) -> Result<SmartFolderImport> {
    let mut report = SmartFolderImport::default();
    let mut imported = read_imported(conn);
    // A folder that was never imported and is gone from Eagle: drop it, so the "not
    // imported" tooltip does not list it forever. Imported ones stay as the delete guard.
    let live: std::collections::HashSet<&str> =
        root.smart_folders.iter().flat_map(all_ids).collect();
    let before = imported.len();
    imported.retain(|id, entry| entry.imported || live.contains(id.as_str()));
    let mut imported_changed = imported.len() != before;
    if root.smart_folders.is_empty() && !imported_changed {
        return Ok(report);
    }
    let translated = translate_smart_folders(&root.smart_folders, &folder_map(conn)?);

    let mut presets = read_presets(conn)?;
    let mut presets_changed = false;

    for t in translated {
        if t.eagle_id.is_empty() {
            // Unreadable entry: report it every pass, there is nothing to key it on.
            report.skipped += 1;
            report.issues.extend(t.issues);
            continue;
        }
        let fingerprint = t.fingerprint();
        let previous = imported.get(&t.eagle_id);
        if previous.is_some_and(|p| {
            p.fingerprint == fingerprint && p.name == t.name && p.issues == t.issues
        }) {
            continue;
        }
        let preset_id = preset_id_for(&t.eagle_id);
        let existing = presets
            .iter()
            .position(|p| p.get("id").and_then(Value::as_str) == Some(preset_id.as_str()));
        let mut now_imported = previous.is_some_and(|p| p.imported);
        match (&t.preset, existing) {
            (Some(preset), Some(index)) => {
                // Keep a Suzaku rename unless Eagle renamed the folder since.
                let eagle_renamed = previous.is_none_or(|p| p.name != t.name);
                let mut preset = preset.clone();
                if !eagle_renamed && let Some(name) = presets[index].get("name").cloned() {
                    preset["name"] = name;
                }
                if presets[index] != preset {
                    presets[index] = preset;
                    presets_changed = true;
                    report.updated += 1;
                }
                now_imported = true;
            }
            (Some(preset), None) => {
                // Brand new, or skipped before and translatable now. A preset the user
                // deleted after importing it stays deleted.
                if !previous.is_some_and(|p| p.imported) {
                    presets.push(preset.clone());
                    presets_changed = true;
                    report.added += 1;
                    now_imported = true;
                }
            }
            (None, _) => report.skipped += 1,
        }
        report.issues.extend(t.issues.iter().cloned());
        imported.insert(
            t.eagle_id.clone(),
            ImportedSmartFolder {
                fingerprint,
                name: t.name.clone(),
                imported: now_imported,
                issues: t.issues,
            },
        );
        imported_changed = true;
    }

    if !presets_changed && !imported_changed {
        return Ok(report);
    }
    conn.execute_batch("SAVEPOINT eagle_smart_folders")
        .map_err(storage("save Smart Folders"))?;
    let result = (|| {
        if presets_changed {
            write_meta(conn, PRESETS_META_KEY, &Value::Array(presets).to_string())?;
        }
        let imported = serde_json::to_string(&imported)
            .map_err(|e| PhoenixError::Storage(format!("save Smart Folders: {e}")))?;
        write_meta(conn, IMPORTED_META_KEY, &imported)
    })();
    let end = if result.is_ok() {
        "RELEASE eagle_smart_folders"
    } else {
        "ROLLBACK TO eagle_smart_folders; RELEASE eagle_smart_folders"
    };
    conn.execute_batch(end)
        .map_err(storage("save Smart Folders"))?;
    result.map(|()| report)
}

#[cfg(test)]
mod font_and_heif_type_tests {
    use super::*;

    #[test]
    fn translates_eagle_font_category_and_individual_font_or_heif_types() {
        let folder = EagleSmartFolder {
            id: "FONT001".into(),
            name: "Typefaces".into(),
            conditions: vec![json!({
                "match": "AND",
                "boolean": "TRUE",
                "rules": [{ "property": "type", "method": "equal", "value": "font" }]
            })],
            children: Vec::new(),
        };
        let translated = translate_folder(&folder, "Typefaces", &HashMap::new());
        assert!(
            translated.issues.is_empty(),
            "unexpected issues: {:?}",
            translated.issues
        );
        let preset = translated.preset.expect("font preset");
        assert_eq!(preset["kinds"], json!([]));
        assert_eq!(
            preset["extensions"],
            json!(["ttf", "otf", "woff", "woff2", "ttc"])
        );

        // OR group combining Eagle `font` category with `svg` merges extensions without dropping.
        let or_folder = EagleSmartFolder {
            id: "FONT002".into(),
            name: "Fonts & Vectors".into(),
            conditions: vec![json!({
                "match": "OR",
                "boolean": "TRUE",
                "rules": [
                    { "property": "type", "method": "equal", "value": "font" },
                    { "property": "type", "method": "equal", "value": "svg" }
                ]
            })],
            children: Vec::new(),
        };
        let or_translated = translate_folder(&or_folder, "Fonts & Vectors", &HashMap::new());
        assert!(or_translated.issues.is_empty());
        let or_preset = or_translated.preset.expect("or preset");
        assert_eq!(
            or_preset["extensions"],
            json!(["ttf", "otf", "woff", "woff2", "ttc", "svg"])
        );

        // Individual font and HEIF extensions translate cleanly.
        for ext in ["ttf", "otf", "woff", "woff2", "ttc", "heic", "heif"] {
            let single_folder = EagleSmartFolder {
                id: format!("EXT-{ext}"),
                name: ext.into(),
                conditions: vec![json!({
                    "match": "AND",
                    "boolean": "TRUE",
                    "rules": [{ "property": "type", "method": "equal", "value": ext }]
                })],
                children: Vec::new(),
            };
            let res = translate_folder(&single_folder, ext, &HashMap::new());
            assert!(res.issues.is_empty(), "{ext}: {:?}", res.issues);
            assert_eq!(res.preset.unwrap()["extensions"], json!([ext]));
        }
    }

    #[test]
    fn translates_eagle_raw_category_and_individual_camera_raw_types() {
        let raw_folder = EagleSmartFolder {
            id: "RAW-CAT".into(),
            name: "Camera RAWs".into(),
            conditions: vec![json!({
                "match": "AND",
                "boolean": "TRUE",
                "rules": [{ "property": "type", "method": "equal", "value": "raw" }]
            })],
            children: Vec::new(),
        };
        let translated = translate_folder(&raw_folder, "Camera RAWs", &HashMap::new());
        assert!(translated.issues.is_empty(), "{:?}", translated.issues);
        let preset = translated.preset.expect("raw preset");
        assert_eq!(
            preset["extensions"],
            json!(phoenix_core::ingest::RAW_EXTENSIONS)
        );

        for ext in phoenix_core::ingest::RAW_EXTENSIONS {
            let single_folder = EagleSmartFolder {
                id: format!("RAW-{ext}"),
                name: (*ext).into(),
                conditions: vec![json!({
                    "match": "AND",
                    "boolean": "TRUE",
                    "rules": [{ "property": "type", "method": "equal", "value": ext }]
                })],
                children: Vec::new(),
            };
            let res = translate_folder(&single_folder, ext, &HashMap::new());
            assert!(res.issues.is_empty(), "{ext}: {:?}", res.issues);
            assert_eq!(res.preset.unwrap()["extensions"], json!([ext]));
        }
    }

    #[test]
    fn translates_eagle_3d_category_and_individual_3d_model_types() {
        for cat in ["3d", "model", "3dmodel"] {
            let folder = EagleSmartFolder {
                id: format!("M3D-{cat}"),
                name: "3D Models".into(),
                conditions: vec![json!({
                    "match": "AND",
                    "boolean": "TRUE",
                    "rules": [{ "property": "type", "method": "equal", "value": cat }]
                })],
                children: Vec::new(),
            };
            let translated = translate_folder(&folder, "3D Models", &HashMap::new());
            assert!(
                translated.issues.is_empty(),
                "{cat}: {:?}",
                translated.issues
            );
            let preset = translated.preset.expect("3d preset");
            assert_eq!(
                preset["extensions"],
                json!(phoenix_core::ingest::MODEL_3D_EXTENSIONS)
            );
        }

        for ext in phoenix_core::ingest::MODEL_3D_EXTENSIONS {
            let single_folder = EagleSmartFolder {
                id: format!("M3D-{ext}"),
                name: (*ext).into(),
                conditions: vec![json!({
                    "match": "AND",
                    "boolean": "TRUE",
                    "rules": [{ "property": "type", "method": "equal", "value": ext }]
                })],
                children: Vec::new(),
            };
            let res = translate_folder(&single_folder, ext, &HashMap::new());
            assert!(res.issues.is_empty(), "{ext}: {:?}", res.issues);
            assert_eq!(res.preset.unwrap()["extensions"], json!([ext]));
        }
    }
}

#[cfg(test)]
mod tests;
