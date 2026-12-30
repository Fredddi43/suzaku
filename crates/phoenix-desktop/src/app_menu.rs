//! The hamburger app menu at the window's top-left: Library, File, Edit, Find, Organize, View,
//! Plugin and Help flyouts, then Preferences…, Lock Now, About Suzaku and Quit.
//!
//! The menu is drawn in-app (not a native popup) so it looks and behaves the same on every
//! platform and can be tested headlessly. Every entry is a [`MenuAction`] that calls an existing
//! app action; entries whose feature does not exist are simply absent. Labels, enabled state and
//! shortcut hints are computed from [`DesktopState`] each time the menu opens, so rebinding a
//! shortcut in Preferences is reflected here.

use std::path::PathBuf;

use rune::{Align, El, Side, Transition, Tx, col, el, icon, row, text};

use crate::assets;
use crate::command_palette::{PaletteAction, run_palette_action};
use crate::state::{DesktopState, LayoutMode, SettingsTab, ShortcutAction};
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_CONTROL, TYPE_CONTROL_MEDIUM, TYPE_MICRO, TYPE_MICRO_SEMIBOLD, TYPE_SUBHEAD,
    TYPE_TITLE, rgba,
};

/// Key of the hamburger button: the root popover anchors under it.
pub const MENU_BUTTON_KEY: &str = "app-menu-button";

/// Most recent libraries listed in Library → Recent.
const RECENT_LIBRARIES_SHOWN: usize = 8;
/// Most installed plugins listed in Plugin.
const PLUGINS_SHOWN: usize = 10;

const ROOT_W: f32 = 236.0;
const FLYOUT_W: f32 = 272.0;
const ROW_H: f32 = 30.0;
/// Width of the leading icon / check column of every menu row.
const ROOT_ICON: f32 = 15.0;

/// Non-persisted menu state.
#[derive(Clone, Default)]
pub struct AppMenuRuntime {
    pub open: bool,
    /// The section whose flyout is showing.
    pub section: Option<MenuSection>,
    pub about_open: bool,
    /// Keyboard cursor in the root list: the sections, then the footer rows.
    pub cursor: Option<usize>,
    /// Keyboard cursor inside the open flyout (an index into `section_entries`).
    pub flyout_cursor: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuSection {
    Library,
    File,
    Edit,
    Find,
    Organize,
    View,
    Plugin,
    Help,
}

impl MenuSection {
    pub const ALL: [MenuSection; 8] = [
        Self::Library,
        Self::File,
        Self::Edit,
        Self::Find,
        Self::Organize,
        Self::View,
        Self::Plugin,
        Self::Help,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::File => "File",
            Self::Edit => "Edit",
            Self::Find => "Find",
            Self::Organize => "Organize",
            Self::View => "View",
            Self::Plugin => "Plugin",
            Self::Help => "Help",
        }
    }

    pub fn localized_label(self, locale: phoenix_core::Locale) -> &'static str {
        let key = match self {
            Self::Library => "menu.library",
            Self::File => "menu.file",
            Self::Edit => "menu.edit",
            Self::Find => "menu.find",
            Self::Organize => "menu.organize",
            Self::View => "menu.view",
            Self::Plugin => "menu.plugin",
            Self::Help => "menu.help",
        };
        phoenix_core::tr(locale, key)
    }

    fn glyph(self) -> &'static rune::Icon {
        match self {
            Self::Library => &assets::FOLDER_OPEN,
            Self::File => &assets::IMPORT,
            Self::Edit => &assets::UNDO,
            Self::Find => &assets::SEARCH,
            Self::Organize => &assets::TAG_ICON,
            Self::View => &assets::GRID_LAYOUT,
            Self::Plugin => &assets::PUZZLE,
            Self::Help => &assets::INFO_CIRCLE,
        }
    }
}

/// What one menu row does. Each variant maps onto an action that already exists elsewhere.
#[derive(Debug, Clone, PartialEq)]
pub enum MenuAction {
    Palette(PaletteAction),
    OpenLibrary,
    ImportFromApp,
    RecentLibrary(PathBuf),
    RevealLibrary,
    BackupLibraryNow,
    RestoreFromBackup,
    ImportFolder,
    ImportEaglePack,
    ImportPureRef,
    ExportEaglePack,
    PasteImport,
    SelectAll,
    CopyPath,
    DeleteSelection,
    FocusSearch,
    OpenTags,
    NewFolder,
    ToggleSidebar,
    TogglePlugin(String),
    RunPluginAction(String, String),
    ManagePlugins,
    ReloadPlugins,
    About,
    Preferences,
    LockNow,
    Quit,
}

/// One row of a flyout.
#[derive(Debug, Clone, PartialEq)]
pub enum MenuEntry {
    Item {
        label: String,
        hint: Option<String>,
        enabled: bool,
        checked: Option<bool>,
        action: MenuAction,
    },
    Separator,
    /// A small heading for the rows below (stands in for a nested submenu).
    Caption(String),
}

impl MenuEntry {
    fn item(label: impl Into<String>, action: MenuAction) -> Self {
        Self::Item {
            label: label.into(),
            hint: None,
            enabled: true,
            checked: None,
            action,
        }
    }

    fn hint(mut self, text: impl Into<String>) -> Self {
        if let Self::Item { hint, .. } = &mut self {
            *hint = Some(text.into());
        }
        self
    }

    fn enabled(mut self, on: bool) -> Self {
        if let Self::Item { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }

    fn checked(mut self, on: bool) -> Self {
        if let Self::Item { checked, .. } = &mut self {
            *checked = Some(on);
        }
        self
    }
}

/// A chord as this platform writes it: `Ctrl+Shift+Z` on Windows and Linux, `⇧⌘Z` on macOS
/// (where the stored `ctrl` flag means Cmd).
fn chord_label(chord: &crate::state::KeyChord, mac: bool) -> String {
    let key = chord.key.as_str();
    if mac {
        let mut out = String::new();
        if chord.alt {
            out.push('⌥');
        }
        if chord.shift {
            out.push('⇧');
        }
        if chord.ctrl {
            out.push('⌘');
        }
        out.push_str(key);
        out
    } else {
        chord.display_label()
    }
}

#[cfg(test)]
pub(crate) fn chord_label_for_tests(chord: &crate::state::KeyChord, mac: bool) -> String {
    chord_label(chord, mac)
}

fn platform_chord_label(chord: &crate::state::KeyChord) -> String {
    chord_label(chord, cfg!(target_os = "macos"))
}

fn shortcut_hint(state: &DesktopState, action: ShortcutAction) -> String {
    platform_chord_label(&state.shortcut_for(action))
}

/// The hint of a fixed (not rebindable) primary-modifier chord such as Ctrl/Cmd+Z.
fn primary_hint(key: &str, shift: bool) -> String {
    platform_chord_label(&crate::state::KeyChord {
        key: key.to_string(),
        ctrl: true,
        shift,
        alt: false,
    })
}

fn palette(action: PaletteAction) -> MenuAction {
    MenuAction::Palette(action)
}

fn file_label(path: &str) -> String {
    std::path::Path::new(path)
        .file_stem()
        .or_else(|| std::path::Path::new(path).file_name())
        .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
}

/// The entries of `section` for the current state.
pub fn section_entries(state: &DesktopState, section: MenuSection) -> Vec<MenuEntry> {
    use MenuEntry as E;
    let has_library = state.live_library.is_some();
    let selected = state.selection_count();
    let writable = !state.is_read_only();
    let can_edit = writable && state.can_edit_viewer_image();
    match section {
        MenuSection::Library => {
            let active = state.active_library_path();
            let mut entries = vec![
                E::item(state.tr("menu.open_library"), MenuAction::OpenLibrary),
                E::item(
                    state.tr("settings.import_from_another_app"),
                    MenuAction::ImportFromApp,
                ),
            ];
            let recent: Vec<&String> = state
                .prefs
                .recent_libraries
                .iter()
                .filter(|p| {
                    active
                        .as_ref()
                        .is_none_or(|a| a.to_string_lossy() != p.as_str())
                })
                .take(RECENT_LIBRARIES_SHOWN)
                .collect();
            if !recent.is_empty() {
                entries.push(E::Separator);
                entries.push(E::Caption("Recent".to_string()));
                for path in recent {
                    entries.push(E::item(
                        file_label(path),
                        MenuAction::RecentLibrary(PathBuf::from(path)),
                    ));
                }
            }
            entries.push(E::Separator);
            entries.push(
                E::item("Reveal in File Manager", MenuAction::RevealLibrary)
                    .enabled(active.is_some()),
            );
            entries.push(E::Separator);
            entries.push(
                E::item("Back Up Library Now", MenuAction::BackupLibraryNow)
                    .enabled(has_library && state.backup.create_job.is_none()),
            );
            entries.push(
                E::item("Restore from Backup…", MenuAction::RestoreFromBackup)
                    .enabled(has_library && writable),
            );
            if state.has_adopted_eagle_library() {
                entries.push(E::item(
                    "Sync from Another App…",
                    palette(PaletteAction::SyncFromApp),
                ));
                entries.push(
                    E::item("Sync to Another App…", palette(PaletteAction::SyncToEagle))
                        .enabled(writable),
                );
            }
            entries
        }
        MenuSection::File => vec![
            E::item("Import Files…", palette(PaletteAction::ImportFiles))
                .hint(shortcut_hint(state, ShortcutAction::ImportFiles))
                .enabled(has_library && writable),
            E::item("Import Folder…", MenuAction::ImportFolder).enabled(has_library && writable),
            E::item("Import .eaglepack…", MenuAction::ImportEaglePack)
                .enabled(has_library && writable),
            E::item("Import PureRef (.pur)…", MenuAction::ImportPureRef)
                .enabled(has_library && writable),
            E::item("Import from Clipboard", MenuAction::PasteImport)
                .hint(primary_hint("V", false))
                .enabled(has_library && writable),
            E::Separator,
            E::Caption("Export Selection".to_string()),
            E::item("Original Files…", palette(PaletteAction::ExportFiles)).enabled(selected > 0),
            E::item("Metadata as CSV…", palette(PaletteAction::ExportCsv)).enabled(selected > 0),
            E::item(
                "Catalog as Markdown…",
                palette(PaletteAction::ExportMarkdown),
            )
            .enabled(selected > 0),
            E::item("Archive (.eaglepack)…", MenuAction::ExportEaglePack).enabled(selected > 0),
        ],
        MenuSection::Edit => vec![
            E::item("Undo", palette(PaletteAction::Undo)).hint(primary_hint("Z", false)),
            E::item("Redo", palette(PaletteAction::Redo)).hint(primary_hint("Z", true)),
            E::Separator,
            E::item("Select All", MenuAction::SelectAll)
                .hint(primary_hint("A", false))
                .enabled(!state.store.is_empty()),
            E::item("Copy File Path", MenuAction::CopyPath).enabled(selected > 0),
            E::item("Paste Files, Image or URL", MenuAction::PasteImport)
                .hint(primary_hint("V", false))
                .enabled(has_library && writable),
            E::item("Move to Trash", MenuAction::DeleteSelection)
                .hint("Del")
                .enabled(selected > 0 && writable && !state.trash_view),
            E::Separator,
            E::Caption("Image (open in the viewer)".to_string()),
            E::item("Rotate Right", palette(PaletteAction::RotateImageCw))
                .hint(shortcut_hint(state, ShortcutAction::RotateImage))
                .enabled(can_edit),
            E::item("Rotate Left", palette(PaletteAction::RotateImageCcw))
                .hint(shortcut_hint(state, ShortcutAction::RotateImageLeft))
                .enabled(can_edit),
            E::item(
                "Flip Horizontally",
                palette(PaletteAction::FlipImageHorizontal),
            )
            .hint(shortcut_hint(state, ShortcutAction::FlipHorizontal))
            .enabled(can_edit),
            E::item("Flip Vertically", palette(PaletteAction::FlipImageVertical))
                .hint(shortcut_hint(state, ShortcutAction::FlipVertical))
                .enabled(can_edit),
            E::item("Crop…", palette(PaletteAction::CropImage))
                .hint(shortcut_hint(state, ShortcutAction::CropImage))
                .enabled(can_edit),
            E::item("Reset Image Edits", palette(PaletteAction::ResetImageEdits))
                .hint(shortcut_hint(state, ShortcutAction::ResetImageEdits))
                .enabled(can_edit),
        ],
        MenuSection::Find => vec![
            E::item("Search…", MenuAction::FocusSearch)
                .hint(shortcut_hint(state, ShortcutAction::FocusSearch)),
            E::item("Quick Switcher…", palette(PaletteAction::OpenQuickSwitcher))
                .hint(shortcut_hint(state, ShortcutAction::QuickSwitcher)),
            E::Separator,
            E::item("Search by Image…", palette(PaletteAction::SearchByImage)).enabled(has_library),
            E::item(
                "Find Similar to Selection",
                palette(PaletteAction::FindSimilar),
            )
            .enabled(has_library && state.selected_item.is_some()),
            E::Separator,
            E::item("Find Duplicates", palette(PaletteAction::OpenDuplicates))
                .hint(primary_hint("D", true)),
            E::item(
                "Find Missing Originals",
                palette(PaletteAction::AuditOriginals),
            )
            .enabled(has_library),
            E::item("Clear All Filters", palette(PaletteAction::ClearFilters)),
        ],
        MenuSection::Organize => {
            let mut entries = vec![
                E::item("Actions…", palette(PaletteAction::OpenActions))
                    .hint(shortcut_hint(state, ShortcutAction::OpenActions)),
                E::Separator,
                E::item("All Tags", MenuAction::OpenTags),
                E::item(
                    "Auto-Tag Selection",
                    palette(PaletteAction::AutoTagSelection),
                )
                .enabled(selected > 0 && writable),
                E::Separator,
                E::item("New Folder", MenuAction::NewFolder).enabled(has_library && writable),
                E::item(
                    "Move Selection to Folder…",
                    palette(PaletteAction::QuickMove),
                )
                .hint(shortcut_hint(state, ShortcutAction::QuickMove))
                .enabled(selected > 0 && writable),
                E::Separator,
                E::Caption("Smart Folders".to_string()),
                E::item(
                    "Save Current Filters as Smart Folder…",
                    palette(PaletteAction::SaveSmartFolder),
                ),
            ];
            for (index, preset) in state.smart_folders.iter().enumerate().take(10) {
                entries.push(E::item(
                    preset.name.clone(),
                    palette(PaletteAction::SmartFolder(index)),
                ));
            }
            entries
        }
        MenuSection::View => {
            let layout = |label: &str, mode: LayoutMode| {
                E::item(label, palette(PaletteAction::SetLayout(mode)))
                    .checked(state.layout_mode == mode)
            };
            vec![
                E::Caption("Layout".to_string()),
                layout("Justified", LayoutMode::Justified),
                layout("Grid", LayoutMode::Grid),
                layout("Masonry", LayoutMode::Masonry),
                layout("List", LayoutMode::List),
                E::item("View & Layout…", palette(PaletteAction::OpenViewLayout)),
                E::Separator,
                E::item("Show Sidebar", MenuAction::ToggleSidebar)
                    .checked(!state.sidebar_collapsed),
                E::item("Show Inspector", palette(PaletteAction::ToggleInspector))
                    .hint(shortcut_hint(state, ShortcutAction::ToggleInspector))
                    .checked(state.inspector_open),
                E::item("Show Assistant", palette(PaletteAction::ToggleAssistant))
                    .hint(shortcut_hint(state, ShortcutAction::ToggleAssistant))
                    .checked(state.assistant_open),
                E::item("Show Captions", palette(PaletteAction::ToggleCaptions))
                    .hint(shortcut_hint(state, ShortcutAction::ToggleCaptions))
                    .checked(state.show_captions),
                E::Separator,
                E::item("More Columns", palette(PaletteAction::GridMoreColumns))
                    .hint(shortcut_hint(state, ShortcutAction::GridMoreColumns)),
                E::item("Fewer Columns", palette(PaletteAction::GridFewerColumns))
                    .hint(shortcut_hint(state, ShortcutAction::GridFewerColumns)),
                E::Separator,
                E::item("Always on Top", palette(PaletteAction::ToggleAlwaysOnTop))
                    .checked(state.prefs.always_on_top),
                E::item(
                    "Click-Through Overlay",
                    palette(PaletteAction::ToggleClickThrough),
                )
                .hint(shortcut_hint(state, ShortcutAction::ToggleClickThrough))
                .checked(state.click_through)
                .enabled(
                    state.click_through
                        || (crate::window_pin::overlay_supported() && !state.viewer_fullscreen),
                ),
                E::item(
                    "Increase Window Opacity",
                    palette(PaletteAction::WindowOpacityUp),
                )
                .hint(shortcut_hint(state, ShortcutAction::WindowOpacityUp))
                .enabled(crate::window_pin::overlay_supported()),
                E::item(
                    "Decrease Window Opacity",
                    palette(PaletteAction::WindowOpacityDown),
                )
                .hint(shortcut_hint(state, ShortcutAction::WindowOpacityDown))
                .enabled(crate::window_pin::overlay_supported()),
                E::item(
                    "Toggle Full Screen",
                    palette(PaletteAction::ToggleFullscreen),
                )
                .hint(shortcut_hint(state, ShortcutAction::ToggleFullscreen)),
                E::item("Toggle Dark / Light", palette(PaletteAction::ToggleTheme))
                    .hint(shortcut_hint(state, ShortcutAction::ToggleTheme)),
            ]
        }
        MenuSection::Plugin => {
            let plugins = crate::plugins::discover_plugins();
            let mut entries = Vec::new();
            if !crate::plugins::ready() {
                entries.push(E::Caption("Loading plugins…".into()));
            } else if plugins.is_empty() {
                entries.push(E::Caption("No plugins installed".to_string()));
            } else {
                entries.push(E::Caption("Installed".to_string()));
                for plugin in plugins.iter().take(PLUGINS_SHOWN) {
                    entries.push(
                        E::item(
                            plugin.name.clone(),
                            MenuAction::TogglePlugin(plugin.id.clone()),
                        )
                        .checked(crate::plugins::enabled(state, plugin)),
                    );
                }
            }
            let actions = crate::header::toolbar_plugin_actions(state);
            if !actions.is_empty() {
                entries.push(E::Separator);
                entries.push(E::Caption("Actions".to_string()));
                for (plugin_id, action_id, label) in actions {
                    entries.push(E::item(
                        label,
                        MenuAction::RunPluginAction(plugin_id, action_id),
                    ));
                }
            }
            entries.push(E::Separator);
            entries.push(E::item("Manage Plugins…", MenuAction::ManagePlugins));
            entries.push(E::item("Reload Plugins", MenuAction::ReloadPlugins));
            entries
        }
        MenuSection::Help => vec![
            E::item(
                state.tr("settings.keyboard_shortcuts"),
                palette(PaletteAction::ShowShortcuts),
            )
            .hint("?"),
            E::item(state.tr("settings.about_suzaku"), MenuAction::About),
        ],
    }
}

/// The rows below the section list: Preferences…, Lock Now, About, Quit.
pub fn footer_entries(state: &DesktopState) -> Vec<MenuEntry> {
    let quit_label = match (!state.is_locked())
        .then(|| state.updates.ready_version())
        .flatten()
    {
        Some(version) => format!("Quit & Install Suzaku {version}"),
        None => state.tr("menu.quit").to_string(),
    };
    vec![
        MenuEntry::item(state.tr("menu.preferences"), MenuAction::Preferences)
            .hint(shortcut_hint(state, ShortcutAction::OpenSettings)),
        MenuEntry::item(state.tr("lock.lock_now"), MenuAction::LockNow)
            .hint(shortcut_hint(state, ShortcutAction::LockNow)),
        MenuEntry::item(state.tr("settings.about_suzaku"), MenuAction::About),
        MenuEntry::item(quit_label, MenuAction::Quit).hint(primary_hint("Q", false)),
    ]
}

/// Opens the menu with the keyboard cursor on the first section (F10).
pub fn open_menu_from_keyboard(state: &mut DesktopState) {
    // A dialog owns the screen: the menu never opens over a pending confirmation.
    if state.dialog.is_some() {
        return;
    }
    state.app_menu.open = true;
    state.app_menu.cursor = Some(0);
    state.app_menu.section = Some(MenuSection::ALL[0]);
    state.app_menu.flyout_cursor = None;
}

fn close_menu(state: &mut DesktopState) {
    state.app_menu.open = false;
    state.app_menu.section = None;
    state.app_menu.cursor = None;
    state.app_menu.flyout_cursor = None;
}

/// Indexes of the enabled, runnable rows of `entries`.
fn runnable(entries: &[MenuEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, MenuEntry::Item { enabled: true, .. }))
        .map(|(i, _)| i)
        .collect()
}

/// Keyboard control while the menu is open: Up/Down move through the sections and footer rows
/// (or the flyout's items once it has the cursor), Right/Enter open a section's flyout, Left
/// goes back, Enter runs a row, Escape closes. Every other key is swallowed, so nothing reaches
/// the grid behind the menu. Returns `true` when the key was handled.
pub fn menu_key(state: &mut DesktopState, event: &rune::KeyEvent, tx: &mut Tx) -> bool {
    use rune::Key;
    let root_len = MenuSection::ALL.len() + footer_entries(state).len();
    if let Some(flyout_cursor) = state.app_menu.flyout_cursor {
        let Some(section) = state.app_menu.section else {
            state.app_menu.flyout_cursor = None;
            return true;
        };
        let entries = section_entries(state, section);
        let items = runnable(&entries);
        let position = items.iter().position(|&i| i == flyout_cursor).unwrap_or(0);
        match &event.key {
            Key::Down if !items.is_empty() => {
                state.app_menu.flyout_cursor = Some(items[(position + 1) % items.len()]);
            }
            Key::Up if !items.is_empty() => {
                state.app_menu.flyout_cursor =
                    Some(items[(position + items.len() - 1) % items.len()]);
            }
            Key::Left => state.app_menu.flyout_cursor = None,
            Key::Enter => {
                // The entry may have become disabled since the cursor landed on it (Read-Only
                // Mode switched on, a library closed): re-check, like the footer rows do.
                if let Some(MenuEntry::Item {
                    action,
                    enabled: true,
                    ..
                }) = entries.get(flyout_cursor).cloned()
                {
                    close_menu(state);
                    run_menu_action(state, action, tx);
                }
            }
            Key::Escape => close_menu(state),
            _ => {}
        }
        return true;
    }
    let cursor = state.app_menu.cursor.unwrap_or(0).min(root_len - 1);
    let set = |state: &mut DesktopState, index: usize| {
        state.app_menu.cursor = Some(index);
        state.app_menu.section = MenuSection::ALL.get(index).copied();
    };
    match &event.key {
        Key::Down => set(state, (cursor + 1) % root_len),
        Key::Up => set(state, (cursor + root_len - 1) % root_len),
        Key::Right | Key::Enter if cursor < MenuSection::ALL.len() => {
            let section = MenuSection::ALL[cursor];
            state.app_menu.section = Some(section);
            let first = runnable(&section_entries(state, section)).first().copied();
            state.app_menu.flyout_cursor = first;
        }
        Key::Enter => {
            let footer = footer_entries(state);
            if let Some(MenuEntry::Item {
                action,
                enabled: true,
                ..
            }) = footer.get(cursor - MenuSection::ALL.len()).cloned()
            {
                close_menu(state);
                run_menu_action(state, action, tx);
            }
        }
        Key::Escape => close_menu(state),
        _ => {}
    }
    true
}

/// Runs `action`. The caller closes the menu first.
pub fn run_menu_action(state: &mut DesktopState, action: MenuAction, tx: &mut Tx) {
    match action {
        MenuAction::Palette(a) => run_palette_action(state, a, tx),
        MenuAction::OpenLibrary => crate::sidebar::pick_library_file(state, tx),
        MenuAction::ImportFromApp => state.open_dialog(crate::dialogs::Dialog::ImportSources),
        MenuAction::RecentLibrary(path) => state.open_library_path(path),
        MenuAction::RevealLibrary => match state.active_library_path() {
            Some(path) => {
                let _ = tx.reveal_path(path);
            }
            None => state.status_toast = Some("No library is open".to_string()),
        },
        MenuAction::BackupLibraryNow => state.run_backup_now(),
        MenuAction::RestoreFromBackup => state.open_settings(SettingsTab::Backup),
        MenuAction::ImportFolder => {
            if state.reject_if_read_only("import a folder") {
                return;
            }
            tx.open_folder(
                rune::FileDialogOptions {
                    title: "Import a folder into Suzaku".to_string(),
                    ..rune::FileDialogOptions::default()
                },
                |s: &mut DesktopState, result, _tx| {
                    if let Ok(Some(dir)) = result {
                        s.import_paths(vec![dir]);
                    }
                },
            );
        }
        MenuAction::ImportEaglePack => state.begin_import_eaglepack(tx),
        MenuAction::ImportPureRef => state.begin_import_pureref(tx),
        MenuAction::ExportEaglePack => {
            state.begin_export(crate::ops::ExportKind::EaglePack, tx);
        }
        MenuAction::PasteImport => {
            tx.read_clipboard(|s: &mut DesktopState, content, _tx| {
                s.paste_import(content);
            });
        }
        MenuAction::SelectAll => state.select_all_items(),
        MenuAction::CopyPath => {
            let paths: Vec<String> = state
                .selection_ids()
                .into_iter()
                .filter_map(|id| state.item_original_path(id))
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            if paths.is_empty() {
                state.status_toast = Some("No file on disk for the selection".to_string());
            } else {
                let n = paths.len();
                tx.copy(paths.join("\n"));
                state.status_toast = Some(if n == 1 {
                    "Copied the file path".to_string()
                } else {
                    format!("Copied {n} file paths")
                });
            }
        }
        MenuAction::DeleteSelection => {
            let ids = state.selection_ids();
            if !ids.is_empty()
                && !state.reject_if_item_edit_blocked("move items to the Trash")
                && state.apply_items_trash(&ids)
            {
                state.status_toast = Some(if ids.len() == 1 {
                    "Moved to Suzaku Trash (source file untouched)".to_string()
                } else {
                    format!(
                        "Moved {} items to Suzaku Trash (source files untouched)",
                        ids.len()
                    )
                });
            }
        }
        MenuAction::FocusSearch => {
            state.search_focused = true;
            state.search_autocomplete_open = true;
            state.search_ac_navigated = false;
            state.refresh_search_ac_cache();
            tx.focus_when_shown("header-search-input", false);
        }
        MenuAction::OpenTags => crate::sidebar::open_tags_browser(state),
        MenuAction::NewFolder => crate::sidebar::add_top_level_folder(state),
        MenuAction::ToggleSidebar => state.sidebar_collapsed = !state.sidebar_collapsed,
        MenuAction::TogglePlugin(id) => {
            let on = crate::plugins::is_plugin_enabled(state, &id);
            crate::plugins::set_plugin_enabled(state, &id, !on);
        }
        MenuAction::RunPluginAction(plugin, action) => {
            let result = crate::plugins::run_plugin_action(state, &plugin, &action);
            state.status_toast = Some(result.unwrap_or_else(|e| e));
        }
        MenuAction::ManagePlugins => state.open_settings(SettingsTab::Plugins),
        MenuAction::ReloadPlugins => crate::plugins::begin_plugin_scan(state, true),
        MenuAction::About => state.app_menu.about_open = true,
        MenuAction::Preferences => state.open_settings(SettingsTab::General),
        MenuAction::LockNow => state.lock_now(),
        MenuAction::Quit => {
            state.flush_dirty_boards_save();
            phoenix_ai::llama_runtime::kill_all_servers();
            crate::plugin_jobs::global().shutdown();
            tx.quit()
        }
    }
}

// ── View ─────────────────────────────────────────────────────────────────────────────────

/// The hamburger button (sidebar header, or under the collapsed rail's expand control).
pub fn menu_button(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let open = state.app_menu.open;
    el().key(MENU_BUTTON_KEY)
        .size(28.0, 28.0)
        .radius(ui::RADIUS_SMALL)
        .continuous_corners()
        .center()
        .role("button")
        .label("Main menu")
        .help("Menu")
        .focusable(true)
        .press_scale(0.96)
        .fill(if open {
            theme.selrow
        } else {
            rune::Color::TRANSPARENT
        })
        .hover_fill(if open { theme.selrow } else { theme.hover })
        .on_press(|s: &mut DesktopState| {
            s.app_menu.open = !s.app_menu.open;
            s.app_menu.section = None;
            s.app_menu.cursor = None;
            s.app_menu.flyout_cursor = None;
        })
        .child(icon(&assets::MENU, 17.0).color(if open {
            theme.accent
        } else {
            theme.text_secondary
        }))
}

fn panel_style(panel: El, theme: &PhoenixTheme) -> El {
    panel
        .padding(6.0)
        .gap(1.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.menu_surface())
        .backdrop_blur(20.0)
        .border(1.0, theme.border)
        .shadow(
            10.0,
            28.0,
            rgba(0, 0, 0, if theme.dark { 0.45 } else { 0.16 }),
        )
}

fn entry_el(index: usize, entry: &MenuEntry, key_prefix: &str, theme: &PhoenixTheme) -> El {
    match entry {
        MenuEntry::Separator => el()
            .key(format!("{key_prefix}-sep-{index}"))
            .w_full()
            .h(1.0)
            .my(4.0)
            .fill(theme.border),
        MenuEntry::Caption(label) => text(label.to_ascii_uppercase())
            .key(format!("{key_prefix}-cap-{index}"))
            .px(8.0)
            .pt(5.0)
            .pb(2.0)
            .font(TYPE_MICRO_SEMIBOLD)
            .color(theme.text_tertiary),
        MenuEntry::Item {
            label,
            hint,
            enabled,
            checked,
            action,
        } => {
            let ink = if *enabled {
                theme.text_primary
            } else {
                theme.text_tertiary
            };
            let mut r = row()
                .key(format!("{key_prefix}-{index}"))
                .w_full()
                .h(ROW_H)
                .px(8.0)
                .gap(ui::GAP_ROW)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center_y()
                .role(if checked.is_some() {
                    "menuitemcheckbox"
                } else {
                    "menuitem"
                })
                .label(label.clone())
                .focusable(*enabled);
            if let Some(on) = checked {
                r = r.checked(*on);
            }
            // A fixed check column keeps labels aligned whether or not a row is checkable; it is as
            // wide as the section icons of the root rows, so both groups share one label line.
            r = r.child(
                el().size(ROOT_ICON, ROOT_ICON).center().children(
                    checked
                        .filter(|on| *on)
                        .map(|_| icon(&assets::CHECK, 13.0).color(theme.accent)),
                ),
            );
            r = r.child(
                text(label.clone())
                    .font(TYPE_CONTROL)
                    .color(ink)
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            );
            if let Some(h) = hint {
                r = r.child(text(h.clone()).font(TYPE_MICRO).color(theme.text_tertiary));
            }
            if *enabled {
                let action = action.clone();
                r = r.press_scale(0.98).hover_fill(theme.hover).on_press_tx(
                    move |s: &mut DesktopState, tx: &mut Tx| {
                        s.app_menu.open = false;
                        s.app_menu.section = None;
                        s.app_menu.cursor = None;
                        s.app_menu.flyout_cursor = None;
                        run_menu_action(s, action.clone(), tx);
                    },
                );
            }
            r
        }
    }
}

fn flyout(state: &DesktopState, section: MenuSection, theme: &PhoenixTheme) -> El {
    let anchor = format!("app-menu-section-{}", section.label());
    let mut panel = panel_style(
        col()
            .key(format!("app-menu-flyout-{}", section.label()))
            .w(FLYOUT_W)
            .max_h(560.0)
            .scroll(rune::ScrollSpec::default())
            .scroll_edge_fade(12.0),
        theme,
    )
    .anchored_fit(anchor, Side::Right, Align::Start, 8.0)
    .raise();
    for (index, entry) in section_entries(state, section).iter().enumerate() {
        let mut row_el = entry_el(index, entry, "app-menu-item", theme);
        if state.app_menu.flyout_cursor == Some(index) {
            row_el = row_el.fill(theme.selrow);
        }
        panel = panel.child(row_el);
    }
    panel
}

/// The root menu popover, anchored under the hamburger button.
pub fn app_menu_view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut root = panel_style(col().key("app-menu").w(ROOT_W), theme)
        .anchored_fit(MENU_BUTTON_KEY, Side::Bottom, Align::Start, 6.0)
        .modal(true, |s: &mut DesktopState| {
            s.app_menu.open = false;
            s.app_menu.section = None;
            s.app_menu.cursor = None;
            s.app_menu.flyout_cursor = None;
        })
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS);
    for (section_index, section) in MenuSection::ALL.into_iter().enumerate() {
        let open =
            state.app_menu.section == Some(section) || state.app_menu.cursor == Some(section_index);
        let mut r = row()
            .key(format!("app-menu-section-{}", section.label()))
            .w_full()
            .h(ROW_H)
            .px(8.0)
            .gap(ui::GAP_ROW)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center_y()
            .role("menuitem")
            .label(section.localized_label(state.locale()))
            .focusable(true)
            .fill(if open {
                theme.selrow
            } else {
                rune::Color::TRANSPARENT
            })
            .hover_fill(if open { theme.selrow } else { theme.hover })
            .on_hover_change(move |s: &mut DesktopState, over: bool, _tx: &mut Tx| {
                if over {
                    s.app_menu.section = Some(section);
                }
            })
            // Hovering already opens the flyout, so a press must keep it open, not toggle it.
            .on_press(move |s: &mut DesktopState| s.app_menu.section = Some(section))
            .child(icon(section.glyph(), ROOT_ICON).color(theme.text_secondary))
            .child(
                text(section.localized_label(state.locale()))
                    .font(TYPE_CONTROL)
                    .color(theme.text_primary)
                    .grow(1.0),
            )
            .child(icon(&assets::CARET_RIGHT, 11.0).color(theme.text_tertiary));
        if open {
            r = r.child(flyout(state, section, theme));
        }
        root = root.child(r);
    }
    root = root.child(
        el().key("app-menu-divider")
            .w_full()
            .h(1.0)
            .my(4.0)
            .fill(theme.border),
    );
    for (index, entry) in footer_entries(state).iter().enumerate() {
        let under_cursor = state.app_menu.cursor == Some(MenuSection::ALL.len() + index);
        root = root.child(
            entry_el(index, entry, "app-menu-foot", theme)
                .fill(if under_cursor {
                    theme.selrow
                } else {
                    rune::Color::TRANSPARENT
                })
                .on_hover_change(|s: &mut DesktopState, over: bool, _tx: &mut Tx| {
                    if over {
                        s.app_menu.section = None;
                    }
                }),
        );
    }
    root
}

/// "About Suzaku": version and what the app is.
pub fn about_view(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let _ = state;
    let card = col()
        .key("about-card")
        .w(340.0)
        .padding(24.0)
        .gap(12.0)
        .items_center()
        .radius(14.0)
        .continuous_corners()
        .fill(theme.surface)
        .border(1.0, theme.border)
        .shadow(
            16.0,
            48.0,
            rgba(0, 0, 0, if theme.dark { 0.55 } else { 0.18 }),
        )
        .paint_order(1)
        .on_background_press(|_: &mut DesktopState| {})
        .child({
            let badge = el().key("about-brand-icon").size(56.0, 56.0);
            match assets::phoenix_brand_pixels(theme.dark) {
                Some(pixels) => badge
                    .pixels_fit(&pixels, rune::SurfaceFit::Fill)
                    .surface_anchor(Align::Center, Align::Center),
                None => badge
                    .radius(13.0)
                    .clip_rounded(13.0)
                    .fill(theme.mark_bg)
                    .center()
                    .child(icon(&assets::PHOENIX_FLAME, 28.0).color(theme.mark_fg)),
            }
        })
        .child(
            col()
                .items_center()
                .gap(3.0)
                .child(
                    text("Suzaku")
                        .key("about-name")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary),
                )
                .child(
                    text(concat!("Version ", env!("CARGO_PKG_VERSION")))
                        .key("about-version")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_secondary),
                ),
        )
        .child(
            text("Photo and video library.")
                .key("about-description")
                .font(TYPE_SUBHEAD)
                .color(theme.text_tertiary)
                // Centred under the centred name and version, whichever way it wraps.
                .align(Align::Center)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .key("about-close")
                .h(30.0)
                .px(18.0)
                .center()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .role("button")
                .label("Close")
                .focusable(true)
                .press_scale(0.97)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(|s: &mut DesktopState| s.app_menu.about_open = false)
                .child(
                    text("Close")
                        .font(TYPE_CONTROL_MEDIUM)
                        .color(theme.text_primary),
                ),
        );
    el().key("about-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(rgba(4, 6, 10, if theme.dark { 0.6 } else { 0.34 }))
        .backdrop_blur(6.0)
        .center()
        .raise()
        .child(
            el().key("about-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .on_background_press(|s: &mut DesktopState| s.app_menu.about_open = false),
        )
        .child(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_menu_file_section_exposes_pureref_import_and_respects_read_only() {
        let mut s = DesktopState {
            live_library: Some(crate::state::test_adopted_eagle_library("menu-pureref")),
            ..Default::default()
        };

        let entries = section_entries(&s, MenuSection::File);
        let pur_entry = entries.iter().find(|e| {
            matches!(
                e,
                MenuEntry::Item {
                    action: MenuAction::ImportPureRef,
                    ..
                }
            )
        });
        assert!(
            matches!(
                pur_entry,
                Some(MenuEntry::Item {
                    label,
                    enabled: true,
                    ..
                }) if label.contains("PureRef") && label.contains(".pur")
            ),
            "expected enabled Import PureRef (.pur) entry in File menu, got {pur_entry:?}"
        );

        // Read-Only Mode disables the PureRef import entry.
        s.prefs.read_only_mode = true;
        let ro_entries = section_entries(&s, MenuSection::File);
        let ro_pur = ro_entries.iter().find(|e| {
            matches!(
                e,
                MenuEntry::Item {
                    action: MenuAction::ImportPureRef,
                    ..
                }
            )
        });
        assert!(
            matches!(ro_pur, Some(MenuEntry::Item { enabled: false, .. })),
            "expected Import PureRef (.pur) disabled in Read-Only Mode, got {ro_pur:?}"
        );
    }
}
