//! Overlay arbitration: the window shows at most ONE overlay at a time.
//!
//! Every overlay (Actions panel, Quick Switcher, command palette, Preferences, the app menu,
//! About, the filter / sort / breadcrumb / library popovers and the View & Layout toolbar menu)
//! is a plain flag or field its own code opens. Rather than every opener knowing every other
//! overlay, [`DesktopState::arbitrate_overlays`] runs after each key press and each poll: when
//! more than one is open it keeps the one that opened most recently and closes the rest.

use crate::state::DesktopState;

/// The overlays that exclude each other, in the order they win a tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    Preferences,
    About,
    Actions,
    QuickSwitcher,
    CommandPalette,
    AppMenu,
    FilterPopover,
    /// The Scope / Image search / View & Layout toolbar menus.
    HeaderMenu,
    PluginMenu,
    /// The Plugins button's popover (runnable plugins).
    RunnerPopover,
    /// A plugin's runner panel (the Autotagger).
    RunnerPanel,
    CrumbPopover,
    LibrarySwitcher,
}

impl Overlay {
    pub const ALL: [Overlay; 13] = [
        Overlay::Preferences,
        Overlay::About,
        Overlay::Actions,
        Overlay::QuickSwitcher,
        Overlay::CommandPalette,
        Overlay::AppMenu,
        Overlay::FilterPopover,
        Overlay::HeaderMenu,
        Overlay::PluginMenu,
        Overlay::RunnerPopover,
        Overlay::RunnerPanel,
        Overlay::CrumbPopover,
        Overlay::LibrarySwitcher,
    ];

    fn bit(self) -> u32 {
        1 << (self as u32)
    }
}

impl DesktopState {
    /// Whether `overlay` is open.
    pub fn overlay_is_open(&self, overlay: Overlay) -> bool {
        match overlay {
            Overlay::Preferences => self.settings_open,
            Overlay::About => self.app_menu.about_open,
            Overlay::Actions => self.actions.open,
            Overlay::QuickSwitcher => self.quick_switcher.open,
            Overlay::CommandPalette => self.command_palette_open,
            Overlay::AppMenu => self.app_menu.open,
            Overlay::FilterPopover => self.filter_popover_open,
            Overlay::HeaderMenu => self.filter_ui.menu.is_some(),
            Overlay::PluginMenu => self.plugin_toolbar_menu_open,
            Overlay::RunnerPopover => self.runner_popover_open,
            Overlay::RunnerPanel => self.runner_panel.is_some(),
            Overlay::CrumbPopover => self.crumb_popover_open,
            Overlay::LibrarySwitcher => self.library_switcher_open,
        }
    }

    /// Whether a full overlay that owns the screen is open (Preferences, Pair Mobile, About,
    /// Actions, Quick Switcher, command palette, app menu). Window-level shortcuts that act on
    /// the library (undo, export) wait while one is up; light popovers do not count.
    pub fn modal_overlay_open(&self) -> bool {
        self.pairing_modal_open
            || [
                Overlay::Preferences,
                Overlay::About,
                Overlay::Actions,
                Overlay::QuickSwitcher,
                Overlay::CommandPalette,
                Overlay::AppMenu,
                Overlay::RunnerPanel,
            ]
            .into_iter()
            .any(|o| self.overlay_is_open(o))
    }

    /// Every overlay that is open right now.
    pub fn open_overlays(&self) -> Vec<Overlay> {
        Overlay::ALL
            .into_iter()
            .filter(|o| self.overlay_is_open(*o))
            .collect()
    }

    /// Closes `overlay` through its own close path (so its cleanup runs).
    pub fn close_overlay(&mut self, overlay: Overlay) {
        match overlay {
            Overlay::Preferences => self.close_settings(),
            Overlay::About => self.app_menu.about_open = false,
            Overlay::Actions => self.close_actions_panel(),
            Overlay::QuickSwitcher => self.close_quick_switcher(),
            Overlay::CommandPalette => self.command_palette_open = false,
            Overlay::AppMenu => self.app_menu.open = false,
            Overlay::FilterPopover => self.filter_popover_open = false,
            Overlay::HeaderMenu => self.close_header_menu(),
            Overlay::PluginMenu => self.plugin_toolbar_menu_open = false,
            Overlay::RunnerPopover => self.runner_popover_open = false,
            Overlay::RunnerPanel => self.close_runner_panel(),
            Overlay::CrumbPopover => self.crumb_popover_open = false,
            Overlay::LibrarySwitcher => self.library_switcher_open = false,
        }
    }

    /// Opens `overlay` through its own open path after closing every other one.
    pub fn open_overlay(&mut self, overlay: Overlay) {
        for other in self.open_overlays() {
            if other != overlay {
                self.close_overlay(other);
            }
        }
        if self.overlay_is_open(overlay) {
            return;
        }
        match overlay {
            Overlay::Preferences => self.open_settings(crate::state::SettingsTab::General),
            Overlay::About => self.app_menu.about_open = true,
            Overlay::Actions => self.open_actions_panel(),
            Overlay::QuickSwitcher => self.toggle_quick_switcher(),
            Overlay::CommandPalette => self.command_palette_open = true,
            Overlay::AppMenu => self.app_menu.open = true,
            Overlay::FilterPopover => self.filter_popover_open = true,
            Overlay::HeaderMenu => self.toggle_header_menu(crate::header_menus::HeaderMenu::View),
            Overlay::PluginMenu => self.plugin_toolbar_menu_open = true,
            Overlay::RunnerPopover => self.runner_popover_open = true,
            Overlay::RunnerPanel => self.open_runner_panel(crate::autotagger::PLUGIN_ID),
            Overlay::CrumbPopover => self.crumb_popover_open = true,
            Overlay::LibrarySwitcher => self.library_switcher_open = true,
        }
        self.overlay_seen = overlay.bit();
    }

    /// The shortcut of an overlay that has one (command palette, Preferences, Quick Switcher,
    /// Actions) pressed while a *different* overlay is open: switches to it. Every overlay's
    /// own key handling owns the keyboard while it is open, so without this the open one would
    /// swallow the other's shortcut. Chords only: a plain-key rebinding stays with the field
    /// that has focus. `true` when the key was consumed.
    pub fn overlay_switch_key(&mut self, event: &rune::KeyEvent) -> bool {
        use crate::state::ShortcutAction as S;
        if !(event.mods.ctrl || event.mods.cmd || event.mods.alt) {
            return false;
        }
        let open = self.open_overlays();
        if open.is_empty() {
            return false;
        }
        for (action, overlay) in [
            (S::CommandPalette, Overlay::CommandPalette),
            (S::OpenSettings, Overlay::Preferences),
            (S::QuickSwitcher, Overlay::QuickSwitcher),
            (S::OpenActions, Overlay::Actions),
        ] {
            if self.matches_shortcut(action, event) {
                // Its own toggle closes it when it is the one that is open.
                if open == [overlay] {
                    return false;
                }
                self.open_overlay(overlay);
                return true;
            }
        }
        false
    }

    /// Keeps only the overlay that opened most recently. `true` when something was closed.
    pub fn arbitrate_overlays(&mut self) -> bool {
        let open = self.open_overlays();
        // A dialog is the topmost layer: nothing may stay open (or open) beneath it.
        if self.dialog.is_some() {
            let closed = !open.is_empty();
            for overlay in open {
                self.close_overlay(overlay);
            }
            self.overlay_seen = 0;
            return closed;
        }
        let mask = open.iter().fold(0u32, |m, o| m | o.bit());
        let mut closed = false;
        if open.len() > 1 {
            // Newly opened since the last look wins; ties (and a first look) go to the
            // priority order of `Overlay::ALL`.
            let fresh = open.iter().find(|o| self.overlay_seen & o.bit() == 0);
            let keep = *fresh.unwrap_or(&open[0]);
            for overlay in open {
                if overlay != keep {
                    self.close_overlay(overlay);
                    closed = true;
                }
            }
            self.overlay_seen = keep.bit();
        } else {
            self.overlay_seen = mask;
        }
        closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header_menus::HeaderMenu;
    use crate::quick_switcher::SwitcherTab;
    use crate::state::SettingsTab;

    fn open(state: &mut DesktopState, overlay: Overlay) {
        match overlay {
            Overlay::Preferences => state.open_settings(SettingsTab::General),
            Overlay::About => state.app_menu.about_open = true,
            Overlay::Actions => state.open_actions_panel(),
            Overlay::QuickSwitcher => state.open_quick_switcher(SwitcherTab::Folders),
            Overlay::CommandPalette => state.command_palette_open = true,
            Overlay::AppMenu => state.app_menu.open = true,
            Overlay::FilterPopover => state.filter_popover_open = true,
            Overlay::HeaderMenu => state.toggle_header_menu(HeaderMenu::View),
            Overlay::PluginMenu => state.plugin_toolbar_menu_open = true,
            Overlay::RunnerPopover => state.runner_popover_open = true,
            Overlay::RunnerPanel => state.runner_panel = Some("wd3-auto-tagger".into()),
            Overlay::CrumbPopover => state.crumb_popover_open = true,
            Overlay::LibrarySwitcher => state.library_switcher_open = true,
        }
    }

    #[test]
    fn opening_any_overlay_closes_every_other_one() {
        for first in Overlay::ALL {
            for second in Overlay::ALL {
                if first == second {
                    continue;
                }
                let mut s = DesktopState::default();
                open(&mut s, first);
                assert!(!s.arbitrate_overlays());
                assert_eq!(s.open_overlays(), vec![first], "{first:?} alone");
                open(&mut s, second);
                s.arbitrate_overlays();
                assert_eq!(
                    s.open_overlays(),
                    vec![second],
                    "opening {second:?} over {first:?} must close {first:?}"
                );
            }
        }
    }

    #[test]
    fn overlays_that_start_stacked_collapse_to_one() {
        let mut s = DesktopState::default();
        s.actions.open = true;
        s.command_palette_open = true;
        s.app_menu.open = true;
        assert!(s.arbitrate_overlays());
        assert_eq!(s.open_overlays().len(), 1);
        assert!(!s.arbitrate_overlays(), "stable once settled");
    }

    #[test]
    fn closing_the_newest_leaves_nothing_behind() {
        let mut s = DesktopState::default();
        open(&mut s, Overlay::QuickSwitcher);
        s.arbitrate_overlays();
        open(&mut s, Overlay::Actions);
        s.arbitrate_overlays();
        assert_eq!(s.open_overlays(), vec![Overlay::Actions]);
        s.close_actions_panel();
        s.arbitrate_overlays();
        assert!(s.open_overlays().is_empty());
    }
}
