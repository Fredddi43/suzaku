//! Flexible docking and vertical stacking for the four desktop shell panels:
//! Library Browser, Docked Viewer, Info (Inspector) and AI Assistant.
//!
//! Each panel can dock on the Left, Right, or Bottom edge of the workspace, sit side-by-side in
//! its own column, or stack vertically with any other panel (e.g. Viewer above Assistant, or
//! Info stacked with Library). Placements persist in `DesktopPreferences::panel_docks`.

use std::collections::BTreeMap;

use rune::{El, PointerPress, PopupItem, PopupMenu, Tx, col, el, icon, text};
use serde::{Deserialize, Serialize};

use crate::assets;
use crate::state::DesktopState;
use crate::theme::PhoenixTheme;
use crate::ui;

/// One of the four movable desktop shell panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockPanel {
    Library,
    Viewer,
    Info,
    Assistant,
}

impl DockPanel {
    pub const ALL: [DockPanel; 4] = [Self::Library, Self::Viewer, Self::Info, Self::Assistant];

    pub fn id(self) -> &'static str {
        match self {
            Self::Library => "library",
            Self::Viewer => "viewer",
            Self::Info => "info",
            Self::Assistant => "assistant",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Library => "Library",
            Self::Viewer => "Viewer",
            Self::Info => "Info",
            Self::Assistant => "Assistant",
        }
    }

    /// Stable element key for this panel's dock-move button.
    pub fn button_key(self) -> &'static str {
        match self {
            Self::Library => "sidebar-dock-button",
            Self::Viewer => "viewer-pane-dock-button",
            Self::Info => "inspector-dock-button",
            Self::Assistant => "assistant-dock-button",
        }
    }

    pub fn is_open(self, state: &DesktopState) -> bool {
        match self {
            Self::Library => !state.sidebar_collapsed,
            Self::Viewer => state.viewer_pane_open,
            Self::Info => state.inspector_docked(),
            Self::Assistant => state.assistant_open,
        }
    }

    pub fn min_width(self) -> f32 {
        match self {
            Self::Library => 204.0,
            Self::Viewer => 280.0,
            Self::Info => 260.0,
            Self::Assistant => 260.0,
        }
    }

    pub fn max_width(self) -> f32 {
        match self {
            Self::Library => 420.0,
            Self::Viewer => 720.0,
            Self::Info => 540.0,
            Self::Assistant => 540.0,
        }
    }

    pub fn default_width(self) -> f32 {
        match self {
            Self::Library => 240.0,
            Self::Viewer => 380.0,
            Self::Info => 284.0,
            Self::Assistant => 288.0,
        }
    }

    pub fn current_width(self, state: &DesktopState) -> f32 {
        match self {
            Self::Library => state.sidebar_width,
            Self::Viewer => state.viewer_pane_width,
            Self::Info => state.inspector_width,
            Self::Assistant => state.assistant_width,
        }
    }

    pub fn set_width(self, state: &mut DesktopState, w: f32) {
        let clamped = w.clamp(self.min_width(), self.max_width());
        match self {
            Self::Library => state.sidebar_width = clamped,
            Self::Viewer => state.viewer_pane_width = clamped,
            Self::Info => state.inspector_width = clamped,
            Self::Assistant => state.assistant_width = clamped,
        }
    }
}

/// Which workspace edge a shell panel is docked to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockEdge {
    Left,
    #[default]
    Right,
    Bottom,
}

impl DockEdge {
    pub const ALL: [DockEdge; 3] = [Self::Left, Self::Right, Self::Bottom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Bottom => "Bottom",
        }
    }
}

/// Persisted dock placement for one shell panel.
///
/// Panels sharing `(edge, group)` stack vertically in ascending `order`. Panels on the same
/// `edge` with different `group` values sit side-by-side in ascending `group` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelPlacement {
    pub edge: DockEdge,
    pub group: u8,
    pub order: u8,
}

impl Default for PanelPlacement {
    fn default() -> Self {
        Self {
            edge: DockEdge::Right,
            group: 0,
            order: 0,
        }
    }
}

/// Default height of the bottom dock band (points).
pub const DEFAULT_BOTTOM_HEIGHT: f32 = 260.0;
pub const MIN_BOTTOM_HEIGHT: f32 = 160.0;

fn default_library_placement() -> PanelPlacement {
    PanelPlacement {
        edge: DockEdge::Left,
        group: 0,
        order: 0,
    }
}

fn default_viewer_placement() -> PanelPlacement {
    PanelPlacement {
        edge: DockEdge::Right,
        group: 0,
        order: 0,
    }
}

fn default_info_placement() -> PanelPlacement {
    PanelPlacement {
        edge: DockEdge::Right,
        group: 1,
        order: 0,
    }
}

fn default_assistant_placement() -> PanelPlacement {
    PanelPlacement {
        edge: DockEdge::Right,
        group: 2,
        order: 0,
    }
}

fn default_bottom_height() -> f32 {
    DEFAULT_BOTTOM_HEIGHT
}

/// Persisted placements for all four shell panels plus the bottom dock's height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelDockPrefs {
    #[serde(default = "default_library_placement")]
    pub library: PanelPlacement,
    #[serde(default = "default_viewer_placement")]
    pub viewer: PanelPlacement,
    #[serde(default = "default_info_placement")]
    pub info: PanelPlacement,
    #[serde(default = "default_assistant_placement")]
    pub assistant: PanelPlacement,
    #[serde(default = "default_bottom_height")]
    pub bottom_height: f32,
}

impl Default for PanelDockPrefs {
    fn default() -> Self {
        Self {
            library: default_library_placement(),
            viewer: default_viewer_placement(),
            info: default_info_placement(),
            assistant: default_assistant_placement(),
            bottom_height: default_bottom_height(),
        }
    }
}

impl PanelDockPrefs {
    pub fn get(&self, panel: DockPanel) -> PanelPlacement {
        match panel {
            DockPanel::Library => self.library,
            DockPanel::Viewer => self.viewer,
            DockPanel::Info => self.info,
            DockPanel::Assistant => self.assistant,
        }
    }

    pub fn set(&mut self, panel: DockPanel, placement: PanelPlacement) {
        match panel {
            DockPanel::Library => self.library = placement,
            DockPanel::Viewer => self.viewer = placement,
            DockPanel::Info => self.info = placement,
            DockPanel::Assistant => self.assistant = placement,
        }
    }

    pub fn is_default(&self) -> bool {
        let d = Self::default();
        self.library == d.library
            && self.viewer == d.viewer
            && self.info == d.info
            && self.assistant == d.assistant
            && (self.bottom_height - d.bottom_height).abs() < 0.5
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Moves `panel` to its own side-by-side column/slot on `edge`.
    pub fn move_to_edge(&mut self, panel: DockPanel, edge: DockEdge) {
        let next_group = DockPanel::ALL
            .into_iter()
            .filter(|&p| p != panel && self.get(p).edge == edge)
            .map(|p| self.get(p).group.saturating_add(1))
            .max()
            .unwrap_or(0);
        self.set(
            panel,
            PanelPlacement {
                edge,
                group: next_group,
                order: 0,
            },
        );
        self.normalize();
    }

    /// Places `panel` in the same `(edge, group)` stack as `target`, directly above or below it.
    pub fn stack_with(&mut self, panel: DockPanel, target: DockPanel, above: bool) {
        if panel == target {
            return;
        }
        let target_p = self.get(target);
        let mut stack: Vec<DockPanel> = DockPanel::ALL
            .into_iter()
            .filter(|&p| {
                p != panel && {
                    let pl = self.get(p);
                    pl.edge == target_p.edge && pl.group == target_p.group
                }
            })
            .collect();
        stack.sort_by_key(|&p| (self.get(p).order, p));
        let idx = stack
            .iter()
            .position(|&p| p == target)
            .unwrap_or(stack.len());
        let insert_at = if above { idx } else { idx + 1 };
        stack.insert(insert_at, panel);
        for (i, p) in stack.into_iter().enumerate() {
            self.set(
                p,
                PanelPlacement {
                    edge: target_p.edge,
                    group: target_p.group,
                    order: i as u8,
                },
            );
        }
        self.normalize();
    }

    /// Splits `panel` out of its vertical stack into its own column on the same edge.
    pub fn unstack(&mut self, panel: DockPanel) {
        let edge = self.get(panel).edge;
        self.move_to_edge(panel, edge);
    }

    /// Moves `panel` one slot up or down inside its vertical stack.
    pub fn move_in_stack(&mut self, panel: DockPanel, up: bool) {
        let cur = self.get(panel);
        let mut stack: Vec<DockPanel> = DockPanel::ALL
            .into_iter()
            .filter(|&p| {
                let pl = self.get(p);
                pl.edge == cur.edge && pl.group == cur.group
            })
            .collect();
        stack.sort_by_key(|&p| (self.get(p).order, p));
        let Some(pos) = stack.iter().position(|&p| p == panel) else {
            return;
        };
        if up && pos > 0 {
            stack.swap(pos - 1, pos);
        } else if !up && pos + 1 < stack.len() {
            stack.swap(pos, pos + 1);
        } else {
            return;
        }
        for (i, p) in stack.into_iter().enumerate() {
            self.set(
                p,
                PanelPlacement {
                    edge: cur.edge,
                    group: cur.group,
                    order: i as u8,
                },
            );
        }
        self.normalize();
    }

    /// Compacts group and order indices on every edge so they stay small and deterministic.
    fn normalize(&mut self) {
        for edge in DockEdge::ALL {
            let mut groups: BTreeMap<u8, Vec<DockPanel>> = BTreeMap::new();
            for p in DockPanel::ALL {
                let pl = self.get(p);
                if pl.edge == edge {
                    groups.entry(pl.group).or_default().push(p);
                }
            }
            for (new_group, (_old_group, mut panels)) in groups.into_iter().enumerate() {
                panels.sort_by_key(|&p| (self.get(p).order, p));
                for (new_order, p) in panels.into_iter().enumerate() {
                    self.set(
                        p,
                        PanelPlacement {
                            edge,
                            group: new_group as u8,
                            order: new_order as u8,
                        },
                    );
                }
            }
        }
    }

    /// Returns the open panels on `edge` grouped into columns (Left/Right) or side-by-side slots
    /// (Bottom), with each inner `Vec` ordered top-to-bottom.
    pub fn groups_on(
        &self,
        edge: DockEdge,
        is_open: impl Fn(DockPanel) -> bool,
    ) -> Vec<Vec<DockPanel>> {
        let mut groups: BTreeMap<u8, Vec<DockPanel>> = BTreeMap::new();
        for p in DockPanel::ALL {
            if !is_open(p) {
                continue;
            }
            let pl = self.get(p);
            if pl.edge == edge {
                groups.entry(pl.group).or_default().push(p);
            }
        }
        groups
            .into_values()
            .map(|mut panels| {
                panels.sort_by_key(|&p| (self.get(p).order, p));
                panels
            })
            .collect()
    }

    /// Open panels sharing `(edge, group)` with `panel`, ordered top-to-bottom.
    pub fn open_stack_peers(
        &self,
        panel: DockPanel,
        is_open: impl Fn(DockPanel) -> bool,
    ) -> Vec<DockPanel> {
        let cur = self.get(panel);
        let mut peers: Vec<DockPanel> = DockPanel::ALL
            .into_iter()
            .filter(|&p| {
                is_open(p) && {
                    let pl = self.get(p);
                    pl.edge == cur.edge && pl.group == cur.group
                }
            })
            .collect();
        peers.sort_by_key(|&p| (self.get(p).order, p));
        peers
    }
}

/// Builds the native popup menu for moving or stacking `panel`.
pub fn dock_move_menu(state: &DesktopState, panel: DockPanel) -> PopupMenu {
    let docks = &state.prefs.panel_docks;
    let cur = docks.get(panel);
    let peers = docks.open_stack_peers(panel, |p| p.is_open(state));
    let stacked = peers.len() > 1;

    let mut menu = PopupMenu::new()
        .item(
            PopupItem::new("edge-left", "Dock on Left")
                .checked(cur.edge == DockEdge::Left && !stacked),
        )
        .item(
            PopupItem::new("edge-right", "Dock on Right")
                .checked(cur.edge == DockEdge::Right && !stacked),
        )
        .item(
            PopupItem::new("edge-bottom", "Dock at Bottom")
                .checked(cur.edge == DockEdge::Bottom && !stacked),
        );

    if stacked {
        menu = menu.separator();
        let pos = peers.iter().position(|&p| p == panel).unwrap_or(0);
        if pos > 0 {
            menu = menu.item(PopupItem::new("stack-up", "Move Up in Stack"));
        }
        if pos + 1 < peers.len() {
            menu = menu.item(PopupItem::new("stack-down", "Move Down in Stack"));
        }
        menu = menu.item(PopupItem::new("unstack", "Unstack (Side by Side)"));
    }

    let mut targets = PopupMenu::new();
    for other in DockPanel::ALL {
        if other == panel || !other.is_open(state) {
            continue;
        }
        // Only a saved stack makes a placement redundant. A temporary stack can
        // still be made permanent by choosing the same visible arrangement.
        if !peers.windows(2).any(|pair| pair == [panel, other]) {
            targets = targets.item(PopupItem::new(
                format!("stack-above-{}", other.id()),
                format!("Above {}", other.label()),
            ));
        }
        if !peers.windows(2).any(|pair| pair == [other, panel]) {
            targets = targets.item(PopupItem::new(
                format!("stack-below-{}", other.id()),
                format!("Below {}", other.label()),
            ));
        }
    }
    if !targets.entries().is_empty() {
        menu = menu.separator().submenu("Stack with", targets);
    }

    menu.separator()
        .item(PopupItem::new("reset-layout", "Reset Panel Layout").enabled(!docks.is_default()))
}

/// Applies a selection from [`dock_move_menu`] and persists preferences.
pub fn apply_dock_menu_pick(state: &mut DesktopState, panel: DockPanel, picked: &str) {
    match picked {
        "edge-left" => state.prefs.panel_docks.move_to_edge(panel, DockEdge::Left),
        "edge-right" => state.prefs.panel_docks.move_to_edge(panel, DockEdge::Right),
        "edge-bottom" => state
            .prefs
            .panel_docks
            .move_to_edge(panel, DockEdge::Bottom),
        "stack-up" => state.prefs.panel_docks.move_in_stack(panel, true),
        "stack-down" => state.prefs.panel_docks.move_in_stack(panel, false),
        "unstack" => state.prefs.panel_docks.unstack(panel),
        "reset-layout" => state.prefs.panel_docks.reset(),
        other => {
            if let Some(target_id) = other.strip_prefix("stack-above-")
                && let Some(target) = DockPanel::ALL.into_iter().find(|p| p.id() == target_id)
            {
                state.prefs.panel_docks.stack_with(panel, target, true);
            } else if let Some(target_id) = other.strip_prefix("stack-below-")
                && let Some(target) = DockPanel::ALL.into_iter().find(|p| p.id() == target_id)
            {
                state.prefs.panel_docks.stack_with(panel, target, false);
            } else {
                return;
            }
        }
    }
    state.save_prefs();
}

/// Opens the dock-move popup menu at a pointer press (e.g. header right-click).
pub fn open_dock_menu_at(
    state: &mut DesktopState,
    panel: DockPanel,
    press: PointerPress,
    tx: &mut Tx,
) {
    tx.popup_menu(
        dock_move_menu(state, panel),
        press,
        move |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
            if let Some(picked) = picked {
                apply_dock_menu_pick(state, panel, picked);
            }
        },
    );
}

/// Only the top panel in a column shares the window controls and stack indicator.
#[derive(Clone, Copy, Default)]
pub(crate) struct DockHeader {
    pub leading: f32,
    pub trailing: f32,
    pub auto_stacked: bool,
}

impl DockHeader {
    pub fn new(leading: f32, trailing: f32) -> Self {
        Self {
            leading,
            trailing,
            auto_stacked: false,
        }
    }

    pub fn move_button(self, panel: DockPanel, theme: &PhoenixTheme) -> El {
        let dark_surface = panel == DockPanel::Viewer;
        let key = panel.button_key();
        let ink = if dark_surface {
            theme.glass_text_primary
        } else {
            theme.text_secondary
        };
        let hover_bg = if dark_surface {
            crate::theme::rgba(255, 255, 255, 0.12)
        } else {
            theme.hover
        };
        // Keep the same hit area even in the narrow Viewer toolbar.
        let mut button = el()
            .key(key)
            .size(26.0, 26.0)
            .radius(ui::RADIUS_SMALL)
            .continuous_corners()
            .center()
            .role("button")
            .press_scale(0.94)
            .hover_fill(hover_bg);
        if self.auto_stacked {
            let badge = el()
                .key(format!("{key}-auto-stack-badge"))
                .size(26.0, 13.0)
                .center()
                .radius(ui::RADIUS_BADGE)
                .fill(theme.selrow)
                .child(
                    text("Auto")
                        .font(ui::TYPE_MICRO_CONTROL)
                        .color(theme.accent_ink(theme.sidebar)),
                );
            button = button
                .label(format!("Move {} panel · Auto-stacked", panel.label()))
                .help("Auto-stacked to fit. Widen the window to restore columns.")
                .child(
                    col()
                        .center()
                        .child(icon(&assets::DOCK_MOVE, 12.0).color(ink))
                        .child(badge),
                );
        } else {
            button = button
                .label(format!("Move {} panel", panel.label()))
                .help(format!(
                    "Dock {} on Left, Right, Bottom, or stack with another panel",
                    panel.label()
                ))
                .child(icon(&assets::DOCK_MOVE, 14.0).color(ink));
        }
        button.on_press_tx(move |state: &mut DesktopState, tx: &mut Tx| {
            tx.popup_menu(
                dock_move_menu(state, panel),
                key,
                move |state: &mut DesktopState, picked: Option<&str>, _tx: &mut Tx| {
                    if let Some(picked) = picked {
                        apply_dock_menu_pick(state, panel, picked);
                    }
                },
            );
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::PopupEntry;

    #[test]
    fn stack_submenu_omits_only_the_existing_adjacent_placements() {
        use DockPanel::*;
        let mut state = DesktopState {
            sidebar_collapsed: false,
            viewer_pane_open: true,
            inspector_open: true,
            assistant_open: true,
            ..DesktopState::default()
        };
        let docks = &mut state.prefs.panel_docks;
        docks.stack_with(Library, Viewer, true);
        docks.stack_with(Info, Viewer, false);

        let menu = dock_move_menu(&state, Viewer);
        assert!(menu.find("stack-up").is_some());
        assert!(menu.find("stack-down").is_some());
        assert!(menu.find("unstack").is_some());
        assert!(!menu.entries().iter().any(|entry| matches!(
            entry,
            PopupEntry::Item(item) if item.id().starts_with("stack-above-") || item.id().starts_with("stack-below-")
        )));
        let targets = menu
            .entries()
            .iter()
            .find_map(|entry| match entry {
                PopupEntry::Submenu { title, menu, .. } if title == "Stack with" => Some(menu),
                _ => None,
            })
            .expect("Stack with submenu");
        assert_eq!(targets.entries().len(), 4);
        assert!(targets.find("stack-below-library").is_none());
        assert!(targets.find("stack-above-info").is_none());
        assert!(targets.find("stack-above-library").is_some());
        assert!(targets.find("stack-below-info").is_some());
        assert!(targets.find("stack-above-assistant").is_some());
        assert!(targets.find("stack-below-assistant").is_some());
    }

    #[test]
    fn lone_panel_has_no_stack_submenu() {
        let state = DesktopState {
            sidebar_collapsed: false,
            viewer_pane_open: false,
            inspector_open: false,
            assistant_open: false,
            ..DesktopState::default()
        };
        let menu = dock_move_menu(&state, DockPanel::Library);
        assert!(
            !menu
                .entries()
                .iter()
                .any(|entry| matches!(entry, PopupEntry::Submenu { .. }))
        );
    }

    #[test]
    fn defaults_place_library_left_and_three_studio_panels_side_by_side_on_right() {
        let d = PanelDockPrefs::default();
        assert!(d.is_default());
        assert_eq!(d.library.edge, DockEdge::Left);
        assert_eq!(d.viewer.edge, DockEdge::Right);
        assert_eq!(d.info.edge, DockEdge::Right);
        assert_eq!(d.assistant.edge, DockEdge::Right);
        assert_eq!(
            d.groups_on(DockEdge::Right, |_| true),
            vec![
                vec![DockPanel::Viewer],
                vec![DockPanel::Info],
                vec![DockPanel::Assistant],
            ]
        );
    }

    #[test]
    fn move_to_edge_and_stack_with_order_panels_cleanly() {
        let mut d = PanelDockPrefs::default();
        // Dock AI Assistant at the bottom.
        d.move_to_edge(DockPanel::Assistant, DockEdge::Bottom);
        assert_eq!(d.assistant.edge, DockEdge::Bottom);
        assert_eq!(
            d.groups_on(DockEdge::Bottom, |_| true),
            vec![vec![DockPanel::Assistant]]
        );

        // Stack Viewer above Assistant on the bottom, then move Viewer+Assistant back to Right.
        d.stack_with(DockPanel::Viewer, DockPanel::Assistant, true);
        assert_eq!(
            d.groups_on(DockEdge::Bottom, |_| true),
            vec![vec![DockPanel::Viewer, DockPanel::Assistant]]
        );

        // Swap order inside stack.
        d.move_in_stack(DockPanel::Assistant, true);
        assert_eq!(
            d.groups_on(DockEdge::Bottom, |_| true),
            vec![vec![DockPanel::Assistant, DockPanel::Viewer]]
        );

        // Unstack Viewer into its own bottom slot.
        d.unstack(DockPanel::Viewer);
        assert_eq!(
            d.groups_on(DockEdge::Bottom, |_| true),
            vec![vec![DockPanel::Assistant], vec![DockPanel::Viewer]]
        );

        // Move Library to the Right side.
        d.move_to_edge(DockPanel::Library, DockEdge::Right);
        assert!(d.groups_on(DockEdge::Left, |_| true).is_empty());
        assert_eq!(d.library.edge, DockEdge::Right);

        // Reset restores defaults.
        d.reset();
        assert!(d.is_default());
    }

    #[test]
    fn stack_viewer_on_top_of_assistant_on_right_keeps_info_beside_them() {
        let mut d = PanelDockPrefs::default();
        d.stack_with(DockPanel::Viewer, DockPanel::Assistant, true);
        let right = d.groups_on(DockEdge::Right, |_| true);
        assert_eq!(
            right,
            vec![
                vec![DockPanel::Info],
                vec![DockPanel::Viewer, DockPanel::Assistant],
            ]
        );
    }

    #[test]
    fn serde_round_trip_and_missing_fields_default_cleanly() {
        let mut d = PanelDockPrefs::default();
        d.move_to_edge(DockPanel::Assistant, DockEdge::Bottom);
        d.bottom_height = 310.0;
        let json = serde_json::to_string(&d).unwrap();
        let back: PanelDockPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(back, d);

        let empty: PanelDockPrefs = serde_json::from_str("{}").unwrap();
        assert!(empty.is_default());
    }
}
