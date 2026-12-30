//! Preference groups added by the Preferences overhaul (Sidebar, Controls, Preview,
//! Notifications, Password, Auto-Import, AI Models, Developer).
//!
//! Each group is its own `#[serde(default)]` struct so an older `desktop_settings.json` that
//! lacks the field still loads, and every field here has a real consumer: the sidebar, the grid,
//! the viewer, the toast gate, the lock screen, the auto-import watcher, the assistant or the
//! Developer tools card.

use serde::{Deserialize, Serialize};

// ── Sidebar ──────────────────────────────────────────────────────────────────────────────

/// How sibling folders are ordered in the sidebar tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderTreeSort {
    /// The library's own order, then name (the historical behaviour).
    #[default]
    Manual,
    Name,
    MostItems,
    Recent,
}

impl FolderTreeSort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Name => "Name",
            Self::MostItems => "Most Items",
            Self::Recent => "Recently Modified",
        }
    }
}

/// What a double click on a sidebar folder does (after the first click opened it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderDoubleClick {
    #[default]
    ToggleExpand,
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarPrefs {
    /// Trailing item counts on smart views and folders.
    pub show_counts: bool,
    /// The All Tags / Untagged / Duplicates / Random Folder rows.
    pub show_tools: bool,
    pub show_smart_folders: bool,
    pub show_pinned: bool,
    pub folder_sort: FolderTreeSort,
    pub folder_double_click: FolderDoubleClick,
}

impl Default for SidebarPrefs {
    fn default() -> Self {
        Self {
            show_counts: true,
            show_tools: true,
            show_smart_folders: true,
            show_pinned: true,
            folder_sort: FolderTreeSort::Manual,
            folder_double_click: FolderDoubleClick::ToggleExpand,
        }
    }
}

// ── Controls ─────────────────────────────────────────────────────────────────────────────

/// What a double click on a grid or list item does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemDoubleClick {
    #[default]
    OpenViewer,
    OpenDefaultApp,
    RevealInFileManager,
    Nothing,
}

impl ItemDoubleClick {
    pub const ALL: [ItemDoubleClick; 4] = [
        Self::OpenViewer,
        Self::OpenDefaultApp,
        Self::RevealInFileManager,
        Self::Nothing,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenViewer => "Open Viewer",
            Self::OpenDefaultApp => "Default App",
            Self::RevealInFileManager => "Reveal",
            Self::Nothing => "Nothing",
        }
    }
}

/// How a folder card or sidebar folder row is opened with the mouse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderOpenClick {
    /// One click opens the folder (the historical behaviour).
    #[default]
    SingleClick,
    /// A single click does nothing; a double click opens it.
    DoubleClick,
}

impl FolderOpenClick {
    pub const ALL: [FolderOpenClick; 2] = [Self::SingleClick, Self::DoubleClick];

    pub fn label(self) -> &'static str {
        match self {
            Self::SingleClick => "Single Click",
            Self::DoubleClick => "Double Click",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlPrefs {
    pub item_double_click: ItemDoubleClick,
    /// Click needed to open a folder card (grid) or folder row (sidebar tree).
    pub open_folders: FolderOpenClick,
    /// Multiplier on mouse-wheel scrolling in the item grid (`0.5..=3.0`).
    pub grid_wheel_speed: f32,
}

impl Default for ControlPrefs {
    fn default() -> Self {
        Self {
            item_double_click: ItemDoubleClick::OpenViewer,
            open_folders: FolderOpenClick::SingleClick,
            grid_wheel_speed: 1.0,
        }
    }
}

impl ControlPrefs {
    pub const WHEEL_SPEEDS: [(&'static str, f32); 4] = [
        ("Slow", 0.5),
        ("Normal", 1.0),
        ("Fast", 1.5),
        ("Faster", 2.5),
    ];

    /// The wheel multiplier, clamped so a hand-edited file cannot freeze or overshoot the grid.
    pub fn wheel_speed(&self) -> f32 {
        if self.grid_wheel_speed.is_finite() {
            self.grid_wheel_speed.clamp(0.25, 4.0)
        } else {
            1.0
        }
    }
}

// ── Preview ──────────────────────────────────────────────────────────────────────────────

/// The backdrop behind the media in the full-screen viewer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewerBackground {
    /// The original near-black room.
    #[default]
    Dark,
    Black,
    Gray,
    Light,
    Checker,
}

impl ViewerBackground {
    pub const ALL: [ViewerBackground; 5] = [
        Self::Dark,
        Self::Black,
        Self::Gray,
        Self::Light,
        Self::Checker,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Black => "Black",
            Self::Gray => "Gray",
            Self::Light => "Light",
            Self::Checker => "Checkerboard",
        }
    }

    /// `(r, g, b)` of the stage backdrop.
    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Dark => (5, 5, 8),
            Self::Black => (0, 0, 0),
            Self::Gray => (128, 128, 128),
            Self::Light => (244, 244, 246),
            Self::Checker => (175, 175, 175),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewPrefs {
    pub background: ViewerBackground,
    /// Start a video playing as soon as the viewer shows it.
    pub video_autoplay: bool,
}

impl Default for PreviewPrefs {
    fn default() -> Self {
        Self {
            background: ViewerBackground::Dark,
            video_autoplay: true,
        }
    }
}

// ── Notifications ────────────────────────────────────────────────────────────────────────

/// The categories of transient toast the Notifications card can silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyKind {
    Import,
    Duplicates,
    EagleSync,
    AutoImport,
    AutoTag,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationPrefs {
    pub import_done: bool,
    pub duplicates: bool,
    pub eagle_sync: bool,
    pub auto_import: bool,
    pub auto_tag: bool,
}

impl Default for NotificationPrefs {
    fn default() -> Self {
        Self {
            import_done: true,
            duplicates: true,
            eagle_sync: true,
            auto_import: true,
            auto_tag: true,
        }
    }
}

impl NotificationPrefs {
    pub fn allows(&self, kind: NotifyKind) -> bool {
        match kind {
            NotifyKind::Import => self.import_done,
            NotifyKind::Duplicates => self.duplicates,
            NotifyKind::EagleSync => self.eagle_sync,
            NotifyKind::AutoImport => self.auto_import,
            NotifyKind::AutoTag => self.auto_tag,
        }
    }
}

impl crate::state::DesktopState {
    /// Shows `message` as the status toast unless Notifications silences `kind`.
    pub fn notify(&mut self, kind: NotifyKind, message: String) {
        if self.prefs.notifications.allows(kind) {
            self.status_toast_filter = None;
            self.status_toast = Some(message);
        }
    }
}

// ── Password ─────────────────────────────────────────────────────────────────────────────

/// The library lock. Only a salted argon2id PHC string is stored (see `app_lock`). It is a
/// screen lock for the app window, not encryption of the library files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LockPrefs {
    /// `$argon2id$…` PHC string, `None` when no password is set.
    pub password_hash: Option<String>,
    /// Lock again whenever Suzaku hides to the tray.
    pub lock_on_hide: bool,
}

// ── Auto-Import ──────────────────────────────────────────────────────────────────────────

/// One watched folder: files that appear in it are imported into the library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedFolder {
    pub path: String,
    pub enabled: bool,
    /// Absent in older preferences. These watches keep their original unfiled behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<WatchRules>,
}

/// A configured watch belongs to one database and adopted library. Never interpret
/// a local folder ID or apply a tag list in whichever library happens to be open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRules {
    pub database: std::path::PathBuf,
    pub adopted: Option<std::path::PathBuf>,
    pub target: Option<WatchTarget>,
    pub mirror: bool,
    pub tags: Vec<String>,
}

/// Local folders may have no Eagle ID and SQLite can reuse deleted row IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchTarget {
    pub id: u32,
    pub name: String,
    pub parent: Option<u32>,
    pub eagle_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoImportPrefs {
    pub folders: Vec<WatchedFolder>,
}

// ── Autotagger ───────────────────────────────────────────────────────────────────────────

/// The Autotagger plugin's settings (Plugins button → Autotagger). The tuning itself (thresholds, label
/// policy, …) lives in the tagger's own config file, not here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaggerPrefs {
    /// Where the tagger is installed; empty = the default (`D:\Suzaku\autotag` on Windows).
    pub install_dir: String,
    /// Run a nightly pass from inside Suzaku (only while Suzaku is open). Off by default.
    pub schedule_enabled: bool,
    /// Local time of the nightly pass, `HH:MM`.
    pub schedule_time: String,
    /// Also tag videos after the images.
    pub schedule_videos: bool,
    /// The local date (`YYYY-MM-DD`) of the last scheduled start, so it runs once a day.
    pub last_scheduled: String,
}

impl Default for TaggerPrefs {
    fn default() -> Self {
        Self {
            install_dir: String::new(),
            schedule_enabled: false,
            schedule_time: "03:00".to_string(),
            schedule_videos: false,
            last_scheduled: String::new(),
        }
    }
}

// ── AI Models ────────────────────────────────────────────────────────────────────────────

/// One model provider account. The API key itself is never in the settings file: it lives in
/// the operating system's keychain (`key_hint` only remembers its last four characters for the
/// UI), or is read from the environment variable `api_key_env` names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key_env: String,
    pub models: Vec<String>,
    /// The registry row this account came from (`openai`, `ollama`, … or `custom`). Empty on an
    /// account saved before the registry existed: such an account is treated as `custom`.
    pub kind: String,
    /// `…1234` when a key is saved in the keychain, empty otherwise.
    pub key_hint: String,
}

impl AiProvider {
    /// The registry row, `custom` for an unknown or empty kind.
    pub fn spec(&self) -> &'static phoenix_ai::providers::ProviderSpec {
        phoenix_ai::providers::find(&self.kind).unwrap_or_else(phoenix_ai::providers::custom)
    }
}

/// A `(provider id, model)` pick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

/// A GGUF model file the user pointed at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomLocalModel {
    pub name: String,
    pub model_path: String,
    /// The multimodal projector for a vision model, empty for text only.
    pub mmproj_path: String,
}

/// Where local models and the llama.cpp runtime live, and which ones the user added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalModelPrefs {
    /// The folder downloaded models go in; empty means the default inside the data folder.
    pub models_dir: String,
    /// `auto`, `cpu`, `vulkan` or `cuda`.
    pub backend: String,
    /// A `llama-server` the user supplies instead of the managed one; empty means managed.
    pub server_path: String,
    pub custom: Vec<CustomLocalModel>,
    /// Context window the managed server starts with.
    pub ctx_size: u32,
}

impl Default for LocalModelPrefs {
    fn default() -> Self {
        Self {
            models_dir: String::new(),
            backend: "auto".to_string(),
            server_path: String::new(),
            custom: Vec::new(),
            ctx_size: 8192,
        }
    }
}

fn default_ocr_enabled() -> bool {
    true
}

/// On-device image text (OCR) indexing preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OcrPrefs {
    /// Run background native OS OCR on still images automatically.
    #[serde(default = "default_ocr_enabled")]
    pub enabled: bool,
    /// Explicit Linux Tesseract language packs (e.g. `["eng", "jpn"]`).
    /// Empty means automatic detection of installed language packs. Ignored on macOS and Windows.
    #[serde(default)]
    pub languages: Vec<String>,
}

impl Default for OcrPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            languages: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AiModelPrefs {
    pub providers: Vec<AiProvider>,
    /// The assistant-chat model.
    pub default_language: Option<ModelRef>,
    /// The vision / captioning model. Library images are only ever sent to the provider
    /// picked here, and only for this task.
    pub default_vision: Option<ModelRef>,
    /// The embeddings model.
    pub default_embeddings: Option<ModelRef>,
    pub local: LocalModelPrefs,
    /// On-device OCR indexing settings.
    pub ocr: OcrPrefs,
}

pub use phoenix_db::layout::BackupPrefs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_groups_load_with_defaults() {
        let prefs: crate::state::DesktopPreferences =
            serde_json::from_str(r#"{"dark": false}"#).expect("old file loads");
        assert!(!prefs.dark);
        assert_eq!(prefs.sidebar, SidebarPrefs::default());
        assert_eq!(prefs.controls, ControlPrefs::default());
        assert_eq!(prefs.preview, PreviewPrefs::default());
        assert!(prefs.notifications.allows(NotifyKind::Import));
        assert!(prefs.lock.password_hash.is_none());
        assert!(prefs.auto_import.folders.is_empty());
        assert_eq!(prefs.backup, BackupPrefs::default());
    }

    #[test]
    fn partial_groups_keep_unset_fields_at_defaults() {
        let sidebar: SidebarPrefs = serde_json::from_str(r#"{"show_counts": false}"#).unwrap();
        assert!(!sidebar.show_counts);
        assert!(sidebar.show_pinned && sidebar.show_tools);
    }

    #[test]
    fn ai_model_prefs_preserves_legacy_default_embeddings_round_trip() {
        let raw = r#"{
            "ai_models": {
                "providers": [{
                    "id": "openai",
                    "name": "OpenAI",
                    "base_url": "https://api.openai.com/v1",
                    "api_key_env": "",
                    "models": ["gpt-4o", "text-embedding-3-small"],
                    "kind": "openai",
                    "key_hint": "…1234"
                }],
                "default_language": { "provider": "openai", "model": "gpt-4o" },
                "default_embeddings": { "provider": "openai", "model": "text-embedding-3-small" }
            }
        }"#;
        let prefs: crate::state::DesktopPreferences =
            serde_json::from_str(raw).expect("prefs with default_embeddings deserialize");
        assert_eq!(
            prefs.ai_models.default_embeddings,
            Some(ModelRef {
                provider: "openai".into(),
                model: "text-embedding-3-small".into(),
            })
        );
        let serialized = serde_json::to_string(&prefs).expect("prefs re-serialize");
        let reparsed: crate::state::DesktopPreferences =
            serde_json::from_str(&serialized).expect("reparsed prefs deserialize");
        assert_eq!(
            reparsed.ai_models.default_embeddings,
            prefs.ai_models.default_embeddings
        );
    }

    #[test]
    fn wheel_speed_is_clamped() {
        let speed = |v: f32| {
            ControlPrefs {
                grid_wheel_speed: v,
                ..ControlPrefs::default()
            }
            .wheel_speed()
        };
        assert_eq!(speed(f32::NAN), 1.0);
        assert_eq!(speed(99.0), 4.0);
        assert_eq!(speed(0.0), 0.25);
    }

    #[test]
    fn viewer_background_serde_round_trips_all_variants() {
        for (variant, expected_json) in [
            (ViewerBackground::Dark, r#""Dark""#),
            (ViewerBackground::Black, r#""Black""#),
            (ViewerBackground::Gray, r#""Gray""#),
            (ViewerBackground::Light, r#""Light""#),
            (ViewerBackground::Checker, r#""Checker""#),
        ] {
            let encoded = serde_json::to_string(&variant).expect("serialize");
            assert_eq!(encoded, expected_json);
            let decoded: ViewerBackground = serde_json::from_str(&encoded).expect("deserialize");
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn ocr_prefs_backward_compatible_defaults_and_languages_round_trip() {
        // Legacy prefs without `languages` deserialize into automatic mode (empty list).
        let legacy: OcrPrefs = serde_json::from_str(r#"{"enabled": true}"#).expect("legacy ocr");
        assert!(legacy.enabled);
        assert!(legacy.languages.is_empty());

        let empty: OcrPrefs = serde_json::from_str(r#"{}"#).expect("empty ocr");
        assert_eq!(empty, OcrPrefs::default());

        let custom = OcrPrefs {
            enabled: false,
            languages: vec!["eng".to_string(), "jpn".to_string()],
        };
        let encoded = serde_json::to_string(&custom).expect("serialize ocr");
        let decoded: OcrPrefs = serde_json::from_str(&encoded).expect("deserialize ocr");
        assert_eq!(decoded, custom);
    }
}
