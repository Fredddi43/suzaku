//! Smart Auto-Filing Rules Engine.
//!
//! Pure, deterministic evaluation of user-defined filing rules against item metadata, plus
//! strict validation and crash-safe atomic JSON persistence under
//! `<data_dir>/auto_filing_rules.json`.

use std::collections::HashSet;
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

/// Evaluates `rules` deterministically against `input`, returning the merged [`FilingPlan`].
///
/// - Disabled rules and rules with no conditions are skipped.
/// - Rules run in ascending `priority` order (stable tie-breaking by input slice position).
/// - For scalar fields (`set_star`, `set_favourite`), the highest-priority matching rule wins.
/// - When a matching rule has `stop_on_match == true`, subsequent rules are not evaluated.
pub fn evaluate_rules(rules: &[AutoFilingRule], input: &ItemInput) -> FilingPlan {
    let mut order: Vec<usize> = rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| rule.enabled && !rule.conditions.is_empty())
        .map(|(idx, _)| idx)
        .collect();
    order.sort_by_key(|&idx| (rules[idx].priority, idx));

    let norm_ext = normalize_ext(&input.ext);
    let url_host_lower = input
        .url
        .as_deref()
        .and_then(extract_url_host)
        .map(str::to_lowercase);
    let url_lower = input.url.as_deref().map(str::to_lowercase);
    let name_lower = input.name.to_lowercase();
    let existing_tags_lower: HashSet<String> = input
        .tags
        .iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let mut plan = FilingPlan::default();
    let mut planned_tags_lower: HashSet<String> = HashSet::new();
    let mut star_claimed = false;
    let mut favourite_claimed = false;

    for idx in order {
        let rule = &rules[idx];
        let matched = match rule.match_mode {
            MatchMode::All => rule.conditions.iter().all(|cond| {
                condition_matches(
                    cond,
                    input,
                    &norm_ext,
                    &name_lower,
                    url_host_lower.as_deref(),
                    url_lower.as_deref(),
                    &existing_tags_lower,
                )
            }),
            MatchMode::Any => rule.conditions.iter().any(|cond| {
                condition_matches(
                    cond,
                    input,
                    &norm_ext,
                    &name_lower,
                    url_host_lower.as_deref(),
                    url_lower.as_deref(),
                    &existing_tags_lower,
                )
            }),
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
                        if !existing_tags_lower.contains(&lower) && planned_tags_lower.insert(lower)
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

fn condition_matches(
    condition: &RuleCondition,
    input: &ItemInput,
    norm_ext: &str,
    name_lower: &str,
    url_host_lower: Option<&str>,
    url_lower: Option<&str>,
    existing_tags_lower: &HashSet<String>,
) -> bool {
    match condition {
        RuleCondition::DomainContains(needle) => {
            let needle = needle.trim().to_lowercase();
            !needle.is_empty() && url_host_lower.is_some_and(|host| host.contains(&needle))
        }
        RuleCondition::UrlContains(needle) => {
            let needle = needle.trim().to_lowercase();
            !needle.is_empty() && url_lower.is_some_and(|url| url.contains(&needle))
        }
        RuleCondition::ExtensionIn(exts) => {
            !norm_ext.is_empty()
                && exts.iter().any(|candidate| {
                    let norm = normalize_ext(candidate);
                    !norm.is_empty() && norm == norm_ext
                })
        }
        RuleCondition::MediaKind(kind) => input.kind == *kind,
        RuleCondition::NameContains(needle) => {
            let needle = needle.trim().to_lowercase();
            !needle.is_empty() && name_lower.contains(&needle)
        }
        RuleCondition::NameMatchesGlob(pattern) => {
            let pattern = pattern.trim();
            !pattern.is_empty() && glob_match_ci(pattern, &input.name)
        }
        RuleCondition::MinWidth(min) => input.width > 0 && input.width >= *min,
        RuleCondition::MaxWidth(max) => input.width > 0 && input.width <= *max,
        RuleCondition::MinHeight(min) => input.height > 0 && input.height >= *min,
        RuleCondition::MaxHeight(max) => input.height > 0 && input.height <= *max,
        RuleCondition::Orientation(expected) => {
            if input.width == 0 || input.height == 0 {
                return false;
            }
            let actual = if input.width > input.height {
                Orientation::Landscape
            } else if input.height > input.width {
                Orientation::Portrait
            } else {
                Orientation::Square
            };
            actual == *expected
        }
        RuleCondition::HasTag(tag) => {
            let needle = tag.trim().to_lowercase();
            !needle.is_empty() && existing_tags_lower.contains(&needle)
        }
        RuleCondition::MissingTag(tag) => {
            let needle = tag.trim().to_lowercase();
            !needle.is_empty() && !existing_tags_lower.contains(&needle)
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
}
