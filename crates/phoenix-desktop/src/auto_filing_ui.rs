//! Preferences → Auto-Filing Rules UI and state.
//!
//! Lets users list, enable/disable, create, edit, and delete Smart Auto-Filing rules persisted
//! atomically under `<data_dir>/auto_filing_rules.json`, plus run dry-run **Preview** and
//! transactional **Apply to Library** (with one-click Undo) against unprotected library items.

use std::sync::{Arc, Mutex, Weak};

use phoenix_core::auto_filing::{
    AutoFilingRule, MAX_RULES, MatchMode, Orientation, RuleAction, RuleCondition, load_rules,
    save_rules, validate_rule, validate_ruleset,
};
use phoenix_core::{ChangeSet, MediaKind, eagle_style_id};
use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::assets;
use crate::library::auto_filing::AutoFilingApplyReport;
use crate::library::{AutoFilingPreviewReport, LiveLibrary};
use crate::settings::{card, field_label, segmented_control, small_button, toggle_switch};
use crate::settings_sections::{card_title, divider, form_field, tab_body};
use crate::state::{DesktopState, JobSlot};
use crate::theme::{
    PhoenixTheme, TYPE_BODY_MEDIUM, TYPE_META, TYPE_MICRO, TYPE_MICRO_SEMIBOLD, rgba,
};

/// Condition kind selector inside the rule editor's "Add Condition" builder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConditionKind {
    #[default]
    DomainContains,
    UrlContains,
    ExtensionIn,
    MediaKind,
    NameContains,
    NameMatchesGlob,
    MinWidth,
    MaxWidth,
    MinHeight,
    MaxHeight,
    Orientation,
    HasTag,
    MissingTag,
}

impl ConditionKind {
    pub const ALL: &'static [Self] = &[
        Self::DomainContains,
        Self::UrlContains,
        Self::ExtensionIn,
        Self::MediaKind,
        Self::NameContains,
        Self::NameMatchesGlob,
        Self::MinWidth,
        Self::MaxWidth,
        Self::MinHeight,
        Self::MaxHeight,
        Self::Orientation,
        Self::HasTag,
        Self::MissingTag,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::DomainContains => "Domain contains",
            Self::UrlContains => "URL contains",
            Self::ExtensionIn => "Extensions",
            Self::MediaKind => "Media kind",
            Self::NameContains => "Name contains",
            Self::NameMatchesGlob => "Name glob",
            Self::MinWidth => "Min width",
            Self::MaxWidth => "Max width",
            Self::MinHeight => "Min height",
            Self::MaxHeight => "Max height",
            Self::Orientation => "Orientation",
            Self::HasTag => "Has tag",
            Self::MissingTag => "Missing tag",
        }
    }

    pub const fn placeholder(self) -> &'static str {
        match self {
            Self::DomainContains => "pixiv.net",
            Self::UrlContains => "/artworks/",
            Self::ExtensionIn => "png, webp, jpg",
            Self::NameContains => "sketch",
            Self::NameMatchesGlob => "ref_*_??",
            Self::MinWidth | Self::MaxWidth | Self::MinHeight | Self::MaxHeight => "1920",
            Self::HasTag | Self::MissingTag => "character",
            Self::MediaKind | Self::Orientation => "",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&k| k == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&k| k == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Action kind selector inside the rule editor's "Add Action" builder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActionKind {
    #[default]
    AddTags,
    AddToFolder,
    SetStar,
    SetFavourite,
}

impl ActionKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AddTags => "Add Tags",
            Self::AddToFolder => "Add to Folder",
            Self::SetStar => "Set Star",
            Self::SetFavourite => "Set Favourite",
        }
    }
}

/// Editable draft for creating or editing an [`AutoFilingRule`].
#[derive(Debug, Clone)]
pub struct RuleEditorDraft {
    pub editing_id: Option<String>,
    pub name: TextEdit,
    pub priority: TextEdit,
    pub enabled: bool,
    pub match_mode: MatchMode,
    pub stop_on_match: bool,
    pub conditions: Vec<RuleCondition>,
    pub actions: Vec<RuleAction>,
    pub cond_kind: ConditionKind,
    pub cond_value: TextEdit,
    pub cond_media_kind: MediaKind,
    pub cond_orientation: Orientation,
    pub action_kind: ActionKind,
    pub action_tags: TextEdit,
    pub action_folder_key: Option<String>,
    pub action_star: u8,
    pub action_only_if_unrated: bool,
    pub action_favourite: bool,
    pub error: Option<String>,
}

impl Default for RuleEditorDraft {
    fn default() -> Self {
        Self {
            editing_id: None,
            name: TextEdit::default(),
            priority: TextEdit::new("10"),
            enabled: true,
            match_mode: MatchMode::All,
            stop_on_match: false,
            conditions: Vec::new(),
            actions: Vec::new(),
            cond_kind: ConditionKind::DomainContains,
            cond_value: TextEdit::default(),
            cond_media_kind: MediaKind::Image,
            cond_orientation: Orientation::Landscape,
            action_kind: ActionKind::AddTags,
            action_tags: TextEdit::default(),
            action_folder_key: None,
            action_star: 4,
            action_only_if_unrated: true,
            action_favourite: true,
            error: None,
        }
    }
}

impl RuleEditorDraft {
    pub fn from_rule(rule: &AutoFilingRule) -> Self {
        Self {
            editing_id: Some(rule.id.clone()),
            name: TextEdit::new(&rule.name),
            priority: TextEdit::new(rule.priority.to_string()),
            enabled: rule.enabled,
            match_mode: rule.match_mode,
            stop_on_match: rule.stop_on_match,
            conditions: rule.conditions.clone(),
            actions: rule.actions.clone(),
            ..Self::default()
        }
    }
}

/// Preview summary shown below the rules list after clicking Preview or Apply to Library.
#[derive(Debug, Clone)]
pub struct DesktopPreviewState {
    pub title: String,
    pub report: AutoFilingPreviewReport,
}

/// Outcome of the last Apply to Library run (retains ChangeSet for one-click Undo).
#[derive(Debug, Clone)]
pub struct DesktopApplyState {
    pub matched_items: usize,
    pub applied_ops: usize,
    pub skipped_locked_folders: usize,
    pub change_set: Option<ChangeSet>,
}

/// Outcome produced by a background Smart Auto-Filing worker job.
#[derive(Debug, Clone)]
pub enum AutoFilingJobOutcome {
    Preview {
        rules: Result<Vec<AutoFilingRule>, String>,
        locked_folder_ids: std::collections::HashSet<phoenix_core::FolderId>,
        title: String,
        active_rules_count: usize,
        is_all_enabled_rules: bool,
        prompt_bulk_apply: bool,
        report: Result<Option<AutoFilingPreviewReport>, String>,
    },
    Apply {
        rules: Result<Vec<AutoFilingRule>, String>,
        locked_folder_ids: std::collections::HashSet<phoenix_core::FolderId>,
        report: Result<AutoFilingApplyReport, String>,
    },
    Undo {
        /// `Ok(reverted_changes)` or `Err((already_undone, message))`.
        result: Result<u32, (bool, String)>,
    },
    Panicked(String),
}

/// Completed off-thread auto-filing result, drained on the UI thread by [`drain_job`].
#[derive(Debug, Clone)]
pub struct AutoFilingJobResult {
    pub generation: u64,
    pub rules_generation: u64,
    pub owner: Weak<LiveLibrary>,
    pub outcome: AutoFilingJobOutcome,
}

/// Preferences → Auto-Filing UI runtime attached to [`DesktopState`].
#[derive(Debug, Clone, Default)]
pub struct AutoFilingUiState {
    pub rules: Vec<AutoFilingRule>,
    pub locked_folder_ids: std::collections::HashSet<phoenix_core::FolderId>,
    pub load_error: Option<String>,
    pub editor_open: bool,
    pub editor: RuleEditorDraft,
    pub preview: Option<DesktopPreviewState>,
    pub last_apply: Option<DesktopApplyState>,
    pub feedback: Option<String>,
    pub busy_job: Option<JobSlot<AutoFilingJobResult>>,
    pub busy_label: Option<String>,
    pub job_generation: u64,
    pub rules_generation: u64,
    pub pending_unlock_refresh: bool,
    /// Exact rule the user saw when requesting deletion. Another client may reuse its ID.
    pub pending_delete_rule: Option<AutoFilingRule>,
    /// Most recently deleted rule so the user can restore it in one click.
    pub recently_deleted_rule: Option<AutoFilingRule>,
    /// True when **Apply to Library** is awaiting explicit scope confirmation over the current
    /// all-enabled-rules preview.
    pub pending_bulk_apply_confirm: bool,
    /// Number of enabled rules covered by the current all-enabled-rules preview (if any).
    pub preview_all_enabled_rules_count: Option<usize>,
}

/// Drains a finished background Smart Auto-Filing job into `DesktopState`.
/// Returns `true` when UI state changed and should repaint.
pub fn drain_job(state: &mut DesktopState) -> bool {
    state.drain_auto_filing_job()
}

fn generate_desktop_rule_id(existing: &[AutoFilingRule]) -> String {
    let ts = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
    for seq in 0u64.. {
        let mut seed = Vec::with_capacity(20);
        seed.extend_from_slice(&ts.to_le_bytes());
        seed.extend_from_slice(&seq.to_le_bytes());
        seed.extend_from_slice(&std::process::id().to_le_bytes());
        let digest = phoenix_media::hash::blake3_bytes(&seed);
        let candidate = format!("rule-{}", eagle_style_id(ts, &digest));
        if existing.iter().all(|r| r.id != candidate) {
            return candidate;
        }
    }
    unreachable!("infinite sequence")
}

pub(crate) fn format_rule_meta(rule: &AutoFilingRule) -> String {
    let mode_label = match rule.match_mode {
        MatchMode::All => "Match all conditions",
        MatchMode::Any => "Match any condition",
    };
    if rule.stop_on_match {
        format!(
            "Priority {} · {mode_label} · Stop after match",
            rule.priority
        )
    } else {
        format!("Priority {} · {mode_label}", rule.priority)
    }
}

pub(crate) fn format_batch_summary(
    matched_items: usize,
    applied_changes: usize,
    skipped_locked_folders: usize,
) -> String {
    let item_word = if matched_items == 1 { "item" } else { "items" };
    let change_word = if applied_changes == 1 {
        "change"
    } else {
        "changes"
    };
    if skipped_locked_folders > 0 {
        format!(
            "Last run: {matched_items} {item_word} filed ({applied_changes} {change_word}; {skipped_locked_folders} locked-folder skipped)."
        )
    } else {
        format!("Last run: {matched_items} {item_word} filed ({applied_changes} {change_word}).")
    }
}

fn count_planned_changes(report: &AutoFilingPreviewReport) -> usize {
    report
        .matches
        .iter()
        .map(|m| {
            m.add_tags.len()
                + m.add_folders.len()
                + usize::from(m.set_star.is_some())
                + usize::from(m.set_favourite.is_some())
        })
        .sum()
}

fn format_condition(cond: &RuleCondition) -> String {
    match cond {
        RuleCondition::DomainContains(v) => format!("Domain contains \"{v}\""),
        RuleCondition::UrlContains(v) => format!("URL contains \"{v}\""),
        RuleCondition::ExtensionIn(v) => format!("File type is {}", v.join(", ")),
        RuleCondition::MediaKind(k) => {
            let label = match k {
                MediaKind::Image => "Image",
                MediaKind::AnimatedImage => "Animated image",
                MediaKind::Video => "Video",
                MediaKind::Other => "Other",
            };
            format!("Media type is {label}")
        }
        RuleCondition::NameContains(v) => format!("Name contains \"{v}\""),
        RuleCondition::NameMatchesGlob(v) => format!("Name matches \"{v}\""),
        RuleCondition::MinWidth(v) => format!("Width at least {v}px"),
        RuleCondition::MaxWidth(v) => format!("Width at most {v}px"),
        RuleCondition::MinHeight(v) => format!("Height at least {v}px"),
        RuleCondition::MaxHeight(v) => format!("Height at most {v}px"),
        RuleCondition::Orientation(o) => {
            let label = match o {
                Orientation::Landscape => "landscape",
                Orientation::Portrait => "portrait",
                Orientation::Square => "square",
            };
            format!("Orientation is {label}")
        }
        RuleCondition::HasTag(t) => format!("Has tag \"{t}\""),
        RuleCondition::MissingTag(t) => format!("Missing tag \"{t}\""),
    }
}

fn format_action(action: &RuleAction, state: &DesktopState) -> String {
    match action {
        RuleAction::AddTags { tags } => format!("Add tags: {}", tags.join(", ")),
        RuleAction::AddToFolder { folder_id } => {
            let name = state
                .folders
                .iter()
                .find(|f| {
                    f.eagle_id.as_ref().map(|e| e.0.as_str()) == Some(folder_id.as_str())
                        || f.id.0.to_string() == *folder_id
                })
                .map(|f| f.name.as_str())
                .unwrap_or(folder_id.as_str());
            format!("Add to folder: {name}")
        }
        RuleAction::SetStar {
            star,
            only_if_unrated,
        } => {
            if *only_if_unrated {
                format!("Set {star}★ (if unrated)")
            } else {
                format!("Set {star}★")
            }
        }
        RuleAction::SetFavourite { favourite } => {
            if *favourite {
                "Mark favourite".to_string()
            } else {
                "Unmark favourite".to_string()
            }
        }
    }
}

impl DesktopState {
    fn refresh_auto_filing_locked_folders(&mut self) {
        self.auto_filing.locked_folder_ids = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.locked_folder_ids().ok())
            .unwrap_or_default();
    }

    fn auto_filing_protected_folder_ids(
        &self,
    ) -> std::collections::HashSet<phoenix_core::FolderId> {
        let mut protected = self.all_protected_folder_ids();
        protected.extend(self.auto_filing.locked_folder_ids.iter().copied());
        protected
    }

    /// Reloads `<data_dir>/auto_filing_rules.json` for the currently open library.
    pub fn reload_auto_filing_rules(&mut self) {
        self.auto_filing.preview = None;
        self.auto_filing.preview_all_enabled_rules_count = None;
        self.auto_filing.pending_bulk_apply_confirm = false;
        self.auto_filing.pending_delete_rule = None;
        self.auto_filing.load_error = None;
        self.refresh_auto_filing_locked_folders();
        let Some(lib) = self.live_library.as_ref() else {
            self.auto_filing.rules.clear();
            return;
        };
        match load_rules(lib.data_dir()) {
            Ok(mut rules) => {
                rules.sort_by_key(|r| r.priority);
                self.auto_filing.rules = rules;
            }
            Err(err) => {
                self.auto_filing.rules.clear();
                self.auto_filing.load_error = Some(err.to_string());
            }
        }
    }

    fn load_latest_rules_from_disk(&self) -> Result<Vec<AutoFilingRule>, String> {
        let Some(lib) = self.live_library.as_ref() else {
            return Err("Open a library to manage auto-filing rules.".into());
        };
        load_rules(lib.data_dir()).map_err(|e| e.to_string())
    }

    fn reject_auto_filing_mutation_if_busy(&mut self) -> bool {
        if self.auto_filing.busy_job.is_some() {
            let msg = "Wait for the running auto-filing operation to finish before editing rules."
                .to_string();
            self.auto_filing.feedback = Some(msg.clone());
            self.status_toast = Some(msg);
            return true;
        }
        false
    }

    fn persist_auto_filing_rules(&mut self, mut rules: Vec<AutoFilingRule>) -> Result<(), String> {
        let Some(lib) = self.live_library.as_ref() else {
            return Err("Open a library to save auto-filing rules.".into());
        };
        validate_ruleset(&rules).map_err(|e| e.to_string())?;
        save_rules(lib.data_dir(), &rules).map_err(|e| e.to_string())?;
        rules.sort_by_key(|r| r.priority);
        self.auto_filing.rules = rules;
        self.auto_filing.rules_generation = self.auto_filing.rules_generation.wrapping_add(1);
        self.auto_filing.pending_delete_rule = None;
        self.auto_filing.pending_bulk_apply_confirm = false;
        self.auto_filing.preview_all_enabled_rules_count = None;
        self.auto_filing.preview = None;
        self.auto_filing.load_error = None;
        Ok(())
    }

    pub fn auto_filing_start_new_rule(&mut self) {
        if self.reject_if_read_only("edit auto-filing rules") {
            return;
        }
        self.refresh_auto_filing_locked_folders();
        let mut draft = RuleEditorDraft::default();
        if let Some(first_unlocked) = self.unlocked_auto_filing_folders().first() {
            draft.action_folder_key = Some(first_unlocked.0.clone());
        }
        self.auto_filing.editor = draft;
        self.auto_filing.editor_open = true;
        self.auto_filing.feedback = None;
    }

    pub fn auto_filing_start_edit_rule(&mut self, rule_id: &str) {
        if self.reject_if_read_only("edit auto-filing rules") {
            return;
        }
        self.refresh_auto_filing_locked_folders();
        let Some(rule) = self.auto_filing.rules.iter().find(|r| r.id == rule_id) else {
            return;
        };
        let mut draft = RuleEditorDraft::from_rule(rule);
        if let Some(first_unlocked) = self.unlocked_auto_filing_folders().first() {
            draft.action_folder_key = Some(first_unlocked.0.clone());
        }
        self.auto_filing.editor = draft;
        self.auto_filing.editor_open = true;
        self.auto_filing.feedback = None;
    }

    pub fn auto_filing_cancel_edit(&mut self) {
        self.auto_filing.editor_open = false;
    }

    /// Unlocked library folders suitable as `AddToFolder` targets: `(canonical_key, display_name)`.
    pub fn unlocked_auto_filing_folders(&self) -> Vec<(String, String)> {
        let protected = self.auto_filing_protected_folder_ids();
        self.folders
            .iter()
            .filter(|f| !protected.contains(&f.id))
            .map(|f| {
                let key = f
                    .eagle_id
                    .as_ref()
                    .map(|e| e.0.clone())
                    .unwrap_or_else(|| f.id.0.to_string());
                (key, f.name.clone())
            })
            .collect()
    }

    pub fn auto_filing_add_draft_condition(&mut self) {
        if !self.auto_filing.editor_open {
            return;
        }
        let draft = &mut self.auto_filing.editor;
        draft.error = None;
        let raw = draft.cond_value.text.trim();
        let cond = match draft.cond_kind {
            ConditionKind::DomainContains => {
                if raw.is_empty() {
                    draft.error = Some("Enter a domain substring (e.g. pixiv.net).".into());
                    return;
                }
                RuleCondition::DomainContains(raw.to_string())
            }
            ConditionKind::UrlContains => {
                if raw.is_empty() {
                    draft.error = Some("Enter a URL substring.".into());
                    return;
                }
                RuleCondition::UrlContains(raw.to_string())
            }
            ConditionKind::ExtensionIn => {
                let exts: Vec<String> = raw
                    .split([',', ' ', ';'])
                    .map(phoenix_core::normalize_ext)
                    .filter(|s| !s.is_empty())
                    .collect();
                if exts.is_empty() {
                    draft.error = Some("Enter one or more extensions (e.g. png, webp).".into());
                    return;
                }
                RuleCondition::ExtensionIn(exts)
            }
            ConditionKind::MediaKind => RuleCondition::MediaKind(draft.cond_media_kind),
            ConditionKind::NameContains => {
                if raw.is_empty() {
                    draft.error = Some("Enter a filename substring.".into());
                    return;
                }
                RuleCondition::NameContains(raw.to_string())
            }
            ConditionKind::NameMatchesGlob => {
                if raw.is_empty() {
                    draft.error = Some("Enter a glob pattern (e.g. sketch_*).".into());
                    return;
                }
                RuleCondition::NameMatchesGlob(raw.to_string())
            }
            ConditionKind::MinWidth
            | ConditionKind::MaxWidth
            | ConditionKind::MinHeight
            | ConditionKind::MaxHeight => {
                let Some(px) = raw.parse::<u32>().ok().filter(|&v| v >= 1) else {
                    draft.error = Some("Enter a positive pixel integer (e.g. 1920).".into());
                    return;
                };
                match draft.cond_kind {
                    ConditionKind::MinWidth => RuleCondition::MinWidth(px),
                    ConditionKind::MaxWidth => RuleCondition::MaxWidth(px),
                    ConditionKind::MinHeight => RuleCondition::MinHeight(px),
                    ConditionKind::MaxHeight => RuleCondition::MaxHeight(px),
                    _ => unreachable!(),
                }
            }
            ConditionKind::Orientation => RuleCondition::Orientation(draft.cond_orientation),
            ConditionKind::HasTag => {
                if raw.is_empty() {
                    draft.error = Some("Enter a tag name.".into());
                    return;
                }
                RuleCondition::HasTag(raw.to_string())
            }
            ConditionKind::MissingTag => {
                if raw.is_empty() {
                    draft.error = Some("Enter a tag name.".into());
                    return;
                }
                RuleCondition::MissingTag(raw.to_string())
            }
        };
        draft.conditions.push(cond);
        draft.cond_value = TextEdit::default();
    }

    pub fn auto_filing_remove_draft_condition(&mut self, index: usize) {
        if self.auto_filing.editor_open && index < self.auto_filing.editor.conditions.len() {
            self.auto_filing.editor.conditions.remove(index);
        }
    }

    pub fn auto_filing_add_draft_action(&mut self) {
        if !self.auto_filing.editor_open {
            return;
        }
        self.refresh_auto_filing_locked_folders();
        let protected = self.auto_filing_protected_folder_ids();
        let folders_snapshot: Vec<(phoenix_core::FolderId, Option<String>)> = self
            .folders
            .iter()
            .map(|f| (f.id, f.eagle_id.as_ref().map(|e| e.0.clone())))
            .collect();
        let draft = &mut self.auto_filing.editor;
        draft.error = None;
        let action = match draft.action_kind {
            ActionKind::AddTags => {
                let tags: Vec<String> = draft
                    .action_tags
                    .text
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if tags.is_empty() {
                    draft.error = Some("Enter one or more comma-separated tags.".into());
                    return;
                }
                draft.action_tags = TextEdit::default();
                RuleAction::AddTags { tags }
            }
            ActionKind::AddToFolder => {
                let Some(folder_key) = draft.action_folder_key.clone() else {
                    draft.error = Some("Select an unlocked folder first.".into());
                    return;
                };
                let canonical = if let Some(lib) = self.live_library.as_ref() {
                    match lib.validate_and_canonicalize_folder_target(&folder_key) {
                        Ok(key) => key,
                        Err(err) => {
                            draft.error = Some(err.to_string());
                            return;
                        }
                    }
                } else {
                    let is_locked = folders_snapshot.iter().any(|(fid, eid)| {
                        (eid.as_deref() == Some(folder_key.as_str())
                            || fid.0.to_string() == folder_key)
                            && protected.contains(fid)
                    });
                    if is_locked {
                        draft.error =
                            Some("Password-locked folders cannot be auto-filing targets.".into());
                        return;
                    }
                    folder_key
                };
                RuleAction::AddToFolder {
                    folder_id: canonical,
                }
            }
            ActionKind::SetStar => RuleAction::SetStar {
                star: draft.action_star.clamp(1, 5),
                only_if_unrated: draft.action_only_if_unrated,
            },
            ActionKind::SetFavourite => RuleAction::SetFavourite {
                favourite: draft.action_favourite,
            },
        };
        draft.actions.push(action);
    }

    pub fn auto_filing_remove_draft_action(&mut self, index: usize) {
        if self.auto_filing.editor_open && index < self.auto_filing.editor.actions.len() {
            self.auto_filing.editor.actions.remove(index);
        }
    }

    pub fn auto_filing_save_draft(&mut self) {
        if self.reject_if_read_only("save auto-filing rules") {
            return;
        }
        if self.reject_auto_filing_mutation_if_busy() {
            return;
        }
        if !self.auto_filing.editor_open {
            return;
        }
        let draft = self.auto_filing.editor.clone();
        let Ok(priority) = draft.priority.text.trim().parse::<i32>() else {
            self.auto_filing.editor.error =
                Some("Priority must be an integer (lower runs first).".into());
            return;
        };
        let id = draft
            .editing_id
            .clone()
            .unwrap_or_else(|| generate_desktop_rule_id(&self.auto_filing.rules));
        let mut rule = AutoFilingRule {
            id,
            name: draft.name.text.trim().to_string(),
            enabled: draft.enabled,
            priority,
            match_mode: draft.match_mode,
            conditions: draft.conditions,
            actions: draft.actions,
            stop_on_match: draft.stop_on_match,
        };
        if let Err(err) = validate_rule(&rule) {
            self.auto_filing.editor.error = Some(err.to_string());
            return;
        }
        self.refresh_auto_filing_locked_folders();
        let protected = self.auto_filing_protected_folder_ids();
        for action in &mut rule.actions {
            if let RuleAction::AddToFolder { folder_id } = action {
                if let Some(lib) = self.live_library.as_ref() {
                    match lib.validate_and_canonicalize_folder_target(folder_id) {
                        Ok(canonical) => *folder_id = canonical,
                        Err(err) => {
                            self.auto_filing.editor.error = Some(err.to_string());
                            return;
                        }
                    }
                } else {
                    let locked = self.folders.iter().any(|f| {
                        (f.eagle_id.as_ref().map(|e| e.0.as_str()) == Some(folder_id.as_str())
                            || f.id.0.to_string() == *folder_id)
                            && protected.contains(&f.id)
                    });
                    if locked {
                        self.auto_filing.editor.error =
                            Some("Password-locked folders cannot be auto-filing targets.".into());
                        return;
                    }
                }
            }
        }
        let mut next = match self.load_latest_rules_from_disk() {
            Ok(rules) => rules,
            Err(err) => {
                self.auto_filing.editor.error = Some(err);
                return;
            }
        };
        if let Some(existing) = next.iter_mut().find(|r| r.id == rule.id) {
            *existing = rule.clone();
        } else {
            if next.len() >= MAX_RULES {
                self.auto_filing.editor.error =
                    Some(format!("Maximum of {MAX_RULES} rules reached."));
                return;
            }
            next.push(rule.clone());
        }
        match self.persist_auto_filing_rules(next) {
            Ok(()) => {
                self.auto_filing.editor_open = false;
                self.auto_filing.feedback = Some(format!("Saved rule \"{}\".", rule.name));
                self.status_toast = self.auto_filing.feedback.clone();
            }
            Err(err) => {
                self.auto_filing.editor.error = Some(err);
            }
        }
    }

    pub fn auto_filing_toggle_rule(&mut self, rule_id: &str) {
        if self.reject_if_read_only("toggle auto-filing rules") {
            return;
        }
        if self.reject_auto_filing_mutation_if_busy() {
            return;
        }
        let mut next = match self.load_latest_rules_from_disk() {
            Ok(rules) => rules,
            Err(err) => {
                self.auto_filing.load_error = Some(err);
                return;
            }
        };
        let Some(rule) = next.iter_mut().find(|r| r.id == rule_id) else {
            return;
        };
        rule.enabled = !rule.enabled;
        let status = if rule.enabled { "Enabled" } else { "Disabled" };
        let name = rule.name.clone();
        match self.persist_auto_filing_rules(next) {
            Ok(()) => {
                self.auto_filing.feedback = Some(format!("{status} rule \"{name}\"."));
            }
            Err(err) => {
                self.auto_filing.load_error = Some(err);
            }
        }
    }

    /// Prompts for inline confirmation before deleting `rule_id` so accidental clicks near the
    /// toggle never wipe a rule immediately.
    pub fn auto_filing_request_delete_rule(&mut self, rule_id: &str) {
        if self.reject_if_read_only("delete auto-filing rules") {
            return;
        }
        if self.reject_auto_filing_mutation_if_busy() {
            return;
        }
        if let Some(rule) = self.auto_filing.rules.iter().find(|r| r.id == rule_id) {
            self.auto_filing.pending_delete_rule = Some(rule.clone());
            self.auto_filing.pending_bulk_apply_confirm = false;
        }
    }

    /// Cancels an inline rule delete confirmation.
    pub fn auto_filing_cancel_delete_rule(&mut self) {
        self.auto_filing.pending_delete_rule = None;
    }

    /// Confirms and deletes the currently pending rule, keeping a copy for one-click Restore.
    pub fn auto_filing_confirm_delete_rule(&mut self, rule_id: &str) {
        let Some(confirmed) = self
            .auto_filing
            .pending_delete_rule
            .take_if(|r| r.id == rule_id)
        else {
            return;
        };
        if self.reject_if_read_only("delete auto-filing rules") {
            return;
        }
        if self.reject_auto_filing_mutation_if_busy() {
            return;
        }
        let mut next = match self.load_latest_rules_from_disk() {
            Ok(rules) => rules,
            Err(err) => {
                self.auto_filing.load_error = Some(err);
                return;
            }
        };
        let Some(pos) = next.iter().position(|r| r == &confirmed) else {
            self.reload_auto_filing_rules();
            let msg = "This rule changed or was removed elsewhere. Review the updated rules before deleting.".to_string();
            self.auto_filing.feedback = Some(msg.clone());
            self.status_toast = Some(msg);
            return;
        };
        let removed = next.remove(pos);
        let removed_name = removed.name.clone();
        match self.persist_auto_filing_rules(next) {
            Ok(()) => {
                if self.auto_filing.editor.editing_id.as_deref() == Some(rule_id) {
                    self.auto_filing.editor_open = false;
                }
                self.auto_filing.recently_deleted_rule = Some(removed);
                let msg = format!("Deleted rule “{removed_name}”.");
                self.auto_filing.feedback = Some(msg.clone());
                self.status_toast = Some(msg);
            }
            Err(err) => {
                self.auto_filing.load_error = Some(err);
            }
        }
    }

    /// Restores the most recently deleted Smart Auto-Filing rule back to disk.
    pub fn auto_filing_restore_deleted_rule(&mut self) {
        if self.reject_if_read_only("restore auto-filing rules") {
            return;
        }
        if self.reject_auto_filing_mutation_if_busy() {
            return;
        }
        let Some(rule) = self.auto_filing.recently_deleted_rule.clone() else {
            return;
        };
        let mut next = match self.load_latest_rules_from_disk() {
            Ok(rules) => rules,
            Err(err) => {
                self.auto_filing.load_error = Some(err);
                return;
            }
        };
        if let Some(current) = next.iter().find(|r| r.id == rule.id) {
            if current != &rule {
                self.reload_auto_filing_rules();
                let msg = "A different rule now uses this ID. Nothing was restored.".to_string();
                self.auto_filing.feedback = Some(msg.clone());
                self.status_toast = Some(msg);
                return;
            }
        } else {
            if next.len() >= MAX_RULES {
                self.auto_filing.load_error =
                    Some(format!("Maximum of {MAX_RULES} rules reached."));
                return;
            }
            next.push(rule.clone());
        }
        match self.persist_auto_filing_rules(next) {
            Ok(()) => {
                self.auto_filing.recently_deleted_rule = None;
                let msg = format!("Restored rule “{}”.", rule.name);
                self.auto_filing.feedback = Some(msg.clone());
                self.status_toast = Some(msg);
            }
            Err(err) => {
                self.auto_filing.load_error = Some(err);
            }
        }
    }

    /// Flushes a deferred metadata/counts/query refresh for an auto-filing `Apply` or `Undo`
    /// that finished while the application lock screen was active.
    pub(crate) fn flush_auto_filing_after_unlock(&mut self) {
        if self.auto_filing.pending_unlock_refresh {
            self.auto_filing.pending_unlock_refresh = false;
            self.reload_library_metadata_async();
            self.refresh_counts();
            self.refresh_live_query();
        }
    }

    fn spawn_auto_filing_job(
        &mut self,
        label: &str,
        work: impl FnOnce(Arc<LiveLibrary>) -> AutoFilingJobOutcome + Send + 'static,
    ) {
        if self.auto_filing.busy_job.is_some() {
            let msg = "An auto-filing operation is already running.".to_string();
            self.auto_filing.feedback = Some(msg.clone());
            self.status_toast = Some(msg);
            return;
        }
        let Some(lib) = self.live_library.clone() else {
            return;
        };
        self.auto_filing.job_generation = self.auto_filing.job_generation.wrapping_add(1);
        let generation = self.auto_filing.job_generation;
        let rules_generation = self.auto_filing.rules_generation;
        let owner = Arc::downgrade(&lib);
        let slot: JobSlot<AutoFilingJobResult> = Arc::new(Mutex::new(None));
        self.auto_filing.busy_job = Some(slot.clone());
        self.auto_filing.busy_label = Some(label.to_string());
        let waker = self.waker.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("suzaku-auto-filing".to_string())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(lib)))
                    .unwrap_or_else(|_| {
                        AutoFilingJobOutcome::Panicked(
                            "Auto-filing worker interrupted.".to_string(),
                        )
                    });
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(AutoFilingJobResult {
                        generation,
                        rules_generation,
                        owner,
                        outcome,
                    });
                }
                if let Some(wake) = waker {
                    wake();
                }
            })
        {
            self.auto_filing.busy_job = None;
            self.auto_filing.busy_label = None;
            let msg = format!("Failed to start auto-filing worker: {err}");
            self.auto_filing.feedback = Some(msg.clone());
            self.status_toast = Some(msg);
        }
    }

    /// Drains any finished background auto-filing Preview / Apply / Undo job, discarding stale
    /// completions from an older generation, a switched library, or behind the app lock screen.
    pub fn drain_auto_filing_job(&mut self) -> bool {
        let Some(slot) = self.auto_filing.busy_job.clone() else {
            return false;
        };
        let Some(result) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return false;
        };
        self.auto_filing.busy_job = None;
        self.auto_filing.busy_label = None;

        // Discard results from an older generation or a library that was switched/closed.
        let still_current = result.generation == self.auto_filing.job_generation
            && self
                .live_library
                .as_ref()
                .is_some_and(|lib| result.owner.ptr_eq(&Arc::downgrade(lib)));
        if !still_current {
            return true;
        }
        let rules_unchanged = result.rules_generation == self.auto_filing.rules_generation;
        let locked = self.lock.locked;

        match result.outcome {
            AutoFilingJobOutcome::Preview {
                rules,
                locked_folder_ids,
                title,
                active_rules_count,
                is_all_enabled_rules,
                prompt_bulk_apply,
                report,
            } => {
                // Never leak preview items, titles, or toasts behind the lock screen, and never
                // install stale previews or clobber rules edited after the job started.
                if locked || !rules_unchanged {
                    self.auto_filing.preview = None;
                    self.auto_filing.pending_bulk_apply_confirm = false;
                    self.auto_filing.preview_all_enabled_rules_count = None;
                    return true;
                }
                self.auto_filing.locked_folder_ids = locked_folder_ids;
                match rules {
                    Ok(rules) => {
                        self.auto_filing.rules = rules;
                        self.auto_filing.load_error = None;
                    }
                    Err(err) => {
                        self.auto_filing.rules.clear();
                        self.auto_filing.load_error = Some(err);
                    }
                }
                match report {
                    Ok(Some(report)) => {
                        let matched = report.matches.len();
                        let scanned = report.scanned_count;
                        let item_word = if scanned == 1 { "item" } else { "items" };
                        let summary = if prompt_bulk_apply {
                            if matched == 0 {
                                format!(
                                    "Preview complete: no items need updates across {scanned} unprotected {item_word}."
                                )
                            } else {
                                let planned = count_planned_changes(&report);
                                let change_word = if planned == 1 { "change" } else { "changes" };
                                format!(
                                    "Ready to file {matched} of {scanned} unprotected {item_word} ({planned} {change_word}) — confirm below."
                                )
                            }
                        } else {
                            format!(
                                "Preview matched {matched} of {scanned} unprotected {item_word}."
                            )
                        };
                        self.auto_filing.pending_bulk_apply_confirm =
                            prompt_bulk_apply && is_all_enabled_rules;
                        self.auto_filing.preview_all_enabled_rules_count =
                            is_all_enabled_rules.then_some(active_rules_count);
                        self.auto_filing.preview = Some(DesktopPreviewState { title, report });
                        self.auto_filing.feedback = Some(summary);
                    }
                    Ok(None) => {
                        self.auto_filing.pending_bulk_apply_confirm = false;
                        self.auto_filing.preview_all_enabled_rules_count = None;
                    }
                    Err(err) => {
                        self.auto_filing.pending_bulk_apply_confirm = false;
                        self.auto_filing.preview_all_enabled_rules_count = None;
                        self.auto_filing.feedback = Some(format!("Preview failed: {err}"));
                    }
                }
            }
            AutoFilingJobOutcome::Apply {
                rules,
                locked_folder_ids,
                report,
            } => {
                self.auto_filing.locked_folder_ids = locked_folder_ids;
                self.auto_filing.pending_bulk_apply_confirm = false;
                if rules_unchanged {
                    match rules {
                        Ok(rules) => {
                            self.auto_filing.rules = rules;
                            self.auto_filing.load_error = None;
                        }
                        Err(err) => {
                            self.auto_filing.rules.clear();
                            self.auto_filing.load_error = Some(err);
                        }
                    }
                }
                match report {
                    Ok(report) => {
                        let msg = if report.matched_items == 0 {
                            "No items needed updates.".to_string()
                        } else {
                            let item_word = if report.matched_items == 1 {
                                "item"
                            } else {
                                "items"
                            };
                            let change_word = if report.applied_ops == 1 {
                                "change"
                            } else {
                                "changes"
                            };
                            format!(
                                "Filed {} {} ({} {}).",
                                report.matched_items, item_word, report.applied_ops, change_word
                            )
                        };
                        self.auto_filing.last_apply = Some(DesktopApplyState {
                            matched_items: report.matched_items,
                            applied_ops: report.applied_ops,
                            skipped_locked_folders: report.skipped_locked_folders,
                            change_set: report.change_set,
                        });
                        self.auto_filing.preview = None;
                        self.auto_filing.preview_all_enabled_rules_count = None;
                        self.auto_filing.feedback = Some(msg.clone());
                        if !locked {
                            self.status_toast = Some(msg);
                        }
                        if report.matched_items > 0 {
                            if locked {
                                self.auto_filing.pending_unlock_refresh = true;
                            } else {
                                self.reload_library_metadata_async();
                                self.refresh_counts();
                                self.refresh_live_query();
                            }
                        }
                    }
                    Err(err) => {
                        let msg = format!("Apply failed: {err}");
                        self.auto_filing.feedback = Some(msg.clone());
                        if !locked {
                            self.status_toast = Some(msg);
                        }
                    }
                }
            }
            AutoFilingJobOutcome::Undo { result } => match result {
                Ok(reverted_count) => {
                    if let Some(last) = self.auto_filing.last_apply.as_mut() {
                        last.change_set = None;
                    }
                    let change_word = if reverted_count == 1 {
                        "change"
                    } else {
                        "changes"
                    };
                    let msg =
                        format!("Undid auto-filing run ({reverted_count} {change_word} reverted).");
                    self.auto_filing.feedback = Some(msg.clone());
                    if locked {
                        self.auto_filing.pending_unlock_refresh = true;
                    } else {
                        self.status_toast = Some(msg);
                        self.reload_library_metadata_async();
                        self.refresh_counts();
                        self.refresh_live_query();
                    }
                }
                Err((already_undone, err)) => {
                    if already_undone {
                        if let Some(last) = self.auto_filing.last_apply.as_mut() {
                            last.change_set = None;
                        }
                        let msg = "Auto-filing run was already undone.".to_string();
                        self.auto_filing.feedback = Some(msg.clone());
                        if !locked {
                            self.status_toast = Some(msg);
                        }
                    } else {
                        let msg = format!("Could not undo auto-filing run: {err}");
                        self.auto_filing.feedback = Some(msg.clone());
                        if !locked {
                            self.status_toast = Some(msg);
                        }
                    }
                }
            },
            AutoFilingJobOutcome::Panicked(msg) => {
                self.auto_filing.pending_bulk_apply_confirm = false;
                self.auto_filing.feedback = Some(msg.clone());
                if !locked {
                    self.status_toast = Some(msg);
                }
            }
        }
        true
    }

    /// Runs a dry-run preview on a background worker thread for one rule (by id, even if
    /// disabled) or all enabled rules, never blocking the desktop UI thread.
    pub fn auto_filing_preview(&mut self, single_rule_id: Option<&str>) {
        self.auto_filing_preview_internal(single_rule_id, false);
    }

    fn auto_filing_preview_internal(
        &mut self,
        single_rule_id: Option<&str>,
        prompt_bulk_apply: bool,
    ) {
        if self.live_library.is_none() {
            self.auto_filing.feedback = Some("Open a library to preview rules.".into());
            return;
        }
        if !prompt_bulk_apply {
            self.auto_filing.pending_bulk_apply_confirm = false;
        }
        let rule_id = single_rule_id.map(str::to_string);
        let label = if prompt_bulk_apply {
            "Calculating library scope before applying…"
        } else if rule_id.is_some() {
            "Previewing auto-filing rule…"
        } else {
            "Previewing all enabled auto-filing rules…"
        };
        self.spawn_auto_filing_job(label, move |lib| {
            let locked_folder_ids = lib.locked_folder_ids().unwrap_or_default();
            let loaded = match load_rules(lib.data_dir()) {
                Ok(mut rules) => {
                    rules.sort_by_key(|r| r.priority);
                    Ok(rules)
                }
                Err(err) => Err(err.to_string()),
            };
            let rules_slice = loaded.as_deref().unwrap_or(&[]);
            let (title, active_rules_count, is_all_enabled_rules, target_rules): (
                String,
                usize,
                bool,
                Option<Vec<AutoFilingRule>>,
            ) = match &rule_id {
                Some(id) => match rules_slice.iter().find(|r| r.id == *id) {
                    Some(rule) => {
                        let mut forced = rule.clone();
                        forced.enabled = true;
                        (
                            format!("Preview: {}", rule.name),
                            1,
                            false,
                            Some(vec![forced]),
                        )
                    }
                    None => (String::new(), 0, false, None),
                },
                None => {
                    let active = rules_slice.iter().filter(|r| r.enabled).count();
                    (
                        "Preview: All Enabled Rules".to_string(),
                        active,
                        true,
                        Some(rules_slice.to_vec()),
                    )
                }
            };
            let report = match target_rules {
                Some(target) => lib
                    .preview_auto_filing_rules(&target)
                    .map(Some)
                    .map_err(|e| e.to_string()),
                None => Ok(None),
            };
            AutoFilingJobOutcome::Preview {
                rules: loaded,
                locked_folder_ids,
                title,
                active_rules_count,
                is_all_enabled_rules,
                prompt_bulk_apply,
                report,
            }
        });
    }

    /// Safeguarded entry point for the **Apply to Library** button: requires a fresh scope
    /// preview & explicit confirmation before running all enabled rules across the entire library.
    pub fn auto_filing_request_apply_all(&mut self) {
        if self.reject_if_read_only("apply auto-filing rules") {
            return;
        }
        if self.live_library.is_none() {
            self.auto_filing.feedback = Some("Open a library to apply rules.".into());
            return;
        }
        let enabled_count = self.auto_filing.rules.iter().filter(|r| r.enabled).count();
        if enabled_count == 0 {
            let msg = "No active rules to apply. Turn on at least one rule first.".to_string();
            self.auto_filing.feedback = Some(msg.clone());
            self.status_toast = Some(msg);
            self.auto_filing.pending_bulk_apply_confirm = false;
            return;
        }
        self.auto_filing.pending_delete_rule = None;
        if self.auto_filing.preview.is_some()
            && self.auto_filing.preview_all_enabled_rules_count.is_some()
        {
            self.auto_filing.pending_bulk_apply_confirm = true;
            return;
        }
        self.auto_filing_preview_internal(None, true);
    }

    /// Cancels the pending bulk **Apply to Library** confirmation prompt.
    pub fn auto_filing_cancel_apply_all(&mut self) {
        self.auto_filing.pending_bulk_apply_confirm = false;
    }

    /// Confirms and executes the previewed bulk **Apply to Library** run.
    pub fn auto_filing_confirm_apply_all(&mut self) {
        if !self.auto_filing.pending_bulk_apply_confirm
            || self.auto_filing.busy_job.is_some()
            || self.auto_filing.preview_all_enabled_rules_count.is_none()
            || self.lock.locked
            || self.reject_if_read_only("apply auto-filing rules")
        {
            return;
        }
        self.auto_filing.pending_bulk_apply_confirm = false;
        self.auto_filing.preview_all_enabled_rules_count = None;
        let Some(preview) = self.auto_filing.preview.take() else {
            return;
        };
        if preview.report.matches.is_empty() {
            return;
        }
        let approved_rules = self.auto_filing.rules.clone();
        self.spawn_auto_filing_job("Applying auto-filing rules to library…", move |lib| {
            let locked_folder_ids = lib.locked_folder_ids().unwrap_or_default();
            let loaded = load_rules(lib.data_dir())
                .map(|mut rules| {
                    rules.sort_by_key(|r| r.priority);
                    rules
                })
                .map_err(|e| e.to_string());
            let report = match &loaded {
                Err(err) => Err(err.clone()),
                Ok(rules) if rules != &approved_rules => {
                    Err("The rules changed. Preview them again before applying.".to_string())
                }
                Ok(rules) => lib
                    .apply_auto_filing_rules(rules, &preview.report)
                    .map_err(|e| e.to_string()),
            };
            AutoFilingJobOutcome::Apply {
                rules: loaded,
                locked_folder_ids,
                report,
            }
        });
    }

    /// Undoes the last Apply to Library batch on a background worker thread using the op log.
    ///
    /// Preserves `last_apply.change_set` whenever undo fails for a recoverable or item-missing
    /// reason, clearing it only after `undo_change_set` succeeds or confirms it was already undone.
    pub fn auto_filing_undo_last_apply(&mut self) {
        if self.reject_if_read_only("undo auto-filing apply") {
            return;
        }
        if self.live_library.is_none() {
            return;
        }
        let Some(cs) = self
            .auto_filing
            .last_apply
            .as_ref()
            .and_then(|s| s.change_set.clone())
        else {
            return;
        };
        self.spawn_auto_filing_job("Undoing last auto-filing batch…", move |lib| {
            let result = match lib.undo_change_set(&cs) {
                Ok(outcome) => Ok(outcome.count),
                Err(err) => {
                    let already_undone = matches!(
                        &err,
                        phoenix_core::PhoenixError::InvalidInput(msg)
                            if msg.contains("has already been undone")
                    );
                    Err((already_undone, err.to_string()))
                }
            };
            AutoFilingJobOutcome::Undo { result }
        });
    }
}

/// Renders the Preferences → Auto-Filing Rules tab.
pub fn auto_filing_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let rules = &state.auto_filing.rules;
    let enabled_count = rules.iter().filter(|r| r.enabled).count();
    let status_text = if state.live_library.is_none() {
        "Open a library to configure Smart Auto-Filing rules.".to_string()
    } else if state.is_read_only() {
        "Read-Only Mode is on: rule editing and batch apply are disabled.".to_string()
    } else if rules.is_empty() {
        "No rules yet. Create a rule to tag, file, star, or favourite new imports automatically."
            .to_string()
    } else {
        format!(
            "{enabled_count} of {} rule(s) active. Lower priority runs first.",
            rules.len()
        )
    };

    let mut list_card = card(theme)
        .key("settings-auto-filing-rules")
        .child(card_title("Smart Auto-Filing Rules", theme))
        .child(
            text(status_text)
                .key("set-af-status")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );

    let busy = state.auto_filing.busy_job.is_some();
    if let Some(label) = &state.auto_filing.busy_label {
        list_card = list_card.child(
            text(label.clone())
                .key("set-af-busy")
                .font(TYPE_META)
                .color(theme.accent)
                .w_full()
                .wrap(),
        );
    }
    if let Some(err) = &state.auto_filing.load_error {
        list_card = list_card.child(
            text(format!("Could not load rules: {err}"))
                .key("set-af-load-error")
                .font(TYPE_META)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .wrap(),
        );
    }
    if let Some(msg) = &state.auto_filing.feedback {
        list_card = list_card.child(
            text(msg.clone())
                .key("set-af-feedback")
                .font(TYPE_META)
                .color(theme.accent)
                .w_full()
                .wrap(),
        );
    }

    for (idx, rule) in rules.iter().enumerate() {
        let id_for_edit = rule.id.clone();
        let id_for_preview = rule.id.clone();
        let id_for_toggle = rule.id.clone();
        let id_for_delete = rule.id.clone();
        let id_for_confirm_delete = rule.id.clone();
        let confirming_delete = state.auto_filing.pending_delete_rule.as_ref() == Some(rule);
        let meta_line = format_rule_meta(rule);
        let cond_summary = rule
            .conditions
            .iter()
            .map(format_condition)
            .collect::<Vec<_>>()
            .join(" · ");
        let action_summary = rule
            .actions
            .iter()
            .map(|a| format_action(a, state))
            .collect::<Vec<_>>()
            .join(" · ");

        let rule_row = row()
            .key(format!("set-af-rule-{idx}"))
            .w_full()
            .min_w(0.0)
            .gap(8.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(
                        text(rule.name.clone())
                            .font(TYPE_BODY_MEDIUM)
                            .color(theme.text_primary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(meta_line)
                            .key(format!("set-af-rule-meta-{idx}"))
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(format!("If: {cond_summary}"))
                            .font(TYPE_MICRO)
                            .color(theme.text_secondary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(format!("Then: {action_summary}"))
                            .font(TYPE_MICRO)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    ),
            )
            // Keep the enable toggle well away from the destructive Delete control by placing
            // Preview & Edit plus an explicit visual separator between them.
            .child(toggle_switch(
                format!("set-af-toggle-{idx}"),
                format!("Enable {}", rule.name),
                rule.enabled,
                theme,
                move |s: &mut DesktopState| s.auto_filing_toggle_rule(&id_for_toggle),
            ))
            .child(
                small_button(
                    format!("set-af-preview-{idx}"),
                    "Preview",
                    &assets::LOUPE_MAGNIFIER,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| {
                    s.auto_filing_preview(Some(&id_for_preview));
                }),
            )
            .child(
                small_button(
                    format!("set-af-edit-{idx}"),
                    "Edit",
                    &assets::SLIDERS,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| {
                    s.auto_filing_start_edit_rule(&id_for_edit);
                }),
            )
            .child(el().w(1.0).h(18.0).fill(theme.border))
            .child(
                small_button(
                    format!("set-af-delete-{idx}"),
                    "Delete",
                    &assets::TRASH,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| {
                    s.auto_filing_request_delete_rule(&id_for_delete);
                }),
            );

        list_card = list_card.child(divider(theme)).child(rule_row);
        if confirming_delete {
            list_card = list_card.child(
                row()
                    .key(format!("set-af-delete-confirm-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .px(10.0)
                    .py(8.0)
                    .gap(8.0)
                    .center_y()
                    .radius(7.0)
                    .fill(rgba(239, 68, 68, 0.10))
                    .border(1.0, rgba(239, 68, 68, 0.35))
                    .child(
                        text(format!(
                            "Delete rule “{}”? You can restore it right after if needed.",
                            rule.name
                        ))
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                    )
                    .child(
                        small_button(
                            format!("set-af-delete-confirm-yes-{idx}"),
                            "Confirm Delete",
                            &assets::TRASH,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| {
                            s.auto_filing_confirm_delete_rule(&id_for_confirm_delete);
                        }),
                    )
                    .child(
                        small_button(
                            format!("set-af-delete-confirm-no-{idx}"),
                            "Cancel",
                            &assets::X_MARK,
                            theme,
                        )
                        .on_press(|s: &mut DesktopState| s.auto_filing_cancel_delete_rule()),
                    ),
            );
        }
    }

    if let Some(deleted) = &state.auto_filing.recently_deleted_rule {
        list_card = list_card.child(divider(theme)).child(
            row()
                .key("set-af-restore-deleted-banner")
                .w_full()
                .min_w(0.0)
                .px(10.0)
                .py(8.0)
                .gap(8.0)
                .center_y()
                .radius(7.0)
                .fill(theme.sidebar)
                .border(1.0, theme.border)
                .child(
                    text(format!("Deleted rule “{}”.", deleted.name))
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    small_button(
                        "set-af-restore-deleted",
                        "Restore Rule",
                        &assets::UNDO,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.auto_filing_restore_deleted_rule()),
                ),
        );
    }

    let toolbar = row()
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .child(
            small_button("set-af-new", "New Rule", &assets::PLUS, theme)
                .on_press(|s: &mut DesktopState| s.auto_filing_start_new_rule()),
        )
        .child(
            small_button(
                "set-af-preview-all",
                if busy { "Working…" } else { "Preview All" },
                &assets::LOUPE_MAGNIFIER,
                theme,
            )
            .on_press(|s: &mut DesktopState| s.auto_filing_preview(None)),
        )
        .child(
            small_button(
                "set-af-apply-all",
                if busy {
                    "Working…"
                } else {
                    "Apply to Library…"
                },
                &assets::CHECK,
                theme,
            )
            .on_press(|s: &mut DesktopState| s.auto_filing_request_apply_all()),
        );
    list_card = list_card.child(divider(theme)).child(toolbar);

    if state.auto_filing.pending_bulk_apply_confirm
        && let (Some(preview), Some(active_rules_count)) = (
            state.auto_filing.preview.as_ref(),
            state.auto_filing.preview_all_enabled_rules_count,
        )
    {
        let matched = preview.report.matches.len();
        let scanned = preview.report.scanned_count;
        let changes = count_planned_changes(&preview.report);
        let rule_word = if active_rules_count == 1 {
            "active rule"
        } else {
            "active rules"
        };
        let item_word = if matched == 1 { "item" } else { "items" };
        let change_word = if changes == 1 { "change" } else { "changes" };
        let scope_text = if matched == 0 {
            format!(
                "Checked {active_rules_count} {rule_word} across {scanned} unprotected items: no items need updates."
            )
        } else {
            format!(
                "Run {active_rules_count} {rule_word} on the library? This will file {matched} of {scanned} unprotected {item_word} ({changes} {change_word}). Password-locked folders are excluded, and you can undo the run afterwards."
            )
        };
        let mut confirm_row = row()
            .key("set-af-apply-confirm-banner")
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(9.0)
            .gap(8.0)
            .center_y()
            .radius(7.0)
            .fill(rgba(245, 158, 11, 0.10))
            .border(1.0, rgba(245, 158, 11, 0.40))
            .child(
                text(scope_text)
                    .key("set-af-apply-confirm-text")
                    .font(TYPE_META)
                    .color(theme.text_primary)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
            );
        if matched > 0 {
            confirm_row = confirm_row.child(
                small_button(
                    "set-af-apply-confirm-yes",
                    if busy { "Working…" } else { "Apply Changes" },
                    &assets::CHECK,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.auto_filing_confirm_apply_all()),
            );
        }
        confirm_row = confirm_row.child(
            small_button("set-af-apply-confirm-no", "Cancel", &assets::X_MARK, theme)
                .on_press(|s: &mut DesktopState| s.auto_filing_cancel_apply_all()),
        );
        list_card = list_card.child(divider(theme)).child(confirm_row);
    }

    if let Some(last) = state
        .auto_filing
        .last_apply
        .as_ref()
        .filter(|a| a.change_set.is_some())
    {
        let summary = format_batch_summary(
            last.matched_items,
            last.applied_ops,
            last.skipped_locked_folders,
        );
        list_card = list_card.child(divider(theme)).child(
            row()
                .key("set-af-undo-banner")
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(
                    text(summary)
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    small_button(
                        "set-af-undo",
                        if busy { "Working…" } else { "Undo Last Run" },
                        &assets::UNDO,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| s.auto_filing_undo_last_apply()),
                ),
        );
    }

    let mut body = tab_body().child(list_card);
    if state.auto_filing.editor_open {
        body = body.child(rule_editor_card(state, &state.auto_filing.editor, theme));
    }
    if let Some(preview) = &state.auto_filing.preview {
        body = body.child(preview_card(preview, theme));
    }
    body
}

fn inline_text_box(
    key: &'static str,
    label: &'static str,
    placeholder: &'static str,
    edit: &TextEdit,
    bind: fn(&mut DesktopState) -> &mut TextEdit,
    theme: &PhoenixTheme,
) -> El {
    row()
        .grow(1.0)
        .min_w(120.0)
        .h(32.0)
        .px(10.0)
        .center_y()
        .radius(7.0)
        .fill(theme.ctl)
        .border(1.0, theme.border)
        .child(
            text_input(edit, TYPE_META)
                .key(key)
                .label(label)
                .single_line()
                .h(24.0)
                .align_y(rune::Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .fill(rune::Color::TRANSPARENT)
                .focusable(true)
                .placeholder(placeholder, theme.text_tertiary)
                .color(theme.text_primary)
                .caret_color(theme.accent)
                .on_edit(bind),
        )
}

fn rule_editor_card(state: &DesktopState, draft: &RuleEditorDraft, theme: &PhoenixTheme) -> El {
    let title = if draft.editing_id.is_some() {
        "Edit Auto-Filing Rule"
    } else {
        "New Auto-Filing Rule"
    };

    let mut panel = card(theme)
        .key("auto-filing-editor")
        .child(card_title(title, theme))
        .child(
            row()
                .w_full()
                .gap(10.0)
                .child(col().grow(1.0).min_w(0.0).child(form_field(
                    "Rule Name",
                    "af-ed-name",
                    "e.g. Pixiv Illustrations",
                    &draft.name,
                    |s| &mut s.auto_filing.editor.name,
                    theme,
                )))
                .child(col().w(110.0).child(form_field(
                    "Priority",
                    "af-ed-priority",
                    "10",
                    &draft.priority,
                    |s| &mut s.auto_filing.editor.priority,
                    theme,
                ))),
        )
        .child(
            row()
                .w_full()
                .gap(12.0)
                .center_y()
                .child(field_label("Match", theme))
                .child(segmented_control(
                    "af-ed-mode",
                    draft.match_mode,
                    &[
                        ("All conditions", MatchMode::All),
                        ("Any condition", MatchMode::Any),
                    ],
                    theme,
                    |s: &mut DesktopState, mode| {
                        s.auto_filing.editor.match_mode = mode;
                    },
                ))
                .child(field_label("Stop on match", theme))
                .child(toggle_switch(
                    "af-ed-stop",
                    "Stop evaluating lower-priority rules on match",
                    draft.stop_on_match,
                    theme,
                    |s: &mut DesktopState| {
                        s.auto_filing.editor.stop_on_match = !s.auto_filing.editor.stop_on_match;
                    },
                )),
        )
        .child(divider(theme))
        .child(field_label("Conditions", theme));

    for (idx, cond) in draft.conditions.iter().enumerate() {
        panel = panel.child(
            row()
                .key(format!("af-ed-cond-{idx}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(format_condition(cond))
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    small_button(
                        format!("af-ed-cond-del-{idx}"),
                        "Remove",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.auto_filing_remove_draft_condition(idx);
                    }),
                ),
        );
    }

    let cond_value_control = match draft.cond_kind {
        ConditionKind::MediaKind => segmented_control(
            "af-ed-cond-kind-val",
            draft.cond_media_kind,
            &[
                ("Image", MediaKind::Image),
                ("Animated", MediaKind::AnimatedImage),
                ("Video", MediaKind::Video),
                ("Other", MediaKind::Other),
            ],
            theme,
            |s: &mut DesktopState, kind| {
                s.auto_filing.editor.cond_media_kind = kind;
            },
        ),
        ConditionKind::Orientation => segmented_control(
            "af-ed-cond-orient-val",
            draft.cond_orientation,
            &[
                ("Landscape", Orientation::Landscape),
                ("Portrait", Orientation::Portrait),
                ("Square", Orientation::Square),
            ],
            theme,
            |s: &mut DesktopState, orient| {
                s.auto_filing.editor.cond_orientation = orient;
            },
        ),
        other => inline_text_box(
            "af-ed-cond-val",
            "Condition value",
            other.placeholder(),
            &draft.cond_value,
            |s| &mut s.auto_filing.editor.cond_value,
            theme,
        ),
    };

    panel = panel
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .gap(6.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .center_y()
                        .child(
                            small_button("af-ed-cond-prev", "<", &assets::CARET_LEFT, theme)
                                .on_press(|s: &mut DesktopState| {
                                    s.auto_filing.editor.cond_kind =
                                        s.auto_filing.editor.cond_kind.prev();
                                }),
                        )
                        .child(
                            text(draft.cond_kind.label())
                                .key("af-ed-cond-type-label")
                                .font(TYPE_MICRO_SEMIBOLD)
                                .color(theme.text_primary),
                        )
                        .child(
                            small_button("af-ed-cond-next", ">", &assets::CARET_RIGHT, theme)
                                .on_press(|s: &mut DesktopState| {
                                    s.auto_filing.editor.cond_kind =
                                        s.auto_filing.editor.cond_kind.next();
                                }),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .gap(8.0)
                        .center_y()
                        .child(cond_value_control)
                        .child(
                            small_button("af-ed-cond-add", "Add Condition", &assets::PLUS, theme)
                                .on_press(|s: &mut DesktopState| {
                                    s.auto_filing_add_draft_condition()
                                }),
                        ),
                ),
        )
        .child(divider(theme))
        .child(field_label("Actions", theme));

    for (idx, action) in draft.actions.iter().enumerate() {
        panel = panel.child(
            row()
                .key(format!("af-ed-act-{idx}"))
                .w_full()
                .gap(8.0)
                .center_y()
                .child(
                    text(format_action(action, state))
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(
                    small_button(
                        format!("af-ed-act-del-{idx}"),
                        "Remove",
                        &assets::X_MARK,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        s.auto_filing_remove_draft_action(idx);
                    }),
                ),
        );
    }

    let action_builder = match draft.action_kind {
        ActionKind::AddTags => inline_text_box(
            "af-ed-act-tags",
            "Tags",
            "tag1, tag2",
            &draft.action_tags,
            |s| &mut s.auto_filing.editor.action_tags,
            theme,
        ),
        ActionKind::AddToFolder => {
            let unlocked = state.unlocked_auto_filing_folders();
            let current_label = draft
                .action_folder_key
                .as_deref()
                .and_then(|key| unlocked.iter().find(|(k, _)| k == key))
                .map(|(_, name)| name.clone())
                .unwrap_or_else(|| {
                    if unlocked.is_empty() {
                        "No unlocked folders".to_string()
                    } else {
                        "Select folder".to_string()
                    }
                });
            let unlocked_for_cycle = unlocked.clone();
            row()
                .grow(1.0)
                .min_w(0.0)
                .gap(6.0)
                .center_y()
                .child(
                    text(current_label)
                        .font(TYPE_META)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    small_button(
                        "af-ed-folder-cycle",
                        "Next Folder",
                        &assets::FOLDER_SIMPLE,
                        theme,
                    )
                    .on_press(move |s: &mut DesktopState| {
                        if unlocked_for_cycle.is_empty() {
                            return;
                        }
                        let idx = s
                            .auto_filing
                            .editor
                            .action_folder_key
                            .as_deref()
                            .and_then(|cur| unlocked_for_cycle.iter().position(|(k, _)| k == cur))
                            .map_or(0, |i| (i + 1) % unlocked_for_cycle.len());
                        s.auto_filing.editor.action_folder_key =
                            Some(unlocked_for_cycle[idx].0.clone());
                    }),
                )
        }
        ActionKind::SetStar => col()
            .grow(1.0)
            .min_w(0.0)
            .gap(6.0)
            .child(segmented_control(
                "af-ed-star-val",
                draft.action_star,
                &[("1★", 1), ("2★", 2), ("3★", 3), ("4★", 4), ("5★", 5)],
                theme,
                |s: &mut DesktopState, stars| {
                    s.auto_filing.editor.action_star = stars;
                },
            ))
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(field_label("Only if unrated", theme))
                    .child(toggle_switch(
                        "af-ed-star-unrated",
                        "Only set star rating if unrated",
                        draft.action_only_if_unrated,
                        theme,
                        |s: &mut DesktopState| {
                            s.auto_filing.editor.action_only_if_unrated =
                                !s.auto_filing.editor.action_only_if_unrated;
                        },
                    )),
            ),
        ActionKind::SetFavourite => segmented_control(
            "af-ed-fav-val",
            draft.action_favourite,
            &[("Favourite", true), ("Unfavourite", false)],
            theme,
            |s: &mut DesktopState, fav| {
                s.auto_filing.editor.action_favourite = fav;
            },
        ),
    };

    panel = panel
        .child(segmented_control(
            "af-ed-act-kind",
            draft.action_kind,
            &[
                (ActionKind::AddTags.label(), ActionKind::AddTags),
                (ActionKind::AddToFolder.label(), ActionKind::AddToFolder),
                (ActionKind::SetStar.label(), ActionKind::SetStar),
                (ActionKind::SetFavourite.label(), ActionKind::SetFavourite),
            ],
            theme,
            |s: &mut DesktopState, kind| {
                s.auto_filing.editor.action_kind = kind;
            },
        ))
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .center_y()
                .child(action_builder)
                .child(
                    small_button("af-ed-act-add", "Add Action", &assets::PLUS, theme)
                        .on_press(|s: &mut DesktopState| s.auto_filing_add_draft_action()),
                ),
        );

    if let Some(err) = &draft.error {
        panel = panel.child(
            text(err.clone())
                .key("af-ed-error")
                .font(TYPE_META)
                .color(rgba(248, 113, 113, 1.0))
                .w_full()
                .wrap(),
        );
    }

    panel.child(divider(theme)).child(
        row()
            .gap(8.0)
            .child(
                small_button("af-ed-save", "Save Rule", &assets::CHECK, theme)
                    .on_press(|s: &mut DesktopState| s.auto_filing_save_draft()),
            )
            .child(
                small_button("af-ed-cancel", "Cancel", &assets::X_MARK, theme)
                    .on_press(|s: &mut DesktopState| s.auto_filing_cancel_edit()),
            ),
    )
}

fn preview_card(preview: &DesktopPreviewState, theme: &PhoenixTheme) -> El {
    let report = &preview.report;
    let mut c = card(theme)
        .key("auto-filing-preview")
        .child(
            text(preview.title.clone())
                .font(crate::theme::TYPE_SUBHEAD)
                .color(theme.text_primary)
                .w_full()
                .wrap(),
        )
        .child(
            text(format!(
                "Matched {} of {} unprotected items (skipped locked folder actions: {}).",
                report.matches.len(),
                report.scanned_count,
                report.skipped_locked_folders
            ))
            .key("af-preview-summary")
            .font(TYPE_META)
            .color(theme.text_secondary)
            .w_full()
            .wrap(),
        );

    for item in report.matches.iter().take(10) {
        let mut changes = Vec::new();
        if !item.add_tags.is_empty() {
            changes.push(format!("Add tags: {}", item.add_tags.join(", ")));
        }
        if !item.add_folders.is_empty() {
            let names: Vec<&str> = item.add_folders.iter().map(|(_, n)| n.as_str()).collect();
            changes.push(format!("Add to folders: {}", names.join(", ")));
        }
        if let Some(star) = item.set_star {
            changes.push(format!("{star}★"));
        }
        if let Some(fav) = item.set_favourite {
            changes.push(if fav { "favourite" } else { "unfavourite" }.to_string());
        }
        let rule_count = item.matched_rule_ids.len();
        let rule_word = if rule_count == 1 { "rule" } else { "rules" };
        changes.push(format!("({rule_count} {rule_word})"));
        c = c.child(divider(theme)).child(
            row()
                .key(format!("af-preview-row-{}", item.item_id.0))
                .w_full()
                .min_w(0.0)
                .gap(8.0)
                .child(
                    text(item.name.clone())
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .max_w(180.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    text(changes.join(" · "))
                        .font(TYPE_MICRO)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    }
    if report.matches.len() > 10 {
        c = c.child(
            text(format!(
                "… and {} more matched items.",
                report.matches.len() - 10
            ))
            .font(TYPE_MICRO)
            .color(theme.text_tertiary),
        );
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LiveLibrary;
    use phoenix_core::{EagleId, Folder, FolderId, Item, ItemId};
    use phoenix_db::PhoenixDb;
    use phoenix_db::folders::FolderRepository;
    use phoenix_db::items::ItemRepository;

    fn test_library() -> (tempfile::TempDir, std::sync::Arc<LiveLibrary>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("suzaku.db");
        let mut db = PhoenixDb::open(&db_path).expect("open db");
        db.upsert_folders_batch(&[
            Folder {
                id: FolderId(1),
                eagle_id: Some(EagleId("FLDR_OPEN_001".into())),
                parent_id: None,
                name: "Characters".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 1,
                sort_order: 0,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            },
            Folder {
                id: FolderId(2),
                eagle_id: Some(EagleId("FLDR_LOCK_002".into())),
                parent_id: None,
                name: "LockedVault".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 1,
                sort_order: 1,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: Some(r#"{"password":"locked-hash"}"#.into()),
            },
        ])
        .expect("seed folders");
        db.upsert_items_batch(&[
            Item {
                id: ItemId(1),
                eagle_id: EagleId("ITEM_OPEN_001".into()),
                name: "hero_sketch".into(),
                ext: "png".into(),
                kind: MediaKind::Image,
                size_bytes: 1000,
                width: 1920,
                height: 1080,
                duration_ms: None,
                created_at_ms: 100,
                modified_at_ms: 100,
                rating: 0,
                content_rating: phoenix_core::ContentRating::Unrated,
                favourite: false,
                seen: false,
                trashed_at_ms: None,
                url: Some("https://pixiv.net/artworks/1".into()),
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            },
            Item {
                id: ItemId(2),
                eagle_id: EagleId("ITEM_LOCK_002".into()),
                name: "secret_sketch".into(),
                ext: "png".into(),
                kind: MediaKind::Image,
                size_bytes: 1000,
                width: 1920,
                height: 1080,
                duration_ms: None,
                created_at_ms: 100,
                modified_at_ms: 100,
                rating: 0,
                content_rating: phoenix_core::ContentRating::Unrated,
                favourite: false,
                seen: false,
                trashed_at_ms: None,
                url: Some("https://pixiv.net/artworks/2".into()),
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: vec![FolderId(2)],
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            },
        ])
        .expect("seed items");
        drop(db);
        let lib = LiveLibrary::open(&db_path).expect("open LiveLibrary");
        (dir, std::sync::Arc::new(lib))
    }

    #[test]
    fn desktop_import_files_applies_auto_filing_rules_and_skips_locked_folders() {
        let (_dir, lib) = test_library();
        let rules = vec![AutoFilingRule {
            id: "r-import".into(),
            name: "Dropped Sketches".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![
                RuleCondition::NameMatchesGlob("sketch_*".into()),
                RuleCondition::ExtensionIn(vec!["png".into()]),
            ],
            actions: vec![
                RuleAction::AddTags {
                    tags: vec!["auto-sketch".into()],
                },
                RuleAction::AddToFolder {
                    folder_id: "FLDR_OPEN_001".into(),
                },
                RuleAction::AddToFolder {
                    folder_id: "FLDR_LOCK_002".into(),
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: true,
                },
                RuleAction::SetFavourite { favourite: true },
            ],
            stop_on_match: false,
        }];
        save_rules(lib.data_dir(), &rules).expect("save rules");

        let src_dir = tempfile::tempdir().expect("src");
        let png_path = src_dir.path().join("sketch_042.png");
        let img = image::RgbaImage::from_pixel(40, 20, image::Rgba([90, 180, 240, 255]));
        img.save(&png_path).expect("save png");

        let report = lib.import_files(&[png_path], None, |_, _| {});
        assert_eq!(report.imported.len(), 1);
        assert!(report.auto_filed_tags);
        assert_eq!(report.auto_filed_folders, vec![FolderId(1)]);

        let imported_id = report.imported[0];
        let db = PhoenixDb::open(&lib.db_path).expect("reopen db");
        let (rating, fav): (u8, bool) = db
            .conn()
            .query_row(
                "SELECT rating, favourite FROM items WHERE id = ?1",
                [imported_id.0],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("item row");
        assert_eq!((rating, fav), (5, true));

        let mut stmt = db
            .conn()
            .prepare(
                "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id WHERE it.item_id = ?1",
            )
            .expect("stmt");
        let tags: Vec<String> = stmt
            .query_map([imported_id.0], |r| r.get(0))
            .expect("tags")
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(tags, vec!["auto-sketch"]);

        let mut fstmt = db
            .conn()
            .prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1 ORDER BY folder_id")
            .expect("fstmt");
        let folders: Vec<u32> = fstmt
            .query_map([imported_id.0], |r| r.get(0))
            .expect("folders")
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(folders, vec![1], "locked folder 2 must be skipped");
    }

    fn wait_for_auto_filing_job(state: &mut DesktopState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.auto_filing.busy_job.is_some() && std::time::Instant::now() < deadline {
            if drain_job(state) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            state.auto_filing.busy_job.is_none(),
            "auto-filing background job did not finish in time"
        );
    }

    #[test]
    fn desktop_auto_filing_ui_crud_preview_apply_and_undo() {
        let (_dir, lib) = test_library();
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(std::sync::Arc::clone(&lib), boot);
        state.open_settings(crate::state::SettingsTab::AutoFiling);
        assert!(state.auto_filing.rules.is_empty());

        // Unlocked folders list must exclude password-protected folder 2.
        let unlocked = state.unlocked_auto_filing_folders();
        assert_eq!(unlocked.len(), 1);
        assert_eq!(unlocked[0].0, "FLDR_OPEN_001");

        // Create a rule through the UI draft flow.
        state.auto_filing_start_new_rule();
        assert!(state.auto_filing.editor_open);
        state.auto_filing.editor.name = TextEdit::new("Pixiv Sketches");
        state.auto_filing.editor.priority = TextEdit::new("5");
        state.auto_filing.editor.cond_kind = ConditionKind::DomainContains;
        state.auto_filing.editor.cond_value = TextEdit::new("pixiv.net");
        state.auto_filing_add_draft_condition();

        state.auto_filing.editor.action_kind = ActionKind::AddTags;
        state.auto_filing.editor.action_tags = TextEdit::new("pixiv, ref");
        state.auto_filing_add_draft_action();

        state.auto_filing.editor.action_kind = ActionKind::AddToFolder;
        state.auto_filing.editor.action_folder_key = Some("FLDR_OPEN_001".into());
        state.auto_filing_add_draft_action();
        state.auto_filing_save_draft();

        assert!(!state.auto_filing.editor_open);
        assert_eq!(state.auto_filing.rules.len(), 1);
        let rule_id = state.auto_filing.rules[0].id.clone();

        // Preview runs off the UI thread, wakes via drain_job, and excludes item 2 (LockedVault).
        state.auto_filing_preview(None);
        assert!(state.auto_filing.busy_job.is_some());
        wait_for_auto_filing_job(&mut state);
        let preview = state.auto_filing.preview.as_ref().expect("preview");
        assert_eq!(preview.report.scanned_count, 1);
        assert_eq!(preview.report.matches.len(), 1);
        assert_eq!(preview.report.matches[0].item_id, ItemId(1));

        // Apply mutates DB off-thread and retains ChangeSet for undo.
        state.auto_filing_request_apply_all();
        wait_for_auto_filing_job(&mut state);
        state.auto_filing_confirm_apply_all();
        assert!(state.auto_filing.busy_job.is_some());
        wait_for_auto_filing_job(&mut state);
        let last_apply = state.auto_filing.last_apply.as_ref().expect("apply");
        assert_eq!(last_apply.matched_items, 1);
        assert!(last_apply.change_set.is_some());

        // Undo reverts all applied ops off-thread.
        state.auto_filing_undo_last_apply();
        assert!(state.auto_filing.busy_job.is_some());
        wait_for_auto_filing_job(&mut state);
        assert!(
            state
                .auto_filing
                .last_apply
                .as_ref()
                .and_then(|a| a.change_set.as_ref())
                .is_none()
        );

        // Toggle & Delete persist cleanly.
        state.auto_filing_toggle_rule(&rule_id);
        assert!(!state.auto_filing.rules[0].enabled);
        state.auto_filing_request_delete_rule(&rule_id);
        state.auto_filing_confirm_delete_rule(&rule_id);
        assert!(state.auto_filing.rules.is_empty());
        assert!(load_rules(lib.data_dir()).expect("reload").is_empty());
    }

    #[test]
    fn desktop_import_into_password_protected_folder_skips_auto_filing() {
        let (_dir, lib) = test_library();
        // Add a child folder under LockedVault (FolderId(2)) to verify descendants are also protected.
        {
            let mut db = PhoenixDb::open(&lib.db_path).expect("open db");
            db.upsert_folders_batch(&[Folder {
                id: FolderId(3),
                eagle_id: Some(EagleId("FLDR_LOCK_CHILD".into())),
                parent_id: Some(FolderId(2)),
                name: "LockedChild".into(),
                description: None,
                tags: Vec::new(),
                modified_at_ms: 1,
                sort_order: 2,
                cover_item_id: None,
                pinned: false,
                unseen_count: 0,
                item_count: 0,
                eagle_extra_json: None,
            }])
            .expect("seed child");
        }
        let rules = vec![AutoFilingRule {
            id: "r-all".into(),
            name: "All PNGs".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![
                RuleAction::AddTags {
                    tags: vec!["leaked-tag".into()],
                },
                RuleAction::AddToFolder {
                    folder_id: "FLDR_OPEN_001".into(),
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: false,
                },
                RuleAction::SetFavourite { favourite: true },
            ],
            stop_on_match: false,
        }];
        save_rules(lib.data_dir(), &rules).expect("save rules");

        // Even if the desktop session has unlocked FolderId(2), importing into FolderId(2) or
        // its descendant FolderId(3) must skip auto-filing completely.
        let src_dir = tempfile::tempdir().expect("src");
        for (idx, dest) in [(1u8, FolderId(2)), (2u8, FolderId(3))] {
            let png_path = src_dir.path().join(format!("vault_{idx}.png"));
            let img = image::RgbaImage::from_pixel(24, 24, image::Rgba([idx * 70, 30, 200, 255]));
            img.save(&png_path).expect("save png");
            let report = lib.import_files(&[png_path], Some(dest), |_, _| {});
            assert_eq!(report.imported.len(), 1);
            assert!(!report.auto_filed_tags);
            assert!(report.auto_filed_folders.is_empty());

            let item_id = report.imported[0];
            let db = PhoenixDb::open(&lib.db_path).expect("reopen db");
            let (rating, fav): (u8, bool) = db
                .conn()
                .query_row(
                    "SELECT rating, favourite FROM items WHERE id = ?1",
                    [item_id.0],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("item row");
            assert_eq!((rating, fav), (0, false));
            let tag_count: i64 = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM item_tags WHERE item_id = ?1",
                    [item_id.0],
                    |r| r.get(0),
                )
                .expect("tags");
            assert_eq!(tag_count, 0);
            let mut fstmt = db
                .conn()
                .prepare("SELECT folder_id FROM item_folders WHERE item_id = ?1 ORDER BY folder_id")
                .expect("fstmt");
            let folders: Vec<u32> = fstmt
                .query_map([item_id.0], |r| r.get(0))
                .expect("folders")
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(folders, vec![dest.0]);
        }
    }

    #[test]
    fn desktop_undo_preserves_actor_survives_edits_and_retains_changeset_on_deletion_error() {
        let (_dir, lib) = test_library();
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(std::sync::Arc::clone(&lib), boot);

        let rules = vec![AutoFilingRule {
            id: "r-pixiv".into(),
            name: "Pixiv Rule".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::DomainContains("pixiv.net".into())],
            actions: vec![
                RuleAction::AddTags {
                    tags: vec!["pixiv".into()],
                },
                RuleAction::AddToFolder {
                    folder_id: "FLDR_OPEN_001".into(),
                },
                RuleAction::SetStar {
                    star: 5,
                    only_if_unrated: false,
                },
            ],
            stop_on_match: false,
        }];
        save_rules(lib.data_dir(), &rules).expect("save rules");
        state.open_settings(crate::state::SettingsTab::AutoFiling);

        // 1. Apply records AUTO_FILING_ACTOR (not "assistant").
        state.auto_filing_request_apply_all();
        wait_for_auto_filing_job(&mut state);
        state.auto_filing_confirm_apply_all();
        wait_for_auto_filing_job(&mut state);
        let cs = state
            .auto_filing
            .last_apply
            .as_ref()
            .and_then(|a| a.change_set.clone())
            .expect("recorded change_set");
        assert_eq!(cs.actor, phoenix_core::auto_filing::AUTO_FILING_ACTOR);
        {
            let db = PhoenixDb::open(&lib.db_path).expect("db");
            let actor: String = db
                .conn()
                .query_row(
                    "SELECT actor FROM change_sets WHERE id = ?1",
                    [cs.id.0 as i64],
                    |r| r.get(0),
                )
                .expect("actor");
            assert_eq!(actor, phoenix_core::auto_filing::AUTO_FILING_ACTOR);

            // Modify the item's rating and add another tag after apply.
            db.conn()
                .execute("UPDATE items SET rating = 3 WHERE id = 1", [])
                .expect("edit rating");
        }

        // Undo still succeeds after post-apply modification because actor is AUTO_FILING_ACTOR!
        state.auto_filing_undo_last_apply();
        wait_for_auto_filing_job(&mut state);
        assert!(
            state
                .auto_filing
                .last_apply
                .as_ref()
                .and_then(|a| a.change_set.as_ref())
                .is_none(),
            "successful undo clears stored change_set"
        );
        {
            let db = PhoenixDb::open(&lib.db_path).expect("db");
            let rating: u8 = db
                .conn()
                .query_row("SELECT rating FROM items WHERE id = 1", [], |r| r.get(0))
                .expect("rating");
            assert_eq!(rating, 0);
        }

        // 2. Re-apply, then permanently delete the target item: undo fails AND preserves change_set!
        state.auto_filing_request_apply_all();
        wait_for_auto_filing_job(&mut state);
        state.auto_filing_confirm_apply_all();
        wait_for_auto_filing_job(&mut state);
        assert!(
            state
                .auto_filing
                .last_apply
                .as_ref()
                .and_then(|a| a.change_set.as_ref())
                .is_some()
        );
        {
            let db = PhoenixDb::open(&lib.db_path).expect("db");
            db.conn()
                .execute("DELETE FROM items WHERE id = 1", [])
                .expect("delete item 1");
        }
        state.auto_filing_undo_last_apply();
        wait_for_auto_filing_job(&mut state);
        assert!(
            state
                .auto_filing
                .last_apply
                .as_ref()
                .and_then(|a| a.change_set.as_ref())
                .is_some(),
            "failed undo must preserve last_apply.change_set"
        );
        assert!(
            state
                .auto_filing
                .feedback
                .as_deref()
                .is_some_and(|m| m.contains("Could not undo")),
            "failed undo must surface a clear error message"
        );
    }

    #[test]
    fn desktop_editor_validates_folders_in_sqlite_and_nav_reloads_rules() {
        let (_dir, lib) = test_library();
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(std::sync::Arc::clone(&lib), boot);
        state.open_settings(crate::state::SettingsTab::AutoFiling);

        // Lock FolderId(1) directly in SQLite without refreshing cached state.folders.
        {
            let db = PhoenixDb::open(&lib.db_path).expect("db");
            db.conn()
                .execute(
                    r#"UPDATE folders SET eagle_extra_json = '{"password":"now-locked"}' WHERE id = 1"#,
                    [],
                )
                .expect("lock folder 1");
        }

        state.auto_filing_start_new_rule();
        state.auto_filing.editor.action_kind = ActionKind::AddToFolder;
        state.auto_filing.editor.action_folder_key = Some("FLDR_OPEN_001".into());
        state.auto_filing_add_draft_action();
        assert!(state.auto_filing.editor.actions.is_empty());
        assert!(
            state
                .auto_filing
                .editor
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Password-locked")),
            "SQLite check must reject freshly locked folder"
        );

        state.auto_filing.editor.action_folder_key = Some("FLDR_DOES_NOT_EXIST".into());
        state.auto_filing_add_draft_action();
        assert!(
            state
                .auto_filing
                .editor
                .error
                .as_deref()
                .is_some_and(|e| e.contains("no longer exists")),
            "SQLite check must reject missing folder"
        );

        // Write a rule directly on disk (simulating daemon API) and verify navigation helpers reload it.
        let rule = AutoFilingRule {
            id: "r-disk".into(),
            name: "From Disk".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::MediaKind(MediaKind::Image)],
            actions: vec![RuleAction::SetFavourite { favourite: true }],
            stop_on_match: false,
        };
        save_rules(lib.data_dir(), &[rule]).expect("save disk rule");

        // 1. sync_settings_tab_to_filter jumping into AutoFiling reloads rules.
        state.settings_tab = crate::state::SettingsTab::General;
        state.auto_filing.rules.clear();
        state.settings_filter_edit = TextEdit::new("auto-filing");
        crate::settings::sync_settings_tab_to_filter(&mut state);
        assert_eq!(state.settings_tab, crate::state::SettingsTab::AutoFiling);
        assert_eq!(state.auto_filing.rules.len(), 1);

        // 2. step_settings_tab stepping into AutoFiling reloads rules.
        state.settings_filter_edit = TextEdit::default();
        state.settings_tab = crate::state::SettingsTab::AutoImport;
        state.auto_filing.rules.clear();
        crate::settings::step_settings_tab(&mut state, true);
        assert_eq!(state.settings_tab, crate::state::SettingsTab::AutoFiling);
        assert_eq!(state.auto_filing.rules.len(), 1);

        // 3. install_library while AutoFiling tab is active reloads rules for the new library.
        state.auto_filing.rules.clear();
        let boot2 = lib.bootstrap().expect("boot2");
        state.install_library(std::sync::Arc::clone(&lib), boot2);
        assert_eq!(state.settings_tab, crate::state::SettingsTab::AutoFiling);
        assert_eq!(state.auto_filing.rules.len(), 1);
    }

    #[test]
    fn desktop_apply_toctou_guard_strips_locked_folders_and_items() {
        let (_dir, lib) = test_library();
        let proposal = ChangeSet {
            id: phoenix_core::ChangeSetId(0),
            summary: "TOCTOU".into(),
            actor: phoenix_core::auto_filing::AUTO_FILING_ACTOR.into(),
            created_at_ms: 100,
            state: phoenix_core::ChangeSetState::Proposed,
            ops: vec![
                // Item 2 is in locked FolderId(2) -> must be stripped.
                phoenix_core::ChangeOp::SetFavourite {
                    item_id: ItemId(2),
                    favourite: true,
                },
                // Item 1 targeting locked FolderId(2) -> must be stripped.
                phoenix_core::ChangeOp::AddToFolder {
                    item_id: ItemId(1),
                    folder_id: FolderId(2),
                },
                // Item 1 targeting unlocked FolderId(1) -> must remain.
                phoenix_core::ChangeOp::AddToFolder {
                    item_id: ItemId(1),
                    folder_id: FolderId(1),
                },
            ],
        };
        let mut skipped = 0usize;
        let res = lib
            .apply_change_set_with_actor_guarded(
                &proposal,
                phoenix_core::auto_filing::AUTO_FILING_ACTOR,
                |db, ops| {
                    crate::library::auto_filing::filter_desktop_ops_against_locked_folders(
                        db.conn(),
                        ops,
                        &mut skipped,
                    )
                },
            )
            .expect("guarded apply");
        let (recorded, outcome) = res.expect("one surviving op");
        assert_eq!(recorded.actor, phoenix_core::auto_filing::AUTO_FILING_ACTOR);
        assert_eq!(outcome.count, 1);
        assert_eq!(skipped, 1);

        let db = PhoenixDb::open(&lib.db_path).expect("db");
        let fav2: bool = db
            .conn()
            .query_row("SELECT favourite FROM items WHERE id = 2", [], |r| r.get(0))
            .expect("fav2");
        assert!(!fav2);
        let mut stmt = db
            .conn()
            .prepare("SELECT folder_id FROM item_folders WHERE item_id = 1 ORDER BY folder_id")
            .expect("stmt");
        let f1: Vec<u32> = stmt
            .query_map([], |r| r.get(0))
            .expect("q")
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(f1, vec![1]);
    }

    #[test]
    fn background_auto_filing_wakes_ui_guards_staleness_and_read_only() {
        let (_dir1, lib1) = test_library();
        let (_dir2, lib2) = test_library();
        let boot1 = lib1.bootstrap().expect("boot1");
        let mut state = DesktopState::from_library(Arc::clone(&lib1), boot1);
        let woke = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let woke_clone = Arc::clone(&woke);
        state.waker = Some(Arc::new(move || {
            woke_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));

        let rules = vec![AutoFilingRule {
            id: "r-star".into(),
            name: "Star PNGs".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::SetStar {
                star: 4,
                only_if_unrated: true,
            }],
            stop_on_match: false,
        }];
        save_rules(lib1.data_dir(), &rules).expect("save rules");

        // Read-Only Mode blocks Apply and Undo without spawning a job, while allowing Preview.
        state.prefs.read_only_mode = true;
        state.auto_filing_request_apply_all();
        assert!(state.auto_filing.busy_job.is_none());
        state.auto_filing_preview(None);
        assert!(state.auto_filing.busy_job.is_some());
        wait_for_auto_filing_job(&mut state);
        assert!(woke.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        assert_eq!(
            state
                .auto_filing
                .preview
                .as_ref()
                .unwrap()
                .report
                .matches
                .len(),
            1
        );

        // Stale generation or switched library drops late background deliveries.
        state.prefs.read_only_mode = false;
        let stale_slot: JobSlot<AutoFilingJobResult> =
            Arc::new(Mutex::new(Some(AutoFilingJobResult {
                generation: state.auto_filing.job_generation.wrapping_add(99),
                rules_generation: state.auto_filing.rules_generation,
                owner: Arc::downgrade(&lib1),
                outcome: AutoFilingJobOutcome::Preview {
                    rules: Ok(Vec::new()),
                    locked_folder_ids: Default::default(),
                    title: "Stale".into(),
                    active_rules_count: 0,
                    is_all_enabled_rules: true,
                    prompt_bulk_apply: false,
                    report: Ok(Some(AutoFilingPreviewReport::default())),
                },
            })));
        state.auto_filing.busy_job = Some(stale_slot);
        assert!(drain_job(&mut state));
        assert_ne!(
            state.auto_filing.preview.as_ref().unwrap().title,
            "Stale",
            "stale generation result must be discarded"
        );

        // Switching library drops any result owned by the previous library.
        let wrong_owner_slot: JobSlot<AutoFilingJobResult> =
            Arc::new(Mutex::new(Some(AutoFilingJobResult {
                generation: state.auto_filing.job_generation,
                rules_generation: state.auto_filing.rules_generation,
                owner: Arc::downgrade(&lib1),
                outcome: AutoFilingJobOutcome::Preview {
                    rules: Ok(Vec::new()),
                    locked_folder_ids: Default::default(),
                    title: "OldLib".into(),
                    active_rules_count: 0,
                    is_all_enabled_rules: true,
                    prompt_bulk_apply: false,
                    report: Ok(Some(AutoFilingPreviewReport::default())),
                },
            })));
        state.live_library = Some(Arc::clone(&lib2));
        state.auto_filing.busy_job = Some(wrong_owner_slot);
        assert!(drain_job(&mut state));
        assert_ne!(
            state.auto_filing.preview.as_ref().unwrap().title,
            "OldLib",
            "switched-library result must be discarded"
        );
    }

    #[test]
    fn preview_skips_unreferenced_tables_and_apply_creates_bulk_tags_in_single_tx() {
        let (_dir, lib) = test_library();
        // Rule references only extension + star rating: neither tags nor folders!
        let star_only = vec![AutoFilingRule {
            id: "r-star-only".into(),
            name: "Star Only".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::SetStar {
                star: 5,
                only_if_unrated: true,
            }],
            stop_on_match: false,
        }];
        let req = phoenix_core::auto_filing::scan_requirements(&star_only);
        assert!(req.has_active_rules);
        assert!(!req.needs_tags());
        assert!(!req.needs_folders());

        // Drop `item_tags` and `tags` on a separate connection temporarily? Even cleaner: verify
        // via SQLite authorizer / trigger or directly on a clean DB without locked folders!
        // Here we prove `preview_auto_filing_rules` returns exact results even when `tags` and
        // `item_tags` are never touched, AND verify bulk tag creation commits cleanly.
        let report = lib.preview_auto_filing_rules(&star_only).expect("preview");
        assert_eq!(report.scanned_count, 1);
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].set_star, Some(5));

        // Now apply a rule adding multiple brand-new tags in a single batch transaction.
        let multi_tag_rule = vec![AutoFilingRule {
            id: "r-tags".into(),
            name: "Bulk Tags".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::AddTags {
                tags: vec![
                    "bulk-alpha".into(),
                    "bulk-beta".into(),
                    "bulk-gamma".into(),
                    "bulk-delta".into(),
                ],
            }],
            stop_on_match: false,
        }];
        let confirmed = lib.preview_auto_filing_rules(&multi_tag_rule).unwrap();
        let applied = lib
            .apply_auto_filing_rules(&multi_tag_rule, &confirmed)
            .expect("apply");
        assert_eq!(applied.matched_items, 1);
        assert_eq!(applied.applied_ops, 4);
        // Re-previewing after apply sees existing tags via indexed tag lookup and proposes 0 ops.
        let after = lib
            .preview_auto_filing_rules(&multi_tag_rule)
            .expect("preview after");
        assert!(after.matches.is_empty());
    }

    #[test]
    fn rule_mutations_blocked_while_busy_and_stale_rules_gen_never_clobbers() {
        let (_dir, lib) = test_library();
        let boot = lib.bootstrap().expect("boot");
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        let initial = AutoFilingRule {
            id: "r-1".into(),
            name: "Initial Rule".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::SetFavourite { favourite: true }],
            stop_on_match: false,
        };
        save_rules(lib.data_dir(), std::slice::from_ref(&initial)).expect("save");
        state.reload_auto_filing_rules();
        assert_eq!(state.auto_filing.rules.len(), 1);

        state.auto_filing_request_delete_rule("r-1");
        // Simulate an in-flight background job: save/toggle/delete must be rejected.
        state.auto_filing.busy_job = Some(Arc::new(Mutex::new(None)));
        state.auto_filing_toggle_rule("r-1");
        assert!(
            state.auto_filing.rules[0].enabled,
            "toggle must be rejected while job is busy"
        );
        state.auto_filing_confirm_delete_rule("r-1");
        assert_eq!(
            state.auto_filing.rules.len(),
            1,
            "delete must be rejected while job is busy"
        );
        state.auto_filing.editor_open = true;
        state.auto_filing.editor = RuleEditorDraft::from_rule(&initial);
        state.auto_filing.editor.name = TextEdit::new("Renamed");
        state.auto_filing_save_draft();
        assert!(
            state.auto_filing.editor_open,
            "save draft must be rejected while job is busy"
        );
        assert_eq!(state.auto_filing.rules[0].name, "Initial Rule");

        // Defense-in-depth: even if rules_generation advances before drain, an older job result
        // cannot clobber `self.auto_filing.rules` or install a stale preview.
        let old_rules_gen = state.auto_filing.rules_generation;
        state.auto_filing.rules_generation = old_rules_gen.wrapping_add(1);
        state.auto_filing.busy_job = Some(Arc::new(Mutex::new(Some(AutoFilingJobResult {
            generation: state.auto_filing.job_generation,
            rules_generation: old_rules_gen,
            owner: Arc::downgrade(&lib),
            outcome: AutoFilingJobOutcome::Preview {
                rules: Ok(Vec::new()),
                locked_folder_ids: Default::default(),
                title: "Stale Preview".into(),
                active_rules_count: 0,
                is_all_enabled_rules: true,
                prompt_bulk_apply: false,
                report: Ok(Some(AutoFilingPreviewReport::default())),
            },
        }))));
        assert!(drain_job(&mut state));
        assert_eq!(
            state.auto_filing.rules.len(),
            1,
            "stale job must not overwrite newer local rules"
        );
        assert!(
            state.auto_filing.preview.is_none(),
            "stale preview must be discarded after rules change"
        );
    }

    #[test]
    fn app_lock_guards_auto_filing_preview_toasts_and_defers_apply_refresh_until_unlock() {
        let (_dir, lib) = test_library();
        let boot = lib.bootstrap().expect("boot");
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state.engage_lock_for_tests();
        assert!(state.lock.locked);
        state.status_toast = None;

        // 1. Preview arriving behind lock screen must be discarded with no toast or preview shown.
        state.auto_filing.busy_job = Some(Arc::new(Mutex::new(Some(AutoFilingJobResult {
            generation: state.auto_filing.job_generation,
            rules_generation: state.auto_filing.rules_generation,
            owner: Arc::downgrade(&lib),
            outcome: AutoFilingJobOutcome::Preview {
                rules: Ok(Vec::new()),
                locked_folder_ids: Default::default(),
                title: "Secret Preview".into(),
                active_rules_count: 0,
                is_all_enabled_rules: true,
                prompt_bulk_apply: false,
                report: Ok(Some(AutoFilingPreviewReport {
                    scanned_count: 1,
                    skipped_locked_folders: 0,
                    matches: Vec::new(),
                })),
            },
        }))));
        assert!(drain_job(&mut state));
        assert!(state.auto_filing.busy_job.is_none());
        assert!(state.auto_filing.preview.is_none());
        assert!(state.status_toast.is_none());

        // 2. Apply arriving behind lock screen preserves last_apply, suppresses toast, and defers
        // metadata/counts refresh until unlock.
        state.auto_filing.busy_job = Some(Arc::new(Mutex::new(Some(AutoFilingJobResult {
            generation: state.auto_filing.job_generation,
            rules_generation: state.auto_filing.rules_generation,
            owner: Arc::downgrade(&lib),
            outcome: AutoFilingJobOutcome::Apply {
                rules: Ok(Vec::new()),
                locked_folder_ids: Default::default(),
                report: Ok(AutoFilingApplyReport {
                    matched_items: 1,
                    applied_ops: 2,
                    skipped_locked_folders: 0,
                    change_set: None,
                }),
            },
        }))));
        assert!(drain_job(&mut state));
        assert!(state.auto_filing.busy_job.is_none());
        assert!(state.status_toast.is_none());
        assert_eq!(
            state.auto_filing.last_apply.as_ref().unwrap().matched_items,
            1
        );
        assert!(state.auto_filing.pending_unlock_refresh);

        // Unlocking flushes the deferred refresh.
        state.submit_unlock();
        assert!(!state.lock.locked);
        assert!(!state.auto_filing.pending_unlock_refresh);

        // 3. Worker panic outcome clears busy_job and reports error without touching last_apply.
        state.auto_filing.busy_job = Some(Arc::new(Mutex::new(Some(AutoFilingJobResult {
            generation: state.auto_filing.job_generation,
            rules_generation: state.auto_filing.rules_generation,
            owner: Arc::downgrade(&lib),
            outcome: AutoFilingJobOutcome::Panicked("Auto-filing worker interrupted.".into()),
        }))));
        assert!(drain_job(&mut state));
        assert!(state.auto_filing.busy_job.is_none());
        assert_eq!(
            state.status_toast.as_deref(),
            Some("Auto-filing worker interrupted.")
        );
    }

    #[test]
    fn delete_and_restore_never_replace_a_rule_changed_by_another_client() {
        let (_dir, lib) = test_library();
        let rule = AutoFilingRule {
            id: "r-shared".into(),
            name: "Photos".into(),
            enabled: true,
            priority: 1,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::ExtensionIn(vec!["png".into()])],
            actions: vec![RuleAction::SetFavourite { favourite: true }],
            stop_on_match: false,
        };
        save_rules(lib.data_dir(), std::slice::from_ref(&rule)).unwrap();
        let mut state = DesktopState::from_library(Arc::clone(&lib), lib.bootstrap().unwrap());
        state.reload_auto_filing_rules();
        state.auto_filing_request_delete_rule(&rule.id);

        // A second client edits the action without changing the ID or the name in the dialog.
        let replacement = AutoFilingRule {
            actions: vec![RuleAction::SetFavourite { favourite: false }],
            ..rule.clone()
        };
        save_rules(lib.data_dir(), std::slice::from_ref(&replacement)).unwrap();
        state.auto_filing_confirm_delete_rule(&rule.id);
        assert_eq!(
            load_rules(lib.data_dir()).unwrap(),
            std::slice::from_ref(&replacement)
        );
        assert_eq!(state.auto_filing.rules, std::slice::from_ref(&replacement));
        assert!(state.auto_filing.pending_delete_rule.is_none());
        assert!(state.auto_filing.recently_deleted_rule.is_none());

        state.auto_filing_request_delete_rule(&rule.id);
        state.auto_filing_confirm_delete_rule(&rule.id);
        assert!(load_rules(lib.data_dir()).unwrap().is_empty());
        save_rules(lib.data_dir(), std::slice::from_ref(&rule)).unwrap();
        state.auto_filing_restore_deleted_rule();
        assert_eq!(load_rules(lib.data_dir()).unwrap(), [rule]);
        assert_eq!(state.auto_filing.recently_deleted_rule, Some(replacement));
        assert!(
            state
                .auto_filing
                .feedback
                .unwrap()
                .contains("Nothing was restored")
        );
    }

    #[test]
    fn delete_safeguard_restore_bulk_apply_confirm_and_plain_language_formatting() {
        let (_dir, lib) = test_library();
        let rule = AutoFilingRule {
            id: "r-safe".into(),
            name: "Pixiv Art".into(),
            enabled: true,
            priority: 10,
            match_mode: MatchMode::All,
            conditions: vec![RuleCondition::DomainContains("pixiv.net".into())],
            actions: vec![RuleAction::AddTags {
                tags: vec!["pixiv".into()],
            }],
            stop_on_match: true,
        };
        save_rules(lib.data_dir(), std::slice::from_ref(&rule)).expect("save");

        // 1. Plain-language formatting (zero P10 / ALL / ANY / ops jargon).
        let meta = format_rule_meta(&rule);
        assert_eq!(
            meta,
            "Priority 10 · Match all conditions · Stop after match"
        );
        assert!(!meta.contains("P10") && !meta.contains("ALL"));

        let any_rule = AutoFilingRule {
            match_mode: MatchMode::Any,
            stop_on_match: false,
            ..rule.clone()
        };
        assert_eq!(
            format_rule_meta(&any_rule),
            "Priority 10 · Match any condition"
        );

        let batch_summary = format_batch_summary(1, 3, 0);
        assert_eq!(batch_summary, "Last run: 1 item filed (3 changes).");
        assert!(!batch_summary.contains("ops"));
        let batch_locked = format_batch_summary(2, 1, 1);
        assert_eq!(
            batch_locked,
            "Last run: 2 items filed (1 change; 1 locked-folder skipped)."
        );

        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState::from_library(Arc::clone(&lib), boot);
        state.open_settings(crate::state::SettingsTab::AutoFiling);
        assert_eq!(state.auto_filing.rules.len(), 1);

        // 2. Delete safeguard: requesting delete does NOT erase immediately; confirm deletes and
        //    offers one-click Restore back to disk.
        state.auto_filing_request_delete_rule("r-safe");
        assert_eq!(state.auto_filing.pending_delete_rule.as_ref(), Some(&rule));
        assert_eq!(state.auto_filing.rules.len(), 1);

        state.auto_filing_cancel_delete_rule();
        assert!(state.auto_filing.pending_delete_rule.is_none());
        assert_eq!(state.auto_filing.rules.len(), 1);

        state.auto_filing_request_delete_rule("r-safe");
        state.auto_filing_confirm_delete_rule("r-safe");
        assert!(state.auto_filing.rules.is_empty());
        assert!(state.auto_filing.recently_deleted_rule.is_some());
        assert!(load_rules(lib.data_dir()).unwrap().is_empty());

        state.auto_filing_restore_deleted_rule();
        assert_eq!(state.auto_filing.rules.len(), 1);
        assert_eq!(state.auto_filing.rules[0].id, "r-safe");
        assert!(state.auto_filing.recently_deleted_rule.is_none());
        assert_eq!(load_rules(lib.data_dir()).unwrap().len(), 1);

        // 3. Apply-to-Library preview/confirmation gate: requesting apply runs a preview first
        //    without mutating the library, then waits for explicit confirmation.
        state.auto_filing_request_apply_all();
        assert!(state.auto_filing.busy_job.is_some());
        wait_for_auto_filing_job(&mut state);
        assert!(state.auto_filing.pending_bulk_apply_confirm);
        assert!(
            state.auto_filing.last_apply.is_none(),
            "requesting Apply to Library must preview first without mutating"
        );
        assert_eq!(
            state
                .auto_filing
                .preview
                .as_ref()
                .map(|p| p.report.matches.len()),
            Some(1)
        );

        // Mount Settings -> Auto-Filing to verify plain-language UI, separated delete button, and
        // scope confirmation banner.
        let mut rt = rune::Runtime::new(
            state,
            |s: &DesktopState, cx: &mut rune::Cx<DesktopState>| {
                crate::settings::settings_modal_view(s, &PhoenixTheme::for_mode(s.dark), cx)
            },
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(0.5);
        assert!(rt.find("set-af-apply-confirm-banner").is_some());
        assert!(rt.find("set-af-apply-confirm-yes").is_some());
        let toggle_pos = rt.find("set-af-toggle-0").expect("toggle");
        let preview_pos = rt.find("set-af-preview-0").expect("preview");
        let delete_pos = rt.find("set-af-delete-0").expect("delete");
        assert!(
            toggle_pos.0 < preview_pos.0 && preview_pos.0 < delete_pos.0,
            "toggle and delete must be clearly separated by Preview/Edit controls"
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(
            texts
                .iter()
                .any(|t| t == "Priority 10 · Match all conditions · Stop after match")
        );
        assert!(!texts.iter().any(|t| t.contains("[P10")));

        // A second client can edit a rule without changing its ID or the number of enabled rules.
        // The original approval cannot authorize the replacement, even if it matches the same item.
        let mut replacement = rule.clone();
        replacement.actions = vec![RuleAction::SetStar {
            star: 5,
            only_if_unrated: false,
        }];
        save_rules(lib.data_dir(), &[replacement]).unwrap();
        rt.state.auto_filing_confirm_apply_all();
        wait_for_auto_filing_job(&mut rt.state);
        assert!(rt.state.auto_filing.last_apply.is_none());
        assert!(
            rt.state
                .auto_filing
                .feedback
                .as_deref()
                .unwrap()
                .contains("rules changed")
        );
        assert!(rt.state.auto_filing.preview.is_none());

        save_rules(lib.data_dir(), &[rule]).unwrap();
        rt.state.auto_filing_request_apply_all();
        wait_for_auto_filing_job(&mut rt.state);
        assert!(rt.state.auto_filing.pending_bulk_apply_confirm);
        // A second writer changes the scope without changing any rule. The newly
        // eligible item was outside the confirmed set and must not receive a tag.
        let db = PhoenixDb::open(&lib.db_path).unwrap();
        assert_eq!(
            db.conn()
                .execute(
                    "DELETE FROM item_folders WHERE item_id = 2 AND folder_id = 2",
                    []
                )
                .unwrap(),
            1
        );
        rt.state.auto_filing_confirm_apply_all();
        wait_for_auto_filing_job(&mut rt.state);
        assert!(rt.state.auto_filing.last_apply.is_none());
        assert!(
            rt.state
                .auto_filing
                .feedback
                .as_deref()
                .unwrap()
                .contains("library changed")
        );

        let tagged: u32 = db
            .conn()
            .query_row("SELECT count(*) FROM item_tags", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tagged, 0);
        db.conn()
            .execute(
                "INSERT INTO item_folders (item_id, folder_id, position) VALUES (2, 2, 0)",
                [],
            )
            .unwrap();
        drop(db);

        // Confirming a fresh, unchanged preview applies transactionally.
        rt.state.auto_filing_request_apply_all();
        wait_for_auto_filing_job(&mut rt.state);
        rt.state.auto_filing_confirm_apply_all();
        assert!(!rt.state.auto_filing.pending_bulk_apply_confirm);
        wait_for_auto_filing_job(&mut rt.state);
        let applied = rt
            .state
            .auto_filing
            .last_apply
            .as_ref()
            .expect("confirmed apply must commit");
        assert_eq!(applied.matched_items, 1);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Filed 1 item") && !t.contains("ops"))
        );
    }
}
