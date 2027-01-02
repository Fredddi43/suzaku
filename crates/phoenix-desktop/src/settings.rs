//! Unified two-column Settings Modal (`Ctrl+,` / header & sidebar Gear buttons):
//! - General & Library (subfolders default expanded, sticky multiselect, library info, library
//!   switching, Eagle adoption and Read-Only Mode)
//! - Appearance & Grid (Dark/Light studio theme, captions, layout defaults)
//! - Viewer (mousewheel Zoom vs Prev/Next, full-res preload radius ±1..±5, Loupe magnification &
//!   shape, video arrow-key seeking and global mute)
//! - Auto-Tagging (WD3 download, confidence thresholds and review preferences)
//! - Plugins (discover, enable/disable, inline configure, run actions, open plugins folder, install
//!   from a local file / folder or any git repo / `plugin.json` URL)
//! - MCP & Mobile Sync (MCP on/off with a status light that follows whether the background
//!   server answers, the real tool count, agent access, and a stdio MCP client config to copy)
//! - Shortcuts (quick keybinding overview)

use rune::{
    Align, Color, Cx, El, ScrollSpec, TextEdit, Transition, Tx, col, el, icon, row, text,
    text_input,
};

use crate::assets;
use crate::plugins::{discover_plugins, is_plugin_enabled, run_plugin_action, set_plugin_enabled};
use crate::state::{DesktopState, McpStatus, McpWriteMode, SettingsTab};
use crate::subfolder_dock::SubfolderDock;
use crate::theme as ui;
use crate::theme::{
    PhoenixTheme, TYPE_BODY, TYPE_BODY_MEDIUM, TYPE_META, TYPE_META_MEDIUM, TYPE_META_TABULAR,
    TYPE_MICRO, TYPE_MICRO_CONTROL, TYPE_MICRO_SEMIBOLD, TYPE_MICRO_TABULAR, TYPE_SUBHEAD,
    TYPE_TITLE, rgba,
};

pub(crate) fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(crate) fn status_badge_green(label: &str, theme: &PhoenixTheme) -> El {
    let (bg, border, fg) = if theme.dark {
        (
            rgba(34, 197, 94, 0.16),
            rgba(74, 222, 128, 0.38),
            rgba(134, 239, 172, 1.0),
        )
    } else {
        (
            rgba(22, 163, 74, 0.12),
            rgba(22, 163, 74, 0.34),
            rgba(21, 128, 61, 1.0),
        )
    };
    row()
        .h(24.0)
        .px(9.0)
        .center()
        .radius(ui::RADIUS_PANEL)
        .fill(bg)
        .border(1.0, border)
        .child(text(label).font(TYPE_MICRO_SEMIBOLD).color(fg))
}

/// A crisp micro label above a settings input.
pub(crate) fn field_label(label: &'static str, theme: &PhoenixTheme) -> El {
    text(label)
        .font(TYPE_MICRO_SEMIBOLD)
        .color(theme.text_tertiary)
}

/// Renders the unified Settings modal overlay when `state.settings_open` is `true`.
pub fn settings_modal_view(
    state: &DesktopState,
    theme: &PhoenixTheme,
    cx: &mut Cx<DesktopState>,
) -> El {
    let (window_w, window_h) = cx.window_size();
    let modal_w = (window_w - 64.0).clamp(680.0, 900.0);
    let modal_h = (window_h - 68.0).clamp(500.0, 680.0);
    let top_rim = if theme.dark {
        rgba(255, 255, 255, 0.16)
    } else {
        rgba(15, 23, 42, 0.10)
    };
    let plugins = discover_plugins();
    let active_plugins = plugins
        .iter()
        .filter(|p| crate::plugins::enabled(state, p))
        .count();

    let locale = state.locale();
    let (title, subtitle) = tab_title_for(locale, state.settings_tab);

    let nav = left_nav(state, theme, active_plugins, plugins.len());
    let body = match state.settings_tab {
        SettingsTab::General => general_tab(state, theme),
        SettingsTab::Appearance => appearance_tab(state, theme),
        SettingsTab::Viewer => viewer_tab(state, theme),
        SettingsTab::AutoTagging => crate::wd3::auto_tagging_tab(state, theme),
        SettingsTab::Plugins => plugins_tab(state, theme, &plugins),
        SettingsTab::McpAndSync => mcp_tab(state, theme),
        SettingsTab::Shortcuts => shortcuts_tab(state, theme),
        SettingsTab::Sidebar => crate::settings_sections::sidebar_tab(state, theme),
        SettingsTab::Controls => crate::settings_sections::controls_tab(state, theme),
        SettingsTab::Notifications => crate::settings_sections::notifications_tab(state, theme),
        SettingsTab::Password => crate::settings_sections::password_tab(state, theme),
        SettingsTab::AutoImport => crate::settings_sections::auto_import_tab(state, theme),
        SettingsTab::AutoFiling => crate::auto_filing_ui::auto_filing_tab(state, theme),
        SettingsTab::Backup => crate::backup_ui::backup_tab(state, theme),
        SettingsTab::AiModels => crate::settings_sections::ai_models_tab(state, theme),
        SettingsTab::Developer => crate::settings_sections::developer_tab(state, theme),
    };

    let right_pane = col()
        .key("settings-right")
        .grow(1.0)
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(theme.surface)
        .child(
            row()
                .key("settings-header")
                .w_full()
                .min_h(60.0)
                .px(24.0)
                // The title starts at the nav's: the nav's 12 pt padding plus the middle of its
                // 32 pt `Preferences` row. The close button follows the title's centre.
                .pt(SETTINGS_TITLE_TOP)
                .pb(12.0)
                .gap(12.0)
                .items_start()
                .border_sides([0.0, 0.0, 1.0, 0.0], theme.border)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .shrink()
                        .gap(2.0)
                        .child(
                            text(title)
                                .key("settings-title")
                                .font(ui::TYPE_DISPLAY_SM)
                                .color(theme.text_primary)
                                .w_full()
                                .truncate(),
                        )
                        .child(
                            text(subtitle)
                                .font(TYPE_META)
                                .color(theme.text_tertiary)
                                .w_full()
                                .wrap(),
                        ),
                )
                .child(
                    el().key("settings-close")
                        .mt(-1.5)
                        .size(28.0, 28.0)
                        .radius(7.0)
                        .center()
                        .role("button")
                        .label(state.tr("settings.close_settings"))
                        .focusable(true)
                        .press_scale(0.96)
                        .hover_fill(theme.ctl_strong)
                        .on_press(|s: &mut DesktopState| s.close_settings())
                        .child(icon(&assets::X_MARK, ui::ICON_INLINE).color(theme.text_secondary)),
                ),
        )
        .child(
            col()
                .key("settings-scroll")
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .px(24.0)
                .pt(18.0)
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(16.0)
                .child(body)
                // Explicit bottom spacer inside the scroll flow so scrolling to the end of
                // long tabs (like Plugins) always leaves breathing room above the modal edge.
                .child(el().key("settings-scroll-end-pad").w_full().h(36.0)),
        )
        // The scroll area ends at the modal's rounded bottom edge: a soft fade into the pane's
        // own colour makes a card cut by it read as "more below" instead of a chopped line.
        // Non-interactive (no handlers), so wheel and clicks reach the content beneath it.
        .child(
            el().key("settings-scroll-fade")
                .pin(Some(0.0), None, Some(0.0), Some(0.0))
                .h(SETTINGS_BOTTOM_FADE)
                .linear_gradient(
                    std::f32::consts::PI,
                    [(0.0, theme.surface.alpha(0.0)), (1.0, theme.surface)],
                ),
        );

    let panel = row()
        .key("settings-modal")
        .w(modal_w)
        .h(modal_h)
        .radius(ui::RADIUS_MODAL)
        .continuous_corners()
        .clip_rounded(ui::RADIUS_MODAL)
        .fill(theme.surface)
        .border_gradient(1.0, top_rim, theme.border)
        .shadow(
            24.0,
            64.0,
            rgba(0, 0, 0, if theme.dark { 0.62 } else { 0.22 }),
        )
        .transition(Transition::opacity())
        .transition_motion(ui::APPEAR, ui::DISMISS)
        // Above the positioned backdrop sibling, which would otherwise stack over it.
        .paint_order(1)
        // A press lands on the topmost pressable element under the pointer: this no-op catcher
        // keeps a click on the panel's blank space from reaching the dismissing backdrop.
        .on_background_press(|_: &mut DesktopState| {})
        .child(nav)
        .child(right_pane);

    // The dismissing backdrop is a sibling behind the panel (not an ancestor), and the panel
    // catches presses on its own blank space, so only a click outside the panel closes Settings.
    el().key("settings-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(rgba(4, 6, 10, if theme.dark { 0.62 } else { 0.36 }))
        .backdrop_blur(8.0)
        .center()
        .raise()
        .child(
            el().key("settings-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .on_background_press(|s: &mut DesktopState| s.close_settings()),
        )
        .child(panel)
}

/// Height of the soft fade at the bottom of the settings content.
const SETTINGS_BOTTOM_FADE: f32 = 28.0;

/// Nav groups, in display order: `(heading, tabs)`.
pub const SETTINGS_GROUPS: &[(&str, &[SettingsTab])] = &[
    (
        "Application",
        &[
            SettingsTab::General,
            SettingsTab::Appearance,
            SettingsTab::Sidebar,
            SettingsTab::Controls,
            SettingsTab::Viewer,
            SettingsTab::Shortcuts,
            SettingsTab::Notifications,
        ],
    ),
    (
        "Library",
        &[
            SettingsTab::Password,
            SettingsTab::AutoImport,
            SettingsTab::AutoFiling,
            SettingsTab::Backup,
        ],
    ),
    (
        "Intelligence",
        &[SettingsTab::AutoTagging, SettingsTab::AiModels],
    ),
    (
        "Extend",
        &[
            SettingsTab::McpAndSync,
            SettingsTab::Plugins,
            SettingsTab::Developer,
        ],
    ),
];

/// Title and one-line subtitle of the right pane for `tab`.
fn tab_title_for(locale: phoenix_core::Locale, tab: SettingsTab) -> (&'static str, &'static str) {
    let title = tab_label_for(locale, tab);
    let subtitle = match tab {
        SettingsTab::General => "Library, browsing and startup.",
        SettingsTab::Appearance => "Theme, thumbnail captions and grid spacing.",
        SettingsTab::Sidebar => "Visible sections, item counts and folder order.",
        SettingsTab::Controls => "Selection, double-click, mouse wheel, and arrow-key behavior.",
        SettingsTab::Viewer => {
            "Viewer backdrop, default fit, video playback, preloading, and the Loupe lens."
        }
        SettingsTab::Shortcuts => {
            "Rebind any action. Conflicts swap automatically; your choices are saved."
        }
        SettingsTab::Notifications => "Choose which background activities show a notification.",
        SettingsTab::Password => {
            "The password locks this window. Library files remain unencrypted."
        }
        SettingsTab::AutoImport => "Watch folders and add new files to the library as they appear.",
        SettingsTab::AutoFiling => {
            "Automatically tag, file, star, or favourite items on import and batch-apply rules."
        }
        SettingsTab::Backup => {
            "Scheduled SQLite catalog snapshots, daily pre-AI checkpoints, and verified restore."
        }
        SettingsTab::AutoTagging => {
            "Set up local image tagging and choose which predictions to review."
        }
        SettingsTab::AiModels => {
            "Provider accounts, models for each task, local models, and config export / import."
        }
        SettingsTab::McpAndSync => {
            "Always-on background MCP server for external AI agents and mobile pairing."
        }
        SettingsTab::Plugins => {
            "Extend themes, toolbar actions, auto-taggers, and external script hooks."
        }
        SettingsTab::Developer => {
            "Data and log locations, diagnostics, and plugin development helpers."
        }
    };
    (title, subtitle)
}

/// Searchable text of every Settings tab: its nav label plus the titles, descriptions and
/// key terms of the settings it holds (the Settings filter matches against this). The slice
/// order is irrelevant to the nav, which follows [`SETTINGS_GROUPS`].
pub const SETTINGS_INDEX: &[(SettingsTab, &str, &str)] = &[
    (
        SettingsTab::General,
        "General",
        "general language locale translation i18n english chinese japanese korean spanish german \
         french portuguese russian italian library multiselect expand subfolders by default include subfolder items \
         descendant folder items browsing parent folder library path database items count \
         tray boot startup login minimized background eagle sync auto-sync another app import recent libraries switch \
         adopt read-only software updates automatic updates check for updates version release notes",
    ),
    (
        SettingsTab::Appearance,
        "Appearance",
        "appearance theme color mode dark light oled studio preset accent swatch hex custom \
         colors background surface chassis canvas thumbnail corner radius grid show item \
         captions filename dimensions right studio side-by-side split assistant info dock",
    ),
    (
        SettingsTab::Sidebar,
        "Sidebar",
        "sidebar counts item counts numbers rows tools all tags untagged duplicates random \
         folder smart folders pinned section folder order sort name most items recent manual \
         double-click double click expand collapse",
    ),
    (
        SettingsTab::Controls,
        "Controls",
        "controls mouse wheel scroll speed zoom behavior double-click double click item open \
         viewer default app reveal arrow keys video seek previous next sticky multiselect ctrl \
         shift picks selection",
    ),
    (
        SettingsTab::Viewer,
        "Preview",
        "preview viewer background backdrop dark black gray light checkerboard \
         video autoplay loop mute muted global mute full-resolution preload radius \
         neighbours loupe magnification lens shape circle square squircle",
    ),
    (
        SettingsTab::Shortcuts,
        "Shortcuts",
        "keyboard shortcuts shortcut hotkeys keys keybindings rebind reset chord conflict \
         lock now fixed keys",
    ),
    (
        SettingsTab::Notifications,
        "Notifications",
        "notifications toast toasts notify import finished duplicates auto-import eagle sync \
         auto-tag tagging done silence mute messages",
    ),
    (
        SettingsTab::Password,
        "Password",
        "password lock library lock now passcode security argon2 salted hash unlock launch \
         startup tray hidden screen lock",
    ),
    (
        SettingsTab::AutoImport,
        "Auto-Import",
        "auto-import auto import watch watched folders inbox monitor new files add remove \
         folder watcher automatic destination mirror subfolders default tags",
    ),
    (
        SettingsTab::AutoFiling,
        "Auto-Filing",
        "auto-filing auto filing smart rules organize tag folder star rating favourite priority \
         domain url extension glob orientation preview apply batch",
    ),
    (
        SettingsTab::Backup,
        "Backup",
        "backup backups scheduled daily weekly retention prune snapshot snapshots restore \
         checkpoint pre-ai pre-restore sqlite safety recovery folder destination",
    ),
    (
        SettingsTab::AutoTagging,
        "Auto-Tagging",
        "auto tagging auto-tagger wd3 onnx model local setup install download cpu gpu \
         general character confidence threshold import review stage tags suggestions",
    ),
    (
        SettingsTab::AiModels,
        "AI Models",
        "ai models providers provider add remove default language model vision model embeddings \
         export import config json api key keychain environment variable openai ollama anthropic \
         openrouter deepseek opencode zen go mistral groq xai grok together fireworks cerebras \
         perplexity moonshot kimi qwen dashscope zhipu glm z.ai azure bedrock gemini lm studio \
         llama.cpp vllm local models download gguf huggingface endpoint base url test connection",
    ),
    (
        SettingsTab::McpAndSync,
        "MCP & Mobile Sync",
        "mcp server daemon background agents endpoint port tools write policy direct control \
         propose config json mobile pair pairing sync qr code lan tailscale magicdns url \
         paired devices revoke unpair iphone ipad android",
    ),
    (
        SettingsTab::Plugins,
        "Plugins",
        "plugins plugin store sources catalog repository extensions macros batch hooks scripts themes toolbar actions inspector \
         panel enable disable folder install git metadata prompt comfyui a1111 stable diffusion funscript devices",
    ),
    (
        SettingsTab::Developer,
        "Developer",
        "developer debug diagnostics logs log file data folder open copy diagnostics verbose \
         logging plugins folder reload plugins version about",
    ),
];

/// Whether `tab` matches the Settings filter `query` (case-insensitive; every word must hit).
pub fn settings_tab_matches(tab: SettingsTab, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let Some((_, label, terms)) = SETTINGS_INDEX.iter().find(|(t, _, _)| *t == tab) else {
        return false;
    };
    let mut hay = format!("{} {}", label.to_ascii_lowercase(), terms);
    if tab == SettingsTab::General {
        hay.push_str(crate::crash_reports::search_terms());
    }
    q.split_whitespace().all(|word| hay.contains(word))
}

/// Tabs matching `query`, in nav order.
pub fn settings_matching_tabs(query: &str) -> Vec<SettingsTab> {
    SETTINGS_GROUPS
        .iter()
        .flat_map(|(_, tabs)| tabs.iter().copied())
        .filter(|tab| settings_tab_matches(*tab, query))
        .collect()
}

fn select_settings_tab(state: &mut DesktopState, tab: SettingsTab) {
    state.paired_device_confirm_revoke = None;
    state.auto_import.confirm_remove = None;
    state.clear_ai_confirmations();
    state.settings_language_open = false;
    state.settings_tab = tab;
    if tab == SettingsTab::AutoTagging {
        state.refresh_wd3();
    } else if tab == SettingsTab::AutoFiling {
        state.reload_auto_filing_rules();
    } else if tab == SettingsTab::Backup {
        state.refresh_backups();
    } else if tab == SettingsTab::McpAndSync {
        state.refresh_paired_devices();
    } else if tab == SettingsTab::Plugins {
        crate::plugin_store_ui::ensure_loaded(state);
    }
}

/// After the filter text changes: when the open tab no longer matches, jump to the first tab
/// that does.
pub fn sync_settings_tab_to_filter(state: &mut DesktopState) {
    let q = state.settings_filter_edit.text.clone();
    if settings_tab_matches(state.settings_tab, &q) {
        return;
    }
    if let Some(first) = settings_matching_tabs(&q).first() {
        select_settings_tab(state, *first);
    }
}

/// `Up` / `Down` inside Settings: steps to the previous / next tab among those the filter
/// shows (wrapping).
pub fn step_settings_tab(state: &mut DesktopState, forward: bool) {
    let tabs = settings_matching_tabs(&state.settings_filter_edit.text);
    if tabs.is_empty() {
        return;
    }
    let at = tabs.iter().position(|t| *t == state.settings_tab);
    let next = match at {
        Some(i) if forward => (i + 1) % tabs.len(),
        Some(i) => (i + tabs.len() - 1) % tabs.len(),
        None => 0,
    };
    select_settings_tab(state, tabs[next]);
}

fn tab_glyph(tab: SettingsTab) -> &'static rune::Icon {
    match tab {
        SettingsTab::General => &assets::FOLDER_OPEN,
        SettingsTab::Appearance => &assets::SUN_MOON,
        SettingsTab::Viewer => &assets::LOUPE_MAGNIFIER,
        SettingsTab::AutoTagging => &assets::SPARKLE,
        SettingsTab::Plugins => &assets::PUZZLE,
        SettingsTab::McpAndSync => &assets::BOLT,
        SettingsTab::Shortcuts => &assets::KEYBOARD,
        SettingsTab::Sidebar => &assets::SIDEBAR_LEFT,
        SettingsTab::Controls => &assets::CURSOR_ARROW,
        SettingsTab::Notifications => &assets::BELL,
        SettingsTab::Password => &assets::LOCK,
        SettingsTab::AutoImport => &assets::FOLDER_DOWNLOAD,
        SettingsTab::AutoFiling => &assets::SLIDERS,
        SettingsTab::Backup => &assets::REFRESH,
        SettingsTab::AiModels => &assets::CHIP,
        SettingsTab::Developer => &assets::TERMINAL,
    }
}

fn tab_label_for(locale: phoenix_core::Locale, tab: SettingsTab) -> &'static str {
    if tab == SettingsTab::Backup {
        return "Backup";
    }
    let key = match tab {
        SettingsTab::General => "settings.general",
        SettingsTab::Appearance => "settings.appearance",
        SettingsTab::Sidebar => "settings.sidebar",
        SettingsTab::Controls => "settings.controls",
        SettingsTab::Viewer => "settings.preview",
        SettingsTab::Shortcuts => "settings.shortcuts",
        SettingsTab::Notifications => "settings.notifications",
        SettingsTab::Password => "settings.password",
        SettingsTab::AutoImport => "settings.auto_import",
        SettingsTab::AutoFiling => "settings.auto_filing_rules",
        SettingsTab::Backup => unreachable!("handled above"),
        SettingsTab::AutoTagging => "settings.auto_tagging",
        SettingsTab::AiModels => "settings.ai_models",
        SettingsTab::McpAndSync => "settings.mcp_and_sync",
        SettingsTab::Plugins => "settings.plugins",
        SettingsTab::Developer => "settings.developer",
    };
    phoenix_core::tr(locale, key)
}

fn group_heading_for(locale: phoenix_core::Locale, heading: &str) -> &'static str {
    let key = match heading {
        "Application" => "settings.group_application",
        "Library" => "settings.group_library",
        "Intelligence" => "settings.group_intelligence",
        "Extend" => "settings.group_extend",
        _ => return "SETTINGS",
    };
    phoenix_core::tr(locale, key)
}

/// Top padding of the right pane's header, so its title sits on the nav's `Preferences` line.
const SETTINGS_TITLE_TOP: f32 = 15.5;

fn left_nav(
    state: &DesktopState,
    theme: &PhoenixTheme,
    active_plugins: usize,
    total_plugins: usize,
) -> El {
    let filter_q = state.settings_filter_edit.text.trim().to_ascii_lowercase();

    let rail = col()
        .key("settings-nav")
        .w(234.0)
        .h_full()
        .min_h(0.0)
        .padding(ui::PAD_PANEL)
        .gap(4.0)
        .fill(theme.sidebar)
        .border_sides([0.0, 1.0, 0.0, 0.0], theme.border)
        .child(
            row()
                .w_full()
                .h(32.0)
                .px(6.0)
                .mb(4.0)
                .center_y()
                .gap(7.0)
                .child(icon(&assets::SETTINGS_GEAR, 17.0).color(theme.accent))
                .child(
                    text(state.tr("nav.preferences"))
                        .key("settings-nav-title")
                        .font(TYPE_TITLE)
                        .color(theme.text_primary),
                ),
        )
        .child(
            row()
                .key("settings-filter-box")
                .w_full()
                .h(30.0)
                .px(9.0)
                .mb(6.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(7.0)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(icon(&assets::SEARCH, 13.0).color(theme.text_tertiary))
                .child(
                    text_input(&state.settings_filter_edit, TYPE_META)
                        .key("settings-filter-input")
                        .label(state.tr("settings.search_preferences"))
                        .single_line()
                        .h(24.0)
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .placeholder(state.tr("settings.search_preferences"), theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .on_edit(|s: &mut DesktopState| &mut s.settings_filter_edit)
                        .on_input_change(|s: &mut DesktopState, _| {
                            sync_settings_tab_to_filter(s);
                        }),
                )
                .children((!filter_q.is_empty()).then(|| {
                    el().key("settings-filter-clear")
                        .size(18.0, 18.0)
                        .radius(9.0)
                        .center()
                        .role("button")
                        .label("Clear settings filter")
                        .focusable(true)
                        .hover_fill(theme.hover)
                        .on_press(|s: &mut DesktopState| {
                            s.settings_filter_edit = TextEdit::default();
                        })
                        .child(icon(&assets::X_MARK, 10.0).color(theme.text_secondary))
                })),
        );

    // The grouped list scrolls on its own, so every section stays reachable in a short window.
    let mut list = col()
        .key("settings-nav-list")
        .scroll_edge_fade(14.0)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(2.0)
        .scroll(ScrollSpec::default());
    let mut shown = 0;
    for &(heading, tabs) in SETTINGS_GROUPS {
        let visible: Vec<SettingsTab> = tabs
            .iter()
            .copied()
            .filter(|tab| settings_tab_matches(*tab, &filter_q))
            .collect();
        if visible.is_empty() {
            continue;
        }
        list = list.child(
            text(group_heading_for(state.locale(), heading).to_uppercase())
                .key(format!("settings-group-{heading}"))
                .px(8.0)
                .pt(if shown == 0 { 2.0 } else { 10.0 })
                .pb(3.0)
                .font(TYPE_MICRO_SEMIBOLD)
                .color(theme.text_tertiary),
        );
        for tab in visible {
            shown += 1;
            list = list.child(nav_row(state, theme, tab, active_plugins, total_plugins));
        }
    }
    if shown == 0 {
        list = list.child(
            text(state.tr("settings.no_settings_match"))
                .key("settings-filter-empty")
                .px(8.0)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary),
        );
    }
    rail.child(list.child(el().h(16.0)))
}

fn nav_row(
    state: &DesktopState,
    theme: &PhoenixTheme,
    tab: SettingsTab,
    active_plugins: usize,
    total_plugins: usize,
) -> El {
    let label = tab_label_for(state.locale(), tab);
    let glyph = tab_glyph(tab);
    let active = state.settings_tab == tab;
    let mut r = row()
        .key(format!("settings-tab-{tab:?}"))
        .w_full()
        .h(32.0)
        .pl(12.0)
        .pr(10.0)
        .gap(9.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .center_y()
        .role("button")
        .label(label)
        .focusable(true)
        .press_scale(0.97)
        .fill(if active {
            theme.selrow
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if active { theme.selrow } else { theme.hover })
        .on_press(move |s: &mut DesktopState| {
            select_settings_tab(s, tab);
        });
    // Pinned accent indicator bar (matches sidebar): icons stay aligned across active/inactive rows.
    if active {
        r = r.child(
            el().pin(Some(2.0), Some(7.0), None, Some(7.0))
                .w(3.0)
                .radius(1.5)
                .fill(theme.accent),
        );
    }
    r = r
        .child(icon(glyph, ui::ICON_ROW).color(if active {
            theme.accent
        } else {
            theme.text_secondary
        }))
        .child(
            text(label)
                .font(if active { TYPE_BODY_MEDIUM } else { TYPE_BODY })
                .color(if active {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    if tab == SettingsTab::Plugins {
        r = r.child(
            row()
                .h(18.0)
                .px(6.0)
                .center()
                .radius(9.0)
                .fill(theme.ctl)
                .child(
                    text(format!("{active_plugins}/{total_plugins}"))
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_secondary),
                ),
        );
    } else if tab == SettingsTab::McpAndSync
        && let Some(color) = mcp_status_color(state.mcp_status())
    {
        r = r.child(el().size(7.0, 7.0).radius(3.5).fill(color));
    } else if tab == SettingsTab::Password && state.prefs.lock.password_hash.is_some() {
        r = r.child(icon(&assets::CHECK, 12.0).color(theme.accent));
    }
    r
}

pub(crate) fn card(theme: &PhoenixTheme) -> El {
    col()
        .w_full()
        .min_w(0.0)
        .padding(ui::PAD_CARD)
        .gap(12.0)
        .radius(ui::RADIUS_PANEL)
        .continuous_corners()
        .fill(theme.card)
        .border(1.0, theme.border)
}

/// Side-by-side setting row for compact controls (toggle switches, buttons, small segmented pills).
/// The leading text column always wraps cleanly inside its flex budget and never collides with
/// the trailing control.
pub(crate) fn setting_row(title: &str, desc: &str, control: El, theme: &PhoenixTheme) -> El {
    row()
        .w_full()
        .min_w(0.0)
        .gap(16.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .shrink()
                .gap(3.0)
                .child(
                    text(title)
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(desc)
                        .font(TYPE_META)
                        .color(theme.text_tertiary)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(control)
}

/// Stacked setting row for wide multi-option segmented controls so both the description and
/// every segmented option get clean, uncramped breathing room at every window width.
pub(crate) fn setting_row_stacked(
    title: &str,
    desc: &str,
    control: El,
    theme: &PhoenixTheme,
) -> El {
    col()
        .w_full()
        .min_w(0.0)
        .gap(9.0)
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    text(title)
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(desc)
                        .font(TYPE_META)
                        .color(theme.text_tertiary)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(row().w_full().child(control))
}

pub(crate) fn toggle_switch(
    key: impl Into<String>,
    label: impl Into<String>,
    on: bool,
    theme: &PhoenixTheme,
    on_press: impl Fn(&mut DesktopState) + 'static,
) -> El {
    el().key(key.into())
        .size(38.0, 22.0)
        .radius(11.0)
        .continuous_corners()
        .role("switch")
        .label(label.into())
        .checked(on)
        .focusable(true)
        .press_scale(0.95)
        .fill(if on {
            theme.accent_fill
        } else {
            theme.ctl_strong
        })
        .border(
            1.0,
            if on {
                theme.accent
            } else {
                theme.border_strong
            },
        )
        .on_press(on_press)
        .child(
            el().pin(Some(if on { 18.0 } else { 2.0 }), Some(2.0), None, None)
                .size(16.0, 16.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(Color::WHITE)
                .shadow(1.0, 3.0, rgba(0, 0, 0, 0.30)),
        )
}

pub(crate) fn segmented_control<T: Copy + PartialEq + 'static>(
    key: &'static str,
    current: T,
    options: &[(&'static str, T)],
    theme: &PhoenixTheme,
    on_select: impl Fn(&mut DesktopState, T) + Copy + 'static,
) -> El {
    let mut well = row()
        .key(key)
        .h(30.0)
        .padding(2.0)
        .gap(2.0)
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .fill(theme.sidebar)
        .border(1.0, theme.border);
    for &(label, val) in options {
        let on = current == val;
        well = well.child(
            el().key(format!("{key}-{label}"))
                .h(26.0)
                .px(11.0)
                .radius(ui::RADIUS_SMALL)
                .continuous_corners()
                .center()
                .role("button")
                .label(label)
                .focusable(true)
                .checked(on)
                .press_scale(0.96)
                .fill(if on { theme.selrow } else { Color::TRANSPARENT })
                .border(
                    1.0,
                    if on {
                        theme.accent.alpha(0.48)
                    } else {
                        Color::TRANSPARENT
                    },
                )
                .hover_fill(if on { theme.selrow } else { theme.hover })
                .on_press(move |s: &mut DesktopState| on_select(s, val))
                .child(text(label).font(TYPE_META_MEDIUM).color(if on {
                    theme.text_primary
                } else {
                    theme.text_secondary
                })),
        );
    }
    well
}

/// A compact secondary button used by the Library & Access and Install Plugin cards.
pub(crate) fn small_button(
    key: impl Into<String>,
    label: impl Into<String>,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
) -> El {
    let label = label.into();
    row()
        .key(key.into())
        .h(28.0)
        .px(10.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(7.0)
        .continuous_corners()
        .role("button")
        .label(label.clone())
        .focusable(true)
        .press_scale(0.96)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(1.0, theme.border)
        .child(icon(glyph, 13.0).color(theme.text_secondary))
        .child(text(label).font(TYPE_META_MEDIUM).color(theme.text_primary))
}

/// A compact primary accent button for prominent Settings actions such as Quit & Install.
pub(crate) fn primary_button(
    key: impl Into<String>,
    label: impl Into<String>,
    glyph: &'static rune::Icon,
    theme: &PhoenixTheme,
) -> El {
    let label = label.into();
    row()
        .key(key.into())
        .h(28.0)
        .px(11.0)
        .gap(ui::GAP_INLINE)
        .center_y()
        .radius(7.0)
        .continuous_corners()
        .role("button")
        .label(label.clone())
        .focusable(true)
        .press_scale(0.96)
        .fill(theme.accent_fill)
        .hover_brightness(1.08)
        .child(icon(glyph, 13.0).color(theme.on_accent))
        .child(text(label).font(TYPE_META_MEDIUM).color(theme.on_accent))
}

/// General → Library storage: where the library's data lives, the database location (with a
/// recommendation on a slow or removable disk) and the explicit Sync to Eagle.
/// What the Library Storage card shows: the open library's, or a stand-in for `--snap` scenes.
#[derive(Debug, Clone)]
pub struct StorageView {
    pub layout: phoenix_db::layout::Layout,
    pub drive: Option<phoenix_db::layout::DriveInfo>,
}

fn storage_view(state: &DesktopState) -> Option<StorageView> {
    if let Some(view) = &state.storage_view_override {
        return Some(view.clone());
    }
    let lib = state.live_library.as_ref()?;
    Some(StorageView {
        layout: lib.layout.clone(),
        drive: lib.drive.clone(),
    })
}

fn library_storage_card(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let view = storage_view(state)?;
    let layout = &view.layout;
    let mono = |key: &'static str, value: String| {
        text(value)
            .key(key)
            .font(TYPE_MICRO.mono())
            .color(theme.text_tertiary)
            .w_full()
            .truncate()
    };
    let note = |key: &'static str, value: String, strong: bool| {
        text(value)
            .key(key)
            .font(if strong { TYPE_META_MEDIUM } else { TYPE_META })
            .color(if strong {
                theme.text_primary
            } else {
                theme.text_tertiary
            })
            .w_full()
            .wrap()
    };
    let mut card_el = card(theme)
        .key("settings-library-storage")
        .child(
            text(state.tr("settings.library_storage"))
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(note(
            "set-storage-data",
            if layout.portable {
                "Suzaku keeps this library's data (imports, indexes, exports) in a suzaku folder inside the library, so it moves with it.".to_string()
            } else {
                "This library's data sits beside its database. On the next launch, Suzaku moves the data into the library’s suzaku folder.".to_string()
            },
            false,
        ))
        .child(mono("set-storage-data-path", layout.data_dir.to_string_lossy().to_string()))
        .child(note(
            "set-storage-db",
            if layout.db_in_library {
                "The database is in the library.".to_string()
            } else if layout.portable {
                "The database stays on this computer. Automatic copies can be several hours old. Save a snapshot before moving this library to another computer.".to_string()
            } else {
                "The database is beside the library data.".to_string()
            },
            true,
        ))
        .child(mono("set-storage-db-path", layout.db_path.to_string_lossy().to_string()));
    if let Some(drive) = &view.drive
        && layout.db_in_library
        && phoenix_db::layout::recommends_local_database(drive.kind)
    {
        card_el = card_el.child(note(
            "set-storage-advice",
            format!(
                "Drive type — {}. We recommend keeping the database on this computer for faster access and protection against a disconnected drive.",
                drive.detail
            ),
            true,
        ));
    }
    if layout.portable {
        let in_library = layout.db_in_library;
        if !in_library {
            card_el = card_el.child(if state.snapshot_job.is_some() {
                note(
                    "set-storage-saving",
                    "Saving a snapshot. Keep the library connected…".into(),
                    true,
                )
            } else {
                row().w_full().child(
                    small_button(
                        "set-storage-snapshot",
                        "Save Snapshot Now",
                        &assets::COPY,
                        theme,
                    )
                    .on_press(DesktopState::save_library_snapshot),
                )
            });
        }
        card_el = card_el.child(
            row().w_full().child(
                small_button(
                    "set-storage-move-db",
                    if in_library {
                        "Keep Database on This Computer"
                    } else {
                        "Move Database into the Library"
                    },
                    &assets::FOLDER_OPEN,
                    theme,
                )
                .on_press(move |s: &mut DesktopState| s.request_db_location(!in_library)),
            ),
        );
    }
    if state.has_adopted_eagle_library() || state.storage_view_override.is_some() {
        card_el = card_el
            .child(el().w_full().h(1.0).fill(theme.border))
            .child(note(
                "set-sync-to-eagle-note",
                "Send new items, tags, folders, ratings, notes and Trash changes back to the original library. Suzaku backs up each file before replacing it.".to_string(),
                false,
            ))
            .child(
                row().w_full().child(
                    small_button("set-sync-to-eagle", state.tr("settings.sync_to_another_app"), &assets::REFRESH, theme)
                        .on_press(|s: &mut DesktopState| s.open_dialog(crate::dialogs::Dialog::SyncDestinations)),
                ),
            );
    }
    Some(card_el)
}

/// General → Library & Access: the active library and its path, one-click recent libraries,
/// `Switch Library…`, `Import from Eagle Library…` and the Read-Only Mode switch.
fn library_access_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let active = state
        .active_library_path()
        .map(|p| p.to_string_lossy().to_string());
    let mut card_el = card(theme)
        .key("settings-library-access")
        .child(
            text(state.tr("settings.library_access"))
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(crate::state::display_library_name(&state.library_name).to_string())
                        .key("settings-library-name")
                        .font(TYPE_BODY_MEDIUM)
                        .color(theme.text_primary)
                        .w_full()
                        .truncate(),
                )
                .child(
                    text(
                        active
                            .clone()
                            .unwrap_or_else(|| "Demo library (not saved to disk)".to_string()),
                    )
                    .key("settings-library-path")
                    .font(TYPE_MICRO.mono())
                    .color(theme.text_tertiary)
                    .w_full()
                    .truncate(),
                ),
        );
    let recents: Vec<String> = state
        .prefs
        .recent_libraries
        .iter()
        .filter(|p| Some(*p) != active.as_ref())
        .take(6)
        .cloned()
        .collect();
    if !recents.is_empty() {
        card_el = card_el
            .child(el().w_full().h(1.0).fill(theme.border))
            .child(
                text(state.tr("settings.recent_libraries"))
                    .font(TYPE_META_MEDIUM)
                    .color(theme.text_secondary),
            );
        for (i, path) in recents.into_iter().enumerate() {
            let target = path.clone();
            card_el = card_el.child(
                row()
                    .key(format!("settings-recent-library-{i}"))
                    .w_full()
                    .min_w(0.0)
                    .gap(10.0)
                    .center_y()
                    .child(
                        text(path)
                            .font(TYPE_MICRO.mono())
                            .color(theme.text_secondary)
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(
                        small_button(
                            format!("settings-recent-library-{i}-switch"),
                            state.tr("common.switch"),
                            &assets::FOLDER_OPEN,
                            theme,
                        )
                        .on_press(move |s: &mut DesktopState| {
                            s.open_library_path(std::path::PathBuf::from(&target));
                        }),
                    ),
            );
        }
    }
    card_el
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .child(
                    small_button("settings-switch-library", state.tr("settings.switch_library"), &assets::FOLDER_OPEN, theme)
                        .on_press(|s: &mut DesktopState, tx: &mut Tx| {
                            crate::sidebar::pick_library_file(s, tx);
                        }),
                )
                .child(
                    small_button("settings-adopt-eagle", state.tr("settings.import_from_another_app"), &assets::IMPORT, theme)
                        .on_press(|s: &mut DesktopState| {
                            s.open_dialog(crate::dialogs::Dialog::ImportSources);
                        }),
                ),
        )
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(setting_row(
            "Auto-Sync Imported Library",
            "Watch the app library this one was imported from for newly added or edited items and sync automatically.",
            toggle_switch(
                "set-eagle-auto-sync",
                "Auto-Sync Imported Library",
                state.prefs.eagle_auto_sync,
                theme,
                |s: &mut DesktopState| s.toggle_eagle_auto_sync(),
            ),
            theme,
        ))
        .children(state.eagle_watcher_status().map(|status| {
            text(status)
                .key("set-eagle-watcher-status")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap()
        }))
        .children(state.has_adopted_eagle_library().then(|| {
            row().w_full().child(
                small_button(
                    "set-sync-eagle-now",
                    if state.eagle_sync_job.is_some() { state.tr("sync.syncing") } else { state.tr("settings.sync_from_another_app") },
                    &assets::REFRESH,
                    theme,
                )
                .on_press(|s: &mut DesktopState| s.open_dialog(crate::dialogs::Dialog::SyncSources)),
            )
        }))
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(setting_row(
            state.tr("lock.read_only_mode"),
            "Lock the library against edits: ratings, tags, renames, moves, imports and trash are refused until you switch it off. Browsing and exports still work.",
            toggle_switch(
                "set-read-only",
                state.tr("lock.read_only_mode"),
                state.is_read_only(),
                theme,
                |s: &mut DesktopState| s.toggle_read_only_mode(),
            ),
            theme,
        ))
}

/// Plugins → Install Plugin: a local `plugin.json` / folder, or any repo / manifest URL.
fn install_plugin_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let busy = state.plugin_install_job.is_some();
    card(theme)
        .key("settings-install-plugin")
        .child(text("Install Plugin").font(TYPE_SUBHEAD).color(theme.text_primary))
        .child(
            text("From a local plugin.json or plugin folder, or any GitHub / GitLab / git repository or direct plugin.json URL. New plugins install switched off.")
                .font(TYPE_META)
                .color(theme.text_tertiary)
                .w_full()
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .gap(ui::GAP_ROW)
                .child(
                    small_button("settings-install-plugin-file", "Install from File…", &assets::IMPORT, theme)
                        .on_press(|_s: &mut DesktopState, tx: &mut Tx| {
                            let options = rune::FileDialogOptions {
                                title: "Install Suzaku plugin (plugin.json)".to_string(),
                                filters: vec![("Plugin manifest".to_string(), vec!["json".to_string()])],
                                ..rune::FileDialogOptions::default()
                            };
                            tx.open_file(options, |s: &mut DesktopState, result, _tx| {
                                if let Ok(Some(path)) = result {
                                    crate::plugins::begin_install_plugin_path(s, path);
                                }
                            });
                        }),
                )
                .child(
                    small_button("settings-install-plugin-folder", "Install from Folder…", &assets::FOLDER_OPEN, theme)
                        .on_press(|_s: &mut DesktopState, tx: &mut Tx| {
                            let options = rune::FileDialogOptions {
                                title: "Install Suzaku plugin folder".to_string(),
                                ..rune::FileDialogOptions::default()
                            };
                            tx.open_folder(options, |s: &mut DesktopState, result, _tx| {
                                if let Ok(Some(path)) = result {
                                    crate::plugins::begin_install_plugin_path(s, path);
                                }
                            });
                        }),
                ),
        )
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .child(
                    row()
                        .h(28.0)
                        .px(8.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .center_y()
                        .radius(7.0)
                        .fill(theme.sidebar)
                        .border(1.0, theme.border)
                        .child(
                            text_input(&state.plugin_install_edit, TYPE_MICRO.mono())
                                .key("settings-plugin-url-input")
                                .label("Plugin repository or plugin.json URL")
                                .single_line()
                                .h(24.0)
                                .align_y(Align::Center)
                                .grow(1.0)
                                .min_w(0.0)
                                .fill(Color::TRANSPARENT)
                                .focusable(true)
                                .placeholder(
                                    "https://github.com/user/repo or https://.../plugin.json",
                                    theme.text_tertiary,
                                )
                                .color(theme.text_primary)
                                .caret_color(theme.accent)
                                .on_edit(|s: &mut DesktopState| &mut s.plugin_install_edit)
                                .on_submit(|s: &mut DesktopState, _tx| {
                                    crate::plugins::begin_install_plugin_url(s);
                                }),
                        ),
                )
                .child(
                    small_button(
                        "settings-install-plugin-url",
                        if busy { "Installing…" } else { "Install from URL" },
                        &assets::EXTERNAL_LINK,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| crate::plugins::begin_install_plugin_url(s)),
                ),
        )
        .child(
            row()
                .key("settings-official-plugin-repo")
                .gap(ui::GAP_INLINE)
                .center_y()
                .role("button")
                .label("Use the official Suzaku plugin repository")
                .focusable(true)
                .hover_brightness(1.1)
                .on_press(|s: &mut DesktopState| {
                    s.plugin_install_edit = TextEdit::new(crate::plugins::OFFICIAL_PLUGIN_REPO);
                })
                .child(icon(&assets::PUZZLE, 12.0).color(theme.accent))
                .child(
                    text(format!("Use official repo · {}", crate::plugins::OFFICIAL_PLUGIN_REPO))
                        .font(TYPE_MICRO)
                        .color(theme.accent),
                ),
        )
}

/// General → Language selector dropdown with native language names.
fn language_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let pref = state.locale_preference();
    let current_label = match pref {
        phoenix_core::Locale::System => state.tr("settings.system_default"),
        other => other.native_name(),
    };
    let trigger = row()
        .key("set-language-dropdown")
        .h(30.0)
        .min_w(168.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(ui::RADIUS_CONTROL)
        .continuous_corners()
        .role("button")
        .label(format!(
            "{}: {}",
            state.tr("settings.language"),
            current_label
        ))
        .focusable(true)
        .press_scale(0.97)
        .fill(theme.ctl)
        .hover_fill(theme.ctl_strong)
        .border(
            1.0,
            if state.settings_language_open {
                theme.accent
            } else {
                theme.border
            },
        )
        .on_press(|s: &mut DesktopState| {
            s.settings_language_open = !s.settings_language_open;
        })
        .child(
            text(current_label)
                .font(TYPE_META_MEDIUM)
                .color(theme.text_primary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        )
        .child(icon(&assets::CARET_DOWN, 11.0).color(theme.text_secondary));

    let mut c = card(theme)
        .key("settings-language-card")
        .child(
            text(state.tr("settings.language"))
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(setting_row(
            state.tr("settings.language"),
            state.tr("settings.language_desc"),
            trigger,
            theme,
        ));

    if state.settings_language_open {
        let mut menu = col()
            .key("set-language-menu")
            .w_full()
            .padding(4.0)
            .gap(2.0)
            .radius(ui::RADIUS_CONTROL)
            .continuous_corners()
            .fill(theme.sidebar)
            .border(1.0, theme.border);
        for loc in phoenix_core::Locale::ALL_CHOICES {
            let selected = pref == loc;
            let label = match loc {
                phoenix_core::Locale::System => state.tr("settings.system_default"),
                other => other.native_name(),
            };
            menu = menu.child(
                row()
                    .key(format!("set-language-opt-{}", loc.tag()))
                    .w_full()
                    .h(28.0)
                    .px(10.0)
                    .gap(8.0)
                    .center_y()
                    .radius(ui::RADIUS_SMALL)
                    .continuous_corners()
                    .role("menuitemradio")
                    .label(label)
                    .checked(selected)
                    .focusable(true)
                    .fill(if selected {
                        theme.selrow
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(if selected { theme.selrow } else { theme.hover })
                    .on_press(move |s: &mut DesktopState| s.set_language(loc))
                    .child(
                        text(label)
                            .font(if selected {
                                TYPE_BODY_MEDIUM
                            } else {
                                TYPE_BODY
                            })
                            .color(if selected {
                                theme.text_primary
                            } else {
                                theme.text_secondary
                            })
                            .grow(1.0)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .children(selected.then(|| icon(&assets::CHECK, 12.0).color(theme.accent))),
            );
        }
        c = c.child(menu);
    }
    c
}

fn general_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    col()
        .w_full()
        .min_w(0.0)
        .gap(14.0)
        .child(language_card(state, theme))
        .child(
            card(theme)
                .child(
                    text(state.tr("settings.browsing"))
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    "Expand Subfolders by Default",
                    "Show subfolders above the items when you open a folder.",
                    toggle_switch(
                        "set-subfolders-default",
                        "Expand Subfolders by Default",
                        state.prefs.subfolders_expanded_default,
                        theme,
                        |s: &mut DesktopState| {
                            s.prefs.subfolders_expanded_default =
                                !s.prefs.subfolders_expanded_default;
                            crate::grid::set_subfolders_expanded(
                                s,
                                s.prefs.subfolders_expanded_default,
                            );
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row_stacked(
                    "Subfolder Panel Position",
                    "Dock the subfolder panel above, below, left of or right of a folder's items. Drag its divider to resize; double-click the divider to reset.",
                    segmented_control(
                        "set-subfolder-dock",
                        state.prefs.subfolder_dock,
                        &[
                            (SubfolderDock::Top.label(), SubfolderDock::Top),
                            (SubfolderDock::Bottom.label(), SubfolderDock::Bottom),
                            (SubfolderDock::Left.label(), SubfolderDock::Left),
                            (SubfolderDock::Right.label(), SubfolderDock::Right),
                        ],
                        theme,
                        crate::grid::set_subfolder_dock,
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Include Subfolder Items",
                    "Show items from nested folders in the current grid.",
                    toggle_switch(
                        "set-include-subfolders",
                        "Include Subfolder Items",
                        state.include_subfolders,
                        theme,
                        |s: &mut DesktopState| {
                            let next = !s.include_subfolders;
                            s.set_include_subfolders(next);
                        },
                    ),
                    theme,
                )),
        )
        .child(
            card(theme)
                .child(
                    text(state.tr("settings.active_library"))
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    crate::state::display_library_name(&state.library_name),
                    &format!(
                        "{} items · {} folders · {} tags",
                        format_thousands(state.total_items as usize),
                        format_thousands(state.folders.len()),
                        format_thousands(state.tag_catalog.len()),
                    ),
                    status_badge_green(
                        match state.live_library.as_ref() {
                            Some(lib) if !lib.is_catalog_ready() => "● Indexing…",
                            _ => "● Indexed",
                        },
                        theme,
                    ),
                    theme,
                )),
        )
        .children(library_storage_card(state, theme))
        .child(background_startup_card(state, theme))
        .child(crate::updates::settings(state, theme))
        .child(library_access_card(state, theme))
        .children(crate::crash_reports::card(state, theme))
}

/// General → Background & Startup: Start at Boot, Start Minimized to Tray and Keep Running in
/// Background (mirrored by the tray menu's checkmarks).
fn background_startup_card(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let mut card_el = card(theme)
        .key("settings-background-startup")
        .child(
            text(state.tr("settings.background_startup"))
                .font(TYPE_SUBHEAD)
                .color(theme.text_primary),
        )
        .child(setting_row(
            "Start Suzaku at Boot",
            "Launch Suzaku automatically when you sign in.",
            toggle_switch(
                "set-start-at-boot",
                "Start Suzaku at Boot",
                state.prefs.start_at_boot,
                theme,
                |s: &mut DesktopState| s.toggle_start_at_boot(),
            ),
            theme,
        ));
    if let Some(note) = &state.login_item_status_note {
        card_el = card_el.child(
            text(note.clone())
                .key("set-start-at-boot-note")
                .font(TYPE_META)
                .color(theme.text_secondary)
                .w_full()
                .wrap(),
        );
    }
    card_el
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(setting_row(
            "Start Minimized to Tray",
            "Launch quietly in the system tray without opening the window.",
            toggle_switch(
                "set-start-minimized",
                "Start Minimized to Tray",
                state.prefs.start_minimized,
                theme,
                |s: &mut DesktopState| s.toggle_start_minimized(),
            ),
            theme,
        ))
        .child(el().w_full().h(1.0).fill(theme.border))
        .child(setting_row(
            "Keep Running in Background",
            if cfg!(target_os = "macos") {
                "Closing the window hides Suzaku to the system tray for instant reopening. Quit from the tray menu or Cmd+Q."
            } else {
                "Closing the window hides Suzaku to the system tray for instant reopening. Quit from the tray menu or Ctrl+Q."
            },
            toggle_switch(
                "set-keep-running",
                "Keep Running in Background",
                state.prefs.keep_running_in_background,
                theme,
                |s: &mut DesktopState| s.toggle_keep_running_in_background(),
            ),
            theme,
        ))
}

fn appearance_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    use crate::state::ThemePreset;
    let color_hint = |color: rune::Color| color.hex()[..7].to_ascii_uppercase();
    let accent_swatches: &[(&str, &str)] = &[
        ("Vermilion", if theme.dark { "#FF8564" } else { "#AC3217" }),
        ("Sapphire", "#5B9BFF"),
        ("Indigo", "#6366F1"),
        ("Violet", "#A855F7"),
        ("Rose", "#F43F5E"),
        ("Amber", "#F59E0B"),
        ("Emerald", "#10B981"),
        ("Cyan", "#06B6D4"),
        ("Coral", "#FB7185"),
    ];

    let dot_ring = if theme.dark {
        rgba(255, 255, 255, 0.24)
    } else {
        rgba(15, 23, 42, 0.20)
    };
    let mut presets_wrap = row()
        .key("set-theme-presets")
        .w_full()
        .flex_wrap()
        .gap(ui::GAP_ROW);
    for (idx, &preset) in ThemePreset::ALL.iter().enumerate() {
        let active = state.prefs.theme_preset.in_mode(state.dark) == preset;
        let (bg_h, surf_h, acc_h) = preset.preview_hex();
        let c_bg = PhoenixTheme::parse_hex_color(bg_h).unwrap_or(theme.bg);
        let c_surf = PhoenixTheme::parse_hex_color(surf_h).unwrap_or(theme.surface);
        let c_acc = PhoenixTheme::parse_hex_color(acc_h).unwrap_or(theme.accent);
        presets_wrap = presets_wrap.child(
            row()
                .key(format!("set-theme-preset-{idx}"))
                .h(34.0)
                .px(10.0)
                .gap(ui::GAP_ROW)
                .center_y()
                .radius(ui::RADIUS_CONTROL)
                .continuous_corners()
                .role("button")
                .label(preset.label())
                .focusable(true)
                .press_scale(0.96)
                .fill(if active { theme.selrow } else { theme.sidebar })
                .border(1.0, if active { theme.accent } else { theme.border })
                .hover_fill(theme.hover)
                .on_press(move |s: &mut DesktopState| {
                    s.prefs.theme_preset = preset;
                    s.dark = preset.is_dark();
                    s.prefs.dark = s.dark;
                    s.save_prefs();
                })
                .child(
                    row()
                        .gap(3.0)
                        .center_y()
                        .child(
                            el().size(10.0, 10.0)
                                .radius(5.0)
                                .fill(c_bg)
                                .border(1.0, dot_ring),
                        )
                        .child(
                            el().size(10.0, 10.0)
                                .radius(5.0)
                                .fill(c_surf)
                                .border(1.0, dot_ring),
                        )
                        .child(
                            el().size(10.0, 10.0)
                                .radius(5.0)
                                .fill(c_acc)
                                .border(1.0, dot_ring),
                        ),
                )
                .child(
                    text(preset.label())
                        .font(TYPE_MICRO_CONTROL)
                        .color(if active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        }),
                ),
        );
    }

    let mut swatches_row = row()
        .key("set-accent-swatches")
        .w_full()
        .flex_wrap()
        .gap(ui::GAP_ROW)
        .center_y();
    for (idx, &(name, hex)) in accent_swatches.iter().enumerate() {
        let hex_owned = hex.to_string();
        let color = PhoenixTheme::parse_hex_color(hex).unwrap_or(theme.accent);
        let active = state.prefs.accent_hex.eq_ignore_ascii_case(hex);
        swatches_row = swatches_row.child(
            el().key(format!("set-accent-swatch-{idx}"))
                .size(24.0, 24.0)
                .radius(ui::RADIUS_PANEL)
                .center()
                .role("button")
                .label(format!("Accent {name} ({hex})"))
                .help(format!("{name} ({hex})"))
                .focusable(true)
                .press_scale(0.94)
                .fill(color)
                .border(
                    if active { 2.0 } else { 1.0 },
                    if active {
                        theme.text_primary
                    } else {
                        theme.border
                    },
                )
                .on_press(move |s: &mut DesktopState| {
                    s.prefs.accent_hex = hex_owned.clone();
                    s.settings_accent_hex_edit = TextEdit::new(&hex_owned);
                    s.save_prefs();
                }),
        );
    }
    swatches_row = swatches_row.child(
        row()
            .h(26.0)
            .w(116.0)
            .px(8.0)
            .gap(ui::GAP_INLINE)
            .center_y()
            .radius(ui::RADIUS_SMALL)
            .fill(theme.sidebar)
            .border(1.0, theme.border)
            .child(el().size(10.0, 10.0).radius(5.0).fill(
                PhoenixTheme::parse_hex_color(&state.prefs.accent_hex).unwrap_or(theme.accent),
            ))
            .child(
                text_input(&state.settings_accent_hex_edit, TYPE_MICRO.mono())
                    .key("set-accent-hex")
                    .label("Custom accent hex color")
                    .single_line()
                    .align_y(Align::Center)
                    .placeholder(color_hint(theme.accent), theme.text_tertiary)
                    .color(theme.text_primary)
                    .caret_color(theme.accent)
                    .fill(Color::TRANSPARENT)
                    .focusable(true)
                    .grow(1.0)
                    .min_w(0.0)
                    .h(22.0)
                    .on_edit(|s: &mut DesktopState| &mut s.settings_accent_hex_edit)
                    .on_input_change(|s: &mut DesktopState, _| {
                        let txt = s.settings_accent_hex_edit.text.trim().to_string();
                        if txt.is_empty() || PhoenixTheme::parse_hex_color(&txt).is_some() {
                            s.prefs.accent_hex = txt;
                            s.save_prefs();
                        }
                    }),
            ),
    );

    let custom_surfaces = row()
        .w_full()
        .min_w(0.0)
        .gap(10.0)
        .flex_wrap()
        .child(
            row()
                .h(28.0)
                .w(190.0)
                .px(8.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .fill(theme.sidebar)
                .border(1.0, theme.border)
                .child(text("Window").font(TYPE_MICRO).color(theme.text_tertiary))
                .child(
                    el().size(10.0, 10.0)
                        .radius(5.0)
                        .fill(theme.bg)
                        .border(1.0, dot_ring),
                )
                .child(
                    text_input(&state.settings_bg_hex_edit, TYPE_MICRO.mono())
                        .key("set-bg-hex")
                        .label("Custom chassis background hex color")
                        .single_line()
                        .align_y(Align::Center)
                        .placeholder(color_hint(theme.bg), theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .grow(1.0)
                        .min_w(0.0)
                        .h(22.0)
                        .on_edit(|s: &mut DesktopState| &mut s.settings_bg_hex_edit)
                        .on_input_change(|s: &mut DesktopState, _| {
                            let txt = s.settings_bg_hex_edit.text.trim().to_string();
                            if txt.is_empty() || PhoenixTheme::parse_hex_color(&txt).is_some() {
                                s.prefs.custom_bg_hex = txt;
                                s.save_prefs();
                            }
                        }),
                ),
        )
        .child(
            row()
                .h(28.0)
                .w(190.0)
                .px(8.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .fill(theme.sidebar)
                .border(1.0, theme.border)
                .child(text("Canvas").font(TYPE_MICRO).color(theme.text_tertiary))
                .child(
                    el().size(10.0, 10.0)
                        .radius(5.0)
                        .fill(theme.surface)
                        .border(1.0, dot_ring),
                )
                .child(
                    text_input(&state.settings_surface_hex_edit, TYPE_MICRO.mono())
                        .key("set-surface-hex")
                        .label("Custom canvas surface hex color")
                        .single_line()
                        .align_y(Align::Center)
                        .placeholder(color_hint(theme.surface), theme.text_tertiary)
                        .color(theme.text_primary)
                        .caret_color(theme.accent)
                        .fill(Color::TRANSPARENT)
                        .focusable(true)
                        .grow(1.0)
                        .min_w(0.0)
                        .h(22.0)
                        .on_edit(|s: &mut DesktopState| &mut s.settings_surface_hex_edit)
                        .on_input_change(|s: &mut DesktopState, _| {
                            let txt = s.settings_surface_hex_edit.text.trim().to_string();
                            if txt.is_empty() || PhoenixTheme::parse_hex_color(&txt).is_some() {
                                s.prefs.custom_surface_hex = txt;
                                s.save_prefs();
                            }
                        }),
                ),
        )
        .child(
            row()
                .key("set-theme-reset")
                .h(28.0)
                .px(10.0)
                .center()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label("Reset theme colors")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(|s: &mut DesktopState| {
                    s.prefs.theme_preset = if s.dark {
                        ThemePreset::ObsidianStudio
                    } else {
                        ThemePreset::MuseumAlabaster
                    };
                    s.prefs.accent_hex.clear();
                    s.prefs.custom_bg_hex.clear();
                    s.prefs.custom_surface_hex.clear();
                    s.prefs.card_radius = 8.0;
                    s.settings_accent_hex_edit = TextEdit::default();
                    s.settings_bg_hex_edit = TextEdit::default();
                    s.settings_surface_hex_edit = TextEdit::default();
                    s.save_prefs();
                })
                .child(
                    text("Reset Colors")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_primary),
                ),
        );

    col()
        .w_full()
        .min_w(0.0)
        .gap(14.0)
        .child(
            card(theme)
                .child(
                    text("Theme & Custom Colors")
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    "Color Mode",
                    "Switch between Dark and Light studio modes.",
                    segmented_control(
                        "set-theme-mode",
                        state.dark,
                        &[("Dark", true), ("Light", false)],
                        theme,
                        |s: &mut DesktopState, dark| {
                            s.dark = dark;
                            s.prefs.dark = dark;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(
                    col()
                        .w_full()
                        .gap(ui::GAP_INLINE)
                        .child(
                            text("Theme Presets")
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary),
                        )
                        .child(presets_wrap),
                )
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(
                    col()
                        .w_full()
                        .gap(ui::GAP_INLINE)
                        .child(
                            text("Accent Color")
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary),
                        )
                        .child(swatches_row),
                )
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(
                    col()
                        .w_full()
                        .gap(ui::GAP_INLINE)
                        .child(
                            text("Custom colors")
                                .font(TYPE_BODY_MEDIUM)
                                .color(theme.text_primary),
                        )
                        .child(custom_surfaces),
                ),
        )
        .child(
            card(theme)
                .child(
                    text("Grid & Studio Layout")
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    "Thumbnail Corner Radius",
                    "Adjust card corner roundness across the media grid.",
                    segmented_control(
                        "set-card-radius",
                        state.prefs.card_radius.round() as i32,
                        &[("0px", 0), ("4px", 4), ("8px", 8), ("12px", 12)],
                        theme,
                        |s: &mut DesktopState, r| {
                            s.prefs.card_radius = r as f32;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Show Item Captions",
                    "Display filename and pixel dimensions beneath thumbnails in grid views (C).",
                    toggle_switch(
                        "set-captions",
                        "Show Item Captions",
                        state.show_captions,
                        theme,
                        |s| {
                            let next = !s.show_captions;
                            s.set_show_captions(next);
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Panel Dock Layout",
                    "Use the dock icon on any panel header (Library, Viewer, Info, Assistant, Subfolders) to move or stack panels.",
                    small_button(
                        "set-reset-panel-layout",
                        "Reset Layout",
                        &assets::DOCK_MOVE,
                        theme,
                    )
                    .on_press(|s: &mut DesktopState| {
                        s.prefs.panel_docks.reset();
                        s.save_prefs();
                        s.status_toast = Some("Panel layout reset to defaults".to_string());
                    }),
                    theme,
                )),
        )
}

fn viewer_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    use crate::prefs_ext::ViewerBackground;
    col()
        .w_full()
        .min_w(0.0)
        .gap(14.0)
        .child(
            card(theme)
                .key("settings-preview-image")
                .child(
                    text("Image")
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row_stacked(
                    "Viewer Background",
                    "The backdrop behind images and videos in the full-screen Viewer.",
                    segmented_control(
                        "set-viewer-bg",
                        state.prefs.preview.background,
                        &ViewerBackground::ALL.map(|b| (b.label(), b)),
                        theme,
                        |s: &mut DesktopState, bg| {
                            s.prefs.preview.background = bg;
                            s.viewer_edit.background =
                                crate::viewer::edit::StageBackground::from_viewer_bg(bg);
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Full-Resolution Preload Radius",
                    "How many previous and next images to decode at full resolution in the background while viewing.",
                    segmented_control(
                        "set-preload-radius",
                        state.prefs.viewer_preload_radius,
                        &[("±1", 1u8), ("±2", 2u8), ("±3", 3u8), ("±5", 5u8)],
                        theme,
                        |s: &mut DesktopState, r| {
                            s.prefs.viewer_preload_radius = r;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Loupe Magnification (Z)",
                    "Default zoom level for the cursor-following optical detail loupe. Scroll while Loupe is active to adjust.",
                    segmented_control(
                        "set-loupe-zoom",
                        (state.prefs.viewer_loupe_zoom * 10.0).round() as i32,
                        &[("2×", 20), ("2.5×", 25), ("4×", 40), ("6×", 60)],
                        theme,
                        |s: &mut DesktopState, z10| {
                            s.prefs.viewer_loupe_zoom = (z10 as f32) / 10.0;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Loupe Lens Shape",
                    "Optical circle or precision squircle lens (Shift+Z in Viewer).",
                    segmented_control(
                        "set-loupe-shape",
                        state.prefs.viewer_loupe_square,
                        &[("Circle", false), ("Squircle", true)],
                        theme,
                        |s: &mut DesktopState, sq| {
                            s.prefs.viewer_loupe_square = sq;
                            s.save_prefs();
                        },
                    ),
                    theme,
                )),
        )
        .child(
            card(theme)
                .key("settings-preview-video")
                .child(
                    text("Video")
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    "Autoplay Videos",
                    "Start a video playing as soon as the Viewer shows it. Off opens it paused on the first frame.",
                    toggle_switch(
                        "set-video-autoplay",
                        "Autoplay Videos",
                        state.prefs.preview.video_autoplay,
                        theme,
                        |s: &mut DesktopState| {
                            s.prefs.preview.video_autoplay = !s.prefs.preview.video_autoplay;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Loop Videos",
                    "Restart a video when it reaches the end. Toggle per clip with the repeat button in the player.",
                    toggle_switch(
                        "set-video-loop",
                        "Loop Videos",
                        state.prefs.video_looping,
                        theme,
                        |s: &mut DesktopState| {
                            s.prefs.video_looping = !s.prefs.video_looping;
                            s.save_prefs();
                            crate::inspector::apply_inspector_video_prefs(s);
                        },
                    ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row(
                    "Global Mute Videos",
                    "Start every video muted in the Viewer and Inspector previews.",
                    toggle_switch(
                        "set-video-global-mute",
                        "Global Mute Videos",
                        state.prefs.video_global_mute,
                        theme,
                        |s: &mut DesktopState| {
                            s.prefs.video_global_mute = !s.prefs.video_global_mute;
                            if s.prefs.video_global_mute {
                                s.prefs.video_muted = true;
                            }
                            s.save_prefs();
                            crate::inspector::apply_inspector_video_prefs(s);
                        },
                    ),
                    theme,
                )),
        )
}

fn plugins_tab(
    state: &DesktopState,
    theme: &PhoenixTheme,
    plugins: &[crate::plugins::PluginManifest],
) -> El {
    let mut stack = col().w_full().min_w(0.0).gap(12.0);
    if let Some(confirm_card) = crate::plugin_store_ui::pending_command_confirm_card(state, theme) {
        stack = stack.child(confirm_card);
    }
    stack = stack
        .child(install_plugin_card(state, theme))
        .child(crate::plugin_store_ui::plugin_sources_card(state, theme))
        .child(crate::plugin_store_ui::plugin_store_card(state, theme))
        .child(
            row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(ui::GAP_ROW)
                .child(
                    text(format!("Installed Plugins ({})", plugins.len()))
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    row()
                        .key("settings-reload-plugins")
                        .h(28.0)
                        .px(10.0)
                        .gap(ui::GAP_INLINE)
                        .center_y()
                        .radius(7.0)
                        .role("button")
                        .label("Reload Plugins")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(|s: &mut DesktopState| crate::plugins::begin_plugin_scan(s, true))
                        .child(icon(&assets::REFRESH, 13.0).color(theme.text_secondary))
                        .child(
                            text("Reload")
                                .font(TYPE_META_MEDIUM)
                                .color(theme.text_primary),
                        ),
                )
                .child(
                    row()
                        .key("settings-open-plugins-dir")
                        .h(28.0)
                        .px(10.0)
                        .gap(ui::GAP_INLINE)
                        .center_y()
                        .radius(7.0)
                        .role("button")
                        .label("Open Plugins Folder")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(crate::plugins::open_plugins_folder)
                        .child(icon(&assets::FOLDER_OPEN, ui::ICON_INLINE).color(theme.chip_folder))
                        .child(
                            text("Open Plugins Folder")
                                .font(TYPE_META_MEDIUM)
                                .color(theme.text_primary),
                        ),
                ),
        );

    if plugins.is_empty() {
        stack = stack.child(
            card(theme)
                .key("settings-plugins-empty")
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(12.0)
                        .child(
                            el().size(34.0, 34.0)
                                .radius(ui::RADIUS_CONTROL)
                                .center()
                                .fill(theme.ctl)
                                .border(1.0, theme.border)
                                .child(icon(&assets::PUZZLE, 17.0).color(theme.text_tertiary)),
                        )
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .shrink()
                                .gap(4.0)
                                .child(
                                    text("No plugins installed yet")
                                        .font(TYPE_BODY_MEDIUM)
                                        .color(theme.text_primary)
                                        .w_full()
                                        .wrap(),
                                )
                                .child(
                                    text("Install official plugins (Autotagger, Prompt Extractor, Funscript, themes, macros) from the Plugin Store above (Fredddi43/suzaku-plugins), from a local file/folder or URL, or place plugin folders inside your plugins directory.")
                                        .font(TYPE_META)
                                        .color(theme.text_tertiary)
                                        .w_full()
                                        .wrap(),
                                ),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .gap(ui::GAP_ROW)
                        .flex_wrap()
                        .child(
                            small_button(
                                "settings-plugins-empty-open-dir",
                                "Open Plugins Folder",
                                &assets::FOLDER_OPEN,
                                theme,
                            )
                            .on_press(crate::plugins::open_plugins_folder),
                        ),
                ),
        );
    }

    for plugin in plugins {
        let enabled = crate::plugins::enabled(state, plugin);
        let display_name = plugin.display_name().to_string();
        let pid_toggle = plugin.id.clone();
        let display_name_toggle = display_name.clone();
        let has_panel = plugin
            .capabilities
            .contains(&crate::plugins::PluginCapability::RunnerPanel);
        let has_actions = !plugin.actions.is_empty();
        let pid_expand = plugin.id.clone();
        let expanded = !has_panel
            && enabled
            && state.plugin_config_expanded.as_deref() == Some(plugin.id.as_str());
        let read_only = state.prefs.read_only_mode;

        let mut cap_row = row().w_full().flex_wrap().gap(5.0);
        for cap in &plugin.capabilities {
            let is_cmd_hook = matches!(cap, crate::plugins::PluginCapability::CommandHook);
            let (fill, border, fg) = if is_cmd_hook {
                (
                    rgba(239, 68, 68, 0.14),
                    rgba(239, 68, 68, 0.42),
                    rgba(248, 113, 113, 1.0),
                )
            } else {
                (theme.ctl, theme.border, theme.text_secondary)
            };
            cap_row = cap_row.child(
                row()
                    .h(20.0)
                    .px(7.0)
                    .center()
                    .radius(5.0)
                    .fill(fill)
                    .border(1.0, border)
                    .child(
                        text(if is_cmd_hook {
                            "Script Hook (OS Commands)"
                        } else {
                            cap.label()
                        })
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(fg),
                    ),
            );
        }

        let mut title_row = row()
            .w_full()
            .min_w(0.0)
            .gap(ui::GAP_INLINE)
            .center_y()
            .child(
                text(display_name.clone())
                    .font(TYPE_SUBHEAD)
                    .color(theme.text_primary)
                    .min_w(0.0)
                    .shrink()
                    .truncate(),
            )
            .child(
                row()
                    .h(18.0)
                    .px(6.0)
                    .center()
                    .radius(4.0)
                    .fill(theme.ctl)
                    .child(
                        text(format!("v{}", plugin.version))
                            .font(TYPE_MICRO_TABULAR)
                            .color(theme.text_tertiary),
                    ),
            );
        if plugin.builtin {
            title_row = title_row.child(
                row()
                    .h(18.0)
                    .px(6.0)
                    .center()
                    .radius(4.0)
                    .fill(theme.ctl)
                    .child(
                        text("Built-in")
                            .font(TYPE_MICRO_SEMIBOLD)
                            .color(theme.text_tertiary),
                    ),
            );
        }

        let mut pcard = card(theme)
            .key(format!("plugin-card-{}", plugin.id))
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .items_start()
                    .gap(12.0)
                    .child(
                        el().size(34.0, 34.0)
                            .radius(ui::RADIUS_CONTROL)
                            .center()
                            .fill(if enabled {
                                theme.accent.alpha(0.16)
                            } else {
                                theme.ctl
                            })
                            .border(1.0, theme.border)
                            .child(icon(&assets::PUZZLE, 17.0).color(if enabled {
                                theme.accent
                            } else {
                                theme.text_tertiary
                            })),
                    )
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .shrink()
                            .gap(3.0)
                            .child(title_row)
                            .child(
                                text(&plugin.description)
                                    .font(TYPE_META)
                                    .color(theme.text_secondary)
                                    .w_full()
                                    .wrap(),
                            ),
                    )
                    .child(
                        row()
                            .gap(ui::GAP_ROW)
                            .center_y()
                            .pt(2.0)
                            .children((enabled && (has_actions || has_panel)).then(|| {
                                el().key(format!("plugin-cfg-{}", plugin.id))
                                    .h(26.0)
                                    .px(9.0)
                                    .radius(ui::RADIUS_SMALL)
                                    .center()
                                    .role("button")
                                    .label(if has_panel {
                                        format!("Open {display_name}")
                                    } else {
                                        format!("{display_name} actions")
                                    })
                                    .focusable(true)
                                    .fill(theme.ctl)
                                    .hover_fill(theme.ctl_strong)
                                    .on_press(move |s: &mut DesktopState| {
                                        if has_panel && enabled {
                                            s.open_runner_panel(&pid_expand);
                                        } else if s.plugin_config_expanded.as_deref()
                                            == Some(pid_expand.as_str())
                                        {
                                            s.plugin_config_expanded = None;
                                        } else {
                                            s.plugin_config_expanded = Some(pid_expand.clone());
                                        }
                                    })
                                    .child(
                                        text(if has_panel && enabled {
                                            "Open…"
                                        } else if expanded {
                                            "Hide"
                                        } else {
                                            "Actions"
                                        })
                                        .font(TYPE_MICRO_SEMIBOLD)
                                        .color(theme.text_secondary),
                                    )
                            }))
                            .children((!plugin.builtin).then(|| {
                                let pid_uninstall = plugin.id.clone();
                                let name_uninstall = display_name.clone();
                                let root_uninstall = plugin.root_dir.clone();
                                let mut btn = row()
                                    .key(format!("plugin-uninstall-{}", plugin.id))
                                    .h(26.0)
                                    .px(9.0)
                                    .gap(5.0)
                                    .center_y()
                                    .radius(ui::RADIUS_SMALL)
                                    .role("button")
                                    .label(format!("Uninstall {display_name}"))
                                    .focusable(true)
                                    .press_scale(0.96)
                                    .fill(theme.ctl)
                                    .hover_fill(theme.ctl_strong)
                                    .border(1.0, theme.border)
                                    .on_press(move |s: &mut DesktopState| {
                                        crate::plugin_store_ui::begin_uninstall_plugin(
                                            s,
                                            pid_uninstall.clone(),
                                            name_uninstall.clone(),
                                            root_uninstall.clone(),
                                        );
                                    })
                                    .child(icon(&assets::TRASH, 12.0).color(if read_only {
                                        theme.text_tertiary
                                    } else {
                                        theme.text_secondary
                                    }))
                                    .child(text("Uninstall").font(TYPE_MICRO_SEMIBOLD).color(
                                        if read_only {
                                            theme.text_tertiary
                                        } else {
                                            theme.text_secondary
                                        },
                                    ));
                                if read_only {
                                    btn = btn.opacity(0.45);
                                }
                                btn
                            }))
                            .child(toggle_switch(
                                format!("plugin-toggle-{}", plugin.id),
                                format!("Enable {display_name}"),
                                enabled,
                                theme,
                                move |s: &mut DesktopState| {
                                    let next = !is_plugin_enabled(s, &pid_toggle);
                                    set_plugin_enabled(s, &pid_toggle, next);
                                    s.status_toast = Some(format!(
                                        "{} plugin “{display_name_toggle}”",
                                        if next { "Enabled" } else { "Disabled" }
                                    ));
                                },
                            )),
                    ),
            )
            .child(cap_row);

        if expanded && !plugin.actions.is_empty() {
            let mut acts = col()
                .w_full()
                .min_w(0.0)
                .pt(10.0)
                .gap(ui::GAP_ROW)
                .border_sides([1.0, 0.0, 0.0, 0.0], theme.border);
            for act in &plugin.actions {
                let pid = plugin.id.clone();
                let aid = act.id.clone();
                let mut info_col = col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(
                        text(&act.label)
                            .font(TYPE_META_MEDIUM)
                            .color(theme.text_primary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text(&act.description)
                            .font(TYPE_MICRO)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    );
                if !act.command.is_empty() {
                    info_col = info_col.child(
                        text(format!("Command: {}", act.command.join(" ")))
                            .font(TYPE_MICRO.mono())
                            .color(rgba(248, 113, 113, 1.0))
                            .w_full()
                            .wrap(),
                    );
                }
                acts = acts.child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(12.0)
                        .child(info_col)
                        .child(
                            el().key(format!("plugin-run-{}-{}", plugin.id, act.id))
                                .h(26.0)
                                .px(11.0)
                                .radius(ui::RADIUS_SMALL)
                                .center()
                                .role("button")
                                .label(format!("Run {}", act.label))
                                .focusable(true)
                                .press_scale(0.96)
                                .fill(theme.accent_fill)
                                .hover_brightness(1.08)
                                .on_press(move |s: &mut DesktopState| {
                                    match run_plugin_action(s, &pid, &aid) {
                                        Ok(msg) => {
                                            s.status_toast = Some(msg);
                                            s.close_settings();
                                        }
                                        Err(e) => s.status_toast = Some(e),
                                    }
                                })
                                .child(
                                    text("Run").font(TYPE_MICRO_SEMIBOLD).color(theme.on_accent),
                                ),
                        ),
                );
            }
            pcard = pcard.child(acts);
        }

        stack = stack.child(pcard);
    }

    stack
}

/// Green while the MCP server answers, amber while it is on but the background server does not,
/// grey until the first check lands, and no light while it is off.
pub(crate) fn mcp_status_color(status: McpStatus) -> Option<Color> {
    match status {
        McpStatus::Live => Some(MCP_LIVE),
        McpStatus::NotResponding => Some(MCP_NOT_RESPONDING),
        McpStatus::Checking => Some(MCP_CHECKING),
        McpStatus::Off => None,
    }
}

const MCP_LIVE: Color = rgba(74, 222, 128, 1.0);
const MCP_NOT_RESPONDING: Color = rgba(251, 191, 36, 1.0);
const MCP_CHECKING: Color = rgba(148, 163, 184, 1.0);

/// The status line under the MCP card's title.
pub(crate) fn mcp_status_text(status: McpStatus) -> &'static str {
    match status {
        McpStatus::Live => "Running. AI agents can connect with the config below.",
        McpStatus::NotResponding => {
            "Turned on, but Suzaku's background server isn't responding. It starts with Suzaku; \
             restart the app if this lasts."
        }
        McpStatus::Checking => "Checking whether Suzaku's background server is running…",
        McpStatus::Off => "Off. AI agents can't reach your library.",
    }
}

/// Shown under the config row: the copied config names the library open now.
pub(crate) const MCP_CONFIG_LIBRARY_NOTE: &str =
    "The config points at the library that's open now. Copy it again after you switch libraries.";

/// The text of the config row: the command the copied config runs (the literal `command` and
/// first argument an MCP client starts), or why there is nothing to copy.
pub(crate) fn mcp_command_label(daemon: Option<&std::path::Path>) -> String {
    mcp_command_label_for(daemon, crate::MICROSOFT_STORE)
}

pub(crate) fn mcp_command_label_for(
    daemon: Option<&std::path::Path>,
    microsoft_store: bool,
) -> String {
    match daemon {
        Some(bin) => format!(
            "{} --mcp-stdio",
            crate::library::mcp_daemon_command_for(bin, microsoft_store)
        ),
        None => "Suzaku's background server isn't installed next to this app, so there is no \
                 config to copy."
            .to_string(),
    }
}

/// The value of the Tools box: the count the server listed, or a dash while it is unknown.
pub(crate) fn mcp_tool_count_label(count: Option<usize>) -> String {
    match count {
        Some(1) => "1 tool".to_string(),
        Some(n) => format!("{n} tools"),
        None => "—".to_string(),
    }
}

fn mcp_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let status = state.mcp_status();
    let light = mcp_status_color(status);
    let daemon = crate::library::local_daemon_binary();
    let config = daemon.as_deref().map(|bin| {
        let db = state.active_library_path();
        let data_dir = phoenix_db::layout::user_dir();
        crate::library::mcp_stdio_config(bin, db.as_deref(), data_dir.as_deref())
    });
    let command_line = mcp_command_label(daemon.as_deref());

    let copy_row = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(10.0)
        .padding(10.0)
        .radius(7.0)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(
            text(command_line)
                .font(TYPE_META.mono())
                .color(theme.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .truncate(),
        );
    let copy_row = match config {
        Some(copy_cfg) => copy_row.child(
            row()
                .key("settings-copy-mcp")
                .h(28.0)
                .px(11.0)
                .gap(ui::GAP_INLINE)
                .center_y()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label("Copy MCP Config JSON")
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.accent_fill)
                .hover_brightness(1.08)
                .on_press(move |s: &mut DesktopState, tx: &mut Tx| {
                    tx.copy(copy_cfg.clone());
                    s.status_toast = Some("Copied MCP config JSON".to_string());
                })
                .child(icon(&assets::COPY, 13.0).color(theme.on_accent))
                .child(
                    text("Copy MCP Config")
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(theme.on_accent),
                ),
        ),
        None => copy_row,
    };

    col()
        .w_full()
        .min_w(0.0)
        .gap(14.0)
        .child(
            col()
                .w_full()
                .min_w(0.0)
                .padding(ui::PAD_CARD)
                .gap(14.0)
                .radius(11.0)
                .continuous_corners()
                .fill(theme.card)
                .border_gradient(
                    1.0,
                    match status {
                        McpStatus::Live => {
                            rgba(74, 222, 128, if theme.dark { 0.38 } else { 0.45 })
                        }
                        McpStatus::NotResponding => {
                            rgba(251, 191, 36, if theme.dark { 0.32 } else { 0.4 })
                        }
                        McpStatus::Checking | McpStatus::Off => theme.border,
                    },
                    theme.border,
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(12.0)
                        .child(
                            col().pt(5.0).child(
                                el().key("settings-mcp-status-light")
                                    .size(10.0, 10.0)
                                    .radius(5.0)
                                    .fill(light.unwrap_or(theme.text_tertiary))
                                    .shadow(
                                        0.0,
                                        if status == McpStatus::Live { 10.0 } else { 0.0 },
                                        if status == McpStatus::Live {
                                            rgba(74, 222, 128, 0.55)
                                        } else {
                                            rgba(0, 0, 0, 0.0)
                                        },
                                    ),
                            ),
                        )
                        .child(
                            col()
                                .grow(1.0)
                                .min_w(0.0)
                                .shrink()
                                .gap(3.0)
                                .child(
                                    text("MCP Server for AI Agents")
                                        .font(TYPE_SUBHEAD)
                                        .color(theme.text_primary)
                                        .w_full()
                                        .wrap(),
                                )
                                .child(
                                    text(mcp_status_text(status))
                                        .font(TYPE_META)
                                        .color(theme.text_secondary)
                                        .w_full()
                                        .wrap(),
                                ),
                        )
                        .child(col().pt(1.0).child(toggle_switch(
                            "set-mcp-enabled",
                            "Enable MCP Server",
                            state.prefs.mcp_enabled,
                            theme,
                            |s| {
                                s.prefs.mcp_enabled = !s.prefs.mcp_enabled;
                                s.save_prefs();
                            },
                        ))),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .equal_columns(3)
                        .gap(ui::GAP_ROW)
                        .child(telemetry_box(
                            "Status",
                            match status {
                                McpStatus::Live => "Running",
                                McpStatus::NotResponding => "Not responding",
                                McpStatus::Checking => "Checking…",
                                McpStatus::Off => "Off",
                            },
                            theme,
                        ))
                        .child(telemetry_box(
                            "Tools",
                            &mcp_tool_count_label(state.mcp_tool_count),
                            theme,
                        ))
                        .child(telemetry_box(
                            "Agent Access",
                            match state.prefs.mcp_write_mode {
                                McpWriteMode::ReadOnly => "Read-only",
                                McpWriteMode::ProposeChangeSet => "Propose changes",
                                McpWriteMode::DirectControl => "Full app control",
                            },
                            theme,
                        )),
                )
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(setting_row_stacked(
                    "Agent Access",
                    "Choose whether AI agents can only read your library, propose changes for you \
                     to review, or edit and control the app directly.",
                    segmented_control(
                        "set-mcp-write",
                        state.prefs.mcp_write_mode,
                        &[
                            ("Read-Only", McpWriteMode::ReadOnly),
                            ("Propose", McpWriteMode::ProposeChangeSet),
                            ("Full Control", McpWriteMode::DirectControl),
                        ],
                        theme,
                        |s: &mut DesktopState, m| {
                            s.prefs.mcp_write_mode = m;
                            s.save_prefs();
                        },
                    ),
                    theme,
                ))
                .child(copy_row)
                .child(
                    text(MCP_CONFIG_LIBRARY_NOTE)
                        .font(TYPE_META)
                        .color(theme.text_tertiary)
                        .w_full()
                        .wrap(),
                ),
        )
        .child(
            card(theme)
                .key("settings-mobile-pairing-card")
                .child(
                    text("Mobile Companion Pairing")
                        .font(TYPE_SUBHEAD)
                        .color(theme.text_primary),
                )
                .child(setting_row(
                    "Pair Suzaku Mobile",
                    "Open the QR pairing modal to connect your iPhone or Android device over Tailscale or LAN.",
                    row()
                        .key("settings-open-pair")
                        .h(30.0)
                        .px(12.0)
                        .gap(ui::GAP_INLINE)
                        .center_y()
                        .radius(7.0)
                        .role("button")
                        .label("Open Pairing Modal")
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(|s: &mut DesktopState| {
                            s.open_pairing_modal();
                        })
                        .child(icon(&assets::MOBILE_PAIR, ui::ICON_INLINE).color(theme.accent))
                        .child(
                            text("Pair Mobile…")
                                .font(TYPE_META_MEDIUM)
                                .color(theme.text_primary),
                        ),
                    theme,
                ))
                .child(el().w_full().h(1.0).fill(theme.border))
                .child(paired_devices_section(state, theme)),
        )
}

/// Window within which a paired mobile device shows the green "recently active" dot (5 minutes).
pub(crate) const PAIRED_DEVICE_ACTIVE_WINDOW_MS: i64 = 5 * 60 * 1_000;

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn paired_device_is_recently_active(
    dev: &crate::library::PairedDeviceInfo,
    now_ms: i64,
) -> bool {
    dev.last_seen_ms > 0
        && now_ms >= dev.last_seen_ms
        && now_ms.saturating_sub(dev.last_seen_ms) <= PAIRED_DEVICE_ACTIVE_WINDOW_MS
}

pub(crate) fn format_relative_age(ts_ms: i64, now_ms: i64) -> String {
    if ts_ms <= 0 {
        return "unknown".to_string();
    }
    let delta_ms = now_ms.saturating_sub(ts_ms).max(0);
    let secs = delta_ms / 1_000;
    if secs < 45 {
        "just now".to_string()
    } else if secs < 3_600 {
        format!("{}m ago", (secs / 60).max(1))
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

pub(crate) fn format_paired_device_subtitle(
    dev: &crate::library::PairedDeviceInfo,
    now_ms: i64,
) -> String {
    let mut parts = Vec::new();
    if paired_device_is_recently_active(dev, now_ms) {
        parts.push(format!(
            "Active {}",
            format_relative_age(dev.last_seen_ms, now_ms)
        ));
    } else if dev.last_seen_ms > 0 {
        parts.push(format!(
            "Last seen {}",
            format_relative_age(dev.last_seen_ms, now_ms)
        ));
    }
    if let Some(addr) = dev.remote_addr.as_deref().filter(|s| !s.is_empty()) {
        parts.push(addr.to_string());
    }
    if dev.paired_at_ms > 0 {
        parts.push(format!(
            "Paired {}",
            format_relative_age(dev.paired_at_ms, now_ms)
        ));
    }
    if parts.is_empty() {
        dev.platform.label().to_string()
    } else {
        parts.join(" · ")
    }
}

fn paired_devices_section(state: &DesktopState, theme: &PhoenixTheme) -> El {
    let now_ms = current_unix_ms();
    let count = state.paired_devices.len();
    let mut header = row()
        .key("settings-paired-devices-header")
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .child(
            text("Paired Devices")
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary),
        );
    if count > 0 {
        header = header.child(
            row()
                .key("settings-paired-devices-count")
                .h(18.0)
                .px(6.0)
                .center()
                .radius(9.0)
                .fill(theme.ctl)
                .child(
                    text(count.to_string())
                        .font(TYPE_MICRO_TABULAR)
                        .color(theme.text_secondary),
                ),
        );
    }
    header = header.child(el().grow(1.0)).child(
        row()
            .key("settings-paired-devices-refresh")
            .h(24.0)
            .px(8.0)
            .gap(5.0)
            .center_y()
            .radius(ui::RADIUS_SMALL)
            .role("button")
            .label("Refresh paired devices")
            .focusable(true)
            .press_scale(0.96)
            .fill(theme.ctl)
            .hover_fill(theme.ctl_strong)
            .border(1.0, theme.border)
            .on_press(|s: &mut DesktopState| s.refresh_paired_devices())
            .child(icon(&assets::REFRESH, 11.0).color(theme.text_secondary))
            .child(
                text(if state.paired_devices_loading {
                    "Refreshing…"
                } else {
                    "Refresh"
                })
                .font(TYPE_MICRO_CONTROL)
                .color(theme.text_secondary),
            ),
    );

    let mut section = col()
        .key("settings-paired-devices")
        .w_full()
        .min_w(0.0)
        .gap(8.0)
        .child(header);

    if let Some(err) = state.paired_devices_error.as_deref() {
        section = section.child(
            text(err)
                .key("settings-paired-devices-error")
                .font(TYPE_MICRO)
                .color(theme.destructive)
                .w_full()
                .wrap(),
        );
    }

    if state.paired_devices.is_empty() {
        let (title, hint) = if state.paired_devices_loading {
            (
                "Checking paired devices…",
                "Asking Suzaku Server for connected mobile companions.",
            )
        } else {
            (
                "No paired devices yet",
                "Click “Pair Mobile…” above and scan the QR code from Suzaku Mobile to connect.",
            )
        };
        return section.child(
            col()
                .key("settings-paired-devices-empty")
                .w_full()
                .min_w(0.0)
                .padding(12.0)
                .gap(3.0)
                .radius(ui::RADIUS_CONTROL)
                .fill(theme.sidebar)
                .border(1.0, theme.border)
                .child(
                    text(title)
                        .font(TYPE_META_MEDIUM)
                        .color(theme.text_secondary)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(hint)
                        .font(TYPE_MICRO)
                        .color(theme.text_tertiary)
                        .w_full()
                        .wrap(),
                ),
        );
    }

    let mut list = col()
        .key("settings-paired-devices-list")
        .w_full()
        .min_w(0.0)
        .gap(6.0);

    for dev in &state.paired_devices {
        let active = paired_device_is_recently_active(dev, now_ms);
        let subtitle = format_paired_device_subtitle(dev, now_ms);
        let confirming = state.paired_device_confirm_revoke.as_deref() == Some(dev.id.as_str());
        let revoking = state.paired_device_revoking.as_deref() == Some(dev.id.as_str());
        let dev_id = dev.id.clone();

        let mut name_row = row().w_full().min_w(0.0).gap(6.0).center_y();
        if active {
            name_row = name_row.child(
                el().key(format!("settings-paired-device-active-{}", dev.id))
                    .size(7.0, 7.0)
                    .radius(3.5)
                    .fill(MCP_LIVE),
            );
        }
        name_row = name_row.child(
            text(&dev.name)
                .key(format!("settings-paired-device-name-{}", dev.id))
                .font(TYPE_BODY_MEDIUM)
                .color(theme.text_primary)
                .min_w(0.0)
                .shrink()
                .truncate(),
        );
        let platform_label = dev.platform.label();
        if !dev
            .name
            .to_ascii_lowercase()
            .contains(&platform_label.to_ascii_lowercase())
        {
            name_row = name_row.child(
                row()
                    .h(17.0)
                    .px(5.0)
                    .center()
                    .radius(4.0)
                    .fill(theme.ctl)
                    .child(
                        text(platform_label)
                            .font(TYPE_MICRO)
                            .color(theme.text_tertiary),
                    ),
            );
        }

        let controls = if revoking {
            row()
                .h(26.0)
                .px(9.0)
                .center()
                .radius(ui::RADIUS_SMALL)
                .fill(theme.ctl)
                .border(1.0, theme.border)
                .child(
                    text("Revoking…")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.text_tertiary),
                )
        } else if confirming {
            let confirm_id = dev_id.clone();
            row()
                .gap(6.0)
                .center_y()
                .child(
                    row()
                        .key(format!("settings-paired-device-revoke-cancel-{}", dev.id))
                        .h(26.0)
                        .px(8.0)
                        .center()
                        .radius(ui::RADIUS_SMALL)
                        .role("button")
                        .label(format!("Cancel revoking {}", dev.name))
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.ctl)
                        .hover_fill(theme.ctl_strong)
                        .border(1.0, theme.border)
                        .on_press(|s: &mut DesktopState| {
                            s.paired_device_confirm_revoke = None;
                        })
                        .child(
                            text("Cancel")
                                .font(TYPE_MICRO_CONTROL)
                                .color(theme.text_secondary),
                        ),
                )
                .child(
                    row()
                        .key(format!("settings-paired-device-revoke-confirm-{}", dev.id))
                        .h(26.0)
                        .px(9.0)
                        .center()
                        .radius(ui::RADIUS_SMALL)
                        .role("button")
                        .label(format!("Confirm revoke {}", dev.name))
                        .focusable(true)
                        .press_scale(0.96)
                        .fill(theme.destructive)
                        .hover_brightness(1.08)
                        .on_press(move |s: &mut DesktopState| {
                            s.revoke_paired_device(&confirm_id);
                        })
                        .child(text("Revoke").font(TYPE_MICRO_SEMIBOLD).color(Color::WHITE)),
                )
        } else {
            let ask_id = dev_id.clone();
            row()
                .key(format!("settings-paired-device-revoke-{}", dev.id))
                .h(26.0)
                .px(9.0)
                .center()
                .radius(ui::RADIUS_SMALL)
                .role("button")
                .label(format!("Revoke {}", dev.name))
                .focusable(true)
                .press_scale(0.96)
                .fill(theme.ctl)
                .hover_fill(theme.ctl_strong)
                .border(1.0, theme.border)
                .on_press(move |s: &mut DesktopState| {
                    s.paired_device_confirm_revoke = Some(ask_id.clone());
                })
                .child(
                    text("Revoke")
                        .font(TYPE_MICRO_CONTROL)
                        .color(theme.destructive),
                )
        };

        let device_row = row()
            .key(format!("settings-paired-device-{}", dev.id))
            .w_full()
            .min_w(0.0)
            .padding(10.0)
            .gap(10.0)
            .center_y()
            .radius(ui::RADIUS_CONTROL)
            .fill(theme.sidebar)
            .border(1.0, theme.border)
            .child(
                el().size(30.0, 30.0)
                    .radius(7.0)
                    .center()
                    .fill(if active {
                        theme.accent.alpha(0.14)
                    } else {
                        theme.ctl
                    })
                    .border(1.0, theme.border)
                    .child(icon(&assets::MOBILE_PAIR, 15.0).color(if active {
                        theme.accent
                    } else {
                        theme.text_secondary
                    })),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(name_row)
                    .child(
                        text(subtitle)
                            .key(format!("settings-paired-device-meta-{}", dev.id))
                            .font(TYPE_MICRO)
                            .color(theme.text_tertiary)
                            .w_full()
                            .truncate(),
                    ),
            )
            .child(controls);

        list = list.child(device_row);
    }

    section.child(list)
}

fn telemetry_box(label: &str, value: &str, theme: &PhoenixTheme) -> El {
    col()
        .min_w(0.0)
        .padding(10.0)
        .gap(3.0)
        .radius(ui::RADIUS_CONTROL)
        .fill(theme.sidebar)
        .border(1.0, theme.border)
        .child(
            text(label)
                .font(TYPE_MICRO)
                .color(theme.text_tertiary)
                .w_full()
                .truncate(),
        )
        .child(
            text(value)
                .font(TYPE_META_TABULAR)
                .color(theme.text_primary)
                .w_full()
                .truncate(),
        )
}

fn shortcuts_tab(state: &DesktopState, theme: &PhoenixTheme) -> El {
    use crate::state::ShortcutAction;
    let mut c = card(theme).child(
        row()
            .w_full()
            .min_w(0.0)
            .gap(10.0)
            .center_y()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .shrink()
                    .gap(2.0)
                    .child(
                        text("Customizable Keyboard Shortcuts")
                            .font(TYPE_SUBHEAD)
                            .color(theme.text_primary)
                            .w_full()
                            .wrap(),
                    )
                    .child(
                        text("Click any keycap button, then press your new key combination. Press Esc to cancel.")
                            .font(TYPE_MICRO)
                            .color(theme.text_tertiary)
                            .w_full()
                            .wrap(),
                    ),
            )
            .child(
                row()
                    .key("set-shortcuts-reset-all")
                    .h(26.0)
                    .px(10.0)
                    .center()
                    .radius(ui::RADIUS_SMALL)
                    .role("button")
                    .label("Reset all shortcuts")
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(theme.ctl)
                    .hover_fill(theme.ctl_strong)
                    .border(1.0, theme.border)
                    .on_press(|s: &mut DesktopState| s.reset_all_shortcuts())
                    .child(
                        text("Reset All")
                            .font(TYPE_MICRO_CONTROL)
                            .color(theme.text_primary),
                    ),
            ),
    );
    for (idx, &action) in ShortcutAction::ALL.iter().enumerate() {
        let capturing = state.capturing_shortcut == Some(action);
        let chord = state.shortcut_for(action);
        let customized = state.prefs.shortcuts.contains_key(&action);
        let key_text = if capturing {
            "Press key…".to_string()
        } else {
            chord.display_label()
        };
        let mut right = row().gap(ui::GAP_INLINE).center_y();
        if customized {
            right = right.child(
                row()
                    .key(format!("set-shortcut-reset-{idx}"))
                    .h(24.0)
                    .px(7.0)
                    .center()
                    .radius(5.0)
                    .role("button")
                    .label(format!("Reset {}", action.label()))
                    .focusable(true)
                    .press_scale(0.96)
                    .fill(theme.ctl)
                    .hover_fill(theme.ctl_strong)
                    .border(1.0, theme.border)
                    .on_press(move |s: &mut DesktopState| s.reset_shortcut(action))
                    .child(text("Reset").font(TYPE_MICRO).color(theme.text_secondary)),
            );
        }
        right = right.child(
            row()
                .key(format!("set-shortcut-{idx}"))
                .h(24.0)
                .px(9.0)
                .center()
                .radius(5.0)
                .role("button")
                .label(format!("Change shortcut for {}", action.label()))
                .focusable(true)
                .press_scale(0.96)
                .fill(if capturing {
                    theme.accent_fill
                } else if customized {
                    theme.selrow
                } else {
                    theme.sidebar
                })
                .border(
                    1.0,
                    if capturing || customized {
                        theme.accent
                    } else {
                        theme.border
                    },
                )
                .hover_fill(if capturing {
                    theme.accent_fill
                } else {
                    theme.hover
                })
                .on_press(move |s: &mut DesktopState| {
                    s.capturing_shortcut = if s.capturing_shortcut == Some(action) {
                        None
                    } else {
                        Some(action)
                    };
                })
                .child(
                    text(key_text)
                        .font(TYPE_MICRO_SEMIBOLD)
                        .color(if capturing {
                            theme.on_accent
                        } else if customized {
                            theme.accent
                        } else {
                            theme.text_primary
                        }),
                ),
        );

        c = c.child(
            row()
                .w_full()
                .min_w(0.0)
                .min_h(28.0)
                .gap(12.0)
                .center_y()
                .child(
                    text(action.label())
                        .font(TYPE_META)
                        .color(theme.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .shrink()
                        .wrap(),
                )
                .child(right),
        );
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn modal(state: DesktopState) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                settings_modal_view(s, &PhoenixTheme::for_mode(s.dark), cx)
            },
            (1440.0, 900.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt
    }

    #[test]
    fn the_filter_indexes_real_setting_terms_per_tab() {
        for (query, tab) in [
            ("ollama", SettingsTab::AiModels),
            ("endpoint", SettingsTab::AiModels),
            ("threshold", SettingsTab::AutoTagging),
            ("captions", SettingsTab::Appearance),
            ("theme", SettingsTab::Appearance),
            ("lan", SettingsTab::McpAndSync),
            ("tailscale", SettingsTab::McpAndSync),
            ("qr", SettingsTab::McpAndSync),
            ("mcp", SettingsTab::McpAndSync),
            ("shortcut", SettingsTab::Shortcuts),
            ("loupe", SettingsTab::Viewer),
            ("plugin", SettingsTab::Plugins),
            ("auto-filing", SettingsTab::AutoFiling),
            ("rules", SettingsTab::AutoFiling),
            ("backup", SettingsTab::Backup),
            ("restore", SettingsTab::Backup),
            ("check for updates", SettingsTab::General),
        ] {
            assert!(settings_tab_matches(tab, query), "{query} → {tab:?}");
        }
        assert!(settings_matching_tabs("zzzz-nothing").is_empty());
        assert_eq!(settings_matching_tabs("").len(), SETTINGS_INDEX.len());
    }

    #[test]
    fn a_filter_that_hides_the_open_tab_switches_to_the_first_match() {
        let mut s = DesktopState {
            settings_tab: SettingsTab::General,
            settings_filter_edit: TextEdit::new("tailscale"),
            ..DesktopState::default()
        };
        sync_settings_tab_to_filter(&mut s);
        assert_eq!(s.settings_tab, SettingsTab::McpAndSync);
        // A tab that still matches stays.
        s.settings_filter_edit = TextEdit::new("mobile");
        sync_settings_tab_to_filter(&mut s);
        assert_eq!(s.settings_tab, SettingsTab::McpAndSync);
    }

    #[test]
    fn up_and_down_step_through_the_visible_tabs() {
        let mut s = DesktopState {
            settings_tab: SettingsTab::General,
            ..DesktopState::default()
        };
        step_settings_tab(&mut s, true);
        assert_eq!(s.settings_tab, SettingsTab::Appearance);
        step_settings_tab(&mut s, false);
        step_settings_tab(&mut s, false);
        assert_eq!(s.settings_tab, SettingsTab::Developer, "wraps");
        s.settings_filter_edit = TextEdit::new("endpoint");
        s.settings_tab = SettingsTab::AutoTagging;
        step_settings_tab(&mut s, true);
        assert!(settings_tab_matches(s.settings_tab, "endpoint"));
    }

    #[test]
    fn the_filter_has_a_clear_button() {
        let mut state = DesktopState {
            settings_open: true,
            ..DesktopState::default()
        };
        state.settings_filter_edit = TextEdit::new("loupe");
        let mut rt = modal(state);
        let (x, y) = rt.find("settings-filter-clear").expect("× shown with text");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert!(rt.state.settings_filter_edit.text.is_empty());
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("settings-filter-clear").is_none(),
            "hidden when empty"
        );
    }

    #[test]
    fn auto_tagging_offers_real_setup_instead_of_a_fallback_parser_or_endpoint() {
        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::AutoTagging,
            ..DesktopState::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        state.ai_ui.data_root = Some(tmp.path().to_path_buf());
        // With zero bundled plugins, Auto-Tagging guides the user to the Plugin Store.
        let rt_empty = modal(state.clone());
        assert!(rt_empty.presented("set-autotag-open-store").is_some());
        assert!(rt_empty.presented("set-autotag-install").is_none());

        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut state,
            &[crate::autotagger::PLUGIN_ID],
        );
        state.refresh_wd3();
        let rt = modal(state);
        assert!(rt.presented("set-autotag-install").is_some());
        assert!(rt.presented("set-autotag-engine").is_none());
        assert!(rt.presented("set-autotag-thresh").is_some());
        assert!(rt.presented("set-autotag-character").is_some());
        assert!(rt.presented("set-autotag-comfy").is_none());
        assert!(rt.presented("set-llm-endpoint").is_none());
        assert!(
            !tmp.path().join("models").exists(),
            "opening settings should not install anything"
        );
    }

    fn rect_of(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key) && !e.exiting)
            .unwrap_or_else(|| panic!("{key} mounted"))
            .rect
    }

    fn click_at(rt: &mut Runtime<DesktopState>, x: f32, y: f32) {
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.0);
    }

    #[test]
    fn clicking_empty_space_inside_the_modal_keeps_settings_open() {
        for tab in [
            SettingsTab::General,
            SettingsTab::Viewer,
            SettingsTab::Plugins,
            SettingsTab::Shortcuts,
        ] {
            let mut rt = modal(DesktopState {
                settings_open: true,
                settings_tab: tab,
                ..DesktopState::default()
            });
            // Let the open transition (scale 0.96 → 1) settle before aiming at the edges.
            rt.frame(0.5);
            rt.frame(0.5);
            let [x, y, w, h] = rect_of(&rt, "settings-modal");
            // Empty header band left of the close button, and the bottom-left nav corner.
            click_at(&mut rt, x + w * 0.5, y + 6.0);
            assert!(rt.state.settings_open, "{tab:?}: header blank space");
            click_at(&mut rt, x + 20.0, y + h - 20.0);
            assert!(rt.state.settings_open, "{tab:?}: nav blank corner");
            let [sx, sy, sw, sh] = rect_of(&rt, "settings-scroll");
            click_at(&mut rt, sx + sw - 6.0, sy + sh - 6.0);
            assert!(rt.state.settings_open, "{tab:?}: scroll body padding");
        }
    }

    #[test]
    fn clicking_the_scrim_outside_the_modal_closes_settings() {
        let mut rt = modal(DesktopState {
            settings_open: true,
            ..DesktopState::default()
        });
        let [x, y, _, _] = rect_of(&rt, "settings-modal");
        click_at(&mut rt, x / 2.0, y / 2.0);
        assert!(!rt.state.settings_open);
    }

    #[test]
    fn settings_content_fades_out_at_the_modal_bottom_instead_of_being_cut() {
        for tab in [SettingsTab::Controls, SettingsTab::Appearance] {
            let mut rt = modal(DesktopState {
                settings_open: true,
                settings_tab: tab,
                ..DesktopState::default()
            });
            rt.frame(0.5);
            rt.frame(0.5);
            let pane = rect_of(&rt, "settings-right");
            let fade = rect_of(&rt, "settings-scroll-fade");
            assert!(
                (fade[1] + fade[3] - (pane[1] + pane[3])).abs() < 0.5,
                "{tab:?}: the fade sits on the pane's bottom edge"
            );
            assert!(fade[3] >= 24.0, "{tab:?}: a real fade, {fade:?}");
            assert!(
                (fade[2] - pane[2]).abs() < 0.5,
                "{tab:?}: across the whole pane"
            );
            // The scroll end pad is taller than the fade, so scrolled to the end the last card
            // is fully clear of it.
            let scroll = rect_of(&rt, "settings-scroll");
            assert!(scroll[3] > fade[3] * 2.0);
        }
    }

    /// The right pane's title shares a baseline with the nav's `Preferences` title, on every tab.
    #[test]
    fn the_pane_title_sits_on_the_nav_title_line() {
        for tab in [
            SettingsTab::General,
            SettingsTab::AiModels,
            SettingsTab::Plugins,
            SettingsTab::Shortcuts,
        ] {
            let mut rt = modal(DesktopState {
                settings_open: true,
                settings_tab: tab,
                ..DesktopState::default()
            });
            rt.frame(0.5);
            rt.frame(0.5);
            let centre = |key: &str| {
                let [_, y, _, h] = rect_of(&rt, key);
                y + h / 2.0
            };
            let (nav, pane) = (centre("settings-nav-title"), centre("settings-title"));
            assert!(
                (nav - pane).abs() <= 1.0,
                "{tab:?}: nav title centre {nav} vs pane title centre {pane}"
            );
            let close = centre("settings-close");
            assert!(
                (close - pane).abs() <= 1.5,
                "{tab:?}: close button {close} vs title {pane}"
            );
        }
    }

    #[test]
    fn the_scroll_body_leaves_room_below_the_last_card() {
        let _guard = crate::plugins::TestPluginsGuard::install(&[
            "comfyui-prompt-extractor",
            "wd3-auto-tagger",
            "batch-curation-macros",
            "funscript",
        ]);
        let mut rt = modal(DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        });
        rt.frame(0.5);
        rt.frame(0.5);
        let [sx, sy, sw, sh] = rect_of(&rt, "settings-scroll");
        rt.wheel_event(rune::WheelEvent::new(0.0, -100_000.0).at(sx + sw * 0.5, sy + sh * 0.5));
        rt.frame(0.5);
        let pad = rect_of(&rt, "settings-scroll-end-pad");
        let last_card = rt
            .elements()
            .into_iter()
            .filter(|e| {
                e.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("plugin-card-"))
            })
            .map(|e| e.rect)
            .max_by(|a, b| (a[1] + a[3]).total_cmp(&(b[1] + b[3])))
            .expect("at least one plugin card mounted");
        assert!(
            pad[3] >= 36.0 - 0.5,
            "settings scroll end pad should be >= 36 pt tall, got {pad:?}"
        );
        assert!(
            pad[1] >= last_card[1] + last_card[3] - 0.5,
            "end pad ({pad:?}) must follow last plugin card ({last_card:?})"
        );
        assert!(
            last_card[1] + last_card[3] <= sy + sh - 32.0,
            "scrolled to bottom, last plugin card ({last_card:?}) must clear scroll bottom ({}) by >= 32 pt",
            sy + sh
        );
    }

    fn modal_at(state: DesktopState, size: (f32, f32)) -> Runtime<DesktopState> {
        let mut rt = Runtime::new(
            state,
            |s: &DesktopState, cx: &mut Cx<DesktopState>| {
                settings_modal_view(s, &PhoenixTheme::for_mode(s.dark), cx)
            },
            size,
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(0.5);
        rt.frame(0.5);
        rt
    }

    /// Wheels the settings body until `key` sits fully inside the scroll viewport.
    fn reveal(rt: &mut Runtime<DesktopState>, key: &str) -> [f32; 4] {
        let [sx, sy, sw, sh] = rect_of(rt, "settings-scroll");
        for _ in 0..80 {
            let r = rect_of(rt, key);
            if r[1] >= sy && r[1] + r[3] <= sy + sh {
                return r;
            }
            let dy = if r[1] < sy { 60.0 } else { -60.0 };
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(sx + sw * 0.5, sy + sh * 0.5));
            rt.frame(0.5);
        }
        panic!("{key} never scrolled into view");
    }

    const BACKGROUND_CONTROLS: [&str; 4] = [
        "set-start-at-boot",
        "set-start-minimized",
        "set-keep-running",
        "set-eagle-auto-sync",
    ];

    #[cfg(not(all(windows, feature = "microsoft-store")))]
    #[test]
    fn updates_can_be_disabled_without_losing_the_manual_check_in_general() {
        for size in [(1440.0, 900.0), (1280.0, 720.0)] {
            let mut rt = modal_at(
                DesktopState {
                    settings_open: true,
                    settings_tab: SettingsTab::General,
                    ..DesktopState::default()
                },
                size,
            );
            assert!(rt.state.prefs.automatic_updates);
            let [x, y, w, h] = reveal(&mut rt, "set-auto-update");
            click_at(&mut rt, x + w * 0.5, y + h * 0.5);
            assert!(!rt.state.prefs.automatic_updates);
            let [x, _, width, _] = reveal(&mut rt, "set-check-update");
            let [left, _, available, _] = rect_of(&rt, "settings-scroll");
            assert!(x >= left - 0.5 && x + width <= left + available + 0.5);
            let [x, y, w, h] = reveal(&mut rt, "set-auto-update");
            click_at(&mut rt, x + w * 0.5, y + h * 0.5);
            assert!(rt.state.prefs.automatic_updates && rt.state.settings_open);
        }
    }

    #[test]
    fn general_lists_background_startup_and_eagle_sync_controls_inside_the_modal() {
        for size in [(1440.0, 900.0), (1280.0, 720.0)] {
            let mut rt = modal_at(
                DesktopState {
                    settings_open: true,
                    settings_tab: SettingsTab::General,
                    live_library: Some(crate::state::test_adopted_eagle_library("settings")),
                    ..DesktopState::default()
                },
                size,
            );
            let modal = rect_of(&rt, "settings-modal");
            let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
            for title in [
                "Background & Startup",
                "Start Suzaku at Boot",
                "Start Minimized to Tray",
                "Keep Running in Background",
                "Auto-Sync Imported Library",
            ] {
                assert!(texts.iter().any(|t| t == title), "{size:?}: {title}");
            }
            for key in BACKGROUND_CONTROLS
                .into_iter()
                .chain(["set-sync-eagle-now"])
            {
                let [x, y, w, h] = reveal(&mut rt, key);
                let [sx, _, sw, _] = rect_of(&rt, "settings-scroll");
                assert!(
                    x >= sx - 0.5 && x + w <= sx + sw + 0.5,
                    "{size:?}: {key} [{x}, {w}] clipped by the scroll body [{sx}, {sw}]"
                );
                assert!(
                    x >= modal[0]
                        && x + w <= modal[0] + modal[2]
                        && y >= modal[1]
                        && y + h <= modal[1] + modal[3],
                    "{size:?}: {key} leaves the modal {modal:?}"
                );
            }
        }
    }

    #[test]
    fn toggling_background_controls_updates_the_preferences() {
        for size in [(1440.0, 900.0), (1280.0, 720.0)] {
            let mut rt = modal_at(
                DesktopState {
                    settings_open: true,
                    settings_tab: SettingsTab::General,
                    ..DesktopState::default()
                },
                size,
            );
            assert!(
                rt.find("set-sync-eagle-now").is_none(),
                "no library imported from another app"
            );
            let read = |s: &DesktopState| {
                [
                    s.prefs.start_at_boot,
                    s.prefs.start_minimized,
                    s.prefs.keep_running_in_background,
                    s.prefs.eagle_auto_sync,
                ]
            };
            assert_eq!(read(&rt.state), [false, false, true, true]);
            for (i, key) in BACKGROUND_CONTROLS.into_iter().enumerate() {
                let before = read(&rt.state);
                let [x, y, w, h] = reveal(&mut rt, key);
                click_at(&mut rt, x + w * 0.5, y + h * 0.5);
                let after = read(&rt.state);
                assert_eq!(after[i], !before[i], "{size:?}: {key} flips its preference");
                assert!(
                    rt.state.settings_open,
                    "{size:?}: {key} keeps settings open"
                );
            }
            assert!(rt.state.drain_login_item_job());
        }
    }

    #[test]
    fn sync_from_another_app_opens_the_source_list() {
        let mut rt = modal_at(
            DesktopState {
                settings_open: true,
                settings_tab: SettingsTab::General,
                live_library: Some(crate::state::test_adopted_eagle_library("settings-now")),
                ..DesktopState::default()
            },
            (1440.0, 900.0),
        );
        let [x, y, w, h] = reveal(&mut rt, "set-sync-eagle-now");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert_eq!(rt.state.dialog, Some(crate::dialogs::Dialog::SyncSources));
        assert!(
            rt.state.eagle_sync_job.is_none(),
            "picking a source starts it"
        );
    }

    #[test]
    fn the_filter_finds_background_and_eagle_sync_settings() {
        for query in ["tray", "boot", "minimized", "background", "auto-sync"] {
            assert!(settings_tab_matches(SettingsTab::General, query), "{query}");
        }
        for query in ["paired", "devices", "revoke", "iphone", "android"] {
            assert!(
                settings_tab_matches(SettingsTab::McpAndSync, query),
                "{query}"
            );
        }
    }

    #[test]
    fn mobile_companion_card_shows_empty_state_when_no_paired_devices() {
        let mut rt = modal_at(
            DesktopState {
                settings_open: true,
                settings_tab: SettingsTab::McpAndSync,
                ..DesktopState::default()
            },
            (1440.0, 900.0),
        );
        let _ = reveal(&mut rt, "settings-paired-devices-empty");
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Paired Devices"));
        assert!(texts.iter().any(|t| t == "No paired devices yet"));
    }

    #[test]
    fn mobile_companion_card_lists_paired_devices_and_revokes_a_device() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        struct ResetTestDataDir;
        impl Drop for ResetTestDataDir {
            fn drop(&mut self) {
                crate::library::clear_test_daemon_data_dir();
            }
        }

        let now_ms = current_unix_ms();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            dir.path().join("server.json"),
            format!(r#"{{"lan_enabled":true,"port":{port}}}"#),
        )
        .unwrap();
        std::fs::write(dir.path().join("rpc.token"), "test-local-token\n").unwrap();

        let remaining_json = format!(
            r#"{{"status":"success","data":{{"revoked":true,"revokedIds":["dev-iphone"],"tokenRotated":false,"devices":[{{"id":"dev-android","name":"Pixel 9","platform":"android","remoteAddr":"192.168.1.55","pairedAtMs":{},"lastSeenMs":{}}}]}}}}"#,
            now_ms - 86_400_000,
            now_ms - 3_600_000,
        );
        let revoked_requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let revoked_clone = std::sync::Arc::clone(&revoked_requests);
        let server_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                revoked_clone.lock().unwrap().push(req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    remaining_json.len(),
                    remaining_json
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let _reset = ResetTestDataDir;
        crate::library::set_test_daemon_data_dir(Some(dir.path().to_path_buf()));

        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::McpAndSync,
            ..DesktopState::default()
        };
        state.paired_devices = vec![
            crate::library::PairedDeviceInfo {
                id: "dev-iphone".to_string(),
                name: "Studio iPhone".to_string(),
                platform: crate::library::PairedDevicePlatform::Ios,
                user_agent: Some("SuzakuMobile/1.0 (iPhone)".to_string()),
                remote_addr: Some("100.64.0.12".to_string()),
                paired_at_ms: now_ms - 7_200_000,
                last_seen_ms: now_ms - 10_000,
            },
            crate::library::PairedDeviceInfo {
                id: "dev-android".to_string(),
                name: "Pixel 9".to_string(),
                platform: crate::library::PairedDevicePlatform::Android,
                user_agent: Some("okhttp/4.12.0 Android".to_string()),
                remote_addr: Some("192.168.1.55".to_string()),
                paired_at_ms: now_ms - 86_400_000,
                last_seen_ms: now_ms - 3_600_000,
            },
        ];

        let mut rt = modal_at(state, (1440.0, 900.0));
        let _ = reveal(&mut rt, "settings-paired-device-dev-iphone");
        let _ = reveal(&mut rt, "settings-paired-device-dev-android");
        assert!(
            rt.presented("settings-paired-device-active-dev-iphone")
                .is_some(),
            "recently active device shows green status dot"
        );
        assert!(
            rt.presented("settings-paired-device-active-dev-android")
                .is_none(),
            "stale device omits green status dot"
        );

        // Two-step revoke: first click asks for confirmation, Cancel aborts cleanly.
        let [x, y, w, h] = reveal(&mut rt, "settings-paired-device-revoke-dev-iphone");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert_eq!(
            rt.state.paired_device_confirm_revoke.as_deref(),
            Some("dev-iphone")
        );
        let [cx, cy, cw, ch] = reveal(&mut rt, "settings-paired-device-revoke-cancel-dev-iphone");
        click_at(&mut rt, cx + cw * 0.5, cy + ch * 0.5);
        assert!(rt.state.paired_device_confirm_revoke.is_none());
        assert_eq!(rt.state.paired_devices.len(), 2);

        // Clicking Revoke -> Confirm calls POST /api/server/devices/revoke and updates the list.
        let [x, y, w, h] = reveal(&mut rt, "settings-paired-device-revoke-dev-iphone");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        let [rx, ry, rw, rh] = reveal(&mut rt, "settings-paired-device-revoke-confirm-dev-iphone");
        click_at(&mut rt, rx + rw * 0.5, ry + rh * 0.5);

        server_thread.join().unwrap();
        let reqs = revoked_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].starts_with("POST /api/server/devices/revoke "));
        assert!(reqs[0].contains("Bearer test-local-token"));
        assert!(reqs[0].contains("dev-iphone"));

        assert!(rt.state.settings_open);
        assert_eq!(rt.state.paired_devices.len(), 1);
        assert_eq!(rt.state.paired_devices[0].id, "dev-android");
        rt.frame(0.5);
        assert!(rt.presented("settings-paired-device-dev-iphone").is_none());
        assert!(rt.presented("settings-paired-device-dev-android").is_some());
    }

    struct ResetTestPlugins;
    impl Drop for ResetTestPlugins {
        fn drop(&mut self) {
            crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = None);
            crate::plugin_store_ui::set_test_store_data_dir(None);
        }
    }

    #[test]
    fn plugins_tab_renders_empty_state_when_zero_plugins_installed() {
        let _guard = ResetTestPlugins;
        crate::plugins::TEST_PLUGINS.with(|t| *t.borrow_mut() = Some(Vec::new()));

        let mut rt = modal_at(
            DesktopState {
                settings_open: true,
                settings_tab: SettingsTab::Plugins,
                ..DesktopState::default()
            },
            (1280.0, 720.0),
        );
        let modal = rect_of(&rt, "settings-modal");
        let empty = reveal(&mut rt, "settings-plugins-empty");
        let open_dir = reveal(&mut rt, "settings-plugins-empty-open-dir");
        assert!(
            empty[0] >= modal[0] - 0.5 && empty[0] + empty[2] <= modal[0] + modal[2] + 0.5,
            "empty state card must fit inside modal"
        );
        assert!(
            open_dir[2] > 0.0 && open_dir[3] > 0.0,
            "Open Plugins Folder CTA must be rendered in empty state"
        );
        let texts: Vec<String> = rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(texts.iter().any(|t| t == "Installed Plugins (0)"));
        assert!(texts.iter().any(|t| t == "No plugins installed yet"));
        assert!(texts.iter().any(|t| t.contains("Plugin Store")));
    }

    #[test]
    fn toggling_installed_plugin_flashes_display_name_with_id_fallback() {
        let _guard = ResetTestPlugins;
        crate::plugins::TEST_PLUGINS.with(|t| {
            *t.borrow_mut() = Some(vec![
                crate::plugins::PluginManifest {
                    id: "custom-color-helper".to_string(),
                    name: "Color Palette Helper".to_string(),
                    version: "1.0.0".to_string(),
                    author: "Tester".to_string(),
                    description: "Extracts palette metadata.".to_string(),
                    capabilities: vec![crate::plugins::PluginCapability::BatchMacro],
                    theme_override: None,
                    actions: Vec::new(),
                    builtin: false,
                    root_dir: None,
                },
                crate::plugins::PluginManifest {
                    id: "unnamed-hook".to_string(),
                    name: "   ".to_string(),
                    version: "0.1.0".to_string(),
                    author: "Tester".to_string(),
                    description: "Plugin with blank name.".to_string(),
                    capabilities: Vec::new(),
                    theme_override: None,
                    actions: Vec::new(),
                    builtin: false,
                    root_dir: None,
                },
            ]);
        });

        let mut rt = modal_at(
            DesktopState {
                settings_open: true,
                settings_tab: SettingsTab::Plugins,
                ..DesktopState::default()
            },
            (1440.0, 900.0),
        );

        let [x, y, w, h] = reveal(&mut rt, "plugin-toggle-custom-color-helper");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Enabled plugin “Color Palette Helper”")
        );
        assert!(
            !rt.state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("custom-color-helper"),
            "toggle toast must show human-readable name instead of raw ID"
        );

        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Disabled plugin “Color Palette Helper”")
        );

        let [ux, uy, uw, uh] = reveal(&mut rt, "plugin-toggle-unnamed-hook");
        click_at(&mut rt, ux + uw * 0.5, uy + uh * 0.5);
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Enabled plugin “unnamed-hook”")
        );
    }

    #[test]
    fn installed_plugins_card_uninstalls_local_plugin_and_respects_read_only_mode() {
        let _guard = ResetTestPlugins;
        let tmp = tempfile::tempdir().unwrap();
        // Bind & drop a local TCP listener to get an unused port so daemon_request_json falls
        // back to local disk removal without ever touching a live daemon on the host.
        let unused_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            tmp.path().join("server.json"),
            format!(r#"{{"port":{unused_port}}}"#),
        )
        .unwrap();

        let plugins_root = tmp.path().join("plugins");
        let plugin_dir = plugins_root.join("local-url-plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{"id":"local-url-plugin","name":"Local URL Helper","version":"1.2.0","author":"You","description":"Installed from URL."}"#,
        )
        .unwrap();

        crate::plugin_store_ui::set_test_store_data_dir(Some(tmp.path().to_path_buf()));
        crate::plugins::TEST_PLUGINS.with(|t| {
            *t.borrow_mut() = Some(vec![
                crate::plugins::PluginManifest {
                    id: "wd3-auto-tagger".to_string(),
                    name: "Suzaku Autotagger".to_string(),
                    version: "2.0.0".to_string(),
                    author: "Friedemann Lipphardt".to_string(),
                    description: "Unbundled disk-installed autotagger.".to_string(),
                    capabilities: Vec::new(),
                    theme_override: None,
                    actions: Vec::new(),
                    builtin: false,
                    root_dir: None,
                },
                crate::plugins::PluginManifest {
                    id: "local-url-plugin".to_string(),
                    name: "Local URL Helper".to_string(),
                    version: "1.2.0".to_string(),
                    author: "You".to_string(),
                    description: "Installed from URL.".to_string(),
                    capabilities: vec![crate::plugins::PluginCapability::BatchMacro],
                    theme_override: None,
                    actions: Vec::new(),
                    builtin: false,
                    root_dir: Some(plugin_dir.clone()),
                },
            ]);
        });

        let mut state = DesktopState {
            settings_open: true,
            settings_tab: SettingsTab::Plugins,
            ..DesktopState::default()
        };
        state.prefs.enabled_plugins.push("local-url-plugin".into());
        state.prefs.disabled_plugins.push("local-url-plugin".into());
        state.plugin_config_expanded = Some("local-url-plugin".into());
        state.prefs.read_only_mode = true;

        let mut rt = modal_at(state, (1280.0, 720.0));
        // Unbundled official plugins and local plugins both show Uninstall.
        assert!(rt.find("plugin-uninstall-wd3-auto-tagger").is_some());
        let modal = rect_of(&rt, "settings-modal");
        let [x, y, w, h] = reveal(&mut rt, "plugin-uninstall-local-url-plugin");
        assert!(
            x >= modal[0] - 0.5 && x + w <= modal[0] + modal[2] + 0.5,
            "Uninstall button must fit inside 1280x720 modal"
        );

        // Read-Only Mode blocks uninstall with a clear notice and leaves directory intact.
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert!(
            rt.state
                .status_toast
                .as_deref()
                .is_some_and(|t| t.contains("Read-Only Mode")),
            "Read-Only Mode must flash a clear notice"
        );
        assert!(rt.state.plugin_store_ui.busy_job.is_none());
        assert!(plugin_dir.is_dir());

        // Turn off Read-Only Mode and click Uninstall -> removes directory, cleans state, publishes fresh scan.
        let gen_before = crate::plugins::published_generation();
        rt.state.prefs.read_only_mode = false;
        rt.frame(0.0);
        let [x, y, w, h] = reveal(&mut rt, "plugin-uninstall-local-url-plugin");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert!(rt.state.plugin_store_ui.busy_job.is_some());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !crate::plugin_store_ui::drain_job(&mut rt.state)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert!(rt.state.plugin_store_ui.busy_job.is_none());
        assert!(!plugin_dir.exists(), "plugin directory must be removed");
        assert!(
            !rt.state
                .prefs
                .enabled_plugins
                .iter()
                .any(|p| p == "local-url-plugin")
        );
        assert!(
            !rt.state
                .prefs
                .disabled_plugins
                .iter()
                .any(|p| p == "local-url-plugin")
        );
        assert!(rt.state.plugin_config_expanded.is_none());
        assert!(
            crate::plugins::published_generation() > gen_before,
            "uninstall must publish a fresh plugin scan immediately"
        );
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some("Uninstalled plugin “Local URL Helper”")
        );
    }

    #[test]
    fn auto_import_tab_requires_inline_confirmation_and_renders_pending_watch() {
        let lib = crate::state::test_adopted_eagle_library("auto-import-ui");
        let data_dir = lib.db_path.parent().unwrap().to_path_buf();
        let mut state = DesktopState {
            live_library: Some(lib),
            settings_open: true,
            settings_tab: SettingsTab::AutoImport,
            ..DesktopState::default()
        };
        let folder_a = std::env::temp_dir().join("suzaku-ui-watch-a");
        let folder_b = std::env::temp_dir().join("suzaku-ui-watch-b");
        let folder_c = std::env::temp_dir().join("suzaku-ui-watch-c");
        assert!(state.add_watched_folder(&folder_a));
        assert!(state.add_watched_folder(&folder_b));
        let path_a = folder_a.to_str().unwrap().to_owned();
        let path_b = folder_b.to_str().unwrap().to_owned();

        let mut rt = modal_at(state, (1440.0, 900.0));
        let _ = reveal(&mut rt, "set-watch-row-0");
        let _ = reveal(&mut rt, "set-watch-row-1");

        // Clicking remove asks for inline confirmation without deleting immediately.
        let [x, y, w, h] = reveal(&mut rt, "set-watch-remove-0");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        assert_eq!(
            rt.state.auto_import.confirm_remove.as_deref(),
            Some(path_a.as_str())
        );
        assert_eq!(rt.state.prefs.auto_import.folders.len(), 2);

        // Clicking Cancel aborts removal cleanly.
        let [cx, cy, cw, ch] = reveal(&mut rt, "set-watch-remove-cancel-0");
        click_at(&mut rt, cx + cw * 0.5, cy + ch * 0.5);
        assert!(rt.state.auto_import.confirm_remove.is_none());
        assert_eq!(rt.state.prefs.auto_import.folders.len(), 2);

        // Clicking remove -> Remove deletes the confirmed folder.
        let [x, y, w, h] = reveal(&mut rt, "set-watch-remove-0");
        click_at(&mut rt, x + w * 0.5, y + h * 0.5);
        let [rx, ry, rw, rh] = reveal(&mut rt, "set-watch-remove-confirm-0");
        click_at(&mut rt, rx + rw * 0.5, ry + rh * 0.5);
        assert!(rt.state.auto_import.confirm_remove.is_none());
        assert_eq!(rt.state.prefs.auto_import.folders.len(), 1);
        assert_eq!(rt.state.prefs.auto_import.folders[0].path, path_b);

        // Staging a new watch renders the pending header + editor without persisting it.
        rt.state.configure_new_watch(&folder_c);
        assert!(
            rt.state.auto_import.editor.enable,
            "configure_new_watch failed: {:?}",
            rt.state.status_toast
        );
        rt.invalidate();
        rt.frame(0.0);
        let _ = reveal(&mut rt, "set-watch-pending");
        let _ = reveal(&mut rt, "watch-editor");
        assert_eq!(rt.state.prefs.auto_import.folders.len(), 1);

        // Clicking Cancel discards the staged watch with no paused row left behind.
        let [kx, ky, kw, kh] = reveal(&mut rt, "watch-cancel");
        click_at(&mut rt, kx + kw * 0.5, ky + kh * 0.5);
        rt.frame(0.0);
        assert!(rt.presented("set-watch-pending").is_none());
        assert_eq!(rt.state.prefs.auto_import.folders.len(), 1);

        let _ = std::fs::remove_dir_all(data_dir);
    }

    #[test]
    fn mcp_command_label_uses_execution_alias_for_microsoft_store_builds() {
        let windows_apps = std::path::Path::new(
            r"C:\Program Files\WindowsApps\FriedemannLipphardt.Suzaku_1.1.30.0_x64__abc\suzakud.exe",
        );
        assert_eq!(
            mcp_command_label_for(Some(windows_apps), true),
            "suzakud.exe --mcp-stdio"
        );
        assert_eq!(
            mcp_command_label_for(Some(windows_apps), false),
            format!("{} --mcp-stdio", windows_apps.display())
        );
        assert!(!mcp_command_label_for(None, true).contains("suzakud"));
        assert!(!mcp_command_label_for(None, false).contains("suzakud"));

        #[cfg(all(windows, feature = "microsoft-store"))]
        assert_eq!(
            mcp_command_label(Some(windows_apps)),
            "suzakud.exe --mcp-stdio"
        );
    }
}
