//! Smart Auto-Filing Rules Engine.
//!
//! Pure, deterministic evaluation of user-defined filing rules against item metadata, plus
//! strict validation and crash-safe atomic JSON persistence under
//! `<data_dir>/auto_filing_rules.json`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::atomic_fs::{self, WriteOptions};
use crate::error::{PhoenixError, Result};
use crate::model::{MAX_RATING, MediaKind, normalize_ext};

/// File name under `<data_dir>` storing the library's auto-filing rules.
pub const AUTO_FILING_RULES_FILENAME: &str = "auto_filing_rules.json";
/// Actor and tag provenance source recorded for Smart Auto-Filing mutations.
pub const AUTO_FILING_ACTOR: &str = "auto-filing";
/// Maximum number of rules persisted in a single library ruleset.
pub const MAX_RULES: usize = 200;
/// Maximum number of conditions allowed in one rule.
pub const MAX_CONDITIONS_PER_RULE: usize = 32;
/// Maximum number of actions allowed in one rule.
pub const MAX_ACTIONS_PER_RULE: usize = 32;
/// Maximum character length for a rule's `id`.
pub const MAX_RULE_ID_CHARS: usize = 128;
/// Maximum character length for a rule's display `name`.
pub const MAX_RULE_NAME_CHARS: usize = 200;
/// Maximum character length for text/glob/domain/URL condition values.
pub const MAX_PATTERN_CHARS: usize = 512;
/// Maximum number of entries in `ExtensionIn` or `AddTags`.
pub const MAX_LIST_VALUES: usize = 64;
/// Maximum character length of a single tag name in conditions/actions.
pub const MAX_TAG_CHARS: usize = 128;
/// Maximum character length of a single extension entry.
pub const MAX_EXT_CHARS: usize = 32;
/// Maximum character length of a target folder identifier.
pub const MAX_FOLDER_ID_CHARS: usize = 128;
/// Hard ceiling on the persisted rules JSON file size (2 MiB).
pub const MAX_RULES_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Current JSON envelope schema version.
const RULES_FILE_VERSION: u32 = 1;

fn default_true() -> bool {
    true
}

/// How multiple conditions within a single [`AutoFilingRule`] are combined.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

/// Aspect-ratio orientation derived from an item's pixel dimensions (`width > 0 && height > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    Landscape,
    Portrait,
    Square,
}

mod media_kind_serde {
    use super::*;

    pub fn serialize<S>(kind: &MediaKind, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(kind.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> std::result::Result<MediaKind, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.trim().to_ascii_lowercase().as_str() {
            "image" => Ok(MediaKind::Image),
            "animated_image" | "animatedimage" => Ok(MediaKind::AnimatedImage),
            "video" => Ok(MediaKind::Video),
            "other" => Ok(MediaKind::Other),
            _ => Err(serde::de::Error::custom(format!(
                "unknown media kind `{raw}`"
            ))),
        }
    }
}

/// A single predicate checked against an [`ItemInput`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RuleCondition {
    /// Matches when the item's `url` host contains the substring (case-insensitive).
    DomainContains(String),
    /// Matches when the item's `url` contains the substring (case-insensitive).
    UrlContains(String),
    /// Matches when the item's normalized lowercase extension is in this list.
    ExtensionIn(Vec<String>),
    /// Matches when the item's [`MediaKind`] equals the specified kind.
    #[serde(with = "media_kind_serde")]
    MediaKind(MediaKind),
    /// Matches when the item's `name` contains the substring (case-insensitive).
    NameContains(String),
    /// Matches when the item's `name` matches a glob (`*`, `?`, case-insensitive, non-backtracking).
    NameMatchesGlob(String),
    /// Matches when `width > 0 && width >= min`.
    MinWidth(u32),
    /// Matches when `width > 0 && width <= max`.
    MaxWidth(u32),
    /// Matches when `height > 0 && height >= min`.
    MinHeight(u32),
    /// Matches when `height > 0 && height <= max`.
    MaxHeight(u32),
    /// Matches when dimensions are known (`width > 0 && height > 0`) and have this orientation.
    Orientation(Orientation),
    /// Matches when the item already has this tag (case-insensitive).
    HasTag(String),
    /// Matches when the item does NOT have this tag (case-insensitive).
    MissingTag(String),
}

/// An organization action proposed when an [`AutoFilingRule`] matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuleAction {
    /// Adds one or more tags to the item (deduplicated case-insensitively).
    AddTags { tags: Vec<String> },
    /// Files the item into the folder identified by its Eagle ID.
    AddToFolder { folder_id: String },
    /// Sets the item's star rating (`1..=5`), optionally only if currently unrated (`rating == 0`).
    SetStar {
        star: u8,
        #[serde(default)]
        only_if_unrated: bool,
    },
    /// Sets the item's favourite flag.
    SetFavourite { favourite: bool },
}

/// A single Smart Auto-Filing rule.
///
/// Rules are evaluated in ascending [`Self::priority`] order (lower numbers run first; equal
/// priorities preserve their stored order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoFilingRule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub conditions: Vec<RuleCondition>,
    #[serde(default)]
    pub actions: Vec<RuleAction>,
    #[serde(default)]
    pub stop_on_match: bool,
}

/// Item metadata snapshot passed into [`evaluate_rules`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemInput {
    pub name: String,
    pub ext: String,
    pub kind: MediaKind,
    pub width: u32,
    pub height: u32,
    pub url: Option<String>,
    pub tags: Vec<String>,
    pub rating: u8,
    pub favourite: bool,
}

impl Default for ItemInput {
    fn default() -> Self {
        Self {
            name: String::new(),
            ext: String::new(),
            kind: MediaKind::Image,
            width: 0,
            height: 0,
            url: None,
            tags: Vec::new(),
            rating: 0,
            favourite: false,
        }
    }
}

/// Merged filing actions produced by [`evaluate_rules`] for one item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilingPlan {
    pub add_tags: Vec<String>,
    pub add_folders: Vec<String>,
    pub set_star: Option<u8>,
    pub set_favourite: Option<bool>,
    pub matched_rule_ids: Vec<String>,
}

impl FilingPlan {
    /// Returns `true` when at least one effective metadata change is planned.
    pub fn has_changes(&self) -> bool {
        !self.add_tags.is_empty()
            || !self.add_folders.is_empty()
            || self.set_star.is_some()
            || self.set_favourite.is_some()
    }

    /// Returns `true` when no rules matched and no actions are planned.
    pub fn is_empty(&self) -> bool {
        self.matched_rule_ids.is_empty() && !self.has_changes()
    }
}

/// Summary of which join tables and keys are actually inspected by the active (enabled,
/// non-empty-condition) rules in a ruleset. Allows SQLite evaluators to skip scanning
/// `item_tags`, `tags`, `item_folders`, and `folders` whenever no active rule references them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesScanRequirements {
    /// True when at least one enabled rule has at least one condition.
    pub has_active_rules: bool,
    /// Lowercase trimmed tag names referenced by `HasTag`, `MissingTag`, or `AddTags`
    /// (needed to skip adding tags an item already carries).
    pub referenced_tags_lower: HashSet<String>,
    /// Trimmed folder lookup keys referenced by `AddToFolder` actions.
    pub referenced_folder_keys: HashSet<String>,
}

impl RulesScanRequirements {
    /// True when any active rule reads or deduplicates against existing item tags.
    pub fn needs_tags(&self) -> bool {
        !self.referenced_tags_lower.is_empty()
    }

    /// True when any active rule files items into folders.
    pub fn needs_folders(&self) -> bool {
        !self.referenced_folder_keys.is_empty()
    }
}

/// Computes the minimal table/key scan requirements for evaluating `rules`.
pub fn scan_requirements(rules: &[AutoFilingRule]) -> RulesScanRequirements {
    let mut req = RulesScanRequirements::default();
    for rule in rules {
        if !rule.enabled || rule.conditions.is_empty() {
            continue;
        }
        req.has_active_rules = true;
        for cond in &rule.conditions {
            match cond {
                RuleCondition::HasTag(tag) | RuleCondition::MissingTag(tag) => {
                    let lower = tag.trim().to_lowercase();
                    if !lower.is_empty() {
                        req.referenced_tags_lower.insert(lower);
                    }
                }
                _ => {}
            }
        }
        for action in &rule.actions {
            match action {
                RuleAction::AddTags { tags } => {
                    for tag in tags {
                        let lower = tag.trim().to_lowercase();
                        if !lower.is_empty() {
                            req.referenced_tags_lower.insert(lower);
                        }
                    }
                }
                RuleAction::AddToFolder { folder_id } => {
                    let trimmed = folder_id.trim();
                    if !trimmed.is_empty() {
                        req.referenced_folder_keys.insert(trimmed.to_string());
                    }
                }
                RuleAction::SetStar { .. } | RuleAction::SetFavourite { .. } => {}
            }
        }
    }
    req
}

/// Tracks which normalized item metadata fields are referenced by at least one active rule in
/// a [`CompiledRuleset`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectedFields {
    pub ext: bool,
    pub url_host: bool,
    pub url: bool,
    pub name_lower: bool,
    pub name_glob: bool,
    pub tags: bool,
}

/// Reusable per-scan scratch buffers for [`CompiledRuleset::evaluate_with_scratch`].
///
/// Allocating one `AutoFilingScratch` per library scan or import batch avoids reallocating
/// Unicode glob character vectors and tag lookup/deduplication sets across items.
#[derive(Debug, Clone, Default)]
pub struct AutoFilingScratch {
    glob_text_chars: Vec<char>,
    existing_tags_lower: HashSet<String>,
    planned_tag_ids: HashSet<u32>,
}

/// Pre-compiled, priority-sorted Smart Auto-Filing ruleset.
///
/// Compiling once per scan or import batch eliminates per-item rule sorting and per-condition
/// pattern/string allocations, while per-item evaluation lazily normalizes only the item
/// metadata fields actually read by active rules.
#[derive(Debug, Clone)]
pub struct CompiledRuleset {
    rules: Vec<CompiledRule>,
    inspected_fields: InspectedFields,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    id: String,
    match_mode: MatchMode,
    conditions: Vec<CompiledCondition>,
    actions: Vec<CompiledAction>,
    stop_on_match: bool,
}

#[derive(Debug, Clone)]
enum CompiledCondition {
    DomainContains(String),
    UrlContains(String),
    ExtensionIn(HashSet<String>),
    MediaKind(MediaKind),
    NameContains(String),
    NameMatchesGlob(Vec<char>),
    MinWidth(u32),
    MaxWidth(u32),
    MinHeight(u32),
    MaxHeight(u32),
    Orientation(Orientation),
    HasTag(String),
    MissingTag(String),
    Never,
}

#[derive(Debug, Clone)]
struct CompiledTag {
    display: String,
    lower: String,
    lower_id: u32,
}

#[derive(Debug, Clone)]
enum CompiledAction {
    AddTags { tags: Vec<CompiledTag> },
    AddToFolder { folder_id: String },
    SetStar { star: u8, only_if_unrated: bool },
    SetFavourite { favourite: bool },
}

impl CompiledRuleset {
    /// Filters enabled rules with conditions, sorts them once by `(priority, original_index)`,
    /// pre-normalizes condition patterns and action values, and records which item fields are
    /// inspected by active rules.
    pub fn compile(rules: &[AutoFilingRule]) -> Self {
        let mut order: Vec<usize> = rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.enabled && !rule.conditions.is_empty())
            .map(|(idx, _)| idx)
            .collect();
        order.sort_by_key(|&idx| (rules[idx].priority, idx));

        let mut inspected_fields = InspectedFields::default();
        let mut tag_id_map: HashMap<String, u32> = HashMap::new();
        let mut compiled_rules = Vec::with_capacity(order.len());

        for idx in order {
            let rule = &rules[idx];
            let mut conditions = Vec::with_capacity(rule.conditions.len());
            for cond in &rule.conditions {
                conditions.push(compile_condition(cond, &mut inspected_fields));
            }

            let mut actions = Vec::with_capacity(rule.actions.len());
            for action in &rule.actions {
                if let Some(compiled) =
                    compile_action(action, &mut inspected_fields, &mut tag_id_map)
                {
                    actions.push(compiled);
                }
            }

            compiled_rules.push(CompiledRule {
                id: rule.id.clone(),
                match_mode: rule.match_mode,
                conditions,
                actions,
                stop_on_match: rule.stop_on_match,
            });
        }

        Self {
            rules: compiled_rules,
            inspected_fields,
        }
    }

    /// Returns `true` when the compiled ruleset has no active rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Returns the number of active compiled rules.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Returns which normalized item metadata fields are referenced by active rules.
    pub fn inspected_fields(&self) -> InspectedFields {
        self.inspected_fields
    }

    /// Evaluates the compiled ruleset against a single item using fresh scratch buffers.
    pub fn evaluate(&self, input: &ItemInput) -> FilingPlan {
        if self.rules.is_empty() {
            return FilingPlan::default();
        }
        let mut scratch = AutoFilingScratch::default();
        self.evaluate_with_scratch(input, &mut scratch)
    }

    /// Evaluates the compiled ruleset against `input`, reusing `scratch` buffers across items.
    pub fn evaluate_with_scratch(
        &self,
        input: &ItemInput,
        scratch: &mut AutoFilingScratch,
    ) -> FilingPlan {
        if self.rules.is_empty() {
            return FilingPlan::default();
        }
        if !scratch.planned_tag_ids.is_empty() {
            scratch.planned_tag_ids.clear();
        }

        let mut cache = ItemEvalCache::new(input);
        let mut plan = FilingPlan::default();
        let mut star_claimed = false;
        let mut favourite_claimed = false;

        for rule in &self.rules {
            let matched = match rule.match_mode {
                MatchMode::All => rule
                    .conditions
                    .iter()
                    .all(|cond| compiled_condition_matches(cond, &mut cache, scratch)),
                MatchMode::Any => rule
                    .conditions
                    .iter()
                    .any(|cond| compiled_condition_matches(cond, &mut cache, scratch)),
            };
            if !matched {
                continue;
            }
            plan.matched_rule_ids.push(rule.id.clone());

            for action in &rule.actions {
                match action {
                    CompiledAction::AddTags { tags } => {
                        for tag in tags {
                            if !cache.has_existing_tag(scratch, &tag.lower)
                                && scratch.planned_tag_ids.insert(tag.lower_id)
                            {
                                plan.add_tags.push(tag.display.clone());
                            }
                        }
                    }
                    CompiledAction::AddToFolder { folder_id } => {
                        if !plan
                            .add_folders
                            .iter()
                            .any(|existing| existing == folder_id)
                        {
                            plan.add_folders.push(folder_id.clone());
                        }
                    }
                    CompiledAction::SetStar {
                        star,
                        only_if_unrated,
                    } => {
                        if *only_if_unrated && input.rating > 0 {
                            continue;
                        }
                        if !star_claimed {
                            star_claimed = true;
                            if input.rating != *star {
                                plan.set_star = Some(*star);
                            }
                        }
                    }
                    CompiledAction::SetFavourite { favourite } => {
                        if !favourite_claimed {
                            favourite_claimed = true;
                            if input.favourite != *favourite {
                                plan.set_favourite = Some(*favourite);
                            }
                        }
                    }
                }
            }

            if rule.stop_on_match {
                break;
            }
        }

        plan
    }
}

fn compile_condition(cond: &RuleCondition, fields: &mut InspectedFields) -> CompiledCondition {
    match cond {
        RuleCondition::DomainContains(needle) => {
            let needle = needle.trim().to_lowercase();
            if needle.is_empty() {
                CompiledCondition::Never
            } else {
                fields.url_host = true;
                CompiledCondition::DomainContains(needle)
            }
        }
        RuleCondition::UrlContains(needle) => {
            let needle = needle.trim().to_lowercase();
            if needle.is_empty() {
                CompiledCondition::Never
            } else {
                fields.url = true;
                CompiledCondition::UrlContains(needle)
            }
        }
        RuleCondition::ExtensionIn(exts) => {
            let mut set = HashSet::with_capacity(exts.len());
            for candidate in exts {
                let norm = normalize_ext(candidate);
                if !norm.is_empty() {
                    set.insert(norm);
                }
            }
            if set.is_empty() {
                CompiledCondition::Never
            } else {
                fields.ext = true;
                CompiledCondition::ExtensionIn(set)
            }
        }
        RuleCondition::MediaKind(kind) => CompiledCondition::MediaKind(*kind),
        RuleCondition::NameContains(needle) => {
            let needle = needle.trim().to_lowercase();
            if needle.is_empty() {
                CompiledCondition::Never
            } else {
                fields.name_lower = true;
                CompiledCondition::NameContains(needle)
            }
        }
        RuleCondition::NameMatchesGlob(pattern) => {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                CompiledCondition::Never
            } else {
                let mut compiled = Vec::with_capacity(pattern.len());
                for ch in pattern.chars().flat_map(char::to_lowercase) {
                    if ch == '*' && compiled.last() == Some(&'*') {
                        continue;
                    }
                    compiled.push(ch);
                }
                fields.name_glob = true;
                CompiledCondition::NameMatchesGlob(compiled)
            }
        }
        RuleCondition::MinWidth(min) => CompiledCondition::MinWidth(*min),
        RuleCondition::MaxWidth(max) => CompiledCondition::MaxWidth(*max),
        RuleCondition::MinHeight(min) => CompiledCondition::MinHeight(*min),
        RuleCondition::MaxHeight(max) => CompiledCondition::MaxHeight(*max),
        RuleCondition::Orientation(expected) => CompiledCondition::Orientation(*expected),
        RuleCondition::HasTag(tag) => {
            let needle = tag.trim().to_lowercase();
            if needle.is_empty() {
                CompiledCondition::Never
            } else {
                fields.tags = true;
                CompiledCondition::HasTag(needle)
            }
        }
        RuleCondition::MissingTag(tag) => {
            let needle = tag.trim().to_lowercase();
            if needle.is_empty() {
                CompiledCondition::Never
            } else {
                fields.tags = true;
                CompiledCondition::MissingTag(needle)
            }
        }
    }
}

fn compile_action(
    action: &RuleAction,
    fields: &mut InspectedFields,
    tag_id_map: &mut HashMap<String, u32>,
) -> Option<CompiledAction> {
    match action {
        RuleAction::AddTags { tags } => {
            let mut compiled_tags = Vec::with_capacity(tags.len());
            let mut seen_in_action = HashSet::new();
            for raw_tag in tags {
                let trimmed = raw_tag.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let lower = trimmed.to_lowercase();
                let next_id = tag_id_map.len() as u32;
                let lower_id = *tag_id_map.entry(lower.clone()).or_insert(next_id);
                if seen_in_action.insert(lower_id) {
                    compiled_tags.push(CompiledTag {
                        display: trimmed.to_string(),
                        lower,
                        lower_id,
                    });
                }
            }
            if compiled_tags.is_empty() {
                None
            } else {
                fields.tags = true;
                Some(CompiledAction::AddTags {
                    tags: compiled_tags,
                })
            }
        }
        RuleAction::AddToFolder { folder_id } => {
            let fid = folder_id.trim();
            if fid.is_empty() {
                None
            } else {
                Some(CompiledAction::AddToFolder {
                    folder_id: fid.to_string(),
                })
            }
        }
        RuleAction::SetStar {
            star,
            only_if_unrated,
        } => {
            if !(1..=MAX_RATING).contains(star) {
                None
            } else {
                Some(CompiledAction::SetStar {
                    star: *star,
                    only_if_unrated: *only_if_unrated,
                })
            }
        }
        RuleAction::SetFavourite { favourite } => Some(CompiledAction::SetFavourite {
            favourite: *favourite,
        }),
    }
}

fn to_lowercase_cow(s: &str) -> Cow<'_, str> {
    if s.is_ascii() && !s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

fn normalize_ext_cow(ext: &str) -> Cow<'_, str> {
    let trimmed = ext.trim().trim_start_matches('.');
    if !trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(trimmed)
    } else {
        Cow::Owned(trimmed.to_ascii_lowercase())
    }
}

struct ItemEvalCache<'a> {
    input: &'a ItemInput,
    norm_ext: Option<Cow<'a, str>>,
    name_lower: Option<Cow<'a, str>>,
    url_host_lower: Option<Option<Cow<'a, str>>>,
    url_lower: Option<Option<Cow<'a, str>>>,
    glob_chars_ready: bool,
    existing_tags_ready: bool,
}

impl<'a> ItemEvalCache<'a> {
    fn new(input: &'a ItemInput) -> Self {
        Self {
            input,
            norm_ext: None,
            name_lower: None,
            url_host_lower: None,
            url_lower: None,
            glob_chars_ready: false,
            existing_tags_ready: false,
        }
    }

    fn norm_ext(&mut self) -> &str {
        self.norm_ext
            .get_or_insert_with(|| normalize_ext_cow(&self.input.ext))
    }

    fn name_lower(&mut self) -> &str {
        self.name_lower
            .get_or_insert_with(|| to_lowercase_cow(&self.input.name))
    }

    fn url_host_lower(&mut self) -> Option<&str> {
        self.url_host_lower
            .get_or_insert_with(|| {
                self.input
                    .url
                    .as_deref()
                    .and_then(extract_url_host)
                    .map(to_lowercase_cow)
            })
            .as_deref()
    }

    fn url_lower(&mut self) -> Option<&str> {
        self.url_lower
            .get_or_insert_with(|| self.input.url.as_deref().map(to_lowercase_cow))
            .as_deref()
    }

    fn glob_text_chars<'b>(&mut self, scratch: &'b mut AutoFilingScratch) -> &'b [char] {
        if !self.glob_chars_ready {
            scratch.glob_text_chars.clear();
            scratch
                .glob_text_chars
                .extend(self.input.name.chars().flat_map(char::to_lowercase));
            self.glob_chars_ready = true;
        }
        &scratch.glob_text_chars
    }

    fn has_existing_tag(&mut self, scratch: &mut AutoFilingScratch, needle_lower: &str) -> bool {
        if self.input.tags.is_empty() {
            return false;
        }
        if !self.existing_tags_ready {
            scratch.existing_tags_lower.clear();
            for tag in &self.input.tags {
                let trimmed = tag.trim();
                if !trimmed.is_empty() {
                    scratch.existing_tags_lower.insert(trimmed.to_lowercase());
                }
            }
            self.existing_tags_ready = true;
        }
        scratch.existing_tags_lower.contains(needle_lower)
    }
}

fn compiled_condition_matches(
    condition: &CompiledCondition,
    cache: &mut ItemEvalCache<'_>,
    scratch: &mut AutoFilingScratch,
) -> bool {
    match condition {
        CompiledCondition::DomainContains(needle) => cache
            .url_host_lower()
            .is_some_and(|host| host.contains(needle.as_str())),
        CompiledCondition::UrlContains(needle) => cache
            .url_lower()
            .is_some_and(|url| url.contains(needle.as_str())),
        CompiledCondition::ExtensionIn(exts) => {
            let norm_ext = cache.norm_ext();
            !norm_ext.is_empty() && exts.contains(norm_ext)
        }
        CompiledCondition::MediaKind(kind) => cache.input.kind == *kind,
        CompiledCondition::NameContains(needle) => cache.name_lower().contains(needle.as_str()),
        CompiledCondition::NameMatchesGlob(pat) => {
            let txt = cache.glob_text_chars(scratch);
            glob_match_chars(pat, txt)
        }
        CompiledCondition::MinWidth(min) => cache.input.width > 0 && cache.input.width >= *min,
        CompiledCondition::MaxWidth(max) => cache.input.width > 0 && cache.input.width <= *max,
        CompiledCondition::MinHeight(min) => cache.input.height > 0 && cache.input.height >= *min,
        CompiledCondition::MaxHeight(max) => cache.input.height > 0 && cache.input.height <= *max,
        CompiledCondition::Orientation(expected) => {
            if cache.input.width == 0 || cache.input.height == 0 {
                return false;
            }
            let actual = if cache.input.width > cache.input.height {
                Orientation::Landscape
            } else if cache.input.height > cache.input.width {
                Orientation::Portrait
            } else {
                Orientation::Square
            };
            actual == *expected
        }
        CompiledCondition::HasTag(needle) => cache.has_existing_tag(scratch, needle),
        CompiledCondition::MissingTag(needle) => !cache.has_existing_tag(scratch, needle),
        CompiledCondition::Never => false,
    }
}

/// Evaluates `rules` deterministically against `input`, returning the merged [`FilingPlan`].
///
/// - Disabled rules and rules with no conditions are skipped.
/// - Rules run in ascending `priority` order (stable tie-breaking by input slice position).
/// - For scalar fields (`set_star`, `set_favourite`), the highest-priority matching rule wins.
/// - When a matching rule has `stop_on_match == true`, subsequent rules are not evaluated.
///
/// For multi-item scans or batch imports, prefer [`CompiledRuleset::compile`] together with
/// [`CompiledRuleset::evaluate_with_scratch`] to avoid re-sorting rules and re-normalizing
/// condition patterns on every item.
pub fn evaluate_rules(rules: &[AutoFilingRule], input: &ItemInput) -> FilingPlan {
    let mut order: Vec<usize> = rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| rule.enabled && !rule.conditions.is_empty())
        .map(|(idx, _)| idx)
        .collect();
    if order.is_empty() {
        return FilingPlan::default();
    }
    order.sort_by_key(|&idx| (rules[idx].priority, idx));

    let mut cache = ItemEvalCache::new(input);
    let mut scratch = AutoFilingScratch::default();
    let mut plan = FilingPlan::default();
    let mut planned_tags_lower: HashSet<String> = HashSet::new();
    let mut star_claimed = false;
    let mut favourite_claimed = false;

    for idx in order {
        let rule = &rules[idx];
        let matched = match rule.match_mode {
            MatchMode::All => rule
                .conditions
                .iter()
                .all(|cond| raw_condition_matches(cond, &mut cache, &mut scratch)),
            MatchMode::Any => rule
                .conditions
                .iter()
                .any(|cond| raw_condition_matches(cond, &mut cache, &mut scratch)),
        };
        if !matched {
            continue;
        }
        plan.matched_rule_ids.push(rule.id.clone());

        for action in &rule.actions {
            match action {
                RuleAction::AddTags { tags } => {
                    for raw_tag in tags {
                        let tag = raw_tag.trim();
                        if tag.is_empty() {
                            continue;
                        }
                        let lower = tag.to_lowercase();
                        if !cache.has_existing_tag(&mut scratch, &lower)
                            && planned_tags_lower.insert(lower)
                        {
                            plan.add_tags.push(tag.to_string());
                        }
                    }
                }
                RuleAction::AddToFolder { folder_id } => {
                    let fid = folder_id.trim();
                    if !fid.is_empty() && !plan.add_folders.iter().any(|existing| existing == fid) {
                        plan.add_folders.push(fid.to_string());
                    }
                }
                RuleAction::SetStar {
                    star,
                    only_if_unrated,
                } => {
                    if !(1..=MAX_RATING).contains(star) {
                        continue;
                    }
                    if *only_if_unrated && input.rating > 0 {
                        continue;
                    }
                    if !star_claimed {
                        star_claimed = true;
                        if input.rating != *star {
                            plan.set_star = Some(*star);
                        }
                    }
                }
                RuleAction::SetFavourite { favourite } => {
                    if !favourite_claimed {
                        favourite_claimed = true;
                        if input.favourite != *favourite {
                            plan.set_favourite = Some(*favourite);
                        }
                    }
                }
            }
        }

        if rule.stop_on_match {
            break;
        }
    }

    plan
}

fn raw_condition_matches(
    condition: &RuleCondition,
    cache: &mut ItemEvalCache<'_>,
    scratch: &mut AutoFilingScratch,
) -> bool {
    match condition {
        RuleCondition::DomainContains(needle) => {
            let needle = to_lowercase_cow(needle.trim());
            !needle.is_empty()
                && cache
                    .url_host_lower()
                    .is_some_and(|host| host.contains(needle.as_ref()))
        }
        RuleCondition::UrlContains(needle) => {
            let needle = to_lowercase_cow(needle.trim());
            !needle.is_empty()
                && cache
                    .url_lower()
                    .is_some_and(|url| url.contains(needle.as_ref()))
        }
        RuleCondition::ExtensionIn(exts) => {
            let norm_ext = cache.norm_ext();
            !norm_ext.is_empty()
                && exts.iter().any(|candidate| {
                    let norm = normalize_ext_cow(candidate);
                    !norm.is_empty() && norm.as_ref() == norm_ext
                })
        }
        RuleCondition::MediaKind(kind) => cache.input.kind == *kind,
        RuleCondition::NameContains(needle) => {
            let needle = to_lowercase_cow(needle.trim());
            !needle.is_empty() && cache.name_lower().contains(needle.as_ref())
        }
        RuleCondition::NameMatchesGlob(pattern) => {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return false;
            }
            let pat: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
            let txt = cache.glob_text_chars(scratch);
            glob_match_chars(&pat, txt)
        }
        RuleCondition::MinWidth(min) => cache.input.width > 0 && cache.input.width >= *min,
        RuleCondition::MaxWidth(max) => cache.input.width > 0 && cache.input.width <= *max,
        RuleCondition::MinHeight(min) => cache.input.height > 0 && cache.input.height >= *min,
        RuleCondition::MaxHeight(max) => cache.input.height > 0 && cache.input.height <= *max,
        RuleCondition::Orientation(expected) => {
            if cache.input.width == 0 || cache.input.height == 0 {
                return false;
            }
            let actual = if cache.input.width > cache.input.height {
                Orientation::Landscape
            } else if cache.input.height > cache.input.width {
                Orientation::Portrait
            } else {
                Orientation::Square
            };
            actual == *expected
        }
        RuleCondition::HasTag(tag) => {
            let needle = to_lowercase_cow(tag.trim());
            !needle.is_empty() && cache.has_existing_tag(scratch, needle.as_ref())
        }
        RuleCondition::MissingTag(tag) => {
            let needle = to_lowercase_cow(tag.trim());
            !needle.is_empty() && !cache.has_existing_tag(scratch, needle.as_ref())
        }
    }
}

/// Extracts the host portion from an `http://`, `https://`, or scheme-based URL without
/// allocating. Handles `user:pass@`, IPv6 bracketed literals, and `:port`.
pub fn extract_url_host(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let (_, after_scheme) = trimmed.split_once("://")?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .filter(|a| !a.is_empty())?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    if host_port.is_empty() {
        return None;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let (ipv6, _) = rest.split_once(']')?;
        (!ipv6.is_empty()).then_some(ipv6)
    } else {
        let host = host_port
            .split_once(':')
            .map_or(host_port, |(host, _)| host);
        (!host.is_empty()).then_some(host)
    }
}

/// Safe, non-backtracking iterative glob matcher (`*` matches 0+ chars, `?` matches any single
/// char), case-insensitive on Unicode scalars.
///
/// Worst-case time complexity is strictly `O(N * M)` with `O(N + M)` memory and zero recursion,
/// making it immune to catastrophic backtracking (ReDoS).
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let txt: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    glob_match_chars(&pat, &txt)
}

fn glob_match_chars(pat: &[char], txt: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            while pi + 1 < pat.len() && pat[pi + 1] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Validates a single [`AutoFilingRule`] against all structural and size bounds.
pub fn validate_rule(rule: &AutoFilingRule) -> Result<()> {
    let id = rule.id.trim();
    if id.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "rule id must not be empty".into(),
        ));
    }
    if rule.id != id {
        return Err(PhoenixError::InvalidInput(
            "rule id must not have leading or trailing whitespace".into(),
        ));
    }
    if rule.id.chars().count() > MAX_RULE_ID_CHARS {
        return Err(PhoenixError::InvalidInput(format!(
            "rule id exceeds {MAX_RULE_ID_CHARS} characters"
        )));
    }
    if rule.id.chars().any(char::is_control) {
        return Err(PhoenixError::InvalidInput(
            "rule id must not contain control characters".into(),
        ));
    }

    if rule.name.trim().is_empty() {
        return Err(PhoenixError::InvalidInput(
            "rule name must not be empty".into(),
        ));
    }
    if rule.name.chars().count() > MAX_RULE_NAME_CHARS {
        return Err(PhoenixError::InvalidInput(format!(
            "rule name exceeds {MAX_RULE_NAME_CHARS} characters"
        )));
    }
    if rule.name.chars().any(char::is_control) {
        return Err(PhoenixError::InvalidInput(
            "rule name must not contain control characters".into(),
        ));
    }

    if rule.conditions.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "rule must have at least one condition".into(),
        ));
    }
    if rule.conditions.len() > MAX_CONDITIONS_PER_RULE {
        return Err(PhoenixError::InvalidInput(format!(
            "rule exceeds maximum of {MAX_CONDITIONS_PER_RULE} conditions"
        )));
    }
    for cond in &rule.conditions {
        validate_condition(cond)?;
    }

    if rule.actions.is_empty() {
        return Err(PhoenixError::InvalidInput(
            "rule must have at least one action".into(),
        ));
    }
    if rule.actions.len() > MAX_ACTIONS_PER_RULE {
        return Err(PhoenixError::InvalidInput(format!(
            "rule exceeds maximum of {MAX_ACTIONS_PER_RULE} actions"
        )));
    }
    for action in &rule.actions {
        validate_action(action)?;
    }

    Ok(())
}

fn validate_non_empty_bounded(value: &str, label: &str, max_chars: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(PhoenixError::InvalidInput(format!(
            "{label} must not be empty"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(PhoenixError::InvalidInput(format!(
            "{label} exceeds {max_chars} characters"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(PhoenixError::InvalidInput(format!(
            "{label} must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_condition(cond: &RuleCondition) -> Result<()> {
    match cond {
        RuleCondition::DomainContains(s) => {
            validate_non_empty_bounded(s, "domain_contains", MAX_PATTERN_CHARS)
        }
        RuleCondition::UrlContains(s) => {
            validate_non_empty_bounded(s, "url_contains", MAX_PATTERN_CHARS)
        }
        RuleCondition::NameContains(s) => {
            validate_non_empty_bounded(s, "name_contains", MAX_PATTERN_CHARS)
        }
        RuleCondition::NameMatchesGlob(s) => {
            validate_non_empty_bounded(s, "name_matches_glob", MAX_PATTERN_CHARS)
        }
        RuleCondition::ExtensionIn(exts) => {
            if exts.is_empty() {
                return Err(PhoenixError::InvalidInput(
                    "extension_in must contain at least one extension".into(),
                ));
            }
            if exts.len() > MAX_LIST_VALUES {
                return Err(PhoenixError::InvalidInput(format!(
                    "extension_in exceeds maximum of {MAX_LIST_VALUES} entries"
                )));
            }
            for ext in exts {
                if ext.chars().any(char::is_control) {
                    return Err(PhoenixError::InvalidInput(
                        "extension must not contain control characters".into(),
                    ));
                }
                if ext.chars().count() > MAX_EXT_CHARS {
                    return Err(PhoenixError::InvalidInput(format!(
                        "extension `{ext}` exceeds {MAX_EXT_CHARS} characters"
                    )));
                }
                let norm = normalize_ext(ext);
                if norm.is_empty() || norm.chars().count() > MAX_EXT_CHARS {
                    return Err(PhoenixError::InvalidInput(format!(
                        "extension `{ext}` must be 1..={MAX_EXT_CHARS} characters"
                    )));
                }
            }
            Ok(())
        }
        RuleCondition::MediaKind(_) | RuleCondition::Orientation(_) => Ok(()),
        RuleCondition::MinWidth(v)
        | RuleCondition::MaxWidth(v)
        | RuleCondition::MinHeight(v)
        | RuleCondition::MaxHeight(v) => {
            if *v == 0 {
                return Err(PhoenixError::InvalidInput(
                    "dimension condition value must be at least 1".into(),
                ));
            }
            Ok(())
        }
        RuleCondition::HasTag(tag) => validate_non_empty_bounded(tag, "has_tag", MAX_TAG_CHARS),
        RuleCondition::MissingTag(tag) => {
            validate_non_empty_bounded(tag, "missing_tag", MAX_TAG_CHARS)
        }
    }
}

fn validate_action(action: &RuleAction) -> Result<()> {
    match action {
        RuleAction::AddTags { tags } => {
            if tags.is_empty() {
                return Err(PhoenixError::InvalidInput(
                    "add_tags must contain at least one tag".into(),
                ));
            }
            if tags.len() > MAX_LIST_VALUES {
                return Err(PhoenixError::InvalidInput(format!(
                    "add_tags exceeds maximum of {MAX_LIST_VALUES} tags"
                )));
            }
            for tag in tags {
                validate_non_empty_bounded(tag, "tag", MAX_TAG_CHARS)?;
            }
            Ok(())
        }
        RuleAction::AddToFolder { folder_id } => {
            validate_non_empty_bounded(folder_id, "folder_id", MAX_FOLDER_ID_CHARS)
        }
        RuleAction::SetStar { star, .. } => {
            if !(1..=MAX_RATING).contains(star) {
                return Err(PhoenixError::InvalidInput(format!(
                    "set_star must be between 1 and {MAX_RATING}"
                )));
            }
            Ok(())
        }
        RuleAction::SetFavourite { .. } => Ok(()),
    }
}

/// Validates an entire ruleset (total count, unique IDs, and every rule's own bounds).
pub fn validate_ruleset(rules: &[AutoFilingRule]) -> Result<()> {
    if rules.len() > MAX_RULES {
        return Err(PhoenixError::InvalidInput(format!(
            "ruleset exceeds maximum of {MAX_RULES} rules"
        )));
    }
    let mut ids = HashSet::with_capacity(rules.len());
    for rule in rules {
        validate_rule(rule)?;
        if !ids.insert(rule.id.trim()) {
            return Err(PhoenixError::InvalidInput(format!(
                "duplicate rule id `{}`",
                rule.id.trim()
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct RulesFileEnvelope {
    version: u32,
    rules: Vec<AutoFilingRule>,
}

/// Canonical path to `<data_dir>/auto_filing_rules.json`.
pub fn rules_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUTO_FILING_RULES_FILENAME)
}

/// Loads and validates rules from `<data_dir>/auto_filing_rules.json`.
///
/// Returns an empty list if the file does not yet exist.
pub fn load_rules(data_dir: &Path) -> Result<Vec<AutoFilingRule>> {
    let path = rules_file_path(data_dir);
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(PhoenixError::Storage(format!(
                "read auto-filing rules metadata {}: {err}",
                path.display()
            )));
        }
    };
    if meta.len() > MAX_RULES_FILE_BYTES {
        return Err(PhoenixError::Storage(format!(
            "auto-filing rules file exceeds {MAX_RULES_FILE_BYTES} bytes"
        )));
    }
    let raw = fs::read_to_string(&path).map_err(|err| {
        PhoenixError::Storage(format!("read auto-filing rules {}: {err}", path.display()))
    })?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let rules = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<AutoFilingRule>>(trimmed)
    } else {
        serde_json::from_str::<RulesFileEnvelope>(trimmed).map(|env| env.rules)
    }
    .map_err(|err| {
        PhoenixError::Storage(format!("parse auto-filing rules {}: {err}", path.display()))
    })?;
    validate_ruleset(&rules)?;
    Ok(rules)
}

/// Validates and atomically persists `rules` to `<data_dir>/auto_filing_rules.json`.
pub fn save_rules(data_dir: &Path, rules: &[AutoFilingRule]) -> Result<()> {
    validate_ruleset(rules)?;
    let envelope = RulesFileEnvelope {
        version: RULES_FILE_VERSION,
        rules: rules.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|err| PhoenixError::Storage(format!("serialize auto-filing rules: {err}")))?;
    if bytes.len() as u64 > MAX_RULES_FILE_BYTES {
        return Err(PhoenixError::InvalidInput(format!(
            "serialized rules exceed {MAX_RULES_FILE_BYTES} bytes"
        )));
    }
    let path = rules_file_path(data_dir);
    atomic_fs::write(&path, &bytes, WriteOptions::DURABLE.create_parent()).map_err(|err| {
        PhoenixError::Storage(format!("write auto-filing rules {}: {err}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn sample_item() -> ItemInput {
        ItemInput {
            name: "Character_Ref_01".into(),
            ext: "PNG".into(),
            kind: MediaKind::Image,
            width: 1920,
            height: 1080,
            url: Some("https://www.Pixiv.net/en/artworks/12345678?ref=home".into()),
            tags: vec!["Anime".into(), "Concept".into()],
            rating: 0,
            favourite: false,
        }
    }

    fn rule(
        id: &str,
        priority: i32,
        match_mode: MatchMode,
        conditions: Vec<RuleCondition>,
        actions: Vec<RuleAction>,
    ) -> AutoFilingRule {
        AutoFilingRule {
            id: id.into(),
            name: format!("Rule {id}"),
            enabled: true,
            priority,
            match_mode,
            conditions,
            actions,
            stop_on_match: false,
        }
    }

    #[test]
    fn all_condition_variants_evaluate_accurately() {
        let item = sample_item();

        // DomainContains
        let r = rule(
            "domain",
            0,
            MatchMode::All,
            vec![RuleCondition::DomainContains("pixiv.net".into())],
            vec![RuleAction::AddTags {
                tags: vec!["pixiv".into()],
            }],
        );
        assert_eq!(evaluate_rules(&[r], &item).add_tags, vec!["pixiv"]);

        // DomainContains must NOT match path substrings
        let r_path = rule(
            "domain-path",
            0,
            MatchMode::All,
            vec![RuleCondition::DomainContains("artworks".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        assert!(evaluate_rules(&[r_path], &item).matched_rule_ids.is_empty());

        // UrlContains matches path case-insensitively
        let r_url = rule(
            "url",
            0,
            MatchMode::All,
            vec![RuleCondition::UrlContains("/EN/ARTWORKS/".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        assert_eq!(evaluate_rules(&[r_url], &item).set_favourite, Some(true));

        // ExtensionIn normalizes leading dots and case
        let r_ext = rule(
            "ext",
            0,
            MatchMode::All,
            vec![RuleCondition::ExtensionIn(vec![
                ".jpg".into(),
                ".png".into(),
            ])],
            vec![RuleAction::AddTags {
                tags: vec!["raster".into()],
            }],
        );
        assert_eq!(evaluate_rules(&[r_ext], &item).add_tags, vec!["raster"]);

        // MediaKind
        let r_kind = rule(
            "kind",
            0,
            MatchMode::All,
            vec![RuleCondition::MediaKind(MediaKind::Image)],
            vec![RuleAction::AddTags {
                tags: vec!["img".into()],
            }],
        );
        assert_eq!(evaluate_rules(&[r_kind], &item).add_tags, vec!["img"]);
        let r_video = rule(
            "video",
            0,
            MatchMode::All,
            vec![RuleCondition::MediaKind(MediaKind::Video)],
            vec![RuleAction::AddTags {
                tags: vec!["vid".into()],
            }],
        );
        assert!(evaluate_rules(&[r_video], &item).is_empty());

        // NameContains & NameMatchesGlob
        let r_name = rule(
            "name",
            0,
            MatchMode::All,
            vec![
                RuleCondition::NameContains("ref_".into()),
                RuleCondition::NameMatchesGlob("character_*_??".into()),
            ],
            vec![RuleAction::AddToFolder {
                folder_id: "FLDR000000001".into(),
            }],
        );
        assert_eq!(
            evaluate_rules(&[r_name], &item).add_folders,
            vec!["FLDR000000001"]
        );

        // Dimensions & Orientation
        let r_dims = rule(
            "dims",
            0,
            MatchMode::All,
            vec![
                RuleCondition::MinWidth(1920),
                RuleCondition::MaxWidth(3840),
                RuleCondition::MinHeight(1080),
                RuleCondition::MaxHeight(2160),
                RuleCondition::Orientation(Orientation::Landscape),
            ],
            vec![RuleAction::SetStar {
                star: 4,
                only_if_unrated: true,
            }],
        );
        assert_eq!(evaluate_rules(&[r_dims], &item).set_star, Some(4));

        // Portrait & Square checks + 0x0 unknown dimensions must NOT match
        let portrait = ItemInput {
            width: 800,
            height: 1200,
            ..sample_item()
        };
        let square = ItemInput {
            width: 1000,
            height: 1000,
            ..sample_item()
        };
        let unknown_dims = ItemInput {
            width: 0,
            height: 0,
            ..sample_item()
        };
        let r_portrait = rule(
            "p",
            0,
            MatchMode::All,
            vec![RuleCondition::Orientation(Orientation::Portrait)],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        let r_square = rule(
            "s",
            0,
            MatchMode::All,
            vec![RuleCondition::Orientation(Orientation::Square)],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        let r_max_w = rule(
            "mw",
            0,
            MatchMode::All,
            vec![RuleCondition::MaxWidth(500)],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        assert_eq!(
            evaluate_rules(&[r_portrait], &portrait).set_favourite,
            Some(true)
        );
        assert_eq!(
            evaluate_rules(std::slice::from_ref(&r_square), &square).set_favourite,
            Some(true)
        );
        assert!(evaluate_rules(&[r_square], &unknown_dims).is_empty());
        assert!(evaluate_rules(&[r_max_w], &unknown_dims).is_empty());

        // HasTag & MissingTag (case-insensitive)
        let r_tags = rule(
            "tags",
            0,
            MatchMode::All,
            vec![
                RuleCondition::HasTag("anime".into()),
                RuleCondition::MissingTag("reviewed".into()),
            ],
            vec![RuleAction::AddTags {
                tags: vec!["Anime".into(), "needs-review".into()],
            }],
        );
        // Existing "Anime" is deduplicated out; only "needs-review" is added.
        assert_eq!(
            evaluate_rules(&[r_tags], &item).add_tags,
            vec!["needs-review"]
        );
    }

    #[test]
    fn match_mode_all_vs_any() {
        let item = sample_item();
        let conds = vec![
            RuleCondition::DomainContains("pixiv.net".into()),
            RuleCondition::MediaKind(MediaKind::Video),
        ];
        let all_rule = rule(
            "all",
            0,
            MatchMode::All,
            conds.clone(),
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        let any_rule = rule(
            "any",
            0,
            MatchMode::Any,
            conds,
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        assert!(evaluate_rules(&[all_rule], &item).is_empty());
        assert_eq!(evaluate_rules(&[any_rule], &item).set_favourite, Some(true));
    }

    #[test]
    fn priority_ordering_stop_on_match_and_only_if_unrated() {
        let item = sample_item();
        let mut r_low_prio = rule(
            "low",
            20,
            MatchMode::All,
            vec![RuleCondition::MediaKind(MediaKind::Image)],
            vec![
                RuleAction::AddTags {
                    tags: vec!["general".into()],
                },
                RuleAction::SetStar {
                    star: 2,
                    only_if_unrated: false,
                },
            ],
        );
        let mut r_high_prio = rule(
            "high",
            5,
            MatchMode::All,
            vec![RuleCondition::DomainContains("pixiv".into())],
            vec![
                RuleAction::AddTags {
                    tags: vec!["pixiv".into()],
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: true,
                },
            ],
        );
        let r_disabled = AutoFilingRule {
            enabled: false,
            ..rule(
                "disabled",
                1,
                MatchMode::All,
                vec![RuleCondition::MediaKind(MediaKind::Image)],
                vec![RuleAction::SetStar {
                    star: 1,
                    only_if_unrated: false,
                }],
            )
        };

        // Without stop_on_match: both high and low match, high-priority star (5) wins.
        let plan = evaluate_rules(
            &[r_low_prio.clone(), r_high_prio.clone(), r_disabled.clone()],
            &item,
        );
        assert_eq!(plan.matched_rule_ids, vec!["high", "low"]);
        assert_eq!(plan.add_tags, vec!["pixiv", "general"]);
        assert_eq!(plan.set_star, Some(5));

        // With stop_on_match on high: low is never evaluated.
        r_high_prio.stop_on_match = true;
        let stopped = evaluate_rules(&[r_low_prio.clone(), r_high_prio.clone()], &item);
        assert_eq!(stopped.matched_rule_ids, vec!["high"]);
        assert_eq!(stopped.add_tags, vec!["pixiv"]);
        assert_eq!(stopped.set_star, Some(5));

        // only_if_unrated skips already-rated items, allowing lower-priority unconditional SetStar.
        r_high_prio.stop_on_match = false;
        r_low_prio.priority = 10;
        let rated_item = ItemInput {
            rating: 3,
            ..sample_item()
        };
        let rated_plan = evaluate_rules(&[r_high_prio, r_low_prio], &rated_item);
        assert_eq!(rated_plan.set_star, Some(2));
    }

    #[test]
    fn glob_edge_cases_and_redos_resistance() {
        assert!(glob_match_ci("*", ""));
        assert!(glob_match_ci("***", "anything"));
        assert!(glob_match_ci("a?c", "AbC"));
        assert!(!glob_match_ci("a?c", "ac"));
        assert!(glob_match_ci("sketch_*_final", "SKETCH_01_2026_FINAL"));
        assert!(!glob_match_ci("sketch_*_final", "sketch_01_draft"));
        assert!(glob_match_ci("イラスト_*", "イラスト_001"));
        assert!(glob_match_ci("*a*b*c*", "xxayybyyczz"));
        assert!(!glob_match_ci("*a*b*c*", "xxayybyyzz"));

        // Pathological backtracking pattern that causes exponential blowup in naive matchers.
        let evil_pat = "a*".repeat(40) + "b";
        let evil_text = "a".repeat(2000);
        assert!(!glob_match_ci(&evil_pat, &evil_text));
        assert!(glob_match_ci(&evil_pat, &(evil_text + "b")));
    }

    #[test]
    fn url_host_extraction_handles_ports_userinfo_and_ipv6() {
        assert_eq!(
            extract_url_host("https://user:pass@Sub.Example.COM:8443/a/b?c=1"),
            Some("Sub.Example.COM")
        );
        assert_eq!(extract_url_host("http://[::1]:8080/test"), Some("::1"));
        assert_eq!(extract_url_host("data:image/png;base64,AAAA"), None);
        assert_eq!(extract_url_host("not-a-url"), None);
    }

    #[test]
    fn validation_enforces_strict_bounds() {
        let valid = rule(
            "r1",
            0,
            MatchMode::All,
            vec![RuleCondition::MediaKind(MediaKind::Image)],
            vec![RuleAction::SetFavourite { favourite: true }],
        );
        assert!(validate_rule(&valid).is_ok());

        // Empty id / name / conditions / actions
        assert!(
            validate_rule(&AutoFilingRule {
                id: "  ".into(),
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                name: "".into(),
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![],
                ..valid.clone()
            })
            .is_err()
        );

        // Too many conditions / actions
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![
                    RuleCondition::MediaKind(MediaKind::Image);
                    MAX_CONDITIONS_PER_RULE + 1
                ],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![
                    RuleAction::SetFavourite { favourite: true };
                    MAX_ACTIONS_PER_RULE + 1
                ],
                ..valid.clone()
            })
            .is_err()
        );

        // Star out of range
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![RuleAction::SetStar {
                    star: 0,
                    only_if_unrated: false,
                }],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![RuleAction::SetStar {
                    star: 6,
                    only_if_unrated: false,
                }],
                ..valid.clone()
            })
            .is_err()
        );

        // Zero dimension rejected
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![RuleCondition::MinWidth(0)],
                ..valid.clone()
            })
            .is_err()
        );

        // Overlong string rejected (both raw and whitespace-padded)
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![RuleCondition::NameContains(
                    "x".repeat(MAX_PATTERN_CHARS + 1)
                )],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![RuleCondition::NameContains(format!(
                    "{}x{}",
                    " ".repeat(MAX_PATTERN_CHARS),
                    " ".repeat(10)
                ))],
                ..valid.clone()
            })
            .is_err(),
            "whitespace padding must not bypass raw length bounds"
        );
        assert!(
            validate_rule(&AutoFilingRule {
                name: format!("{}a", " ".repeat(MAX_RULE_NAME_CHARS)),
                ..valid.clone()
            })
            .is_err(),
            "whitespace-padded rule name must not bypass length bounds"
        );

        // Untrimmed rule IDs rejected
        for bad_id in [" r1", "r1 ", " r1 ", "\tr1"] {
            assert!(
                validate_rule(&AutoFilingRule {
                    id: bad_id.into(),
                    ..valid.clone()
                })
                .is_err(),
                "untrimmed id `{bad_id:?}` must be rejected"
            );
        }

        // Control characters rejected in id, name, patterns, tags, folder_id, extensions
        assert!(
            validate_rule(&AutoFilingRule {
                id: "r1\nbad".into(),
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                name: "Bad\nName".into(),
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                name: "\tLeadingTab".into(),
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![RuleCondition::DomainContains("pixiv.net\0".into())],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                conditions: vec![RuleCondition::ExtensionIn(vec!["png\n".into()])],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![RuleAction::AddTags {
                    tags: vec!["tag\r".into()],
                }],
                ..valid.clone()
            })
            .is_err()
        );
        assert!(
            validate_rule(&AutoFilingRule {
                actions: vec![RuleAction::AddToFolder {
                    folder_id: "FLDR\x07".into(),
                }],
                ..valid.clone()
            })
            .is_err()
        );

        // Ruleset max count & duplicate IDs
        let dupes = vec![valid.clone(), valid.clone()];
        assert!(validate_ruleset(&dupes).is_err());

        let too_many: Vec<AutoFilingRule> = (0..=MAX_RULES)
            .map(|i| AutoFilingRule {
                id: format!("r-{i}"),
                ..valid.clone()
            })
            .collect();
        assert!(validate_ruleset(&too_many).is_err());
    }

    #[test]
    fn atomic_persistence_round_trips_and_handles_missing_file() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "phoenix-auto-filing-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing file -> empty ruleset
        assert!(load_rules(&dir).unwrap().is_empty());

        let rules = vec![
            rule(
                "pixiv-art",
                10,
                MatchMode::All,
                vec![
                    RuleCondition::DomainContains("pixiv.net".into()),
                    RuleCondition::MediaKind(MediaKind::Image),
                    RuleCondition::Orientation(Orientation::Portrait),
                ],
                vec![
                    RuleAction::AddTags {
                        tags: vec!["pixiv".into(), "illustration".into()],
                    },
                    RuleAction::AddToFolder {
                        folder_id: "FLDR000000001".into(),
                    },
                    RuleAction::SetStar {
                        star: 4,
                        only_if_unrated: true,
                    },
                ],
            ),
            rule(
                "videos",
                20,
                MatchMode::Any,
                vec![
                    RuleCondition::MediaKind(MediaKind::Video),
                    RuleCondition::ExtensionIn(vec!["mp4".into(), "webm".into()]),
                ],
                vec![RuleAction::SetFavourite { favourite: true }],
            ),
        ];

        save_rules(&dir, &rules).unwrap();
        let loaded = load_rules(&dir).unwrap();
        assert_eq!(loaded, rules);

        // No temp files left behind
        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![AUTO_FILING_RULES_FILENAME]);

        // Corrupt JSON on disk returns a storage error instead of silently returning empty.
        fs::write(rules_file_path(&dir), "{ not valid json").unwrap();
        assert!(matches!(load_rules(&dir), Err(PhoenixError::Storage(_))));

        // Invalid ruleset on disk (e.g. untrimmed id) fails validation on load.
        fs::write(
            rules_file_path(&dir),
            r#"{"version":1,"rules":[{"id":" bad ","name":"Bad","enabled":true,"priority":0,"match_mode":"all","conditions":[{"type":"media_kind","value":"image"}],"actions":[{"type":"set_favourite","favourite":true}],"stop_on_match":false}]}"#,
        )
        .unwrap();
        assert!(matches!(
            load_rules(&dir),
            Err(PhoenixError::InvalidInput(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_kind_deserializes_both_snake_and_pascal_case() {
        let snake: RuleCondition =
            serde_json::from_str(r#"{"type":"media_kind","value":"animated_image"}"#).unwrap();
        let pascal: RuleCondition =
            serde_json::from_str(r#"{"type":"media_kind","value":"AnimatedImage"}"#).unwrap();
        assert_eq!(snake, RuleCondition::MediaKind(MediaKind::AnimatedImage));
        assert_eq!(pascal, RuleCondition::MediaKind(MediaKind::AnimatedImage));
    }

    #[test]
    fn compiled_ruleset_tracks_inspected_fields_accurately() {
        // Disabled rules, empty-condition rules, and whitespace-only patterns must not mark fields.
        let inactive = vec![
            AutoFilingRule {
                enabled: false,
                ..rule(
                    "disabled",
                    0,
                    MatchMode::All,
                    vec![
                        RuleCondition::DomainContains("pixiv.net".into()),
                        RuleCondition::UrlContains("artworks".into()),
                        RuleCondition::ExtensionIn(vec!["png".into()]),
                        RuleCondition::NameContains("ref".into()),
                        RuleCondition::NameMatchesGlob("*".into()),
                        RuleCondition::HasTag("anime".into()),
                    ],
                    vec![RuleAction::AddTags {
                        tags: vec!["tag".into()],
                    }],
                )
            },
            rule(
                "no-conds",
                0,
                MatchMode::All,
                vec![],
                vec![RuleAction::AddTags {
                    tags: vec!["tag".into()],
                }],
            ),
            rule(
                "blank-needles",
                0,
                MatchMode::All,
                vec![
                    RuleCondition::DomainContains("   ".into()),
                    RuleCondition::UrlContains("".into()),
                    RuleCondition::ExtensionIn(vec!["...".into(), "  ".into()]),
                    RuleCondition::NameContains(" ".into()),
                    RuleCondition::NameMatchesGlob("  ".into()),
                    RuleCondition::HasTag(" ".into()),
                    RuleCondition::MissingTag("".into()),
                ],
                vec![RuleAction::AddTags {
                    tags: vec!["   ".into()],
                }],
            ),
        ];
        let compiled_inactive = CompiledRuleset::compile(&inactive);
        assert_eq!(compiled_inactive.len(), 1);
        assert_eq!(
            compiled_inactive.inspected_fields(),
            InspectedFields::default()
        );

        // Pure numeric/enum conditions + folder/star/favourite actions inspect zero string/tag fields.
        let dim_only = vec![rule(
            "dims",
            0,
            MatchMode::All,
            vec![
                RuleCondition::MediaKind(MediaKind::Image),
                RuleCondition::MinWidth(100),
                RuleCondition::MaxWidth(4000),
                RuleCondition::MinHeight(100),
                RuleCondition::MaxHeight(4000),
                RuleCondition::Orientation(Orientation::Landscape),
            ],
            vec![
                RuleAction::AddToFolder {
                    folder_id: "FOLD1".into(),
                },
                RuleAction::SetStar {
                    star: 4,
                    only_if_unrated: true,
                },
                RuleAction::SetFavourite { favourite: true },
            ],
        )];
        assert_eq!(
            CompiledRuleset::compile(&dim_only).inspected_fields(),
            InspectedFields::default()
        );

        // Each field-reading condition/action sets only its corresponding flag.
        let ext_only = CompiledRuleset::compile(&[rule(
            "e",
            0,
            MatchMode::All,
            vec![RuleCondition::ExtensionIn(vec![".PNG".into()])],
            vec![RuleAction::SetFavourite { favourite: true }],
        )]);
        assert_eq!(
            ext_only.inspected_fields(),
            InspectedFields {
                ext: true,
                ..InspectedFields::default()
            }
        );

        let host_only = CompiledRuleset::compile(&[rule(
            "h",
            0,
            MatchMode::All,
            vec![RuleCondition::DomainContains("example.com".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        )]);
        assert_eq!(
            host_only.inspected_fields(),
            InspectedFields {
                url_host: true,
                ..InspectedFields::default()
            }
        );

        let url_only = CompiledRuleset::compile(&[rule(
            "u",
            0,
            MatchMode::All,
            vec![RuleCondition::UrlContains("/gallery/".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        )]);
        assert_eq!(
            url_only.inspected_fields(),
            InspectedFields {
                url: true,
                ..InspectedFields::default()
            }
        );

        let name_only = CompiledRuleset::compile(&[rule(
            "n",
            0,
            MatchMode::All,
            vec![RuleCondition::NameContains("sketch".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        )]);
        assert_eq!(
            name_only.inspected_fields(),
            InspectedFields {
                name_lower: true,
                ..InspectedFields::default()
            }
        );

        let glob_only = CompiledRuleset::compile(&[rule(
            "g",
            0,
            MatchMode::All,
            vec![RuleCondition::NameMatchesGlob("sketch_***_??".into())],
            vec![RuleAction::SetFavourite { favourite: true }],
        )]);
        assert_eq!(
            glob_only.inspected_fields(),
            InspectedFields {
                name_glob: true,
                ..InspectedFields::default()
            }
        );

        // AddTags alone must mark tags as inspected for existing-tag deduplication.
        let add_tags_only = CompiledRuleset::compile(&[rule(
            "t",
            0,
            MatchMode::All,
            vec![RuleCondition::MediaKind(MediaKind::Image)],
            vec![RuleAction::AddTags {
                tags: vec!["auto".into()],
            }],
        )]);
        assert_eq!(
            add_tags_only.inspected_fields(),
            InspectedFields {
                tags: true,
                ..InspectedFields::default()
            }
        );
    }

    #[test]
    fn compiled_ruleset_matches_evaluate_rules_across_all_conditions_and_actions() {
        let mut stop_rule = rule(
            "stop-video",
            5,
            MatchMode::All,
            vec![
                RuleCondition::MediaKind(MediaKind::Video),
                RuleCondition::ExtensionIn(vec![".MP4".into(), "webm".into()]),
            ],
            vec![
                RuleAction::AddTags {
                    tags: vec![" Video ".into(), "video".into()],
                },
                RuleAction::AddToFolder {
                    folder_id: " FOLD_VID ".into(),
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: false,
                },
                RuleAction::SetFavourite { favourite: true },
            ],
        );
        stop_rule.stop_on_match = true;

        let rules = vec![
            // Deliberately unsorted priorities with ties to verify stable tie-breaking.
            rule(
                "tie-second-in-priority-20",
                20,
                MatchMode::Any,
                vec![
                    RuleCondition::NameMatchesGlob("  イラスト_***_?? ".into()),
                    RuleCondition::NameMatchesGlob("CHARACTER_***_FINAL".into()),
                    RuleCondition::MissingTag("reviewed".into()),
                ],
                vec![
                    RuleAction::AddTags {
                        tags: vec!["Needs-Review".into(), "pixiv".into()],
                    },
                    RuleAction::AddToFolder {
                        folder_id: "FOLD_REVIEW".into(),
                    },
                    RuleAction::SetStar {
                        star: 2,
                        only_if_unrated: false,
                    },
                    RuleAction::SetFavourite { favourite: false },
                ],
            ),
            rule(
                "tie-first-in-priority-10",
                10,
                MatchMode::All,
                vec![
                    RuleCondition::DomainContains(" PIXIV.NET ".into()),
                    RuleCondition::UrlContains("/ARTWORKS/".into()),
                    RuleCondition::ExtensionIn(vec!["..png".into(), "JPG".into()]),
                    RuleCondition::MinWidth(800),
                    RuleCondition::MaxWidth(4000),
                    RuleCondition::MinHeight(600),
                    RuleCondition::MaxHeight(4000),
                    RuleCondition::Orientation(Orientation::Landscape),
                ],
                vec![
                    RuleAction::AddTags {
                        tags: vec!["Pixiv".into(), "  ".into(), "PIXIV".into()],
                    },
                    RuleAction::AddToFolder {
                        folder_id: " FOLD_PIXIV ".into(),
                    },
                    RuleAction::AddToFolder {
                        folder_id: "FOLD_PIXIV".into(),
                    },
                    RuleAction::SetStar {
                        star: 4,
                        only_if_unrated: true,
                    },
                    RuleAction::SetStar {
                        star: 0, // invalid, ignored
                        only_if_unrated: false,
                    },
                ],
            ),
            rule(
                "tie-second-in-priority-10",
                10,
                MatchMode::All,
                vec![
                    RuleCondition::HasTag(" ANIME ".into()),
                    RuleCondition::NameContains("ref_".into()),
                ],
                vec![
                    RuleAction::AddTags {
                        tags: vec!["Character".into(), "Anime".into()],
                    },
                    RuleAction::SetStar {
                        star: 3,
                        only_if_unrated: false,
                    },
                    RuleAction::SetFavourite { favourite: true },
                ],
            ),
            rule(
                "portrait-unicode",
                15,
                MatchMode::All,
                vec![
                    RuleCondition::Orientation(Orientation::Portrait),
                    RuleCondition::NameContains("straße".into()),
                ],
                vec![RuleAction::AddTags {
                    tags: vec!["deutsch".into()],
                }],
            ),
            rule(
                "square-animated",
                15,
                MatchMode::All,
                vec![
                    RuleCondition::MediaKind(MediaKind::AnimatedImage),
                    RuleCondition::Orientation(Orientation::Square),
                ],
                vec![RuleAction::AddToFolder {
                    folder_id: "FOLD_GIF".into(),
                }],
            ),
            stop_rule,
            AutoFilingRule {
                enabled: false,
                ..rule(
                    "disabled-high",
                    -100,
                    MatchMode::All,
                    vec![RuleCondition::MediaKind(MediaKind::Image)],
                    vec![RuleAction::SetStar {
                        star: 1,
                        only_if_unrated: false,
                    }],
                )
            },
            rule(
                "empty-conds",
                -50,
                MatchMode::All,
                vec![],
                vec![RuleAction::SetFavourite { favourite: true }],
            ),
            rule(
                "blank-condition",
                1,
                MatchMode::All,
                vec![RuleCondition::MissingTag("   ".into())],
                vec![RuleAction::SetFavourite { favourite: true }],
            ),
        ];

        let items = vec![
            sample_item(),
            // Rated item triggers only_if_unrated skip on priority 10 rule, letting next SetStar win.
            ItemInput {
                rating: 4,
                favourite: true,
                ..sample_item()
            },
            // Video triggers stop_on_match before lower-priority rules run.
            ItemInput {
                name: "Character_01_final".into(),
                ext: "mp4".into(),
                kind: MediaKind::Video,
                width: 1920,
                height: 1080,
                url: None,
                tags: vec![],
                rating: 0,
                favourite: false,
            },
            // Unicode name & portrait orientation, no URL.
            ItemInput {
                name: "STRASSE_Straße_01".into(),
                ext: "png".into(),
                kind: MediaKind::Image,
                width: 800,
                height: 1200,
                url: Some("not-a-valid-url".into()),
                tags: vec!["  reviewed ".into()],
                rating: 0,
                favourite: false,
            },
            // Japanese glob match + square animated image.
            ItemInput {
                name: "イラスト_concept_09".into(),
                ext: ".gif".into(),
                kind: MediaKind::AnimatedImage,
                width: 512,
                height: 512,
                url: Some("http://[::1]:8080/test".into()),
                tags: vec![],
                rating: 2,
                favourite: false,
            },
            // Unknown 0x0 dimensions, empty tags, uppercase ASCII.
            ItemInput {
                name: "PLAIN".into(),
                ext: "".into(),
                kind: MediaKind::Other,
                width: 0,
                height: 0,
                url: None,
                tags: vec!["REVIEWED".into()],
                rating: 0,
                favourite: false,
            },
        ];

        let compiled = CompiledRuleset::compile(&rules);
        let mut scratch = AutoFilingScratch::default();

        // Forward pass with reused scratch
        for item in &items {
            let expected = evaluate_rules(&rules, item);
            assert_eq!(compiled.evaluate(item), expected);
            assert_eq!(compiled.evaluate_with_scratch(item, &mut scratch), expected);
        }
        // Reverse pass with the same scratch to ensure no stale state leaks across items
        for item in items.iter().rev() {
            let expected = evaluate_rules(&rules, item);
            assert_eq!(compiled.evaluate_with_scratch(item, &mut scratch), expected);
        }
        assert!(
            scratch.glob_text_chars.capacity() > 0,
            "glob scratch buffer should be reused across items"
        );
    }
}
