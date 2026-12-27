//! Actions: reusable multi-step workflows run on the selected items.
//!
//! An action is a named, ordered list of steps (add tags, set a rating, file into a folder,
//! rename with a pattern, run a plugin action…). Running one applies every step to the current
//! selection and records ONE undoable change: the undo and redo sides of each step are the
//! desktop's own [`Edit`] values (the same history `Ctrl+Z` walks), folded into one
//! [`Edit::Many`]. (The daemon's op-log is for MCP change sets; desktop edits never go through it.)
//!
//! Small selections run inline through [`DesktopState::exec_edit`], which patches every in-memory
//! copy. Large selections (more than [`SYNC_MAX_ITEMS`]) run their database work on a worker
//! thread and refresh the views when it finishes, so a million-item selection never freezes a
//! frame. Plugin steps reuse the declarative plugin engine ([`crate::plugins`]); a plugin's own
//! `AppAction` macros can also be imported as actions ([`import_actions_json`]).
//!
//! Actions are stored per library, in its `schema_meta` table: they refer to that library's
//! folders and tags. The file format ([`ActionFile`]) is versioned and validated on import and
//! portable across libraries (folders travel as name + path, never as an id).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use phoenix_core::{FolderId, ItemId, TagId};
use rune::TextEdit;
use serde::{Deserialize, Serialize};

use crate::app_control::AppAction;
use crate::library::{ItemEditState, LiveLibrary, RenameInfo};
use crate::ops::UNDO_MAX_ITEMS;
use crate::state::{DesktopState, KeyChord, TagDisplayInfo};
use crate::undo::{Edit, UndoEntry};

/// `format` value of an exported action file.
pub const ACTION_FORMAT: &str = "suzaku-action";
/// Newest file schema this build writes and reads.
pub const ACTION_SCHEMA_VERSION: u32 = 1;
/// Most actions kept per library.
pub const MAX_ACTIONS: usize = 200;
/// Most steps one action may have.
pub const MAX_STEPS: usize = 32;
/// Longest action name.
pub const MAX_NAME_CHARS: usize = 60;
/// Longest note / URL / pattern a step stores.
pub const MAX_TEXT_CHARS: usize = 2_000;
/// Most tags one step may name.
pub const MAX_TAGS_PER_STEP: usize = 50;
/// Longest single tag.
pub const MAX_TAG_CHARS: usize = 80;
/// Largest action file accepted on import.
pub const MAX_IMPORT_BYTES: u64 = 256 * 1024;
/// Selections above this run their database work off the UI thread.
pub const SYNC_MAX_ITEMS: usize = 1_500;
/// Longest name a rename pattern may produce.
pub(crate) const MAX_ITEM_NAME_CHARS: usize = 255;

// ── Icons and colours ──────────────────────────────────────────────────────────────────────

/// Icon keys an action can wear (the editor's icon row, in this order).
pub const ACTION_ICON_KEYS: [&str; 10] = [
    "bolt", "sparkle", "tag", "folder", "star", "heart", "eye", "trash", "puzzle", "refresh",
];

/// Colours offered for an action tile (the same eight as tag groups).
pub const ACTION_COLORS: [&str; 8] = crate::dialogs::TAG_GROUP_COLORS;

/// The icon an unknown or missing key falls back to.
pub const DEFAULT_ACTION_ICON: &str = "bolt";

// ── Steps ──────────────────────────────────────────────────────────────────────────────────

/// A folder an action step refers to. The id is a fast path inside the library the action was
/// made in; the name and ancestor path let an imported action find its folder in another one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u32>,
    #[serde(default)]
    pub name: String,
    /// Ancestors, `A / B` (empty at the top level).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
}

impl FolderRef {
    /// A reference to the folder `id` of `state`.
    pub fn to_folder(state: &DesktopState, id: FolderId) -> Self {
        Self {
            id: Some(id.0),
            name: state.folder(id).map(|f| f.name.clone()).unwrap_or_default(),
            path: state.folder_ancestor_path(id),
        }
    }

    /// `Path / Name`, for display.
    pub fn display(&self) -> String {
        if self.path.is_empty() {
            self.name.clone()
        } else {
            format!("{} / {}", self.path, self.name)
        }
    }
}

/// One step of an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionStep {
    AddTags {
        tags: Vec<String>,
    },
    RemoveTags {
        tags: Vec<String>,
    },
    /// Rating 1–5.
    SetRating {
        rating: u8,
    },
    ClearRating,
    AddToFolder {
        folder: FolderRef,
    },
    /// Takes the items out of every folder they are in and files them in this one.
    MoveToFolder {
        folder: FolderRef,
    },
    RemoveFromFolder {
        folder: FolderRef,
    },
    /// An empty text clears the note.
    SetAnnotation {
        text: String,
    },
    /// An empty text clears the source URL.
    SetUrl {
        url: String,
    },
    SetFavourite {
        value: bool,
    },
    SetSeen {
        value: bool,
    },
    /// Renames every item from a pattern: `{name}`, `{ext}`, `{n}` / `{n:3}` (position in the
    /// selection, optionally zero-padded), `{date}` (creation day), `{id}`.
    Rename {
        pattern: String,
    },
    MoveToTrash,
    /// Runs an enabled plugin's declared action on the selection.
    RunPlugin {
        plugin_id: String,
        action_id: String,
    },
}

/// The kinds of step, for the editor's "Add step" chips and a step card's title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepKind {
    AddTags,
    RemoveTags,
    SetRating,
    ClearRating,
    AddToFolder,
    MoveToFolder,
    RemoveFromFolder,
    SetAnnotation,
    SetUrl,
    SetFavourite,
    SetSeen,
    Rename,
    MoveToTrash,
    RunPlugin,
}

impl StepKind {
    pub const ALL: [StepKind; 14] = [
        StepKind::AddTags,
        StepKind::RemoveTags,
        StepKind::SetRating,
        StepKind::ClearRating,
        StepKind::AddToFolder,
        StepKind::MoveToFolder,
        StepKind::RemoveFromFolder,
        StepKind::SetAnnotation,
        StepKind::SetUrl,
        StepKind::SetFavourite,
        StepKind::SetSeen,
        StepKind::Rename,
        StepKind::MoveToTrash,
        StepKind::RunPlugin,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::AddTags => "Add tags",
            Self::RemoveTags => "Remove tags",
            Self::SetRating => "Set rating",
            Self::ClearRating => "Clear rating",
            Self::AddToFolder => "Add to folder",
            Self::MoveToFolder => "Move to folder",
            Self::RemoveFromFolder => "Remove from folder",
            Self::SetAnnotation => "Set note",
            Self::SetUrl => "Set source URL",
            Self::SetFavourite => "Set favorite",
            Self::SetSeen => "Set seen",
            Self::Rename => "Rename",
            Self::MoveToTrash => "Move to Trash",
            Self::RunPlugin => "Run plugin action",
        }
    }

    /// What the step does, one line, for the editor.
    pub fn hint(self) -> &'static str {
        match self {
            Self::AddTags => "Adds each tag to every selected item. Separate tags with commas.",
            Self::RemoveTags => "Takes each tag off every selected item.",
            Self::SetRating => "Gives every selected item this rating.",
            Self::ClearRating => "Removes the rating from every selected item.",
            Self::AddToFolder => "Files the items in this folder; their other folders stay.",
            Self::MoveToFolder => "Takes the items out of all their folders and files them here.",
            Self::RemoveFromFolder => "Takes the items out of this folder.",
            Self::SetAnnotation => "Replaces the note. Leave it empty to clear the note.",
            Self::SetUrl => "Replaces the source URL. Leave it empty to clear it.",
            Self::SetFavourite => "Marks the items as favorites, or removes the mark.",
            Self::SetSeen => "Marks the items as seen or unseen.",
            Self::Rename => "Names each item from a pattern: {name} {ext} {n} {n:3} {date} {id}.",
            Self::MoveToTrash => "Moves the items to the Trash. You can restore them.",
            Self::RunPlugin => {
                "Runs a built-in action of an enabled plugin on the same items (WASM and command plugins run in the background, so they cannot be steps)."
            }
        }
    }
}

impl ActionStep {
    pub fn kind(&self) -> StepKind {
        match self {
            Self::AddTags { .. } => StepKind::AddTags,
            Self::RemoveTags { .. } => StepKind::RemoveTags,
            Self::SetRating { .. } => StepKind::SetRating,
            Self::ClearRating => StepKind::ClearRating,
            Self::AddToFolder { .. } => StepKind::AddToFolder,
            Self::MoveToFolder { .. } => StepKind::MoveToFolder,
            Self::RemoveFromFolder { .. } => StepKind::RemoveFromFolder,
            Self::SetAnnotation { .. } => StepKind::SetAnnotation,
            Self::SetUrl { .. } => StepKind::SetUrl,
            Self::SetFavourite { .. } => StepKind::SetFavourite,
            Self::SetSeen { .. } => StepKind::SetSeen,
            Self::Rename { .. } => StepKind::Rename,
            Self::MoveToTrash => StepKind::MoveToTrash,
            Self::RunPlugin { .. } => StepKind::RunPlugin,
        }
    }

    /// A short human summary of the step (`Add tags: cat, dog`).
    pub fn summary(&self) -> String {
        match self {
            Self::AddTags { tags } => format!("Add tags: {}", tags.join(", ")),
            Self::RemoveTags { tags } => format!("Remove tags: {}", tags.join(", ")),
            Self::SetRating { rating } => format!("Rating {rating}"),
            Self::ClearRating => "Clear rating".to_string(),
            Self::AddToFolder { folder } => format!("Add to {}", folder.name),
            Self::MoveToFolder { folder } => format!("Move to {}", folder.name),
            Self::RemoveFromFolder { folder } => format!("Remove from {}", folder.name),
            Self::SetAnnotation { text } if text.is_empty() => "Clear note".to_string(),
            Self::SetAnnotation { .. } => "Set note".to_string(),
            Self::SetUrl { url } if url.is_empty() => "Clear source URL".to_string(),
            Self::SetUrl { .. } => "Set source URL".to_string(),
            Self::SetFavourite { value: true } => "Mark favorite".to_string(),
            Self::SetFavourite { value: false } => "Unmark favorite".to_string(),
            Self::SetSeen { value: true } => "Mark seen".to_string(),
            Self::SetSeen { value: false } => "Mark unseen".to_string(),
            Self::Rename { pattern } => format!("Rename: {pattern}"),
            Self::MoveToTrash => "Move to Trash".to_string(),
            Self::RunPlugin {
                plugin_id,
                action_id,
            } => {
                format!("Plugin {plugin_id} · {action_id}")
            }
        }
    }

    /// Whether the step is well formed. The message names the problem for the editor.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::AddTags { tags } | Self::RemoveTags { tags } => {
                let named: Vec<&String> = tags.iter().filter(|t| !t.trim().is_empty()).collect();
                if named.is_empty() {
                    return Err("Name at least one tag".to_string());
                }
                if tags.len() > MAX_TAGS_PER_STEP {
                    return Err(format!("At most {MAX_TAGS_PER_STEP} tags per step"));
                }
                if tags.iter().any(|t| t.chars().count() > MAX_TAG_CHARS) {
                    return Err(format!("A tag may have at most {MAX_TAG_CHARS} characters"));
                }
            }
            Self::SetRating { rating } => {
                if !(1..=5).contains(rating) {
                    return Err("A rating is 1 to 5 stars".to_string());
                }
            }
            Self::AddToFolder { folder }
            | Self::MoveToFolder { folder }
            | Self::RemoveFromFolder { folder } => {
                if folder.name.trim().is_empty() {
                    return Err("Choose a folder".to_string());
                }
            }
            Self::SetAnnotation { text } => check_len(text, "The note")?,
            Self::SetUrl { url } => check_len(url, "The URL")?,
            Self::Rename { pattern } => {
                if pattern.trim().is_empty() {
                    return Err("Enter a rename pattern".to_string());
                }
                check_len(pattern, "The pattern")?;
            }
            Self::RunPlugin {
                plugin_id,
                action_id,
            } => {
                if !crate::plugins::is_valid_plugin_id(plugin_id) {
                    return Err("Choose a plugin action".to_string());
                }
                if action_id.len() > 80 || action_id.chars().any(char::is_control) {
                    return Err("The plugin action id is not valid".to_string());
                }
            }
            Self::ClearRating
            | Self::SetFavourite { .. }
            | Self::SetSeen { .. }
            | Self::MoveToTrash => {}
        }
        Ok(())
    }
}

fn check_len(text: &str, what: &str) -> Result<(), String> {
    if text.chars().count() > MAX_TEXT_CHARS {
        Err(format!(
            "{what} may have at most {MAX_TEXT_CHARS} characters"
        ))
    } else {
        Ok(())
    }
}

// ── Actions ────────────────────────────────────────────────────────────────────────────────

/// A saved action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDef {
    pub id: String,
    pub name: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    /// `#RRGGBB`, or none for the neutral tile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub steps: Vec<ActionStep>,
    /// Optional keyboard shortcut that runs the action on the selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<KeyChord>,
}

fn default_icon() -> String {
    DEFAULT_ACTION_ICON.to_string()
}

impl ActionDef {
    pub fn new(name: impl Into<String>, steps: Vec<ActionStep>) -> Self {
        Self {
            id: String::new(),
            name: name.into(),
            icon: default_icon(),
            color: None,
            steps,
            shortcut: None,
        }
    }

    /// Whether the action is well formed (name, step count, every step, colour, icon).
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Give the action a name".to_string());
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(format!(
                "The name may have at most {MAX_NAME_CHARS} characters"
            ));
        }
        if self.steps.is_empty() {
            return Err("Add at least one step".to_string());
        }
        if self.steps.len() > MAX_STEPS {
            return Err(format!("An action may have at most {MAX_STEPS} steps"));
        }
        if let Some(color) = &self.color
            && crate::theme::parse_hex_rgb(color).is_none()
        {
            return Err("The colour must be #RRGGBB".to_string());
        }
        for (index, step) in self.steps.iter().enumerate() {
            step.validate()
                .map_err(|e| format!("Step {}: {e}", index + 1))?;
        }
        Ok(())
    }

    /// `Add tags · Rating 5 · Move to Archive`, for the list.
    pub fn summary(&self) -> String {
        self.steps
            .iter()
            .map(ActionStep::summary)
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

// ── Files ──────────────────────────────────────────────────────────────────────────────────

/// The exported file: a versioned envelope around one action. Shortcuts and ids stay local.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionFile {
    pub format: String,
    pub version: u32,
    pub name: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default)]
    pub color: Option<String>,
    pub steps: Vec<ActionStep>,
}

/// The JSON text of `def`'s export file. Folder ids are dropped: a folder travels by name and
/// path, so the file means the same thing in another library.
pub fn export_action_json(def: &ActionDef) -> String {
    let steps = def
        .steps
        .iter()
        .cloned()
        .map(|step| match step {
            ActionStep::AddToFolder { folder } => ActionStep::AddToFolder {
                folder: portable(folder),
            },
            ActionStep::MoveToFolder { folder } => ActionStep::MoveToFolder {
                folder: portable(folder),
            },
            ActionStep::RemoveFromFolder { folder } => ActionStep::RemoveFromFolder {
                folder: portable(folder),
            },
            other => other,
        })
        .collect();
    let file = ActionFile {
        format: ACTION_FORMAT.to_string(),
        version: ACTION_SCHEMA_VERSION,
        name: def.name.trim().to_string(),
        icon: def.icon.clone(),
        color: def.color.clone(),
        steps,
    };
    serde_json::to_string_pretty(&file).unwrap_or_default()
}

fn portable(mut folder: FolderRef) -> FolderRef {
    folder.id = None;
    folder
}

/// Reads an action file (or a plugin manifest with declarative macros) into new, validated
/// actions with empty ids. Errors say what is wrong with the file.
pub fn import_actions_json(raw: &str) -> Result<Vec<ActionDef>, String> {
    if raw.len() as u64 > MAX_IMPORT_BYTES {
        return Err("The file is too large to be an action".to_string());
    }
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Not a valid JSON file: {e}"))?;
    let Some(object) = value.as_object() else {
        return Err("The file is not an action".to_string());
    };
    match object.get("format").and_then(|v| v.as_str()) {
        Some(ACTION_FORMAT) => {
            let version = object.get("version").and_then(serde_json::Value::as_u64);
            match version {
                Some(v) if v >= 1 && v <= u64::from(ACTION_SCHEMA_VERSION) => {}
                Some(v) if v > u64::from(ACTION_SCHEMA_VERSION) => {
                    return Err(format!(
                        "This action was made by a newer Suzaku (file version {v}); update to import it"
                    ));
                }
                _ => return Err("The action file has no valid version".to_string()),
            }
            let file: ActionFile = serde_json::from_value(value)
                .map_err(|e| format!("The action file is damaged: {e}"))?;
            let mut def = ActionDef::new(file.name, file.steps);
            if ACTION_ICON_KEYS.contains(&file.icon.as_str()) {
                def.icon = file.icon;
            }
            def.color = file.color.map(|c| c.to_ascii_uppercase());
            def.validate()?;
            Ok(vec![def])
        }
        Some(other) => Err(format!("This is a “{other}” file, not an action")),
        None if object.contains_key("actions") && object.contains_key("id") => {
            import_plugin_macros(&value)
        }
        None => Err("This file is not a Suzaku action".to_string()),
    }
}

/// The declarative macros of a plugin manifest, as actions (plugin `AppAction`s are the same
/// primitives the steps are made of, so the overlap is converted instead of re-implemented).
fn import_plugin_macros(manifest: &serde_json::Value) -> Result<Vec<ActionDef>, String> {
    let parsed: crate::plugins::PluginManifest = serde_json::from_value(manifest.clone())
        .map_err(|e| format!("The plugin manifest is damaged: {e}"))?;
    let mut out = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for act in &parsed.actions {
        let mut list: Vec<AppAction> = act.actions.clone();
        if let Some(single) = &act.action {
            list.insert(0, single.clone());
        }
        if list.is_empty() {
            continue;
        }
        let steps = match convert_app_actions(&list) {
            Ok(steps) => steps,
            Err(reason) => {
                skipped.push(format!("“{}”: {reason}", act.label));
                continue;
            }
        };
        let mut def = ActionDef::new(act.label.clone(), steps);
        if def.validate().is_ok() {
            def.name = def.name.trim().to_string();
            out.push(def);
        }
    }
    if out.is_empty() {
        Err(if skipped.is_empty() {
            "No batch macro of this plugin can be imported as an action".to_string()
        } else {
            format!(
                "No macro of this plugin can be imported: {}",
                skipped.join("; ")
            )
        })
    } else {
        Ok(out)
    }
}

/// Converts plugin `AppAction`s into steps, or says why a macro cannot become an action.
fn convert_app_actions(actions: &[AppAction]) -> Result<Vec<ActionStep>, String> {
    let mut steps = Vec::new();
    for action in actions {
        let AppAction::MutateItems {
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
            item_ids,
            restore,
        } = action
        else {
            return Err("it does more than edit items".to_string());
        };
        // An action's steps always apply to every run item. A plugin macro that names its
        // items, restores from the Trash, or sets a name / note / URL (which the plugin applies
        // to the FIRST item only) would mean something else as steps, so it is refused.
        if item_ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
            return Err("it names fixed items, an action runs on the selection".to_string());
        }
        if *restore == Some(true) {
            return Err("it restores items from the Trash".to_string());
        }
        if rename.is_some() || annotation.is_some() || url.is_some() {
            return Err(
                "its name / note / URL change applies to the first item only, an action step applies to every item"
                    .to_string(),
            );
        }
        if let Some(r) = rating {
            steps.push(if *r == 0 {
                ActionStep::ClearRating
            } else {
                ActionStep::SetRating {
                    rating: (*r).min(5),
                }
            });
        }
        if let Some(v) = favourite {
            steps.push(ActionStep::SetFavourite { value: *v });
        }
        if let Some(v) = seen {
            steps.push(ActionStep::SetSeen { value: *v });
        }
        if !add_tags.is_empty() {
            steps.push(ActionStep::AddTags {
                tags: add_tags.clone(),
            });
        }
        if !remove_tags.is_empty() {
            steps.push(ActionStep::RemoveTags {
                tags: remove_tags.clone(),
            });
        }
        if let Some(folder) = add_folder {
            steps.push(ActionStep::AddToFolder {
                folder: FolderRef {
                    id: None,
                    name: folder.clone(),
                    path: String::new(),
                },
            });
        }
        if *trash == Some(true) {
            steps.push(ActionStep::MoveToTrash);
        }
    }
    if steps.is_empty() {
        Err("it changes nothing".to_string())
    } else {
        Ok(steps)
    }
}

/// The plugins the Run Plugin steps of `defs` name (so an import says what it will run).
fn plugins_named(defs: &[ActionDef]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for def in defs {
        for step in &def.steps {
            if let ActionStep::RunPlugin { plugin_id, .. } = step {
                let name = crate::plugins::discover_plugins()
                    .iter()
                    .find(|p| &p.id == plugin_id)
                    .map_or_else(
                        || format!("`{plugin_id}` (not installed)"),
                        |p| format!("“{}”", p.name),
                    );
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

// ── Templates ──────────────────────────────────────────────────────────────────────────────

/// A built-in starting point for "Create from Template".
#[derive(Debug, Clone, Copy)]
pub struct ActionTemplate {
    pub name: &'static str,
    pub blurb: &'static str,
    pub icon: &'static str,
    build: fn() -> Vec<ActionStep>,
}

impl ActionTemplate {
    pub fn steps(&self) -> Vec<ActionStep> {
        (self.build)()
    }

    /// The template as an unsaved action.
    pub fn into_action(self) -> ActionDef {
        let mut def = ActionDef::new(self.name, self.steps());
        def.icon = self.icon.to_string();
        def
    }
}

fn tags(list: &[&str]) -> Vec<String> {
    list.iter().map(|t| (*t).to_string()).collect()
}

/// The built-in templates.
pub const TEMPLATES: &[ActionTemplate] = &[
    ActionTemplate {
        name: "Favorite & five stars",
        blurb: "Mark the best shots: favorite plus a 5-star rating.",
        icon: "star",
        build: || {
            vec![
                ActionStep::SetFavourite { value: true },
                ActionStep::SetRating { rating: 5 },
            ]
        },
    },
    ActionTemplate {
        name: "Mark as reviewed",
        blurb: "Tag as reviewed and mark seen, in one go.",
        icon: "eye",
        build: || {
            vec![
                ActionStep::AddTags {
                    tags: tags(&["reviewed"]),
                },
                ActionStep::SetSeen { value: true },
            ]
        },
    },
    ActionTemplate {
        name: "Needs editing",
        blurb: "Tag for retouching and take the rating back to unrated.",
        icon: "sparkle",
        build: || {
            vec![
                ActionStep::AddTags {
                    tags: tags(&["to-edit"]),
                },
                ActionStep::ClearRating,
            ]
        },
    },
    ActionTemplate {
        name: "File into a folder",
        blurb: "Move the selection into one folder (you pick it) and mark it seen.",
        icon: "folder",
        build: || {
            vec![
                ActionStep::MoveToFolder {
                    folder: FolderRef::default(),
                },
                ActionStep::SetSeen { value: true },
            ]
        },
    },
    ActionTemplate {
        name: "Sequential names",
        blurb: "Rename the selection 001, 002, 003… keeping each old name.",
        icon: "refresh",
        build: || {
            vec![ActionStep::Rename {
                pattern: "{n:3} {name}".to_string(),
            }]
        },
    },
    ActionTemplate {
        name: "Reject",
        blurb: "Tag as rejected, drop the rating and move to the Trash.",
        icon: "trash",
        build: || {
            vec![
                ActionStep::AddTags {
                    tags: tags(&["rejected"]),
                },
                ActionStep::ClearRating,
                ActionStep::MoveToTrash,
            ]
        },
    },
    ActionTemplate {
        name: "Reset notes & source",
        blurb: "Clear the note and the source URL of the selection.",
        icon: "bolt",
        build: || {
            vec![
                ActionStep::SetAnnotation {
                    text: String::new(),
                },
                ActionStep::SetUrl { url: String::new() },
            ]
        },
    },
];

// ── Rename patterns ────────────────────────────────────────────────────────────────────────

/// Expands a rename pattern for one item. `index` counts from 1 in selection order.
pub fn expand_rename_pattern(
    pattern: &str,
    name: &str,
    ext: &str,
    index: usize,
    created_at_ms: i64,
    id: u32,
) -> String {
    let mut out = String::with_capacity(pattern.len() + name.len());
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let Some(close) = tail.find('}') else {
            out.push_str(tail);
            rest = "";
            break;
        };
        let token = &tail[1..close];
        match expand_token(token, name, ext, index, created_at_ms, id) {
            Some(text) => out.push_str(&text),
            None => out.push_str(&tail[..=close]),
        }
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    let cleaned: String = out
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    cleaned.trim().chars().take(MAX_ITEM_NAME_CHARS).collect()
}

fn expand_token(
    token: &str,
    name: &str,
    ext: &str,
    index: usize,
    created_at_ms: i64,
    id: u32,
) -> Option<String> {
    match token {
        "name" => Some(name.to_string()),
        "ext" => Some(ext.to_string()),
        "n" => Some(index.to_string()),
        "id" => Some(id.to_string()),
        "date" => Some(local_date_from_ms(created_at_ms)),
        _ => {
            let width: usize = token.strip_prefix("n:")?.parse().ok()?;
            (width <= 9).then(|| format!("{index:0width$}"))
        }
    }
}

/// `YYYY-MM-DD` of a Unix time in milliseconds, in the local time zone (a photo taken at 08:00
/// in Tokyo is dated that day, not the previous UTC day).
pub fn local_date_from_ms(ms: i64) -> String {
    date_from_ms(ms + crate::filters::local_offset_ms(ms))
}

/// `YYYY-MM-DD` (UTC) of a Unix time in milliseconds.
pub fn date_from_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

// ── Resolved steps and planning ────────────────────────────────────────────────────────────

/// A step with its folders and tags resolved against the open library, ready to plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    AddTags(Vec<String>),
    RemoveTags(Vec<TagId>),
    SetRating(u8),
    SetFavourite(bool),
    SetSeen(bool),
    AddToFolder(FolderId),
    MoveToFolder(FolderId),
    RemoveFromFolder(FolderId),
    SetAnnotation(Option<String>),
    SetUrl(Option<String>),
    Rename(String),
    Trash,
    Plugin {
        plugin_id: String,
        action_id: String,
    },
}

/// Finds the folder a reference means: by id when the name still matches, else by name (and
/// path, when several folders share the name).
pub fn resolve_folder(state: &DesktopState, reference: &FolderRef) -> Result<FolderId, String> {
    let wanted = reference.name.trim();
    if let Some(id) = reference.id.map(FolderId)
        && let Some(folder) = state.folder(id)
        && (wanted.is_empty() || folder.name.eq_ignore_ascii_case(wanted))
    {
        return Ok(id);
    }
    if wanted.is_empty() {
        return Err("no folder is chosen".to_string());
    }
    let named: Vec<FolderId> = state
        .folders
        .iter()
        .filter(|f| f.name.eq_ignore_ascii_case(wanted))
        .map(|f| f.id)
        .collect();
    match named.as_slice() {
        [] => Err(format!("the folder “{wanted}” does not exist")),
        [only] => Ok(*only),
        many => {
            let by_path: Vec<FolderId> = many
                .iter()
                .copied()
                .filter(|id| state.folder_ancestor_path(*id) == reference.path)
                .collect();
            match by_path.as_slice() {
                [only] => Ok(*only),
                _ => Err(format!(
                    "several folders are called “{wanted}”; pick it again in the editor"
                )),
            }
        }
    }
}

/// Resolves every step. The error names the first step that cannot run.
pub fn resolve_steps(state: &DesktopState, steps: &[ActionStep]) -> Result<Vec<Resolved>, String> {
    let mut out = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let n = index + 1;
        step.validate().map_err(|e| format!("Step {n}: {e}"))?;
        let folder = |r: &FolderRef| resolve_folder(state, r).map_err(|e| format!("Step {n}: {e}"));
        out.push(match step {
            ActionStep::AddTags { tags } => Resolved::AddTags(clean_tags(tags)),
            ActionStep::RemoveTags { tags } => Resolved::RemoveTags(
                clean_tags(tags)
                    .iter()
                    .filter_map(|name| state.tag_id_by_name(name))
                    .collect(),
            ),
            ActionStep::SetRating { rating } => Resolved::SetRating((*rating).min(5)),
            ActionStep::ClearRating => Resolved::SetRating(0),
            ActionStep::AddToFolder { folder: f } => Resolved::AddToFolder(folder(f)?),
            ActionStep::MoveToFolder { folder: f } => Resolved::MoveToFolder(folder(f)?),
            ActionStep::RemoveFromFolder { folder: f } => Resolved::RemoveFromFolder(folder(f)?),
            ActionStep::SetAnnotation { text } => {
                Resolved::SetAnnotation((!text.is_empty()).then(|| text.clone()))
            }
            ActionStep::SetUrl { url } => {
                Resolved::SetUrl((!url.trim().is_empty()).then(|| url.trim().to_string()))
            }
            ActionStep::SetFavourite { value } => Resolved::SetFavourite(*value),
            ActionStep::SetSeen { value } => Resolved::SetSeen(*value),
            ActionStep::Rename { pattern } => Resolved::Rename(pattern.clone()),
            ActionStep::MoveToTrash => Resolved::Trash,
            ActionStep::RunPlugin {
                plugin_id,
                action_id,
            } => {
                crate::plugins::plugin_action_runs_inline(plugin_id, action_id)
                    .map_err(|e| format!("Step {n}: {e}"))?;
                Resolved::Plugin {
                    plugin_id: plugin_id.clone(),
                    action_id: action_id.clone(),
                }
            }
        });
    }
    Ok(out)
}

/// Tags trimmed, empty ones dropped, duplicates (ignoring case) removed, order kept.
pub fn clean_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    tags.iter()
        .map(|t| t.trim().trim_start_matches('#').trim().to_string())
        .filter(|t| !t.is_empty() && seen.insert(t.to_lowercase()))
        .collect()
}

/// Splits `cat, dog; fox` into tags.
pub fn parse_tag_list(raw: &str) -> Vec<String> {
    let split: Vec<String> = raw.split([',', ';', '\n']).map(str::to_string).collect();
    clean_tags(&split)
}

/// What planning needs to know about the items, read fresh before every step.
enum Probe<'a> {
    /// Straight from the database (any thread).
    Library(&'a LiveLibrary),
    /// Resident rows, for runs without a database (the demo and headless runs).
    Memory {
        states: HashMap<ItemId, ItemEditState>,
        info: HashMap<ItemId, RenameInfo>,
        folders: Vec<(ItemId, FolderId)>,
    },
}

impl Probe<'_> {
    fn for_state(state: &DesktopState, ids: &[ItemId]) -> Probe<'static> {
        let mut info = HashMap::new();
        let mut folders = Vec::new();
        for id in ids {
            if let Some(row) = state.store.get_by_id(*id) {
                info.insert(
                    *id,
                    RenameInfo {
                        name: row.name.clone(),
                        ext: row.ext.clone(),
                        created_at_ms: row.created_at_ms,
                    },
                );
                folders.extend(row.folders.iter().map(|f| (*id, *f)));
            }
        }
        Probe::Memory {
            states: state.edit_states(ids),
            info,
            folders,
        }
    }

    fn states(&self, ids: &[ItemId]) -> HashMap<ItemId, ItemEditState> {
        match self {
            Probe::Library(lib) => lib.item_edit_states(ids),
            Probe::Memory { states, .. } => states.clone(),
        }
    }

    fn rename_info(&self, ids: &[ItemId]) -> HashMap<ItemId, RenameInfo> {
        match self {
            Probe::Library(lib) => lib.item_rename_info(ids),
            Probe::Memory { info, .. } => info.clone(),
        }
    }

    fn tagged(&self, ids: &[ItemId], tag: TagId) -> HashSet<ItemId> {
        match self {
            Probe::Library(lib) => lib.items_with_tag(ids, tag),
            Probe::Memory { .. } => HashSet::new(),
        }
    }

    fn in_folder(&self, ids: &[ItemId], folder: FolderId) -> HashSet<ItemId> {
        match self {
            Probe::Library(lib) => lib.items_in_folder(ids, folder),
            Probe::Memory { folders, .. } => folders
                .iter()
                .filter(|(_, f)| *f == folder)
                .map(|(id, _)| *id)
                .collect(),
        }
    }

    fn memberships(&self, ids: &[ItemId]) -> Vec<(ItemId, FolderId)> {
        match self {
            Probe::Library(lib) => lib.folder_memberships(ids),
            Probe::Memory { folders, .. } => folders.clone(),
        }
    }
}

/// The atomic edits of one step: `(undo, redo)` pairs, in execution order.
type StepPlan = Vec<(Edit, Edit)>;

/// Plans one data step against the current database state. `undoable` is `false` for huge
/// selections, where reading every previous value would cost more than the edit: the undo side
/// is then a placeholder that is never recorded.
fn plan_step(
    probe: &Probe<'_>,
    ensure_tag: &mut dyn FnMut(&str) -> Option<TagId>,
    step: &Resolved,
    ids: &[ItemId],
    undoable: bool,
) -> Result<StepPlan, String> {
    let nothing = || Edit::Many(Vec::new());
    let mut plan: StepPlan = Vec::new();
    match step {
        Resolved::AddTags(names) => {
            for name in names {
                let tag =
                    ensure_tag(name).ok_or_else(|| format!("Could not create the tag “{name}”"))?;
                let missing: Vec<ItemId> = if undoable {
                    let had = probe.tagged(ids, tag);
                    ids.iter().copied().filter(|id| !had.contains(id)).collect()
                } else {
                    ids.to_vec()
                };
                if !missing.is_empty() {
                    plan.push((
                        if undoable {
                            Edit::RemoveTag {
                                ids: missing.clone(),
                                tag,
                            }
                        } else {
                            nothing()
                        },
                        Edit::AddTag { ids: missing, tag },
                    ));
                }
            }
        }
        Resolved::RemoveTags(tag_ids) => {
            for tag in tag_ids {
                let had: Vec<ItemId> = if undoable {
                    let had = probe.tagged(ids, *tag);
                    ids.iter().copied().filter(|id| had.contains(id)).collect()
                } else {
                    ids.to_vec()
                };
                if !had.is_empty() {
                    plan.push((
                        if undoable {
                            Edit::AddTag {
                                ids: had.clone(),
                                tag: *tag,
                            }
                        } else {
                            nothing()
                        },
                        Edit::RemoveTag {
                            ids: had,
                            tag: *tag,
                        },
                    ));
                }
            }
        }
        Resolved::SetRating(rating) => {
            flag_plan(
                &mut plan,
                probe,
                ids,
                undoable,
                |s| s.rating != *rating,
                |changed, old| {
                    (
                        Edit::Rating(old.iter().map(|s| (s.id, s.rating)).collect()),
                        Edit::Rating(changed.iter().map(|id| (*id, *rating)).collect()),
                    )
                },
            );
        }
        Resolved::SetFavourite(value) => {
            flag_plan(
                &mut plan,
                probe,
                ids,
                undoable,
                |s| s.favourite != *value,
                |changed, old| {
                    (
                        Edit::Favourite(old.iter().map(|s| (s.id, s.favourite)).collect()),
                        Edit::Favourite(changed.iter().map(|id| (*id, *value)).collect()),
                    )
                },
            );
        }
        Resolved::SetSeen(value) => {
            flag_plan(
                &mut plan,
                probe,
                ids,
                undoable,
                |s| s.seen != *value,
                |changed, old| {
                    (
                        Edit::Seen(old.iter().map(|s| (s.id, s.seen)).collect()),
                        Edit::Seen(changed.iter().map(|id| (*id, *value)).collect()),
                    )
                },
            );
        }
        Resolved::AddToFolder(folder) => {
            let to_add: Vec<ItemId> = if undoable {
                let present = probe.in_folder(ids, *folder);
                ids.iter()
                    .copied()
                    .filter(|id| !present.contains(id))
                    .collect()
            } else {
                ids.to_vec()
            };
            if !to_add.is_empty() {
                plan.push((
                    Edit::RemoveFromFolder {
                        ids: to_add.clone(),
                        folder: *folder,
                    },
                    Edit::AddToFolder {
                        ids: to_add,
                        folder: *folder,
                    },
                ));
            }
        }
        Resolved::RemoveFromFolder(folder) => {
            let present: Vec<ItemId> = {
                let present = probe.in_folder(ids, *folder);
                ids.iter()
                    .copied()
                    .filter(|id| present.contains(id))
                    .collect()
            };
            if !present.is_empty() {
                plan.push((
                    Edit::AddToFolder {
                        ids: present.clone(),
                        folder: *folder,
                    },
                    Edit::RemoveFromFolder {
                        ids: present,
                        folder: *folder,
                    },
                ));
            }
        }
        Resolved::MoveToFolder(target) => {
            let memberships = probe.memberships(ids);
            let in_target: HashSet<ItemId> = memberships
                .iter()
                .filter(|(_, f)| f == target)
                .map(|(id, _)| *id)
                .collect();
            let mut by_source: std::collections::BTreeMap<u32, Vec<ItemId>> = Default::default();
            for (id, folder) in &memberships {
                if folder != target {
                    by_source.entry(folder.0).or_default().push(*id);
                }
            }
            let to_add: Vec<ItemId> = ids
                .iter()
                .copied()
                .filter(|id| !in_target.contains(id))
                .collect();
            if !to_add.is_empty() {
                plan.push((
                    Edit::RemoveFromFolder {
                        ids: to_add.clone(),
                        folder: *target,
                    },
                    Edit::AddToFolder {
                        ids: to_add,
                        folder: *target,
                    },
                ));
            }
            for (source, moved) in by_source {
                let source = FolderId(source);
                plan.push((
                    Edit::AddToFolder {
                        ids: moved.clone(),
                        folder: source,
                    },
                    Edit::RemoveFromFolder {
                        ids: moved,
                        folder: source,
                    },
                ));
            }
        }
        Resolved::SetAnnotation(text) => {
            let states = probe.states(ids);
            let mut old = Vec::new();
            let mut new = Vec::new();
            for id in ids {
                let Some(state) = states.get(id) else {
                    continue;
                };
                if state.annotation != *text {
                    old.push((*id, state.annotation.clone()));
                    new.push((*id, text.clone()));
                }
            }
            if !new.is_empty() {
                plan.push((Edit::Annotations(old), Edit::Annotations(new)));
            }
        }
        Resolved::SetUrl(url) => {
            let states = probe.states(ids);
            let mut old = Vec::new();
            let mut new = Vec::new();
            for id in ids {
                let Some(state) = states.get(id) else {
                    continue;
                };
                if state.url != *url {
                    old.push((*id, state.url.clone()));
                    new.push((*id, url.clone()));
                }
            }
            if !new.is_empty() {
                plan.push((Edit::Urls(old), Edit::Urls(new)));
            }
        }
        Resolved::Rename(pattern) => {
            let info = probe.rename_info(ids);
            let mut old = Vec::new();
            let mut new = Vec::new();
            for (index, id) in ids.iter().enumerate() {
                let Some(item) = info.get(id) else { continue };
                let name = expand_rename_pattern(
                    pattern,
                    &item.name,
                    &item.ext,
                    index + 1,
                    item.created_at_ms,
                    id.0,
                );
                if name.is_empty() {
                    return Err("The rename pattern produced an empty name".to_string());
                }
                if name != item.name {
                    old.push((*id, item.name.clone()));
                    new.push((*id, name));
                }
            }
            if !new.is_empty() {
                plan.push((Edit::Names(old), Edit::Names(new)));
            }
        }
        Resolved::Trash => {
            let live: Vec<ItemId> = if undoable {
                let states = probe.states(ids);
                ids.iter()
                    .copied()
                    .filter(|id| states.get(id).is_some_and(|s| s.trashed_at_ms.is_none()))
                    .collect()
            } else {
                ids.to_vec()
            };
            if !live.is_empty() {
                plan.push((Edit::Restore(live.clone()), Edit::Trash(live)));
            }
        }
        Resolved::Plugin { .. } => return Err("A plugin step cannot be planned".to_string()),
    }
    Ok(plan)
}

/// Plans a rating / favourite / seen step: only items whose value changes, with their old values
/// as the undo side.
fn flag_plan(
    plan: &mut StepPlan,
    probe: &Probe<'_>,
    ids: &[ItemId],
    undoable: bool,
    differs: impl Fn(&ItemEditState) -> bool,
    build: impl Fn(&[ItemId], &[ItemEditState]) -> (Edit, Edit),
) {
    if !undoable {
        let (_, redo) = build(ids, &[]);
        plan.push((Edit::Many(Vec::new()), redo));
        return;
    }
    let mut states = probe.states(ids);
    let old: Vec<ItemEditState> = ids
        .iter()
        .filter_map(|id| states.remove(id))
        .filter(|s| differs(s))
        .collect();
    if old.is_empty() {
        return;
    }
    let changed: Vec<ItemId> = old.iter().map(|s| s.id).collect();
    plan.push(build(&changed, &old));
}

// ── The run ────────────────────────────────────────────────────────────────────────────────

/// One action run in flight. It moves to a worker thread for the database part of a large
/// selection and comes back through [`drain_action_results`].
pub struct Run {
    name: String,
    ids: Vec<ItemId>,
    steps: VecDeque<Resolved>,
    total_steps: usize,
    /// `(undo, redo)` of everything applied so far, in order.
    applied: Vec<(Edit, Edit)>,
    undoable: bool,
    /// Items-values changed by data steps (for the toast).
    changed: usize,
    error: Option<String>,
    generation: u64,
    /// Worker results the UI thread still has to fold into its in-memory state.
    pending: Pending,
    /// Shared with the panel / status line: progress, and the Cancel flag the worker polls.
    progress: Arc<Progress>,
    /// The user cancelled: the applied part stays (and stays undoable).
    cancelled: bool,
    /// `ActionsState::owner` of the state that started it.
    owner: u64,
}

/// Live state of a run or a large Undo / Redo on the worker, shared with the UI.
pub struct Progress {
    /// Set by the Cancel button; the worker stops between chunks.
    pub cancel: AtomicBool,
    /// Steps finished.
    pub steps_done: AtomicUsize,
    pub total_steps: AtomicUsize,
    /// Item values written so far (every chunk adds to it).
    pub items_done: AtomicUsize,
    /// Bumped on every change so the UI knows to repaint.
    pub version: AtomicU64,
    /// Tests only: chunks the worker got past its Cancel check and is about to write. Lets a
    /// test cancel at a known point (mid-run) instead of after a guessed sleep.
    #[cfg(test)]
    chunks_entered: AtomicUsize,
    /// Tests only: items per chunk for this run (0 = the real size).
    #[cfg(test)]
    chunk_override: AtomicUsize,
    waker: Option<rune::Waker>,
}

impl Progress {
    fn new(total_steps: usize, waker: Option<rune::Waker>) -> Arc<Self> {
        Arc::new(Self {
            cancel: AtomicBool::new(false),
            steps_done: AtomicUsize::new(0),
            total_steps: AtomicUsize::new(total_steps),
            items_done: AtomicUsize::new(0),
            version: AtomicU64::new(1),
            #[cfg(test)]
            chunks_entered: AtomicUsize::new(0),
            #[cfg(test)]
            chunk_override: AtomicUsize::new(0),
            waker,
        })
    }

    fn tick(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// One line for the status chip.
    pub fn describe(&self, label: &str) -> String {
        let total = self.total_steps.load(Ordering::SeqCst).max(1);
        let step = (self.steps_done.load(Ordering::SeqCst) + 1).min(total);
        let items = self.items_done.load(Ordering::SeqCst);
        if items > 0 {
            format!("{label} · step {step}/{total} · {items} values written")
        } else {
            format!("{label} · step {step}/{total}")
        }
    }
}

#[derive(Default)]
struct Pending {
    folder_counts: HashMap<FolderId, u32>,
    new_tags: Vec<(TagId, String)>,
    removed_tags: Vec<TagId>,
    trashed_ids: HashSet<ItemId>,
    restored: bool,
    any: bool,
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// What the Actions UI keeps in the desktop state.
#[derive(Clone)]
pub struct ActionsState {
    /// The saved actions of the open library.
    pub list: Vec<ActionDef>,
    /// The library epoch `list` was read for (`None` before the first read).
    pub loaded_generation: Option<u64>,
    /// Counts the library switches of *this* state: [`DesktopState::install_library`] builds a
    /// fresh state, hands it this one's `owner` and sets the epoch to this value plus one. Runs,
    /// Undo / Redo jobs, auto-tag results and the loaded list compare against it, not against
    /// the process-wide [`crate::state::current_library_generation`]: another window's (or
    /// another test's) switch must not invalidate this state's runs or reload its list.
    pub library_epoch: u64,
    /// Tests only: items per worker chunk for the runs this state starts (0 = the real size).
    #[cfg(test)]
    pub test_chunk_items: usize,
    /// The panel is open.
    pub open: bool,
    pub view: PanelView,
    pub search_edit: TextEdit,
    /// The action being created or edited.
    pub editor: Option<EditorDraft>,
    /// A run (or a large Undo / Redo) is in flight on a worker thread. While it is, further
    /// runs, Undo and Redo are refused.
    pub running: bool,
    /// A worker thread is writing right now (a big run segment or Undo / Redo). Item edits from
    /// the UI are refused meanwhile: they would land under the worker's own writes, and the
    /// run's single undo step would be recorded after, not before, the edit it must wrap.
    pub worker_in_flight: bool,
    /// What is running, for the status chip.
    pub run_label: String,
    /// Progress and the Cancel flag of the run in flight.
    pub progress: Option<Arc<Progress>>,
    /// Version of `progress` the UI last painted (drives repaints from `on_poll`).
    pub painted_progress: u64,
    /// While a plugin step runs: the items of the run it acts on (never the live selection).
    pub run_targets: Option<Vec<ItemId>>,
    /// Identifies this state's runs in the process-wide worker inboxes (so two windows, or two
    /// tests, never take each other's results).
    pub owner: u64,
    /// The action row the arrow keys highlighted (Enter in the search box runs only this one).
    pub highlight: Option<String>,
    /// A run above the undo limit waits here for a second request (action id, item count).
    pub confirm_large: Option<(String, usize)>,
    /// A line shown in the panel (import result, export path, error).
    pub notice: Option<String>,
    /// An imported file that runs plugins, waiting for the user to confirm it (nothing is added
    /// until then: an action file is code-adjacent, like the plugin it triggers).
    pub pending_import: Option<PendingImport>,
    pub waiting_for_plugins: Option<Vec<ActionDef>>,
    /// The action whose delete is waiting for a second click.
    pub confirm_delete: Option<String>,
    /// The panel was hidden by the password lock or a dialog with a draft in its editor: it
    /// comes back, draft intact, once nothing else is in the way.
    pub resume_draft: bool,
    /// The step card a dragged step hovers over.
    pub drop_hover: Option<usize>,
    /// Selections above this many items run off the UI thread (a field so tests can shrink it).
    pub sync_max_items: usize,
    /// Backs a text field whose draft vanished between frames (never shown).
    pub scratch_edit: TextEdit,
    /// Folder picker rows of the editor, cached by `(query, folder data revision)`.
    pub folder_pick_cache: std::cell::RefCell<Option<FolderPickCache>>,
}

/// The actions of an imported file that names plugins, held until the user confirms.
#[derive(Debug, Clone)]
pub struct PendingImport {
    pub defs: Vec<ActionDef>,
    /// Display names of the plugins the file's steps run.
    pub plugins: Vec<String>,
}

/// Cached folder matches of the step folder picker.
pub type FolderPickCache = (String, u64, std::rc::Rc<Vec<crate::dialogs::PickRow>>);

impl Default for ActionsState {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            loaded_generation: None,
            library_epoch: 0,
            #[cfg(test)]
            test_chunk_items: 0,
            open: false,
            view: PanelView::List,
            search_edit: TextEdit::default(),
            editor: None,
            running: false,
            worker_in_flight: false,
            run_label: String::new(),
            progress: None,
            painted_progress: 0,
            run_targets: None,
            confirm_large: None,
            owner: NEXT_OWNER.fetch_add(1, Ordering::SeqCst),
            highlight: None,
            notice: None,
            pending_import: None,
            waiting_for_plugins: None,
            confirm_delete: None,
            resume_draft: false,
            drop_hover: None,
            sync_max_items: SYNC_MAX_ITEMS,
            scratch_edit: TextEdit::default(),
            folder_pick_cache: std::cell::RefCell::new(None),
        }
    }
}

/// Which page of the panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelView {
    List,
    Templates,
    Editor,
}

/// An action being edited, with a text field per editable step parameter.
#[derive(Clone)]
pub struct EditorDraft {
    /// `Some` when editing a saved action, `None` for a new one.
    pub id: Option<String>,
    pub name_edit: TextEdit,
    pub icon: String,
    pub color: Option<String>,
    pub steps: Vec<StepDraft>,
    pub shortcut: Option<KeyChord>,
    /// The next key press is taken as the shortcut.
    pub capturing_shortcut: bool,
    pub error: Option<String>,
}

/// One step in the editor.
#[derive(Clone)]
pub struct StepDraft {
    pub kind: StepKind,
    /// Tags, note, URL or rename pattern, by kind.
    pub text_edit: TextEdit,
    pub rating: u8,
    pub flag: bool,
    pub folder: FolderRef,
    pub folder_edit: TextEdit,
    pub plugin_id: String,
    pub action_id: String,
}

impl StepDraft {
    pub fn new(kind: StepKind) -> Self {
        Self {
            kind,
            text_edit: TextEdit::default(),
            rating: 5,
            flag: true,
            folder: FolderRef::default(),
            folder_edit: TextEdit::default(),
            plugin_id: String::new(),
            action_id: String::new(),
        }
    }

    pub fn from_step(step: &ActionStep) -> Self {
        let mut draft = Self::new(step.kind());
        match step {
            ActionStep::AddTags { tags } | ActionStep::RemoveTags { tags } => {
                draft.text_edit = TextEdit::new(tags.join(", "));
            }
            ActionStep::SetRating { rating } => draft.rating = *rating,
            ActionStep::AddToFolder { folder }
            | ActionStep::MoveToFolder { folder }
            | ActionStep::RemoveFromFolder { folder } => draft.folder = folder.clone(),
            ActionStep::SetAnnotation { text } => draft.text_edit = TextEdit::new(text),
            ActionStep::SetUrl { url } => draft.text_edit = TextEdit::new(url),
            ActionStep::SetFavourite { value } | ActionStep::SetSeen { value } => {
                draft.flag = *value;
            }
            ActionStep::Rename { pattern } => draft.text_edit = TextEdit::new(pattern),
            ActionStep::RunPlugin {
                plugin_id,
                action_id,
            } => {
                draft.plugin_id.clone_from(plugin_id);
                draft.action_id.clone_from(action_id);
            }
            ActionStep::ClearRating | ActionStep::MoveToTrash => {}
        }
        draft
    }

    /// The step this draft describes (validated separately).
    pub fn to_step(&self) -> ActionStep {
        let text = self.text_edit.text.clone();
        match self.kind {
            StepKind::AddTags => ActionStep::AddTags {
                tags: parse_tag_list(&text),
            },
            StepKind::RemoveTags => ActionStep::RemoveTags {
                tags: parse_tag_list(&text),
            },
            StepKind::SetRating => ActionStep::SetRating {
                rating: self.rating,
            },
            StepKind::ClearRating => ActionStep::ClearRating,
            StepKind::AddToFolder => ActionStep::AddToFolder {
                folder: self.folder.clone(),
            },
            StepKind::MoveToFolder => ActionStep::MoveToFolder {
                folder: self.folder.clone(),
            },
            StepKind::RemoveFromFolder => ActionStep::RemoveFromFolder {
                folder: self.folder.clone(),
            },
            StepKind::SetAnnotation => ActionStep::SetAnnotation { text },
            StepKind::SetUrl => ActionStep::SetUrl {
                url: text.trim().to_string(),
            },
            StepKind::SetFavourite => ActionStep::SetFavourite { value: self.flag },
            StepKind::SetSeen => ActionStep::SetSeen { value: self.flag },
            StepKind::Rename => ActionStep::Rename { pattern: text },
            StepKind::MoveToTrash => ActionStep::MoveToTrash,
            StepKind::RunPlugin => ActionStep::RunPlugin {
                plugin_id: self.plugin_id.clone(),
                action_id: self.action_id.clone(),
            },
        }
    }
}

impl EditorDraft {
    pub fn new_blank() -> Self {
        Self {
            id: None,
            name_edit: TextEdit::default(),
            icon: default_icon(),
            color: None,
            steps: Vec::new(),
            shortcut: None,
            capturing_shortcut: false,
            error: None,
        }
    }

    pub fn from_def(def: &ActionDef, keep_id: bool) -> Self {
        Self {
            id: keep_id.then(|| def.id.clone()),
            name_edit: TextEdit::new(&def.name),
            icon: def.icon.clone(),
            color: def.color.clone(),
            steps: def.steps.iter().map(StepDraft::from_step).collect(),
            shortcut: if keep_id { def.shortcut.clone() } else { None },
            capturing_shortcut: false,
            error: None,
        }
    }

    /// The action this draft describes, validated. The id is kept when editing.
    pub fn to_def(&self) -> Result<ActionDef, String> {
        let def = ActionDef {
            id: self.id.clone().unwrap_or_default(),
            name: self.name_edit.text.trim().to_string(),
            icon: self.icon.clone(),
            color: self.color.clone(),
            steps: self.steps.iter().map(StepDraft::to_step).collect(),
            shortcut: self.shortcut.clone(),
        };
        def.validate()?;
        Ok(def)
    }
}

// ── Persistence ────────────────────────────────────────────────────────────────────────────

/// Parses the stored list; a damaged entry is skipped instead of losing the rest.
pub fn parse_stored_actions(raw: &str) -> Vec<ActionDef> {
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(raw)
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter_map(|v| serde_json::from_value::<ActionDef>(v).ok())
        .filter(|a| !a.id.is_empty() && a.validate().is_ok() && seen.insert(a.id.clone()))
        .take(MAX_ACTIONS)
        .collect()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A new id no saved action uses.
fn fresh_id(list: &[ActionDef]) -> String {
    let mut n = now_ms().unsigned_abs();
    loop {
        let id = format!("act-{n:x}");
        if !list.iter().any(|a| a.id == id) {
            return id;
        }
        n += 1;
    }
}

// ── State methods ──────────────────────────────────────────────────────────────────────────

impl DesktopState {
    /// Loads the saved actions of the open library once per library.
    pub fn ensure_actions_loaded(&mut self) {
        let generation = self.actions.library_epoch;
        if self.actions.loaded_generation == Some(generation) {
            return;
        }
        self.actions.loaded_generation = Some(generation);
        self.actions.list = self
            .live_library
            .as_ref()
            .and_then(|lib| lib.load_actions_json())
            .map(|raw| parse_stored_actions(&raw))
            .unwrap_or_default();
    }

    /// Writes the action list to the library. `false` (with a toast) when it failed.
    fn save_actions(&mut self) -> bool {
        let list = self.actions.list.clone();
        self.save_actions_list(&list)
    }

    /// Writes `list` to the library without touching the in-memory list (so a failed save
    /// leaves what the panel shows equal to what is on disk).
    fn save_actions_list(&mut self, list: &[ActionDef]) -> bool {
        let Some(lib) = self.live_library.clone() else {
            return true;
        };
        let json = serde_json::to_string(list).unwrap_or_else(|_| "[]".to_string());
        match lib.save_actions_json(&json, list.is_empty()) {
            Ok(()) => true,
            Err(e) => {
                self.status_toast = Some(format!("Could not save actions: {e}"));
                false
            }
        }
    }

    /// Hides the panel for the password lock or a dialog without discarding an unsaved draft:
    /// [`Self::resume_actions_if_idle`] (or opening the panel) brings it back as it was.
    pub fn suspend_actions_panel(&mut self) {
        if !self.actions.open {
            return;
        }
        if self.actions.editor.is_some() {
            self.actions.open = false;
            self.actions.resume_draft = true;
        }
    }

    /// Reopens a suspended panel (draft intact) when the lock is off, no dialog is up and no
    /// other overlay is open. `true` when it reopened.
    pub fn resume_actions_if_idle(&mut self) -> bool {
        if !self.actions.resume_draft || self.actions.editor.is_none() {
            self.actions.resume_draft = false;
            return false;
        }
        if self.lock.locked || self.dialog.is_some() || !self.open_overlays().is_empty() {
            return false;
        }
        self.actions.resume_draft = false;
        self.actions.open = true;
        true
    }

    /// Opens the Actions panel on its list.
    pub fn open_actions_panel(&mut self) {
        self.ensure_actions_loaded();
        // A draft that was only hidden comes back instead of being thrown away.
        if self.actions.resume_draft && self.actions.editor.is_some() {
            self.close_transient_overlays_for_actions();
            self.actions.resume_draft = false;
            self.actions.open = true;
            return;
        }
        self.close_transient_overlays_for_actions();
        self.actions.open = true;
        self.actions.view = PanelView::List;
        self.actions.editor = None;
        self.actions.notice = None;
        self.actions.pending_import = None;
        self.actions.confirm_delete = None;
        self.actions.highlight = None;
        self.actions.confirm_large = None;
        self.actions.search_edit = TextEdit::default();
    }

    pub fn close_actions_panel(&mut self) {
        self.actions.open = false;
        self.actions.resume_draft = false;
        self.actions.editor = None;
        self.actions.view = PanelView::List;
        self.actions.notice = None;
    }

    fn close_transient_overlays_for_actions(&mut self) {
        self.command_palette_open = false;
        self.filter_popover_open = false;
        self.plugin_toolbar_menu_open = false;
        self.crumb_popover_open = false;
    }

    /// The saved actions matching the panel's search box (name or step text, ignoring case).
    pub fn actions_matching_search(&self) -> Vec<&ActionDef> {
        let needle = self.actions.search_edit.text.trim().to_lowercase();
        self.actions
            .list
            .iter()
            .filter(|a| {
                needle.is_empty()
                    || a.name.to_lowercase().contains(&needle)
                    || a.summary().to_lowercase().contains(&needle)
            })
            .collect()
    }

    /// Saves the editor's draft as a new or changed action and returns to the list.
    pub fn save_action_draft(&mut self) -> bool {
        let Some(draft) = self.actions.editor.clone() else {
            return false;
        };
        let mut def = match draft.to_def() {
            Ok(def) => def,
            Err(e) => {
                if let Some(d) = self.actions.editor.as_mut() {
                    d.error = Some(e);
                }
                return false;
            }
        };
        if let Some(chord) = &def.shortcut
            && let Err(e) = self.check_action_shortcut(chord, Some(&def.id))
        {
            if let Some(d) = self.actions.editor.as_mut() {
                d.error = Some(e);
            }
            return false;
        }
        let mut list = self.actions.list.clone();
        if def.id.is_empty() {
            if list.len() >= MAX_ACTIONS {
                if let Some(d) = self.actions.editor.as_mut() {
                    d.error = Some(format!("At most {MAX_ACTIONS} actions per library"));
                }
                return false;
            }
            def.id = fresh_id(&list);
            list.push(def);
        } else if let Some(slot) = list.iter_mut().find(|a| a.id == def.id) {
            *slot = def;
        } else {
            list.push(def);
        }
        // Memory changes only once the library has it.
        if !self.save_actions_list(&list) {
            return false;
        }
        self.actions.list = list;
        self.actions.view = PanelView::List;
        self.actions.editor = None;
        self.actions.notice = Some("Action saved".to_string());
        true
    }

    /// Whether `chord` may be bound to an action (everything but the action itself `except`).
    pub fn check_action_shortcut(
        &self,
        chord: &KeyChord,
        except: Option<&str>,
    ) -> Result<(), String> {
        if !(chord.ctrl || chord.alt) {
            return Err("Use Ctrl or Alt in an action shortcut".to_string());
        }
        // One registry answers for the built-ins, the rebindable shortcuts and other actions.
        if let Some(owner) = self.chord_owner(chord, None, except) {
            return Err(format!(
                "{} is already used by {}",
                chord.display_label(),
                owner.describe()
            ));
        }
        Ok(())
    }

    /// Duplicates a saved action under a new name (no shortcut).
    pub fn duplicate_action(&mut self, id: &str) {
        let Some(src) = self.actions.list.iter().find(|a| a.id == id).cloned() else {
            return;
        };
        if self.actions.list.len() >= MAX_ACTIONS {
            self.actions.notice = Some(format!("At most {MAX_ACTIONS} actions per library"));
            return;
        }
        let mut copy = src;
        copy.id = fresh_id(&self.actions.list);
        copy.shortcut = None;
        copy.name = format!("{} copy", copy.name)
            .chars()
            .take(MAX_NAME_CHARS)
            .collect();
        self.actions.list.push(copy);
        if self.save_actions() {
            self.actions.notice = Some("Action duplicated".to_string());
        }
    }

    pub fn delete_action(&mut self, id: &str) {
        let before = self.actions.list.len();
        self.actions.list.retain(|a| a.id != id);
        if self.actions.list.len() != before && self.save_actions() {
            self.actions.notice = Some("Action deleted".to_string());
        }
    }

    /// Adds imported actions (new ids, no shortcuts) and saves them. Returns how many were added,
    /// or `None` when the save failed: the list is then exactly what it was, so the panel never
    /// shows actions that are not on disk.
    pub fn add_imported_actions(&mut self, defs: Vec<ActionDef>) -> Option<usize> {
        let mut list = self.actions.list.clone();
        let mut added = 0;
        for mut def in defs {
            if list.len() >= MAX_ACTIONS {
                break;
            }
            def.id = fresh_id(&list);
            def.shortcut = None;
            list.push(def);
            added += 1;
        }
        if added > 0 {
            if !self.save_actions_list(&list) {
                return None;
            }
            self.actions.list = list;
        }
        Some(added)
    }

    /// Adds `defs` and returns the line the panel shows about it.
    fn add_and_describe_import(&mut self, defs: Vec<ActionDef>, plugins: &[String]) -> String {
        match self.add_imported_actions(defs) {
            None => "Import failed: the actions could not be saved".to_string(),
            Some(n) => {
                let mut line = if n == 0 {
                    "Nothing imported: the action list is full".to_string()
                } else if n == 1 {
                    "Imported 1 action".to_string()
                } else {
                    format!("Imported {n} actions")
                };
                if n > 0 && !plugins.is_empty() {
                    line.push_str(&format!(" · it runs plugin {}", plugins.join(", ")));
                }
                line
            }
        }
    }

    /// Imports an action file from disk and says what happened in the panel. A file whose steps
    /// run plugins is not added until the user confirms ([`Self::confirm_pending_import`]).
    pub fn import_action_file(&mut self, path: &std::path::Path) {
        self.ensure_actions_loaded();
        self.actions.pending_import = None;
        self.actions.waiting_for_plugins = None;
        let result = std::fs::metadata(path)
            .map_err(|e| format!("Cannot read the file: {e}"))
            .and_then(|meta| {
                if meta.len() > MAX_IMPORT_BYTES {
                    Err("The file is too large to be an action".to_string())
                } else {
                    std::fs::read_to_string(path).map_err(|e| format!("Cannot read the file: {e}"))
                }
            })
            .and_then(|raw| import_actions_json(&raw));
        self.finish_action_import(result);
    }

    pub(crate) fn resume_plugin_import(&mut self) {
        if let Some(defs) = self.actions.waiting_for_plugins.take() {
            self.finish_action_import(Ok(defs));
        }
    }

    fn finish_action_import(&mut self, result: Result<Vec<ActionDef>, String>) {
        self.actions.notice = Some(match result {
            Ok(defs)
                if self.plugin_starting
                    && defs.iter().any(|def| {
                        def.steps
                            .iter()
                            .any(|step| matches!(step, ActionStep::RunPlugin { .. }))
                    }) =>
            {
                self.actions.waiting_for_plugins = Some(defs);
                "Checking installed plugins…".to_string()
            }
            Ok(defs) => {
                let plugins = plugins_named(&defs);
                if plugins.is_empty() {
                    self.add_and_describe_import(defs, &plugins)
                } else {
                    let line = format!(
                        "This file runs plugin {}. Import it only if you trust where it came from",
                        plugins.join(", ")
                    );
                    self.actions.pending_import = Some(PendingImport { defs, plugins });
                    line
                }
            }
            Err(e) => format!("Import failed: {e}"),
        });
    }

    /// Adds the file the user was asked to confirm.
    pub fn confirm_pending_import(&mut self) {
        let Some(pending) = self.actions.pending_import.take() else {
            return;
        };
        let line = self.add_and_describe_import(pending.defs, &pending.plugins);
        self.actions.notice = Some(line);
    }

    /// Drops the file the user was asked to confirm.
    pub fn cancel_pending_import(&mut self) {
        if self.actions.pending_import.take().is_some() {
            self.actions.notice = Some("Import cancelled".to_string());
        }
    }

    /// Writes the action's export file to `path`.
    pub fn export_action_file(&mut self, id: &str, path: &std::path::Path) {
        let Some(def) = self.actions.list.iter().find(|a| a.id == id) else {
            return;
        };
        let json = export_action_json(def);
        self.actions.notice = Some(match std::fs::write(path, json) {
            Ok(()) => format!("Exported to {}", path.display()),
            Err(e) => format!("Export failed: {e}"),
        });
    }

    // ── Running ──────────────────────────────────────────────────────────────────────────

    /// Runs the saved action `id` on the current selection.
    pub fn run_action_by_id(&mut self, id: &str) {
        self.ensure_actions_loaded();
        let Some(def) = self.actions.list.iter().find(|a| a.id == id).cloned() else {
            self.status_toast = Some("That action no longer exists".to_string());
            return;
        };
        self.run_action(&def);
    }

    /// Runs `def` on the current selection as one undoable change.
    pub fn run_action(&mut self, def: &ActionDef) {
        if self.actions.running {
            self.status_toast = Some("An action is still running".to_string());
            return;
        }
        if self.reject_if_read_only("run an action") {
            return;
        }
        let ids = self.selection_ids();
        if ids.is_empty() {
            self.status_toast = Some(format!("Select items to run “{}”", def.name));
            return;
        }
        // Past the undo limit nothing can be taken back: ask for a second request first.
        if ids.len() > UNDO_MAX_ITEMS {
            let key = (def.id.clone(), ids.len());
            if self.actions.confirm_large.as_ref() != Some(&key) {
                let msg = format!(
                    "“{}” on {} items cannot be undone (the limit is {UNDO_MAX_ITEMS}). Run it again to confirm.",
                    def.name,
                    ids.len()
                );
                self.actions.confirm_large = Some(key);
                self.actions.notice = Some(msg.clone());
                self.status_toast = Some(msg);
                return;
            }
        }
        self.actions.confirm_large = None;
        let steps = match resolve_steps(self, &def.steps) {
            Ok(steps) => steps,
            Err(e) => {
                self.status_toast = Some(format!("“{}” cannot run: {e}", def.name));
                return;
            }
        };
        // A plugin step runs on the UI thread (it edits through the app, one step at a time), so
        // it cannot take a selection that big a worker would be needed for.
        if ids.len() > self.actions.sync_max_items
            && let Some(at) = steps
                .iter()
                .position(|step| matches!(step, Resolved::Plugin { .. }))
        {
            let msg = format!(
                "“{}” cannot run on {} items: step {} runs a plugin, which only works on up to {} items at a time. Select fewer items",
                def.name,
                ids.len(),
                at + 1,
                self.actions.sync_max_items
            );
            self.actions.notice = Some(msg.clone());
            self.status_toast = Some(msg);
            return;
        }
        let progress = Progress::new(steps.len(), self.waker.clone());
        #[cfg(test)]
        progress
            .chunk_override
            .store(self.actions.test_chunk_items, Ordering::SeqCst);
        let run = Run {
            name: def.name.clone(),
            undoable: ids.len() <= UNDO_MAX_ITEMS,
            ids,
            total_steps: steps.len(),
            steps: steps.into(),
            applied: Vec::new(),
            changed: 0,
            error: None,
            generation: self.actions.library_epoch,
            pending: Pending::default(),
            progress: Arc::clone(&progress),
            cancelled: false,
            owner: self.actions.owner,
        };
        self.actions.running = true;
        self.actions.run_label = def.name.clone();
        self.actions.progress = Some(progress);
        self.close_actions_panel();
        advance_run(self, run);
    }

    /// The saved action bound to `event`, if any.
    pub fn action_for_shortcut(&self, event: &rune::KeyEvent) -> Option<String> {
        self.actions
            .list
            .iter()
            .find(|a| a.shortcut.as_ref().is_some_and(|c| c.matches(event)))
            .map(|a| a.id.clone())
    }

    /// Asks the run (or large Undo / Redo) on the worker to stop after its current chunk.
    pub fn cancel_running_action(&mut self) {
        if let Some(progress) = &self.actions.progress {
            progress.cancel.store(true, Ordering::SeqCst);
            progress.tick();
            self.status_toast = Some(format!(
                "Stopping “{}” after the current chunk…",
                self.actions.run_label
            ));
        }
    }

    /// Frees the busy state (run finished, was dropped or could not start).
    pub(crate) fn clear_running(&mut self) {
        self.actions.running = false;
        self.actions.worker_in_flight = false;
        self.actions.progress = None;
        self.actions.run_label.clear();
    }

    /// Runs an Undo / Redo of `entry` on a worker when it is big enough to freeze a frame.
    /// Hands the entry back when it should run on the UI thread instead.
    pub fn start_history_on_worker(&mut self, entry: UndoEntry, undo: bool) -> Option<UndoEntry> {
        let edit = if undo { &entry.undo } else { &entry.redo };
        let big = edit_size(edit) > self.actions.sync_max_items;
        let (Some(lib), Some(waker)) = (self.live_library.clone(), self.waker.clone()) else {
            return Some(entry);
        };
        if !big || !worker_supports(edit) {
            return Some(entry);
        }
        let label = format!(
            "{} “{}”",
            if undo { "Undoing" } else { "Redoing" },
            entry.label
        );
        let progress = Progress::new(1, Some(waker.clone()));
        self.actions.running = true;
        self.actions.worker_in_flight = true;
        self.actions.run_label = label;
        self.actions.progress = Some(Arc::clone(&progress));
        let job = HistoryJob {
            entry,
            undo,
            pending: Pending::default(),
            error: None,
            generation: self.actions.library_epoch,
            owner: self.actions.owner,
        };
        spawn_history(lib, waker, progress, job);
        None
    }
}

/// Drives a run: plugin steps and small data segments inline, large data segments on a worker.
fn advance_run(state: &mut DesktopState, mut run: Run) {
    loop {
        if run.progress.cancelled() && !run.steps.is_empty() {
            run.cancelled = true;
            run.steps.clear();
        }
        if run.error.is_some() || run.steps.is_empty() {
            finish_run(state, run);
            return;
        }
        if let Some(Resolved::Plugin { .. }) = run.steps.front() {
            let Some(Resolved::Plugin {
                plugin_id,
                action_id,
            }) = run.steps.pop_front()
            else {
                continue;
            };
            run_plugin_step(state, &mut run, &plugin_id, &action_id);
            run.progress.steps_done.fetch_add(1, Ordering::SeqCst);
            run.progress.tick();
            continue;
        }
        let mut segment = Vec::new();
        while let Some(front) = run.steps.front() {
            if matches!(front, Resolved::Plugin { .. }) {
                break;
            }
            segment.extend(run.steps.pop_front());
        }
        let big = run.ids.len() > state.actions.sync_max_items;
        match (&state.live_library, &state.waker) {
            (Some(lib), Some(waker)) if big => {
                state.actions.worker_in_flight = true;
                spawn_segment(Arc::clone(lib), waker.clone(), run, segment);
                return;
            }
            _ => {
                let n = segment.len();
                run_segment_inline(state, &mut run, segment);
                run.progress.steps_done.fetch_add(n, Ordering::SeqCst);
            }
        }
    }
}

fn run_plugin_step(state: &mut DesktopState, run: &mut Run, plugin_id: &str, action_id: &str) {
    // WASM / command hooks finish later and out of order: refuse them before anything runs.
    if let Err(e) = crate::plugins::plugin_action_runs_inline(plugin_id, action_id) {
        run.error = Some(e);
        return;
    }
    let (recorded, cleared) = (state.undo.recorded_count(), state.undo.clear_count());
    // The plugin acts on the run's items, not on the selection (which a Trash step moved).
    state.actions.run_targets = Some(run.ids.clone());
    let result = crate::plugins::run_plugin_action(state, plugin_id, action_id);
    state.actions.run_targets = None;
    match result {
        Ok(_) => match state.undo.take_recorded_since(recorded, cleared) {
            Some(entries) => run
                .applied
                .extend(entries.into_iter().map(|e| (e.undo, e.redo))),
            None => run.undoable = false,
        },
        Err(e) => run.error = Some(format!("plugin step failed: {e}")),
    }
}

fn ensure_tag_inline(state: &mut DesktopState, name: &str) -> Option<TagId> {
    if let Some(tag) = state.tag_id_by_name(name) {
        return Some(tag);
    }
    let tag = match &state.live_library {
        Some(lib) => lib.batch_add_tag(&[], name, now_ms()).ok()?,
        None => TagId(state.tag_catalog.keys().map(|t| t.0).max().unwrap_or(100) + 1),
    };
    state
        .tag_catalog
        .entry(tag)
        .or_insert_with(|| TagDisplayInfo {
            name: name.to_string(),
            group: "General".to_string(),
        });
    state.invalidate_tags_browser();
    Some(tag)
}

fn run_segment_inline(state: &mut DesktopState, run: &mut Run, segment: Vec<Resolved>) {
    for step in segment {
        let lib = state.live_library.clone();
        let probe = match &lib {
            Some(lib) => Probe::Library(lib),
            None => Probe::for_state(state, &run.ids),
        };
        let plan = {
            let mut ensure = |name: &str| ensure_tag_inline(state, name);
            plan_step(&probe, &mut ensure, &step, &run.ids, run.undoable)
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                run.error = Some(e);
                return;
            }
        };
        for (undo, redo) in plan {
            match state.exec_edit_outcome(&redo) {
                crate::ops::EditOutcome::Done => {
                    run.changed += edit_size(&redo);
                    run.applied.push((undo, redo));
                }
                crate::ops::EditOutcome::Partial(written) => {
                    // A busy library stopped the batch after some chunks: those rows are in the
                    // database, so the applied part is recorded (and undoable) like any step.
                    if let Some((undo, redo)) = applied_prefix(&undo, &redo, written) {
                        run.changed += edit_size(&redo);
                        run.applied.push((undo, redo));
                    } else {
                        // A step that cannot be cut: it cannot be taken back as one entry.
                        run.undoable = false;
                        run.changed += written;
                    }
                    run.error = Some(state.status_toast.clone().unwrap_or_else(|| {
                        "the library was busy; part of the change was written".to_string()
                    }));
                    return;
                }
                crate::ops::EditOutcome::Failed => {
                    run.error = Some(
                        state
                            .status_toast
                            .clone()
                            .unwrap_or_else(|| "a write failed".to_string()),
                    );
                    return;
                }
            }
        }
    }
}

/// The first `n` rows of a text batch and the matching rows of its undo, or `None` for an edit
/// that is not a text batch. The undo rows are picked by item id, not by position.
fn applied_prefix(undo: &Edit, redo: &Edit, n: usize) -> Option<(Edit, Edit)> {
    type Rows<T> = Vec<(ItemId, T)>;
    fn cut<T: Clone>(undo: &[(ItemId, T)], redo: &[(ItemId, T)], n: usize) -> (Rows<T>, Rows<T>) {
        let redo: Vec<(ItemId, T)> = redo.iter().take(n).cloned().collect();
        let done: HashSet<ItemId> = redo.iter().map(|(id, _)| *id).collect();
        let undo = undo
            .iter()
            .filter(|(id, _)| done.contains(id))
            .cloned()
            .collect();
        (undo, redo)
    }
    match (undo, redo) {
        (Edit::Names(u), Edit::Names(r)) => {
            let (u, r) = cut(u, r, n);
            Some((Edit::Names(u), Edit::Names(r)))
        }
        (Edit::Annotations(u), Edit::Annotations(r)) => {
            let (u, r) = cut(u, r, n);
            Some((Edit::Annotations(u), Edit::Annotations(r)))
        }
        (Edit::Urls(u), Edit::Urls(r)) => {
            let (u, r) = cut(u, r, n);
            Some((Edit::Urls(u), Edit::Urls(r)))
        }
        _ => None,
    }
}

/// How many item values an edit touches (for the toast).
fn edit_size(edit: &Edit) -> usize {
    match edit {
        Edit::ReviewedTags { batch, .. } => batch.entries.len(),
        Edit::Rating(v) => v.len(),
        Edit::Favourite(v) | Edit::Seen(v) => v.len(),
        Edit::Names(v) => v.len(),
        Edit::Annotations(v) | Edit::Urls(v) => v.len(),
        Edit::AddTag { ids, .. }
        | Edit::RemoveTag { ids, .. }
        | Edit::AddToFolder { ids, .. }
        | Edit::RemoveFromFolder { ids, .. } => ids.len(),
        Edit::FolderPositions { positions, .. } => positions.len(),
        Edit::Trash(ids) | Edit::Restore(ids) => ids.len(),
        Edit::UndoImport { items, .. } | Edit::RedoImport { items, .. } => items.len(),
        Edit::RestoreTag(snapshot) => snapshot.assignments.len(),
        Edit::UnmergeTag { unmerge, .. } => unmerge.from.assignments.len(),
        Edit::RestoreFolders { folders, .. } => folders.iter().map(|f| f.members.len()).sum(),
        Edit::Many(list) => list.iter().map(edit_size).sum(),
        Edit::Name(..)
        | Edit::Annotation(..)
        | Edit::Url(..)
        | Edit::RenameFolder(..)
        | Edit::Image(..)
        | Edit::Thumbnail(..)
        | Edit::RenameTag(..)
        | Edit::DeleteTag(..)
        | Edit::MergeTag { .. }
        | Edit::MoveFolder { .. }
        | Edit::DeleteFolder { .. }
        | Edit::Comment { .. }
        | Edit::RestoreSmartFolder { .. }
        | Edit::DeleteSmartFolder(_)
        | Edit::SmartFolderFilter(_)
        | Edit::BoardItems { .. } => 1,
    }
}

// ── Chunked execution (worker) ─────────────────────────────────────────────────────────────

/// Items per database write on the worker. The write lock is released between chunks, so a
/// million-item run never blocks a UI-thread edit for longer than one chunk. (Not above the
/// library's own text-batch chunk, so a text chunk is one transaction: all or nothing.)
const CHUNK_ITEMS: usize = 2_000;

/// Items per write for `progress`'s run: [`CHUNK_ITEMS`], or in tests the run's own override
/// (kept per run, not process-wide, so parallel tests never see each other's chunk size).
fn chunk_items(progress: &Progress) -> usize {
    #[cfg(test)]
    {
        let n = progress.chunk_override.load(Ordering::SeqCst);
        if n > 0 {
            return n;
        }
    }
    let _ = progress;
    CHUNK_ITEMS
}

/// Whether the worker's executor knows every part of `edit` (a plugin step can fold arbitrary
/// edits into an entry; those run on the UI thread, where `exec_edit` knows them all).
fn worker_supports(edit: &Edit) -> bool {
    match edit {
        Edit::Rating(_)
        | Edit::Favourite(_)
        | Edit::Seen(_)
        | Edit::Names(_)
        | Edit::Annotations(_)
        | Edit::Urls(_)
        | Edit::AddTag { .. }
        | Edit::ReviewedTags { .. }
        | Edit::RemoveTag { .. }
        | Edit::AddToFolder { .. }
        | Edit::RemoveFromFolder { .. }
        | Edit::FolderPositions { .. }
        | Edit::Trash(_)
        | Edit::Restore(_) => true,
        Edit::Many(list) => list.iter().all(worker_supports),
        _ => false,
    }
}

/// `edit` cut into pieces of at most [`CHUNK_ITEMS`] items (each is a valid edit of its own).
fn split_edit(edit: &Edit, size: usize, out: &mut Vec<Edit>) {
    fn pieces<T: Clone>(v: &[T], size: usize) -> Vec<Vec<T>> {
        v.chunks(size.max(1)).map(<[T]>::to_vec).collect()
    }
    match edit {
        Edit::Rating(v) => out.extend(pieces(v, size).into_iter().map(Edit::Rating)),
        Edit::Favourite(v) => out.extend(pieces(v, size).into_iter().map(Edit::Favourite)),
        Edit::Seen(v) => out.extend(pieces(v, size).into_iter().map(Edit::Seen)),
        Edit::Names(v) => out.extend(pieces(v, size).into_iter().map(Edit::Names)),
        Edit::Annotations(v) => out.extend(pieces(v, size).into_iter().map(Edit::Annotations)),
        Edit::Urls(v) => out.extend(pieces(v, size).into_iter().map(Edit::Urls)),
        Edit::AddTag { ids, tag } => out.extend(
            pieces(ids, size)
                .into_iter()
                .map(|ids| Edit::AddTag { ids, tag: *tag }),
        ),
        Edit::RemoveTag { ids, tag } => {
            out.extend(
                pieces(ids, size)
                    .into_iter()
                    .map(|ids| Edit::RemoveTag { ids, tag: *tag }),
            );
        }
        Edit::AddToFolder { ids, folder } => {
            out.extend(pieces(ids, size).into_iter().map(|ids| Edit::AddToFolder {
                ids,
                folder: *folder,
            }));
        }
        Edit::RemoveFromFolder { ids, folder } => {
            out.extend(
                pieces(ids, size)
                    .into_iter()
                    .map(|ids| Edit::RemoveFromFolder {
                        ids,
                        folder: *folder,
                    }),
            );
        }
        Edit::FolderPositions { folder, positions } => {
            out.extend(pieces(positions, size).into_iter().map(|positions| {
                Edit::FolderPositions {
                    folder: *folder,
                    positions,
                }
            }));
        }
        Edit::Trash(ids) => out.extend(pieces(ids, size).into_iter().map(Edit::Trash)),
        Edit::Restore(ids) => out.extend(pieces(ids, size).into_iter().map(Edit::Restore)),
        Edit::Many(list) => list.iter().for_each(|e| split_edit(e, size, out)),
        other => out.push(other.clone()),
    }
}

/// How far `exec_chunks` got.
struct Outcome {
    /// The chunks that were written, in order.
    done: Vec<Edit>,
    /// Every chunk was written.
    complete: bool,
    error: Option<String>,
    cancelled: bool,
}

/// Executes `edit` chunk by chunk, polling the Cancel flag between them.
fn exec_chunks(
    lib: &LiveLibrary,
    edit: &Edit,
    pending: &mut Pending,
    progress: &Progress,
) -> Outcome {
    exec_chunks_sized(lib, edit, pending, progress, chunk_items(progress))
}

fn exec_chunks_sized(
    lib: &LiveLibrary,
    edit: &Edit,
    pending: &mut Pending,
    progress: &Progress,
    size: usize,
) -> Outcome {
    let mut chunks = Vec::new();
    split_edit(edit, size, &mut chunks);
    let total = chunks.len();
    let mut out = Outcome {
        done: Vec::with_capacity(total),
        complete: false,
        error: None,
        cancelled: false,
    };
    for chunk in chunks {
        if progress.cancelled() {
            out.cancelled = true;
            return out;
        }
        #[cfg(test)]
        progress.chunks_entered.fetch_add(1, Ordering::SeqCst);
        match exec_on_library(lib, &chunk, pending) {
            Ok(()) => {
                progress
                    .items_done
                    .fetch_add(edit_size(&chunk), Ordering::SeqCst);
                progress.tick();
                out.done.push(chunk);
            }
            Err(e) => {
                out.error = Some(format!("could not save: {e}"));
                return out;
            }
        }
    }
    out.complete = true;
    out
}

/// The database half of [`DesktopState::exec_edit`] for the edits an action plans.
fn exec_on_library(lib: &LiveLibrary, edit: &Edit, pending: &mut Pending) -> Result<(), String> {
    let stamp = now_ms();
    let err = |e: phoenix_core::PhoenixError| e.to_string();
    match edit {
        Edit::Rating(pairs) => lib.set_ratings(pairs).map_err(err)?,
        Edit::Favourite(pairs) => lib.set_favourites(pairs).map_err(err)?,
        Edit::Seen(pairs) => lib.set_seens(pairs).map_err(err)?,
        Edit::Names(pairs) => lib.set_names_batch(pairs).map_err(err)?,
        Edit::Annotations(pairs) => lib.set_annotations_batch(pairs).map_err(err)?,
        Edit::Urls(pairs) => lib.set_urls_batch(pairs).map_err(err)?,
        Edit::ReviewedTags { batch, add } => {
            let applied = lib.apply_reviewed_tags(batch, *add).map_err(err)?;
            if *add {
                pending.new_tags.extend(applied.vocabulary);
            } else {
                pending.removed_tags.extend(applied.vocabulary.into_keys());
            }
        }
        Edit::AddTag { ids, tag } => lib.batch_add_tag_id(ids, *tag, stamp).map_err(err)?,
        Edit::RemoveTag { ids, tag } => lib.batch_remove_tag(ids, *tag).map_err(err)?,
        Edit::AddToFolder { ids, folder } => {
            lib.add_items_to_folder(ids, *folder).map_err(err)?;
            pending
                .folder_counts
                .insert(*folder, lib.folder_direct_count(*folder));
        }
        Edit::RemoveFromFolder { ids, folder } => {
            lib.remove_items_from_folder(ids, *folder).map_err(err)?;
            pending
                .folder_counts
                .insert(*folder, lib.folder_direct_count(*folder));
        }
        Edit::FolderPositions { folder, positions } => {
            lib.set_folder_item_positions(*folder, positions)
                .map_err(err)?;
        }
        Edit::Trash(ids) => {
            lib.batch_move_to_trash(ids, stamp).map_err(err)?;
            pending.trashed_ids.extend(ids.iter().copied());
        }
        Edit::Restore(ids) => {
            lib.restore_from_trash(ids).map_err(err)?;
            pending.restored = true;
        }
        other => return Err(format!("an action never plans {other:?}")),
    }
    pending.any = true;
    Ok(())
}

// ── Worker segment ─────────────────────────────────────────────────────────────────────────

static ACTION_INBOX: Mutex<Vec<Run>> = Mutex::new(Vec::new());
static HISTORY_INBOX: Mutex<Vec<HistoryJob>> = Mutex::new(Vec::new());

/// Delivers the run back even when the worker thread panics.
struct WorkerGuard {
    run: Option<Run>,
    waker: rune::Waker,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(mut run) = self.run.take() {
            run.error
                .get_or_insert_with(|| "the worker stopped unexpectedly".to_string());
            deliver(run, &self.waker);
        }
    }
}

fn deliver(run: Run, waker: &rune::Waker) {
    ACTION_INBOX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(run);
    waker();
}

fn spawn_segment(lib: Arc<LiveLibrary>, waker: rune::Waker, run: Run, segment: Vec<Resolved>) {
    let guard_waker = waker.clone();
    let spawned = std::thread::Builder::new()
        .name("suzaku-action".to_string())
        .spawn(move || {
            let mut guard = WorkerGuard {
                run: Some(run),
                waker: guard_waker,
            };
            if let Some(run) = guard.run.as_mut() {
                run_segment_on_library(&lib, run, segment);
            }
            if let Some(run) = guard.run.take() {
                deliver(run, &guard.waker);
            }
        });
    if spawned.is_err() {
        // The closure (and the run) are gone with the failed spawn; free the busy flag through
        // the inbox-less path on the next poll.
        ACTION_SPAWN_FAILED.store(true, Ordering::SeqCst);
        waker();
    }
}

static ACTION_SPAWN_FAILED: AtomicBool = AtomicBool::new(false);

fn run_segment_on_library(lib: &LiveLibrary, run: &mut Run, segment: Vec<Resolved>) {
    for step in segment {
        if run.progress.cancelled() {
            run.cancelled = true;
            return;
        }
        let probe = Probe::Library(lib);
        let mut created: Vec<(TagId, String)> = Vec::new();
        let plan = {
            let mut ensure = |name: &str| {
                let tag = lib.batch_add_tag(&[], name, now_ms()).ok()?;
                created.push((tag, name.to_string()));
                Some(tag)
            };
            plan_step(&probe, &mut ensure, &step, &run.ids, run.undoable)
        };
        run.pending.new_tags.extend(created);
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                run.error = Some(e);
                return;
            }
        };
        for (undo, redo) in plan {
            let out = exec_chunks(lib, &redo, &mut run.pending, &run.progress);
            run.changed += out.done.iter().map(edit_size).sum::<usize>();
            if out.complete {
                run.applied.push((undo, redo));
            } else if !out.done.is_empty() {
                // Part of this edit landed: its undo is safe to run whole (it only sets values
                // back), its redo is just the part that was written.
                run.applied.push((undo, Edit::Many(out.done)));
            }
            if out.cancelled {
                run.cancelled = true;
                return;
            }
            if let Some(e) = out.error {
                run.error = Some(e);
                return;
            }
        }
        run.progress.steps_done.fetch_add(1, Ordering::SeqCst);
        run.progress.tick();
    }
}

// ── Large Undo / Redo on the worker ────────────────────────────────────────────────────────

/// An Undo or Redo of a big history entry, executed off the UI thread.
struct HistoryJob {
    entry: UndoEntry,
    undo: bool,
    pending: Pending,
    error: Option<String>,
    generation: u64,
    owner: u64,
}

fn spawn_history(
    lib: Arc<LiveLibrary>,
    waker: rune::Waker,
    progress: Arc<Progress>,
    job: HistoryJob,
) {
    let spawned_waker = waker.clone();
    let slot = Arc::new(Mutex::new(Some(job)));
    let thread_slot = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("suzaku-action-history".to_string())
        .spawn(move || {
            let Some(mut job) = thread_slot.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                return;
            };
            let (edit, previous) = if job.undo {
                (&job.entry.undo, &job.entry.redo)
            } else {
                (&job.entry.redo, &job.entry.undo)
            };
            if let (Edit::Names(pairs), Edit::Names(expected)) = (edit, previous) {
                if progress.cancelled() {
                    job.error = Some("cancelled".into());
                } else {
                    match lib.rename_history(pairs, expected, &job.entry.check).1 {
                        Ok(()) => job.pending.any = true,
                        Err(e) => job.error = Some(e.to_string()),
                    }
                }
            } else {
                let out = exec_chunks(&lib, edit, &mut job.pending, &progress);
                if !out.complete {
                    job.error = Some(match (out.cancelled, out.error) {
                        (_, Some(e)) => e,
                        (true, None) => "cancelled; try again to finish".to_string(),
                        (false, None) => "the worker stopped".to_string(),
                    });
                }
            }
            HISTORY_INBOX
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(job);
            spawned_waker();
        });
    if spawned.is_err() {
        // The job never ran: hand the entry straight back through the inbox.
        if let Some(mut job) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            job.error = Some("could not start a worker".to_string());
            HISTORY_INBOX
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(job);
        }
        waker();
    }
}

/// Applies finished worker segments on the UI thread (called from `on_poll`). `true` when
/// something changed and the window must repaint.
pub fn drain_action_results(state: &mut DesktopState) -> bool {
    let mut changed = false;
    if ACTION_SPAWN_FAILED.swap(false, Ordering::SeqCst) {
        state.clear_running();
        state.status_toast = Some("The action could not start a worker".to_string());
        changed = true;
    }
    if let Some(progress) = &state.actions.progress {
        let version = progress.version.load(Ordering::SeqCst);
        if version != state.actions.painted_progress {
            state.actions.painted_progress = version;
            changed = true;
        }
    }
    let owner = state.actions.owner;
    let jobs: Vec<HistoryJob> = {
        let mut inbox = HISTORY_INBOX.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *inbox)
            .into_iter()
            .partition(|j| j.owner == owner);
        *inbox = others;
        mine
    };
    for mut job in jobs {
        changed = true;
        state.clear_running();
        if job.generation != state.actions.library_epoch {
            state.status_toast = Some(format!(
                "“{}” finished in the library you switched away from",
                job.entry.label
            ));
            continue;
        }
        fold_worker_effects(state, &mut job.pending);
        match job.error {
            None => {
                state.resync_inspector_editors();
                let verb = if job.undo { "Undid" } else { "Redid" };
                state.status_toast = Some(format!("{verb}: {}", job.entry.label));
                state.finish_history_step(job.entry, job.undo);
            }
            Some(e) => state.history_step_failed(job.entry, job.undo, Some(e)),
        }
    }
    let done: Vec<Run> = {
        let mut inbox = ACTION_INBOX.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *inbox)
            .into_iter()
            .partition(|r| r.owner == owner);
        *inbox = others;
        mine
    };
    for mut run in done {
        changed = true;
        if run.generation != state.actions.library_epoch {
            // A run of the library that was switched away from: it says nothing about the
            // worker or the running chip of the library that is open now.
            if !state.actions.worker_in_flight {
                state.clear_running();
            }
            state.status_toast = Some(format!(
                "“{}” finished in the library you switched away from; its undo step is not kept",
                run.name
            ));
            continue;
        }
        // The worker is done: its run may continue inline (plugin steps edit through the UI).
        state.actions.worker_in_flight = false;
        fold_worker_effects(state, &mut run.pending);
        advance_run(state, run);
    }
    changed
}

/// Brings the in-memory state in step with what a worker segment wrote.
fn fold_worker_effects(state: &mut DesktopState, pending: &mut Pending) {
    let pending = std::mem::take(pending);
    if !pending.any && pending.new_tags.is_empty() {
        return;
    }
    state.invalidate_multi_meta();
    if !pending.removed_tags.is_empty() || !pending.new_tags.is_empty() {
        for tag in pending.removed_tags {
            state.tag_catalog.remove(&tag);
        }
        for (tag, name) in pending.new_tags {
            state
                .tag_catalog
                .entry(tag)
                .or_insert_with(|| TagDisplayInfo {
                    name,
                    group: "General".to_string(),
                });
        }
        state.invalidate_tags_browser();
    }
    for (folder, count) in pending.folder_counts {
        state.set_direct_count(folder, count);
    }
    if !pending.trashed_ids.is_empty() {
        state.finish_items_trashed(&pending.trashed_ids);
    }
    // A worker segment may have written notes: drop the tiles' cached ones.
    state.annotations.clear();
    state.refresh_live_query();
    state.sync_selected_detail();
    state.refresh_counts();
}

/// Records the one undo step, tells the user what happened and frees the busy flag.
fn finish_run(state: &mut DesktopState, run: Run) {
    state.clear_running();
    let undoable_all = run.undoable;
    let wrote = !run.applied.is_empty();
    let n_items = run.ids.len();
    let label = format!("Action “{}”", run.name);
    if wrote && undoable_all {
        // Also after an error or a cancel: the part that was applied stays undoable.
        let undo: Vec<Edit> = run.applied.iter().rev().map(|(u, _)| u.clone()).collect();
        let redo: Vec<Edit> = run.applied.iter().map(|(_, r)| r.clone()).collect();
        state.record_undo(label, Edit::Many(undo), Edit::Many(redo));
    } else if wrote {
        // Applied but too large (or a plugin step cleared history) to take back as one step:
        // older steps would now undo against state they never saw.
        state.undo.clear();
    }
    let items = format!("{n_items} {}", if n_items == 1 { "item" } else { "items" });
    let steps = format!(
        "{} {}",
        run.total_steps,
        if run.total_steps == 1 {
            "step"
        } else {
            "steps"
        }
    );
    let kept = if wrote && undoable_all {
        " · the applied part is kept (Ctrl+Z takes it back)"
    } else if wrote {
        " · the applied part is kept (too large to undo)"
    } else {
        ""
    };
    state.status_toast_filter = None;
    state.status_toast = Some(match (&run.error, run.cancelled, wrote) {
        (Some(e), _, _) => format!("“{}” stopped: {e}{kept}", run.name),
        (None, true, _) => format!("“{}” cancelled{kept}", run.name),
        (None, false, true) if !undoable_all => {
            format!("“{}”: {steps} on {items} · too large to undo", run.name)
        }
        (None, false, true) => format!(
            "“{}”: {steps} on {items} · {} values changed",
            run.name, run.changed
        ),
        (None, false, false) => format!("“{}”: nothing to change on {items}", run.name),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_ref(name: &str) -> FolderRef {
        FolderRef {
            id: None,
            name: name.to_string(),
            path: String::new(),
        }
    }

    #[test]
    fn date_token_uses_the_local_day() {
        let ms = 1_733_000_000_000; // 2024-11-30 20:53 UTC
        let expected = date_from_ms(ms + crate::filters::local_offset_ms(ms));
        assert_eq!(local_date_from_ms(ms), expected);
        // Tokyo (UTC+9) is already on December 1st at that instant.
        assert_eq!(date_from_ms(ms + 9 * 3_600_000), "2024-12-01");
    }

    #[test]
    fn rename_patterns_expand_tokens_and_keep_unknown_ones() {
        // Noon UTC: the same calendar day in every zone from UTC-11 to UTC+11.
        let day = 1_732_968_000_000; // 2024-11-30 12:00 UTC
        assert_eq!(
            expand_rename_pattern("{n:3} {name}.{ext}", "Sunset", "jpg", 7, day, 9),
            "007 Sunset.jpg"
        );
        assert_eq!(
            expand_rename_pattern("{date}-{id}", "x", "png", 1, day, 42),
            "2024-11-30-42"
        );
        assert_eq!(
            expand_rename_pattern("{bogus} {n}", "x", "png", 3, day, 1),
            "{bogus} 3"
        );
        assert_eq!(
            expand_rename_pattern("a/b\\c{", "x", "png", 1, day, 1),
            "a_b_c{"
        );
        assert_eq!(
            expand_rename_pattern("{n:12}", "x", "png", 1, day, 1),
            "{n:12}"
        );
        assert_eq!(date_from_ms(0), "1970-01-01");
        assert_eq!(date_from_ms(951_782_400_000), "2000-02-29");
        assert_eq!(date_from_ms(-86_400_000), "1969-12-31");
    }

    #[test]
    fn steps_validate_with_messages_that_name_the_problem() {
        assert!(
            ActionStep::AddTags {
                tags: vec![" ".into()]
            }
            .validate()
            .is_err()
        );
        assert!(ActionStep::SetRating { rating: 0 }.validate().is_err());
        assert!(ActionStep::SetRating { rating: 6 }.validate().is_err());
        assert!(ActionStep::SetRating { rating: 3 }.validate().is_ok());
        assert!(
            ActionStep::MoveToFolder {
                folder: FolderRef::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ActionStep::Rename {
                pattern: "  ".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            ActionStep::RunPlugin {
                plugin_id: "Bad Id".into(),
                action_id: "a".into()
            }
            .validate()
            .is_err()
        );
        assert!(
            ActionStep::SetAnnotation {
                text: String::new()
            }
            .validate()
            .is_ok()
        );
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(ActionStep::SetAnnotation { text: long }.validate().is_err());

        let mut def = ActionDef::new("  ", vec![ActionStep::MoveToTrash]);
        assert!(def.validate().is_err(), "a blank name is refused");
        def.name = "Ok".into();
        assert!(def.validate().is_ok());
        def.steps.clear();
        assert_eq!(def.validate().unwrap_err(), "Add at least one step");
        def.steps = vec![ActionStep::MoveToTrash; MAX_STEPS + 1];
        assert!(def.validate().is_err());
        def.steps = vec![ActionStep::SetRating { rating: 0 }];
        assert!(def.validate().unwrap_err().starts_with("Step 1:"));
        def.steps = vec![ActionStep::MoveToTrash];
        def.color = Some("red".into());
        assert!(def.validate().is_err());
    }

    #[test]
    fn export_import_round_trips_and_strips_local_ids() {
        let mut def = ActionDef::new(
            "Archive",
            vec![
                ActionStep::AddTags {
                    tags: vec!["a".into(), "b".into()],
                },
                ActionStep::MoveToFolder {
                    folder: FolderRef {
                        id: Some(7),
                        name: "Old".into(),
                        path: "Photos / 2024".into(),
                    },
                },
                ActionStep::Rename {
                    pattern: "{n:3}".into(),
                },
            ],
        );
        def.id = "act-1".into();
        def.icon = "folder".into();
        def.color = Some("#30A46C".into());
        def.shortcut = Some(KeyChord::ctrl("1"));
        let json = export_action_json(&def);
        assert!(
            !json.contains("\"id\": 7") && !json.contains("act-1"),
            "local ids stay local"
        );
        assert!(!json.contains("shortcut"), "shortcuts stay local");
        let back = import_actions_json(&json).expect("round trip");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].name, "Archive");
        assert_eq!(back[0].icon, "folder");
        assert_eq!(back[0].steps.len(), 3);
        assert!(back[0].id.is_empty() && back[0].shortcut.is_none());
        match &back[0].steps[1] {
            ActionStep::MoveToFolder { folder } => {
                assert_eq!(folder.id, None);
                assert_eq!(folder.display(), "Photos / 2024 / Old");
            }
            other => panic!("unexpected step {other:?}"),
        }
    }

    #[test]
    fn import_rejects_foreign_newer_damaged_and_invalid_files() {
        for (raw, needle) in [
            ("not json", "Not a valid JSON"),
            ("[1,2]", "not an action"),
            (r#"{"name":"x"}"#, "not a Suzaku action"),
            (r#"{"format":"other","version":1}"#, "not an action"),
            (
                r#"{"format":"suzaku-action","version":99,"name":"x","steps":[]}"#,
                "newer Suzaku",
            ),
            (
                r#"{"format":"suzaku-action","name":"x","steps":[]}"#,
                "no valid version",
            ),
            (
                r#"{"format":"suzaku-action","version":1,"name":"x"}"#,
                "damaged",
            ),
            (
                r#"{"format":"suzaku-action","version":1,"name":"x","steps":[{"type":"warp"}]}"#,
                "damaged",
            ),
            (
                r#"{"format":"suzaku-action","version":1,"name":"","steps":[{"type":"move_to_trash"}]}"#,
                "name",
            ),
            (
                r#"{"format":"suzaku-action","version":1,"name":"x","steps":[{"type":"set_rating","rating":9}]}"#,
                "Step 1",
            ),
        ] {
            let err = import_actions_json(raw).expect_err(raw);
            assert!(err.contains(needle), "{raw}: {err}");
        }
        let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(MAX_IMPORT_BYTES as usize));
        assert!(import_actions_json(&big).unwrap_err().contains("too large"));
        let ok = r##"{"format":"suzaku-action","version":1,"name":"Ok","color":"#e5484d","steps":[{"type":"set_favourite","value":true}]}"##;
        let def = import_actions_json(ok).expect("valid").remove(0);
        assert_eq!(def.color.as_deref(), Some("#E5484D"));
        assert_eq!(def.icon, "bolt");
    }

    #[test]
    fn a_plugin_manifest_imports_its_declarative_macros() {
        let manifest = r#"{
            "id": "tidy", "name": "Tidy", "version": "1", "author": "a", "description": "d",
            "actions": [
              {"id": "keep", "label": "Keep", "description": "",
               "actions": [{"type":"mutate_items","rating":4,"favourite":true,"add_tags":["keeper"]}]},
              {"id": "nav", "label": "Go", "description": "", "action": {"type":"navigate","target":"all"}}
            ]
        }"#;
        let defs = import_actions_json(manifest).expect("macros import");
        assert_eq!(defs.len(), 1, "a navigation action is not an item edit");
        assert_eq!(defs[0].name, "Keep");
        assert_eq!(
            defs[0].steps,
            vec![
                ActionStep::SetRating { rating: 4 },
                ActionStep::SetFavourite { value: true },
                ActionStep::AddTags {
                    tags: vec!["keeper".into()]
                },
            ]
        );
    }

    #[test]
    fn every_template_is_a_wellformed_action_except_for_its_picks() {
        assert!(TEMPLATES.len() >= 5);
        for template in TEMPLATES {
            let def = template.into_action();
            assert!(
                ACTION_ICON_KEYS.contains(&template.icon),
                "{}",
                template.name
            );
            assert!(!template.blurb.is_empty());
            match def.validate() {
                Ok(()) => {}
                Err(e) => assert!(
                    e.contains("Choose a folder"),
                    "{}: only a folder pick may be missing, got {e}",
                    template.name
                ),
            }
        }
    }

    #[test]
    fn tag_lists_split_clean_and_dedupe() {
        assert_eq!(
            parse_tag_list("cat, #dog ;Cat\n fox ,"),
            vec!["cat", "dog", "fox"]
        );
        assert!(parse_tag_list(" , ").is_empty());
    }

    #[test]
    fn stored_actions_skip_damaged_and_duplicate_entries() {
        let raw = r##"[
            {"id":"a","name":"One","steps":[{"type":"move_to_trash"}]},
            {"id":"a","name":"Dup","steps":[{"type":"move_to_trash"}]},
            {"id":"b","name":"Bad","steps":[{"type":"set_rating","rating":0}]},
            {"nope":true},
            {"id":"c","name":"Two","icon":"tag","color":"#E5484D","steps":[{"type":"clear_rating"}],"shortcut":{"key":"1","ctrl":true}}
        ]"##;
        let list = parse_stored_actions(raw);
        assert_eq!(
            list.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            ["a", "c"]
        );
        assert_eq!(list[1].shortcut, Some(KeyChord::ctrl("1")));
        assert!(parse_stored_actions("garbage").is_empty());
    }

    #[test]
    fn app_actions_convert_only_when_every_action_is_an_item_edit() {
        let nav = AppAction::Navigate {
            target: "all".into(),
        };
        assert!(convert_app_actions(&[nav]).is_err());
        let edit = AppAction::MutateItems {
            item_ids: None,
            rating: Some(0),
            favourite: None,
            seen: Some(false),
            add_tags: vec![],
            remove_tags: vec!["old".into()],
            rename: None,
            annotation: None,
            url: None,
            add_folder: Some("Keep".into()),
            trash: Some(true),
            restore: None,
        };
        let steps = convert_app_actions(&[edit]).expect("converts");
        assert_eq!(
            steps,
            vec![
                ActionStep::ClearRating,
                ActionStep::SetSeen { value: false },
                ActionStep::RemoveTags {
                    tags: vec!["old".into()]
                },
                ActionStep::AddToFolder {
                    folder: folder_ref("Keep")
                },
                ActionStep::MoveToTrash,
            ]
        );
    }

    // ── Running on a live library ──────────────────────────────────────────────────────────

    use crate::fast_catalog::TextField;
    use std::path::PathBuf;

    fn live(tag: &str) -> (DesktopState, PathBuf) {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let boot = lib.bootstrap().expect("bootstrap");
        let mut state = DesktopState {
            live_library: Some(Arc::new(lib)),
            folders: boot.folders,
            folder_meta: boot.folder_meta,
            tag_catalog: boot.tag_catalog,
            total_items: boot.total_items,
            active_view: crate::state::ActiveView::AllItems,
            ..DesktopState::default()
        };
        state.refresh_live_query();
        (state, dir)
    }

    fn alt_1() -> KeyChord {
        KeyChord {
            key: "1".into(),
            ctrl: false,
            shift: false,
            alt: true,
        }
    }

    fn ids(list: &[u32]) -> Vec<ItemId> {
        list.iter().map(|n| ItemId(*n)).collect()
    }

    fn select(state: &mut DesktopState, list: &[u32]) {
        state.multi_selection = ids(list).into_iter().collect();
        state.selected_item = list.first().map(|n| ItemId(*n));
    }

    fn big_action() -> ActionDef {
        let mut def = ActionDef::new(
            "Everything",
            vec![
                ActionStep::AddTags {
                    tags: vec!["Fresh".into(), "keeper".into()],
                },
                ActionStep::SetRating { rating: 4 },
                ActionStep::SetFavourite { value: true },
                ActionStep::SetSeen { value: true },
                ActionStep::Rename {
                    pattern: "{n:2}-{name}.{ext}".into(),
                },
                ActionStep::SetAnnotation {
                    text: "note".into(),
                },
                ActionStep::SetUrl {
                    url: "https://example.com/x".into(),
                },
                ActionStep::AddToFolder {
                    folder: folder_ref("Sib1"),
                },
                ActionStep::MoveToFolder {
                    folder: folder_ref("Sib2"),
                },
            ],
        );
        def.id = "act-big".into();
        def
    }

    type Row = (u32, u8, bool, bool, String, Option<String>, Option<String>);

    fn snapshot(state: &DesktopState, list: &[u32]) -> Vec<Row> {
        let lib = state.live_library.as_ref().unwrap();
        let states = lib.item_edit_states(&ids(list));
        list.iter()
            .map(|n| {
                let s = &states[&ItemId(*n)];
                (
                    *n,
                    s.rating,
                    s.favourite,
                    s.seen,
                    s.name.clone(),
                    s.annotation.clone(),
                    s.url.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn a_run_applies_every_step_as_one_undo_and_redo_reapplies_it() {
        let (mut s, dir) = live("actions-run");
        let before = snapshot(&s, &[1, 2, 3]);
        select(&mut s, &[1, 2, 3]);
        let lib = s.live_library.clone().unwrap();
        let undo_before = s.undo.undo_len();
        s.run_action(&big_action());
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("9 steps on 3 items"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(
            s.undo.undo_len(),
            undo_before + 1,
            "one undo step for nine steps"
        );
        assert!(!s.actions.running);

        let after = snapshot(&s, &[1, 2, 3]);
        // `{n}` counts in list order, the order the grid shows the selection in.
        let order: Vec<u32> = s.selection_ids().iter().map(|i| i.0).collect();
        for row in &after {
            assert_eq!((row.1, row.2, row.3), (4, true, true));
            let n = order.iter().position(|id| *id == row.0).unwrap() + 1;
            assert_eq!(
                row.4,
                format!(
                    "{n:02}-item{}.{}",
                    row.0,
                    ["jpg", "jpg", "png"][row.0 as usize - 1]
                )
            );
            assert_eq!(row.5.as_deref(), Some("note"));
            assert_eq!(row.6.as_deref(), Some("https://example.com/x"));
        }
        let fresh = s.tag_id_by_name("fresh").expect("the tag was created");
        assert_eq!(lib.items_with_tag(&ids(&[1, 2, 3]), fresh).len(), 3);
        assert_eq!(
            lib.items_in_folder(&ids(&[1, 2, 3]), FolderId(9)).len(),
            3,
            "moved into Sib2"
        );
        assert!(
            lib.items_in_folder(&ids(&[1, 2, 3]), FolderId(8))
                .is_empty(),
            "Sib1 was left again by the move"
        );

        assert!(s.undo_last_edit());
        assert_eq!(
            snapshot(&s, &[1, 2, 3]),
            before,
            "one Undo restores every value"
        );
        assert!(lib.items_with_tag(&ids(&[1, 2, 3]), fresh).is_empty());
        assert!(
            lib.items_in_folder(&ids(&[1, 2, 3]), FolderId(9))
                .is_empty()
        );
        assert!(s.redo_last_edit());
        assert_eq!(
            snapshot(&s, &[1, 2, 3]),
            after,
            "Redo replays the whole run"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn steps_that_change_nothing_record_nothing_and_say_so() {
        let (mut s, dir) = live("actions-noop");
        select(&mut s, &[1]);
        let mut def = ActionDef::new(
            "Noop",
            vec![
                ActionStep::ClearRating,
                ActionStep::RemoveTags {
                    tags: vec!["nope".into()],
                },
            ],
        );
        def.id = "n".into();
        let before = s.undo.undo_len();
        s.run_action(&def);
        assert_eq!(s.undo.undo_len(), before);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("nothing to change")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trash_and_unresolvable_steps_behave() {
        let (mut s, dir) = live("actions-trash");
        select(&mut s, &[4, 5]);
        let mut def = ActionDef::new(
            "Bin",
            vec![ActionStep::SetRating { rating: 2 }, ActionStep::MoveToTrash],
        );
        def.id = "bin".into();
        s.run_action(&def);
        let lib = s.live_library.clone().unwrap();
        assert!(
            lib.item_edit_states(&ids(&[4, 5]))
                .values()
                .all(|st| st.trashed_at_ms.is_some() && st.rating == 2)
        );
        assert!(s.undo_last_edit());
        assert!(
            lib.item_edit_states(&ids(&[4, 5]))
                .values()
                .all(|st| st.trashed_at_ms.is_none() && st.rating == 0)
        );

        // A folder that no longer exists stops the run before anything is written.
        let mut gone = ActionDef::new(
            "Gone",
            vec![
                ActionStep::SetRating { rating: 5 },
                ActionStep::AddToFolder {
                    folder: folder_ref("Missing"),
                },
            ],
        );
        gone.id = "gone".into();
        select(&mut s, &[1]);
        s.run_action(&gone);
        assert!(
            s.status_toast.as_deref().unwrap().contains("Step 2"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(snapshot(&s, &[1])[0].1, 0, "nothing was applied");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_only_mode_blocks_a_run() {
        let (mut s, dir) = live("actions-ro");
        select(&mut s, &[1]);
        s.prefs.read_only_mode = true;
        s.run_action(&big_action());
        assert!(s.status_toast.as_deref().unwrap().contains("Read-only"));
        assert_eq!(snapshot(&s, &[1])[0].1, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn actions_persist_per_library_and_reload_damaged_free() {
        let (mut s, dir) = live("actions-persist");
        s.ensure_actions_loaded();
        assert!(s.actions.list.is_empty());
        let mut draft = EditorDraft::new_blank();
        draft.name_edit = TextEdit::new("Saved");
        draft.steps.push(StepDraft::new(StepKind::MoveToTrash));
        draft.shortcut = Some(alt_1());
        s.actions.editor = Some(draft);
        assert!(!s.save_action_draft());
        let draft = s.actions.editor.as_mut().unwrap();
        assert!(draft.error.as_deref().unwrap().contains("video playback"));
        draft.shortcut = Some(KeyChord::ctrl("1"));
        assert!(s.save_action_draft());
        let id = s.actions.list[0].id.clone();
        assert!(id.starts_with("act-"));
        // A second draft cannot take the same shortcut.
        let mut again = EditorDraft::new_blank();
        again.name_edit = TextEdit::new("Other");
        again.steps.push(StepDraft::new(StepKind::MoveToTrash));
        again.shortcut = Some(KeyChord::ctrl("1"));
        s.actions.editor = Some(again);
        assert!(!s.save_action_draft());
        assert!(
            s.actions
                .editor
                .as_ref()
                .unwrap()
                .error
                .as_deref()
                .unwrap()
                .contains("used by the action")
        );
        // Reading the library again finds the saved action, shortcut included.
        s.actions.loaded_generation = None;
        s.actions.list.clear();
        s.ensure_actions_loaded();
        assert_eq!(s.actions.list.len(), 1);
        assert_eq!(s.actions.list[0].shortcut, Some(KeyChord::ctrl("1")));
        // A pre-existing action may retain its old shortcut when edited.
        s.actions.list[0].shortcut = Some(alt_1());
        s.actions.editor = Some(EditorDraft::from_def(&s.actions.list[0], true));
        assert!(s.save_action_draft());
        s.actions.loaded_generation = None;
        s.actions.list.clear();
        s.ensure_actions_loaded();
        assert_eq!(s.actions.list[0].shortcut, Some(alt_1()));
        s.duplicate_action(&id);
        assert_eq!(s.actions.list.len(), 2);
        assert!(s.actions.list[1].shortcut.is_none() && s.actions.list[1].name == "Saved copy");
        s.delete_action(&id);
        s.actions.loaded_generation = None;
        s.ensure_actions_loaded();
        assert_eq!(s.actions.list.len(), 1);
        let path = dir.join("exported.json");
        let keep = s.actions.list[0].id.clone();
        s.export_action_file(&keep, &path);
        s.import_action_file(&path);
        assert_eq!(s.actions.list.len(), 2, "{:?}", s.actions.notice);
        assert_eq!(s.actions.notice.as_deref(), Some("Imported 1 action"));
        std::fs::write(&path, "{ nope").unwrap();
        s.import_action_file(&path);
        assert!(
            s.actions
                .notice
                .as_deref()
                .unwrap()
                .starts_with("Import failed")
        );
        assert_eq!(s.actions.list.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_large_selection_runs_on_a_worker_and_is_still_one_undo_step() {
        let (mut s, dir) = live("actions-worker");
        s.waker = Some(Arc::new(|| {}));
        s.actions.sync_max_items = 2;
        let before = snapshot(&s, &[1, 2, 3, 4]);
        select(&mut s, &[1, 2, 3, 4]);
        let undo_before = s.undo.undo_len();
        s.run_action(&big_action());
        assert!(s.actions.running, "the run is in flight on a worker");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.actions.running && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            drain_action_results(&mut s);
        }
        assert!(!s.actions.running, "the worker finished");
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("9 steps on 4 items"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.undo.undo_len(), undo_before + 1);
        let after = snapshot(&s, &[1, 2, 3, 4]);
        assert!(after.iter().all(|r| r.1 == 4 && r.2 && r.3));
        let order: Vec<u32> = s.selection_ids().iter().map(|i| i.0).collect();
        for row in &after {
            let n = order.iter().position(|id| *id == row.0).unwrap() + 1;
            assert!(
                row.4.starts_with(&format!("{n:02}-item{}.", row.0)),
                "{}",
                row.4
            );
        }
        let lib = s.live_library.clone().unwrap();
        assert_eq!(
            lib.items_in_folder(&ids(&[1, 2, 3, 4]), FolderId(9)).len(),
            4
        );
        // The Undo of a worker-sized run runs on the worker too; Undo / Redo / runs are refused
        // while it is in flight (no race against the half-undone state).
        assert!(s.undo_last_edit());
        assert!(s.actions.running, "the undo is in flight on a worker");
        assert!(!s.undo_last_edit(), "no second undo while one runs");
        assert!(!s.redo_last_edit(), "no redo while an undo runs");
        s.run_action(&big_action());
        assert_eq!(
            s.status_toast.as_deref(),
            Some("An action is still running"),
            "no run while an undo runs"
        );
        settle(&mut s);
        assert_eq!(snapshot(&s, &[1, 2, 3, 4]), before);
        assert!(s.undo.can_redo(), "the undone step moved to the redo stack");
        assert!(s.redo_last_edit());
        settle(&mut s);
        assert!(
            snapshot(&s, &[1, 2, 3, 4])
                .iter()
                .all(|r| r.1 == 4 && r.2 && r.3)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Pumps the worker inbox until the run / undo in flight has finished.
    fn settle(s: &mut DesktopState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.actions.running && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            drain_action_results(s);
        }
        assert!(!s.actions.running, "the worker finished");
    }

    #[test]
    fn a_run_past_the_undo_cap_still_applies_but_clears_history() {
        let (mut s, dir) = live("actions-cap");
        select(&mut s, &[1, 2]);
        s.record_undo("old", Edit::Many(vec![]), Edit::Many(vec![]));
        let mut def = ActionDef::new("Rate", vec![ActionStep::SetRating { rating: 3 }]);
        def.id = "r".into();
        // Pretend the selection is larger than the undo cap by running with the flag off.
        let steps = resolve_steps(&s, &def.steps).unwrap();
        let run = Run {
            name: def.name.clone(),
            ids: ids(&[1, 2]),
            total_steps: 1,
            steps: steps.into(),
            applied: Vec::new(),
            undoable: false,
            changed: 0,
            error: None,
            generation: s.actions.library_epoch,
            pending: Pending::default(),
            progress: Progress::new(1, None),
            cancelled: false,
            owner: s.actions.owner,
        };
        s.actions.running = true;
        advance_run(&mut s, run);
        assert_eq!(snapshot(&s, &[1, 2])[0].1, 3);
        assert!(
            !s.undo.can_undo(),
            "older steps can no longer be undone safely"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("too large to undo")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_demo_run_without_a_database_uses_the_resident_rows() {
        let mut s = crate::demo_state(true, crate::state::ActiveView::SetDetail);
        select(&mut s, &[1, 2]);
        let mut def = ActionDef::new(
            "Demo",
            vec![ActionStep::SetRating { rating: 5 }, ActionStep::ClearRating],
        );
        def.id = "d".into();
        s.run_action(&def);
        assert!(
            s.status_toast.as_deref().unwrap().contains("Demo"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(
            s.item_by_id(ItemId(1)).map(|r| r.rating),
            Some(0),
            "the second step sees the first"
        );
        assert!(s.undo_last_edit());
        assert_eq!(
            s.item_by_id(ItemId(1)).map(|r| r.rating),
            Some(demo_rating_of(1))
        );
    }

    fn demo_rating_of(id: u32) -> u8 {
        crate::demo_state(true, crate::state::ActiveView::SetDetail)
            .item_by_id(ItemId(id))
            .map_or(0, |r| r.rating)
    }

    // ── Review-round regressions ───────────────────────────────────────────────────────────

    fn rate_plugin(wasm: bool) -> crate::plugins::PluginManifest {
        let act = crate::plugins::PluginActionDef {
            id: "rate".into(),
            label: "Rate five".into(),
            description: String::new(),
            action: (!wasm).then(|| AppAction::MutateItems {
                item_ids: None,
                rating: Some(5),
                favourite: None,
                seen: None,
                add_tags: vec![],
                remove_tags: vec![],
                rename: None,
                annotation: None,
                url: None,
                add_folder: None,
                trash: None,
                restore: None,
            }),
            actions: Vec::new(),
            wasm: wasm.then(|| "x.wasm".to_string()),
            command: Vec::new(),
        };
        crate::plugins::PluginManifest {
            id: "test-rate".into(),
            name: "Test Rate".into(),
            version: "1".into(),
            author: "t".into(),
            description: String::new(),
            capabilities: Vec::new(),
            theme_override: None,
            actions: vec![act],
            builtin: true,
            root_dir: None,
        }
    }

    fn rating_of_item(state: &DesktopState, n: u32) -> u8 {
        snapshot(state, &[n])[0].1
    }

    #[test]
    fn a_plugin_step_after_a_trash_step_acts_on_the_runs_items_not_the_selection() {
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(vec![rate_plugin(false)]));
        let (mut s, dir) = live("actions-plugin-trash");
        select(&mut s, &[1, 2]);
        let mut def = ActionDef::new(
            "Trash then rate",
            vec![
                ActionStep::MoveToTrash,
                ActionStep::RunPlugin {
                    plugin_id: "test-rate".into(),
                    action_id: "rate".into(),
                },
            ],
        );
        def.id = "tr".into();
        s.run_action(&def);
        assert!(!s.actions.running);
        // Trashing moved the selection somewhere else; the plugin must not have followed it.
        assert!(
            !s.selection_ids().iter().any(|i| i.0 == 1 || i.0 == 2),
            "the selection moved off the trashed items: {:?}",
            s.selection_ids()
        );
        assert_eq!(rating_of_item(&s, 1), 5);
        assert_eq!(rating_of_item(&s, 2), 5);
        for other in [3, 4, 5, 6, 7] {
            assert_eq!(
                rating_of_item(&s, other),
                0,
                "item {other} is not a run item"
            );
        }
        assert!(s.actions.run_targets.is_none(), "the override never leaks");
        // The plugin's edit is folded into the run's single undo step.
        assert_eq!(s.undo.undo_len(), 1, "{:?}", s.status_toast);
        assert!(s.undo_last_edit());
        assert_eq!(rating_of_item(&s, 1), 0);
        let lib = s.live_library.clone().unwrap();
        assert!(
            lib.item_edit_states(&ids(&[1, 2]))
                .values()
                .all(|st| st.trashed_at_ms.is_none())
        );
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn background_plugin_actions_cannot_be_action_steps() {
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(vec![rate_plugin(true)]));
        let (mut s, dir) = live("actions-plugin-wasm");
        select(&mut s, &[1]);
        let mut def = ActionDef::new(
            "Async",
            vec![ActionStep::RunPlugin {
                plugin_id: "test-rate".into(),
                action_id: "rate".into(),
            }],
        );
        def.id = "as".into();
        s.run_action(&def);
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("runs in the background") && toast.contains("Step 1"),
            "{toast}"
        );
        assert!(!s.actions.running);
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failure_midway_keeps_the_applied_part_undoable() {
        let (mut s, dir) = live("actions-partial");
        select(&mut s, &[1, 2]);
        let steps = vec![
            Resolved::SetRating(4),
            Resolved::AddToFolder(FolderId(9_999)),
        ];
        let run = Run {
            name: "Half".into(),
            ids: ids(&[1, 2]),
            total_steps: 2,
            steps: steps.into(),
            applied: Vec::new(),
            undoable: true,
            changed: 0,
            error: None,
            generation: s.actions.library_epoch,
            pending: Pending::default(),
            progress: Progress::new(2, None),
            cancelled: false,
            owner: s.actions.owner,
        };
        s.actions.running = true;
        advance_run(&mut s, run);
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("stopped") && toast.contains("Ctrl+Z"),
            "{toast}"
        );
        assert_eq!(rating_of_item(&s, 1), 4, "the first step stays applied");
        assert_eq!(s.undo.undo_len(), 1, "and is one undo step");
        assert!(s.undo_last_edit());
        assert_eq!(rating_of_item(&s, 1), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelling_a_worker_run_keeps_the_applied_chunks_as_one_undo_step() {
        let (mut s, dir) = live("actions-cancel");
        s.actions.test_chunk_items = 2;
        s.waker = Some(Arc::new(|| {}));
        s.actions.sync_max_items = 2;
        select(&mut s, &[1, 2, 3, 4, 5, 6]);
        let mut def = ActionDef::new("Rate", vec![ActionStep::SetRating { rating: 5 }]);
        def.id = "rate".into();
        let lib = s.live_library.clone().unwrap();
        // The worker's first chunk waits on the database lock; Cancel lands meanwhile. Cancel
        // only once the worker is known to have passed its pre-chunk check (it is then blocked
        // on, or about to take, the lock), however the scheduler orders the threads.
        lib.with_db_locked_for_test(|| {
            s.run_action(&def);
            assert!(
                s.actions.running && s.actions.progress.is_some(),
                "busy state is visible"
            );
            let progress = Arc::clone(s.actions.progress.as_ref().unwrap());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while progress.chunks_entered.load(Ordering::SeqCst) == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the worker never reached its first chunk"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            s.cancel_running_action();
        });
        settle(&mut s);
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("cancelled") && toast.contains("kept"),
            "{toast}"
        );
        let rated = (1..=6).filter(|n| rating_of_item(&s, *n) == 5).count();
        assert!((2..6).contains(&rated), "a partial run: {rated} of 6 rated");
        assert_eq!(s.undo.undo_len(), 1, "the applied part is one undo step");
        assert!(s.undo_last_edit());
        settle(&mut s);
        assert!(
            (1..=6).all(|n| rating_of_item(&s, n) == 0),
            "undo takes the part back"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edits_are_cut_into_chunks_and_every_chunk_reports_progress() {
        let (s, dir) = live("actions-chunks");
        let lib = s.live_library.clone().unwrap();
        let edit = Edit::Rating((1..=7).map(|n| (ItemId(n), 2)).collect());
        let mut parts = Vec::new();
        split_edit(&edit, 3, &mut parts);
        assert_eq!(
            parts.iter().map(edit_size).collect::<Vec<_>>(),
            vec![3, 3, 1]
        );
        let progress = Progress::new(1, None);
        let mut pending = Pending::default();
        let out = exec_chunks_sized(&lib, &edit, &mut pending, &progress, 3);
        assert!(out.complete && out.done.len() == 3);
        assert_eq!(progress.items_done.load(Ordering::SeqCst), 7);
        assert_eq!(
            progress.version.load(Ordering::SeqCst),
            4,
            "one tick per chunk"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_finishing_after_a_library_switch_says_so() {
        let (mut s, dir) = live("actions-switch");
        s.actions.running = true;
        let run = Run {
            name: "Elsewhere".into(),
            ids: ids(&[1]),
            total_steps: 1,
            steps: VecDeque::new(),
            applied: Vec::new(),
            undoable: true,
            changed: 0,
            error: None,
            generation: s.actions.library_epoch.wrapping_sub(1),
            pending: Pending::default(),
            progress: Progress::new(1, None),
            cancelled: false,
            owner: s.actions.owner,
        };
        deliver(run, &(Arc::new(|| {}) as rune::Waker));
        drain_action_results(&mut s);
        assert!(!s.actions.running);
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("Elsewhere") && toast.contains("switched away"),
            "{toast}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_past_the_undo_limit_waits_for_a_second_request() {
        let (mut s, dir) = live("actions-confirm");
        let many: Vec<ItemId> = (1..=(UNDO_MAX_ITEMS as u32 + 1)).map(ItemId).collect();
        s.multi_selection = many.into_iter().collect();
        s.selected_item = Some(ItemId(1));
        let mut def = ActionDef::new("Big", vec![ActionStep::SetFavourite { value: true }]);
        def.id = "big".into();
        s.run_action(&def);
        assert!(!s.actions.running, "the first request only asks");
        assert!(
            s.actions
                .notice
                .as_deref()
                .unwrap()
                .contains("cannot be undone"),
            "{:?}",
            s.actions.notice
        );
        assert!(!snapshot(&s, &[1])[0].2, "nothing was written yet");
        s.run_action(&def);
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("too large to undo")
        );
        assert!(snapshot(&s, &[1])[0].2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plugin_macros_that_would_change_meaning_as_steps_are_refused_with_a_reason() {
        let manifest = |body: &str| {
            format!(
                r#"{{"id":"m","name":"M","version":"1","author":"a","description":"d",
                    "actions":[{{"id":"x","label":"X","description":"","action":{body}}}]}}"#
            )
        };
        for (body, why) in [
            (
                r#"{"type":"mutate_items","rename":"Cover"}"#,
                "first item only",
            ),
            (
                r#"{"type":"mutate_items","annotation":"n","rating":3}"#,
                "first item only",
            ),
            (
                r#"{"type":"mutate_items","item_ids":[4,5],"rating":3}"#,
                "fixed items",
            ),
            (r#"{"type":"mutate_items","restore":true}"#, "restores"),
        ] {
            let err = import_actions_json(&manifest(body)).unwrap_err();
            assert!(err.contains(why), "{body}: {err}");
        }
        assert!(import_actions_json(&manifest(r#"{"type":"mutate_items","rating":3}"#)).is_ok());
    }

    #[test]
    fn a_failed_save_leaves_the_panels_list_unchanged() {
        let (mut s, dir) = live("actions-savefail");
        s.ensure_actions_loaded();
        // Break the table so the write fails.
        {
            let lib = s.live_library.clone().unwrap();
            lib.with_db_locked_for_test(|| {});
        }
        let mut draft = EditorDraft::new_blank();
        draft.name_edit = TextEdit::new("Fresh");
        draft.steps.push(StepDraft::new(StepKind::MoveToTrash));
        s.actions.editor = Some(draft);
        // A library without a writable settings table is simulated by dropping it.
        {
            let lib = s.live_library.clone().unwrap();
            lib.drop_schema_meta_for_test();
        }
        assert!(!s.save_action_draft());
        assert!(
            s.actions.list.is_empty(),
            "memory only changes after the save worked"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("Could not save")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── Catalog stays warm (E3) ────────────────────────────────────────────────────────────

    fn assert_catalog_matches_database(lib: &LiveLibrary) {
        assert!(
            lib.with_fresh_catalog(|_| ()).is_some(),
            "the warm catalog must not have been dropped"
        );
        let conn = crate::library::open_read_only_for_test(lib);
        let fresh = crate::fast_catalog::FastCatalog::build_from_conn(&conn).expect("rebuild");
        lib.with_fresh_catalog(|cat| {
            assert_eq!(cat.name_lower, fresh.name_lower, "names");
            assert_eq!(cat.by_name_asc, fresh.by_name_asc, "name order");
            assert_eq!(cat.has_url, fresh.has_url, "urls");
            assert_eq!(cat.has_note, fresh.has_note, "notes");
            assert_eq!(cat.modified_at_ms, fresh.modified_at_ms, "modified stamps");
            assert_eq!(
                cat.by_modified_desc, fresh.by_modified_desc,
                "modified order"
            );
            fn nonempty<K: Copy + Eq + std::hash::Hash>(
                m: &HashMap<K, roaring::RoaringBitmap>,
            ) -> HashMap<K, roaring::RoaringBitmap> {
                m.iter()
                    .filter(|(_, b)| !b.is_empty())
                    .map(|(k, b)| (*k, b.clone()))
                    .collect()
            }
            assert_eq!(nonempty(&cat.by_tag), nonempty(&fresh.by_tag), "tags");
            assert_eq!(cat.unsorted, fresh.unsorted, "unsorted");
            assert_eq!(
                nonempty(&cat.by_folder_direct),
                nonempty(&fresh.by_folder_direct),
                "folders direct"
            );
            assert_eq!(
                nonempty(&cat.by_folder_recursive),
                nonempty(&fresh.by_folder_recursive),
                "folders recursive"
            );
        })
        .unwrap();
    }

    #[test]
    fn action_writes_patch_the_warm_catalog_instead_of_dropping_it() {
        let (s, dir) = live("actions-catalog");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        lib.save_actions_json("[]", false).unwrap();
        assert_catalog_matches_database(&lib);
        lib.set_names_batch(&[(ItemId(2), "Zed".into()), (ItemId(1), "alpha".into())])
            .unwrap();
        assert_catalog_matches_database(&lib);
        lib.set_annotations_batch(&[
            (ItemId(1), Some("n".into())),
            (ItemId(3), Some(String::new())),
        ])
        .unwrap();
        lib.set_urls_batch(&[(ItemId(2), Some("https://x".into()))])
            .unwrap();
        assert_catalog_matches_database(&lib);
        lib.batch_add_tag(&[], "fresh", 1).unwrap();
        let tag = lib.batch_add_tag(&[ItemId(1)], "kept", 1).unwrap();
        lib.batch_add_tag_id(&[ItemId(2), ItemId(3)], tag, 2)
            .unwrap();
        assert_catalog_matches_database(&lib);
        // Folder membership: into a folder, out of it again, and out of the last one.
        let folder = FolderId(9);
        lib.add_items_to_folder(&ids(&[1, 2]), folder).unwrap();
        assert_catalog_matches_database(&lib);
        lib.remove_items_from_folder(&ids(&[1, 2]), folder).unwrap();
        assert_catalog_matches_database(&lib);
        let memberships = lib.folder_memberships(&ids(&[3, 4, 5]));
        for (item, f) in memberships {
            lib.remove_items_from_folder(&[item], f).unwrap();
        }
        assert_catalog_matches_database(&lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── Final-review regressions ───────────────────────────────────────────────────────────

    #[test]
    fn folder_and_tag_edits_keep_date_modified_in_step_with_sql() {
        let (s, dir) = live("g1-modified");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        let tag = lib.batch_add_tag(&[ItemId(1)], "kept", 1).unwrap();
        // Each path bumps `modified_at_ms` in SQL; the catalog must say the same.
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));
        tick();
        lib.batch_add_tag_id(&ids(&[2, 3]), tag, now_ms()).unwrap();
        assert_catalog_matches_database(&lib);
        tick();
        lib.batch_remove_tag(&ids(&[2]), tag).unwrap();
        assert_catalog_matches_database(&lib);
        tick();
        lib.add_items_to_folder(&ids(&[4]), FolderId(9)).unwrap();
        assert_catalog_matches_database(&lib);
        tick();
        lib.remove_items_from_folder(&ids(&[4]), FolderId(9))
            .unwrap();
        assert_catalog_matches_database(&lib);
        // Date Modified newest-first reads the same order SQL would.
        lib.with_fresh_catalog(|cat| {
            let top = cat.by_modified_desc[0];
            assert_eq!(cat.ids[top as usize], 4, "the last edited item leads");
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_foreign_commit_between_text_chunks_drops_the_catalog() {
        let (s, dir) = live("g3-foreign");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        let pairs: Vec<(ItemId, Option<String>)> = (1..=6u32)
            .map(|n| (ItemId(n), Some(format!("renamed{n}"))))
            .collect();
        let path = lib.db_path.clone();
        let mut hook = |n: usize| {
            if n == 0 {
                // The daemon commits while the batch is between two chunks.
                let other = rusqlite::Connection::open(&path).expect("second connection");
                other
                    .execute("UPDATE items SET name = 'by-daemon' WHERE id = 7", [])
                    .expect("foreign write");
            }
        };
        lib.set_text_batch_chunked(
            TextField::Name,
            "UPDATE items SET name = ?1, modified_at_ms = ?3 WHERE id = ?2",
            &pairs,
            2,
            &mut hook,
        )
        .unwrap();
        assert!(
            lib.with_fresh_catalog(|_| ()).is_none(),
            "a catalog that cannot see the daemon's commit must not claim to be current"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Holds SQLite's write lock from a second connection once the first chunk committed, like
    /// a busy daemon, and hands the connection back through the returned cell.
    fn busy_after_first_chunk(lib: &LiveLibrary) -> Arc<Mutex<Option<rusqlite::Connection>>> {
        let holder: Arc<Mutex<Option<rusqlite::Connection>>> = Arc::new(Mutex::new(None));
        lib.set_text_chunk_rows_for_test(2);
        lib.set_writer_patience_ms_for_test(0);
        let path = lib.db_path.clone();
        let cell = Arc::clone(&holder);
        lib.set_text_chunk_hook_for_test(move |n| {
            if n == 0 {
                let other = rusqlite::Connection::open(&path).expect("second connection");
                other
                    .execute_batch("BEGIN IMMEDIATE")
                    .expect("the daemon's write lock");
                *cell.lock().unwrap() = Some(other);
            }
        });
        holder
    }

    fn visible_name(s: &DesktopState, id: u32) -> String {
        s.store
            .get_by_id(ItemId(id))
            .expect("resident row")
            .name
            .clone()
    }

    /// A busy library stopping a chunked rename half way used to leave the committed rows
    /// unrecorded (no Undo) and unpatched in the visible rows, with a toast saying nothing saved.
    #[test]
    fn a_rename_stopped_half_way_by_a_busy_library_keeps_its_applied_part_undoable() {
        let (mut s, dir) = live("partial-rename");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        let holder = busy_after_first_chunk(&lib);
        let list = [1u32, 2, 3, 4, 5, 6];
        let before = snapshot(&s, &list);
        let before_names: Vec<String> = list.iter().map(|n| visible_name(&s, *n)).collect();
        select(&mut s, &list);
        let undo_before = s.undo.undo_len();
        s.run_action(&ActionDef::new(
            "Prefix",
            vec![ActionStep::Rename {
                pattern: "P{n:2}-{name}.{ext}".into(),
            }],
        ));
        assert!(!s.actions.running);
        // Two rows (the first chunk) are in the database; the rest are not.
        let after = snapshot(&s, &list);
        // (The run goes in list order, which is the store's, not id order.)
        let written: Vec<usize> = (0..list.len())
            .filter(|i| after[*i].4 != before[*i].4)
            .collect();
        assert_eq!(
            written.len(),
            2,
            "exactly the first chunk was written: {after:?}"
        );
        // The visible rows agree with the database for exactly the written part.
        for (i, n) in list.iter().enumerate() {
            assert_eq!(
                visible_name(&s, *n) != before_names[i],
                written.contains(&i),
                "visible row {n}: {}",
                visible_name(&s, *n)
            );
            assert_eq!(
                visible_name(&s, *n),
                after[i].4,
                "visible row {n} matches the database"
            );
        }
        // One undo entry for the applied part, and an honest toast.
        assert_eq!(
            s.undo.undo_len(),
            undo_before + 1,
            "the applied part is recorded"
        );
        let toast = s.status_toast.clone().unwrap();
        assert!(toast.contains("Only 2 of 6 changes were saved"), "{toast}");
        assert!(toast.contains("Ctrl+Z"), "{toast}");
        assert!(toast.to_lowercase().contains("busy"), "{toast}");
        // The catalog was patched with the written rows, never ahead of the database.
        assert_catalog_matches_database(&lib);
        // Undo takes back exactly the two written rows.
        *holder.lock().unwrap() = None;
        lib.set_writer_patience_ms_for_test(5_000);
        assert!(s.undo_last_edit());
        assert_eq!(snapshot(&s, &list), before);
        for (i, n) in list.iter().enumerate() {
            assert_eq!(visible_name(&s, *n), before_names[i]);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same for the other two text batches, straight through `exec_edit_outcome`: the
    /// written rows are patched into the open inspector and the call says how many there were.
    #[test]
    fn a_busy_library_stops_note_and_url_batches_with_a_partial_outcome() {
        for url in [false, true] {
            let (mut s, dir) = live(if url { "partial-url" } else { "partial-note" });
            let lib = s.live_library.clone().unwrap();
            let holder = busy_after_first_chunk(&lib);
            let pairs: Vec<(ItemId, Option<String>)> = (1..=6u32)
                .map(|n| (ItemId(n), Some(format!("v{n}"))))
                .collect();
            let edit = if url {
                Edit::Urls(pairs)
            } else {
                Edit::Annotations(pairs)
            };
            let outcome = s.exec_edit_outcome(&edit);
            assert_eq!(outcome, crate::ops::EditOutcome::Partial(2), "url={url}");
            assert!(!s.exec_edit(&edit), "still busy: nothing more is written");
            *holder.lock().unwrap() = None;
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_chunked_text_batch_without_foreign_commits_keeps_the_catalog() {
        let (s, dir) = live("g3-own");
        let lib = s.live_library.clone().unwrap();
        crate::library::tests::install_catalog(&lib);
        let pairs: Vec<(ItemId, Option<String>)> = (1..=6u32)
            .map(|n| (ItemId(n), Some(format!("renamed{n}"))))
            .collect();
        lib.set_text_batch_chunked(
            TextField::Name,
            "UPDATE items SET name = ?1, modified_at_ms = ?3 WHERE id = ?2",
            &pairs,
            2,
            &mut |_| {},
        )
        .unwrap();
        assert_catalog_matches_database(&lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn mutate_plugin(id: &str, edit: AppAction) -> crate::plugins::PluginManifest {
        let mut plugin = rate_plugin(false);
        plugin.id = id.into();
        plugin.actions[0].id = "go".into();
        plugin.actions[0].action = Some(edit);
        plugin
    }

    #[test]
    fn a_remove_tags_plugin_step_is_undone_with_the_run() {
        let remove = AppAction::MutateItems {
            item_ids: None,
            rating: None,
            favourite: None,
            seen: None,
            add_tags: vec![],
            remove_tags: vec!["kyoto".into()],
            rename: None,
            annotation: None,
            url: None,
            add_folder: None,
            trash: None,
            restore: None,
        };
        crate::plugins::TEST_PLUGINS
            .with(|t| *t.borrow_mut() = Some(vec![mutate_plugin("test-untag", remove)]));
        let (mut s, dir) = live("g2-untag");
        let lib = s.live_library.clone().unwrap();
        select(&mut s, &[1, 2]);
        let both = ids(&[1, 2]);
        let kyoto = s.apply_items_add_tag(&[ItemId(1)], "kyoto").expect("tag");
        let mut def = ActionDef::new(
            "Untag",
            vec![ActionStep::RunPlugin {
                plugin_id: "test-untag".into(),
                action_id: "go".into(),
            }],
        );
        def.id = "ut".into();
        s.run_action(&def);
        assert!(!s.actions.running);
        assert!(lib.items_with_tag(&both, kyoto).is_empty(), "tag removed");
        assert!(s.undo_last_edit(), "the run recorded an undo step");
        let back = lib.items_with_tag(&both, kyoto);
        assert_eq!(
            back,
            [ItemId(1)].into_iter().collect(),
            "Undo restores the tag on the item that had it, and only that item"
        );
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plugin_step_is_refused_on_a_selection_too_big_for_the_ui_thread() {
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(vec![rate_plugin(false)]));
        let (mut s, dir) = live("g6-big-plugin");
        s.actions.sync_max_items = 2;
        select(&mut s, &[1, 2, 3]);
        let mut def = ActionDef::new(
            "Rate five",
            vec![
                ActionStep::SetFavourite { value: true },
                ActionStep::RunPlugin {
                    plugin_id: "test-rate".into(),
                    action_id: "rate".into(),
                },
            ],
        );
        def.id = "bp".into();
        s.run_action(&def);
        let toast = s.status_toast.clone().unwrap();
        assert!(
            toast.contains("step 2") && toast.contains("plugin") && toast.contains("3 items"),
            "{toast}"
        );
        assert!(!s.actions.running, "nothing started");
        for n in [1, 2, 3] {
            assert_eq!(rating_of_item(&s, n), 0, "item {n} untouched");
        }
        assert_eq!(s.undo.undo_len(), 0);
        // Within the limit the same action runs.
        s.actions.sync_max_items = 3;
        s.run_action(&def);
        assert_eq!(rating_of_item(&s, 1), 5);
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn item_edits_are_refused_while_a_worker_writes_for_an_action() {
        let (mut s, dir) = live("g7-edit-during-run");
        let both = ids(&[1, 2]);
        // A worker segment of "Rating 3" is in flight over items 1 and 2.
        s.actions.running = true;
        s.actions.worker_in_flight = true;
        s.actions.run_label = "Rating 3".into();
        s.apply_items_rating(&both, 5);
        assert_eq!(rating_of_item(&s, 1), 0, "the UI edit was not applied");
        assert!(
            s.status_toast.clone().unwrap().contains("Rating 3"),
            "{:?}",
            s.status_toast
        );
        assert_eq!(s.undo.undo_len(), 0, "and it recorded no undo step");
        assert!(
            s.apply_items_add_tag(&both, "late").is_none(),
            "tagging is refused too"
        );
        assert!(!s.apply_items_trash(&both));
        // Once the worker's result is taken the UI may edit again.
        s.clear_running();
        s.apply_items_rating(&both, 5);
        assert_eq!(rating_of_item(&s, 1), 5);
        assert_eq!(s.undo.undo_len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// QS2 / QS3 against a REAL worker segment (not a hand-set flag): a big run holds the
    /// writer, interactive item edits are refused with the Action-running cause (never
    /// "Read-only mode"), and automated work (queued imports, auto-tag results) waits for the
    /// run and then goes through instead of being dropped.
    #[test]
    fn automated_work_waits_for_a_real_worker_segment_and_interactive_edits_are_refused() {
        let (mut s, dir) = live("g7-real-worker");
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut s,
            &[crate::prompt_tags::PLUGIN_ID],
        );
        s.waker = Some(Arc::new(|| {}));
        s.actions.sync_max_items = 2;
        select(&mut s, &[1, 2, 3, 4]);
        let mut def = ActionDef::new("Rate", vec![ActionStep::SetRating { rating: 5 }]);
        def.id = "rate".into();
        let lib = s.live_library.clone().unwrap();
        let library_path = lib.db_path.clone();
        lib.with_db_locked_for_test(|| {
            s.run_action(&def);
            assert!(
                s.actions.worker_in_flight,
                "a real worker segment is in flight"
            );
            // Interactive item edit: refused, with the cause.
            s.apply_items_rating(&ids(&[5]), 2);
            assert!(
                s.status_toast
                    .clone()
                    .unwrap()
                    .starts_with("An Action is running"),
                "{:?}",
                s.status_toast
            );
            // The same refusal for MCP / app-control callers: an error naming the Action.
            let result = crate::app_control::apply_app_action_with_origin(
                &mut s,
                AppAction::MutateItems {
                    item_ids: Some(vec![5]),
                    rating: Some(3),
                    favourite: None,
                    seen: None,
                    add_tags: vec![],
                    remove_tags: vec![],
                    rename: None,
                    annotation: None,
                    url: None,
                    add_folder: None,
                    trash: None,
                    restore: None,
                },
                crate::app_control::ActionOrigin::Mcp,
            );
            assert!(!result.ok);
            assert_eq!(result.message, DesktopState::ACTION_RUNNING_ERROR);
            // An import started now waits in the queue, and the poll does not start it yet.
            s.start_import(vec![std::path::PathBuf::from("/queued/a.png")], None);
            assert_eq!(s.auto_import.queued_len(), 1);
            s.sync_auto_import(std::time::Instant::now());
            assert_eq!(
                s.auto_import.queued_len(),
                1,
                "not popped (and lost) mid-run"
            );
            // A preview can finish, but it can never write over the worker.
            crate::tag_review::tests::seed_ready(&mut s, ItemId(5), "from-prompt");
            s.save_reviewed_tags();
            assert!(!s.saving_review());
            assert!(s.tag_review.is_some());
        });
        settle(&mut s);
        assert!(!s.actions.worker_in_flight);
        assert!(
            lib.get_item_detail(ItemId(5))
                .unwrap()
                .unwrap()
                .0
                .tags
                .is_empty()
        );
        s.save_reviewed_tags();
        crate::tag_review::tests::settle(&mut s);
        assert!(s.tag_review.is_none());
        let tagged = lib
            .get_item_detail(ItemId(5))
            .unwrap()
            .unwrap()
            .0
            .tags
            .len();
        assert_eq!(tagged, 1, "the deferred auto-tag landed");
        // …and starts the queued import.
        s.sync_auto_import(std::time::Instant::now());
        assert_eq!(
            s.auto_import.queued_len(),
            0,
            "the queued import ran after the run"
        );
        assert_eq!(s.live_library.as_ref().unwrap().db_path, library_path);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn install_other_library(s: &mut DesktopState, tag: &str) -> std::path::PathBuf {
        let (lib, dir) = crate::library::tests::seeded_library(tag);
        let boot = lib.bootstrap().unwrap();
        s.install_library(Arc::new(lib), boot);
        dir
    }

    /// S4: the auto-tag inbox and generation belong to the state. Another state installing a
    /// library (another window, a parallel test) used to bump the process-wide generation and
    /// drop this state's waiting results; one state's inbox was also drained by any other.
    #[test]
    fn auto_tag_results_are_per_state_and_survive_another_states_library_switch() {
        let (mut a, dir_a) = live("s4-a");
        let (mut b, dir_b) = live("s4-b");
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut a,
            &[crate::prompt_tags::PLUGIN_ID],
        );
        b.prefs
            .enabled_plugins
            .push(crate::prompt_tags::PLUGIN_ID.to_string());
        crate::tag_review::tests::seed_ready(&mut a, ItemId(5), "from-prompt");
        crate::tag_review::tests::seed_ready(&mut b, ItemId(6), "for-b");
        let other_dir = install_other_library(&mut b, "s4-b2");
        assert!(
            b.tag_review.is_none(),
            "B cannot keep a preview from its previous library"
        );
        a.save_reviewed_tags();
        crate::tag_review::tests::settle(&mut a);
        let tags = |s: &DesktopState, id: u32| {
            s.live_library
                .as_ref()
                .unwrap()
                .get_item_detail(ItemId(id))
                .unwrap()
                .unwrap()
                .0
                .tags
                .len()
        };
        assert_eq!(tags(&a, 5), 1, "not dropped by B's switch");
        assert_eq!(tags(&a, 6), 0, "B's batch was not applied to A");
        // B's own batch was for B's library before the switch: it is stale there now.
        assert!(!b.drain_auto_tag());
        assert_eq!(
            tags(&b, 6),
            0,
            "a scan of the previous library is never applied"
        );
        for d in [dir_a, dir_b, other_dir] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A library switch continues the state's Actions identity with the next epoch (the bump
    /// used to land on the state that was replaced right after).
    #[test]
    fn installing_a_library_advances_the_actions_epoch_of_the_new_state() {
        let (mut s, dir) = live("s4-epoch");
        let (owner, epoch) = (s.actions.owner, s.actions.library_epoch);
        let other = install_other_library(&mut s, "s4-epoch2");
        assert_eq!(s.actions.owner, owner);
        assert_eq!(s.actions.library_epoch, epoch + 1);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other);
    }

    fn plugin_action_file(s: &mut DesktopState, dir: &std::path::Path) -> std::path::PathBuf {
        let mut def = ActionDef::new(
            "Runs a plugin",
            vec![ActionStep::RunPlugin {
                plugin_id: "some-plugin".into(),
                action_id: "go".into(),
            }],
        );
        def.id = "pl".into();
        s.actions.list = vec![def];
        let path = dir.join("plugin-action.json");
        s.export_action_file("pl", &path);
        s.actions.list.clear();
        path
    }

    #[test]
    fn a_plugin_import_waits_for_the_manifest_snapshot_before_confirmation() {
        let (mut s, dir) = live("import-wait");
        s.ensure_actions_loaded();
        let path = plugin_action_file(&mut s, &dir);
        s.plugin_starting = true;
        s.import_action_file(&path);
        assert!(s.actions.pending_import.is_none());
        assert!(!s.actions.notice.as_ref().unwrap().contains("not installed"));
        assert!(crate::plugins::drain_plugin_scan(&mut s));
        assert!(s.actions.pending_import.is_some());
        assert!(s.actions.list.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_imported_action_that_runs_a_plugin_waits_for_confirmation() {
        let (mut s, dir) = live("g-import-confirm");
        s.ensure_actions_loaded();
        let path = plugin_action_file(&mut s, &dir);
        s.import_action_file(&path);
        assert!(
            s.actions.list.is_empty(),
            "nothing is added before the user agrees"
        );
        assert!(s.actions.pending_import.is_some());
        let notice = s.actions.notice.clone().unwrap();
        assert!(
            notice.contains("some-plugin") && notice.contains("trust"),
            "{notice}"
        );
        // Cancel drops it.
        s.cancel_pending_import();
        assert!(s.actions.list.is_empty() && s.actions.pending_import.is_none());
        // Confirm adds it.
        s.import_action_file(&path);
        s.confirm_pending_import();
        assert_eq!(s.actions.list.len(), 1);
        assert!(s.actions.pending_import.is_none());
        assert!(
            s.actions
                .notice
                .clone()
                .unwrap()
                .starts_with("Imported 1 action")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_save_leaves_the_action_list_untouched() {
        let (mut s, dir) = live("g-import-save-fails");
        s.ensure_actions_loaded();
        let lib = s.live_library.clone().unwrap();
        let plain = {
            let mut def = ActionDef::new("Plain", vec![ActionStep::SetRating { rating: 2 }]);
            def.id = "pa".into();
            s.actions.list = vec![def];
            let path = dir.join("plain.json");
            s.export_action_file("pa", &path);
            s.actions.list.clear();
            path
        };
        {
            let other = rusqlite::Connection::open(&lib.db_path).expect("second connection");
            other
                .execute_batch(
                    "CREATE TRIGGER no_meta_insert BEFORE INSERT ON schema_meta
                       BEGIN SELECT RAISE(ABORT, 'disk full'); END;
                     CREATE TRIGGER no_meta_update BEFORE UPDATE ON schema_meta
                       BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }
        s.import_action_file(&plain);
        assert!(
            s.actions.list.is_empty(),
            "the panel must not show an action that is not saved"
        );
        assert!(
            s.actions
                .notice
                .clone()
                .unwrap()
                .starts_with("Import failed")
        );
        assert!(s.status_toast.clone().unwrap().contains("Could not save"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
