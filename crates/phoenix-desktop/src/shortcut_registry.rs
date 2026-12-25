//! The one authoritative registry of every bound shortcut: the fixed built-in chords, the
//! rebindable [`ShortcutAction`]s (default or customised) and the shortcuts of saved Actions.
//!
//! Settings → Shortcuts (`bind_shortcut`) and the Actions editor (`check_action_shortcut`) both
//! ask [`DesktopState::chord_owner`], and the key handler asks it before running an action's
//! shortcut, so no chord can silently shadow, or be shadowed by, another owner.

use crate::state::{DesktopState, KeyChord, ShortcutAction};

/// Chords the window handles itself and users cannot rebind, with what they do. Plain keys
/// (arrows, Enter, digits…) are covered by `is_reserved_fixed_shortcut` in `state.rs`.
const FIXED_CHORDS: &[(&str, bool, bool, bool, &str)] = &[
    // (key, ctrl, shift, alt, what it does)
    ("Z", true, false, false, "Undo"),
    ("Z", true, true, false, "Redo"),
    ("Y", true, false, false, "Redo"),
    ("A", true, false, false, "Select all"),
    ("C", true, false, false, "Copy"),
    ("X", true, false, false, "Cut"),
    ("V", true, false, false, "Paste"),
    ("E", true, false, false, "Export"),
    ("E", true, true, false, "Export selection"),
    ("Q", true, false, false, "Quit"),
    ("F", true, false, false, "Search"),
    ("W", true, false, false, "Close"),
    ("D", true, true, false, "Find duplicates"),
    ("Left", false, false, true, "Back"),
    ("Right", false, false, true, "Forward"),
    ("Left", true, false, false, "Seek video back"),
    ("Right", true, false, false, "Seek video forward"),
    ("Left", false, true, true, "Seek video back"),
    ("Right", false, true, true, "Seek video forward"),
    ("C", false, true, false, "Set video cover frame"),
    ("F2", false, false, false, "Rename selected items"),
    ("F10", false, false, false, "Application menu"),
    ("F11", false, false, false, "Toggle fullscreen"),
    // Ctrl+Plus answers to both `Ctrl+=` and `Ctrl+Shift+=` (the plus alias in `main.rs`).
    ("+", true, false, false, "More columns"),
    ("+", true, true, false, "More columns"),
];

/// Who a chord belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChordOwner {
    /// A fixed window chord (Undo, Back, …).
    Builtin(&'static str),
    /// A rebindable Suzaku shortcut (by its action).
    Shortcut(ShortcutAction),
    /// A saved Action (its id and name).
    Action { id: String, name: String },
}

impl ChordOwner {
    /// Reads as "… is used by <this>".
    pub fn describe(&self) -> String {
        match self {
            Self::Builtin(what) => format!("the app ({what})"),
            Self::Shortcut(action) => format!("“{}”", action.label()),
            Self::Action { name, .. } => format!("the action “{name}”"),
        }
    }
}

/// The fixed built-in owner of `chord`, if any.
pub fn builtin_owner(chord: &KeyChord) -> Option<&'static str> {
    FIXED_CHORDS
        .iter()
        .find(|(key, ctrl, shift, alt, _)| {
            chord.key.eq_ignore_ascii_case(key)
                && chord.ctrl == *ctrl
                && chord.shift == *shift
                && chord.alt == *alt
        })
        .map(|(_, _, _, _, what)| *what)
}

/// Whether `event` matches the registered `Set video cover frame` chord (`Shift+C`).
pub(crate) fn is_set_poster_frame_key(event: &rune::KeyEvent) -> bool {
    KeyChord::from_key_event(event)
        .is_some_and(|chord| builtin_owner(&chord) == Some("Set video cover frame"))
}

impl crate::state::DesktopPreferences {
    /// Older releases reset a single key by forgetting its override. Give the restored
    /// default priority and move only the displaced shortcut, preserving other swaps.
    pub(super) fn repair_shortcut_conflicts(&mut self) {
        use std::collections::{HashMap, hash_map::Entry};

        self.shortcuts
            .retain(|&action, chord| *chord != action.default_chord());
        if self.shortcuts.is_empty() {
            return;
        }
        let mut owners = HashMap::new();
        for &action in ShortcutAction::ALL {
            if !self.shortcuts.contains_key(&action) {
                owners.insert(action.default_chord(), action);
            }
        }
        let mut displaced = Vec::new();
        for (&action, chord) in &self.shortcuts {
            match owners.entry(chord.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(action);
                }
                Entry::Occupied(_) => displaced.push(action),
            }
        }
        for action in displaced {
            // In a longer swap, follow the distinct defaults to the one free key.
            // No cycle can include a displaced action because it owns no key yet.
            let mut free = action.default_chord();
            while let Some(owner) = owners.get(&free) {
                free = owner.default_chord();
            }
            owners.insert(free.clone(), action);
            if free == action.default_chord() {
                self.shortcuts.remove(&action);
            } else {
                self.shortcuts.insert(action, free);
            }
        }
    }
}

impl DesktopState {
    /// The first owner of `chord`: a fixed built-in, a rebindable shortcut (never `except_shortcut`)
    /// or a saved action (never `except_action`).
    pub fn chord_owner(
        &self,
        chord: &KeyChord,
        except_shortcut: Option<ShortcutAction>,
        except_action: Option<&str>,
    ) -> Option<ChordOwner> {
        if let Some(what) = builtin_owner(chord) {
            return Some(ChordOwner::Builtin(what));
        }
        if let Some(action) = ShortcutAction::ALL
            .iter()
            .copied()
            .find(|a| Some(*a) != except_shortcut && self.shortcut_for(*a) == *chord)
        {
            return Some(ChordOwner::Shortcut(action));
        }
        let except_action = except_action.filter(|id| !id.is_empty());
        self.actions
            .list
            .iter()
            .find(|a| Some(a.id.as_str()) != except_action && a.shortcut.as_ref() == Some(chord))
            .map(|a| ChordOwner::Action {
                id: a.id.clone(),
                name: a.name.clone(),
            })
            // Contextual player controls are last so an existing shortcut can still
            // be swapped or reset and saved Actions from earlier releases still run.
            .or_else(|| {
                let keeping_action = except_action.is_some_and(|id| {
                    self.actions
                        .list
                        .iter()
                        .any(|a| a.id == id && a.shortcut.as_ref() == Some(chord))
                });
                (!except_shortcut.is_some_and(|a| a.default_chord() == *chord)
                    && !keeping_action
                    && crate::viewer::video_chord(chord))
                .then_some(ChordOwner::Builtin("video playback"))
            })
    }

    /// Whether the key press `event` belongs to something other than a saved action (so an
    /// action bound to the same chord earlier must not shadow it).
    pub fn event_is_taken_by_app(&self, event: &rune::KeyEvent) -> bool {
        let Some(chord) = KeyChord::from_key_event(event) else {
            return false;
        };
        builtin_owner(&chord).is_some()
            || ShortcutAction::ALL
                .iter()
                .any(|a| self.shortcut_for(*a) == chord)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{ActionDef, ActionStep};

    fn with_action(chord: KeyChord) -> DesktopState {
        let mut s = DesktopState::default();
        let mut def = ActionDef::new("Mine", vec![ActionStep::MoveToTrash]);
        def.id = "mine".into();
        def.shortcut = Some(chord);
        s.actions.list.push(def);
        s
    }

    #[test]
    fn loading_shortcuts_repairs_old_reset_conflicts_without_losing_other_bindings() {
        use ShortcutAction::{PickColor, ToggleInspector, ToggleTheme, ToggleViewerPane};
        let mut s = DesktopState::default();
        let mut prefs = crate::state::DesktopPreferences::default();
        prefs
            .shortcuts
            .insert(ToggleViewerPane, ToggleInspector.default_chord());
        prefs
            .shortcuts
            .insert(ToggleTheme, PickColor.default_chord());
        prefs
            .shortcuts
            .insert(PickColor, ToggleTheme.default_chord());
        let saved = prefs.to_file_json().unwrap();
        s.apply_loaded_prefs(crate::state::DesktopPreferences::from_json(&saved).unwrap());
        assert_eq!(
            s.shortcut_for(ToggleInspector),
            ToggleInspector.default_chord()
        );
        assert_eq!(
            s.shortcut_for(ToggleViewerPane),
            ToggleViewerPane.default_chord()
        );
        assert_eq!(s.shortcut_for(ToggleTheme), PickColor.default_chord());
        assert_eq!(s.shortcut_for(PickColor), ToggleTheme.default_chord());
    }

    #[test]
    fn shortcut_repair_matches_a_clean_reset_after_a_three_way_swap() {
        use ShortcutAction::{PickColor, ToggleInspector, ToggleViewerPane};
        let mut s = DesktopState::default();
        s.bind_shortcut(ToggleInspector, ToggleViewerPane.default_chord());
        s.bind_shortcut(ToggleInspector, PickColor.default_chord());
        let mut legacy = s.prefs.clone();
        legacy.shortcuts.remove(&ToggleInspector);
        s.reset_shortcut(ToggleInspector);
        assert_eq!(
            s.shortcut_for(ToggleInspector),
            ToggleInspector.default_chord()
        );
        assert_eq!(s.shortcut_for(ToggleViewerPane), PickColor.default_chord());
        assert_eq!(s.shortcut_for(PickColor), ToggleViewerPane.default_chord());
        legacy.repair_shortcut_conflicts();
        assert_eq!(s.prefs.shortcuts, legacy.shortcuts);
    }

    #[test]
    fn resetting_shortcuts_never_takes_a_freed_default_from_a_saved_action() {
        let action = ShortcutAction::CommandPalette;
        let mut s = with_action(action.default_chord());
        s.bind_shortcut(action, KeyChord::ctrl("2"));
        s.reset_shortcut(action);
        assert_eq!(s.shortcut_for(action), KeyChord::ctrl("2"));
        assert!(s.status_toast.as_deref().unwrap().contains("Mine"));
        s.reset_all_shortcuts();
        assert_eq!(s.shortcut_for(action), KeyChord::ctrl("2"));
        assert!(s.status_toast.as_deref().unwrap().contains("Mine"));
    }

    #[test]
    fn player_keys_are_visible_to_settings_and_actions_without_breaking_swaps() {
        let mut state = DesktopState::default();
        let action = ShortcutAction::ToggleInspector;
        for chord in [
            KeyChord::plain("6"),
            KeyChord::plain("P"),
            KeyChord::shift("I"),
            KeyChord::plain("Backspace"),
            KeyChord::ctrl("PageDown"),
        ] {
            state.bind_shortcut(action, chord);
            assert_eq!(state.shortcut_for(action), action.default_chord());
            assert!(
                state
                    .status_toast
                    .as_deref()
                    .unwrap()
                    .contains("video playback")
            );
        }
        let alt_five = KeyChord {
            alt: true,
            ..KeyChord::plain("5")
        };
        assert!(
            state
                .check_action_shortcut(&alt_five, None)
                .unwrap_err()
                .contains("video playback")
        );
        state.bind_shortcut(action, KeyChord::plain("V"));
        assert_eq!(state.shortcut_for(action), KeyChord::plain("V"));
        state.reset_shortcut(ShortcutAction::ToggleViewerPane);
        assert_eq!(state.shortcut_for(action), action.default_chord());
    }

    #[test]
    fn an_action_cannot_take_a_builtin_or_a_rebindable_chord() {
        let s = DesktopState::default();
        let alt = |k: &str| KeyChord {
            key: k.into(),
            ctrl: false,
            shift: false,
            alt: true,
        };
        for chord in [
            KeyChord::ctrl_shift("D"),
            alt("Left"),
            alt("Right"),
            KeyChord::ctrl_shift("Z"),
            KeyChord::ctrl("Z"),
            KeyChord::ctrl("J"),
            KeyChord::ctrl("K"),
            KeyChord::ctrl_shift("K"),
        ] {
            let err = s.check_action_shortcut(&chord, None).unwrap_err();
            assert!(
                err.contains("already used by"),
                "{}: {err}",
                chord.display_label()
            );
        }
        assert!(s.check_action_shortcut(&KeyChord::ctrl("1"), None).is_ok());
    }

    #[test]
    fn settings_cannot_rebind_onto_a_chord_an_action_owns_or_a_builtin() {
        let mut s = with_action(KeyChord::ctrl("1"));
        s.bind_shortcut(
            crate::state::ShortcutAction::ToggleTheme,
            KeyChord::ctrl("1"),
        );
        assert_eq!(
            s.shortcut_for(crate::state::ShortcutAction::ToggleTheme),
            crate::state::ShortcutAction::ToggleTheme.default_chord(),
            "the action's chord was not taken"
        );
        assert!(s.status_toast.as_deref().unwrap().contains("action “Mine”"));
        s.bind_shortcut(
            crate::state::ShortcutAction::ToggleTheme,
            KeyChord::ctrl_shift("D"),
        );
        assert_eq!(
            s.shortcut_for(crate::state::ShortcutAction::ToggleTheme),
            crate::state::ShortcutAction::ToggleTheme.default_chord()
        );
        // A free chord still binds.
        s.bind_shortcut(
            crate::state::ShortcutAction::ToggleTheme,
            KeyChord::ctrl("2"),
        );
        assert_eq!(
            s.shortcut_for(crate::state::ShortcutAction::ToggleTheme),
            KeyChord::ctrl("2")
        );
        // …and then the action editor refuses it.
        assert!(
            s.check_action_shortcut(&KeyChord::ctrl("2"), Some("mine"))
                .is_err()
        );
    }

    #[test]
    fn a_stale_action_chord_never_shadows_a_builtin() {
        let s = with_action(KeyChord::ctrl_shift("D"));
        let ev = rune::KeyEvent {
            key: rune::Key::Command('d'),
            mods: rune::Mods {
                ctrl: true,
                cmd: true,
                shift: true,
                ..rune::Mods::default()
            },
        };
        assert!(s.event_is_taken_by_app(&ev));
    }

    #[test]
    fn function_keys_and_the_plus_alias_are_reserved() {
        let s = DesktopState::default();
        for key in ["F2", "F10", "F11"] {
            let chord = KeyChord {
                key: key.into(),
                ctrl: false,
                shift: false,
                alt: false,
            };
            assert!(
                matches!(
                    s.chord_owner(&chord, None, None),
                    Some(ChordOwner::Builtin(_))
                ),
                "{key} belongs to the window"
            );
        }
        for chord in [KeyChord::ctrl("+"), KeyChord::ctrl_shift("+")] {
            assert!(matches!(
                s.chord_owner(&chord, None, None),
                Some(ChordOwner::Builtin(_))
            ));
        }
        let mut s = DesktopState::default();
        s.bind_shortcut(
            crate::state::ShortcutAction::ToggleTheme,
            KeyChord {
                key: "F10".into(),
                ctrl: false,
                shift: false,
                alt: false,
            },
        );
        assert_eq!(
            s.shortcut_for(crate::state::ShortcutAction::ToggleTheme),
            crate::state::ShortcutAction::ToggleTheme.default_chord(),
            "F10 cannot be bound"
        );
    }

    #[test]
    fn set_poster_frame_shift_c_is_registered_in_shortcut_registry() {
        let chord = KeyChord::shift("C");
        assert_eq!(builtin_owner(&chord), Some("Set video cover frame"));
        let ev = rune::KeyEvent {
            key: rune::Key::Text("C".into()),
            mods: rune::Mods {
                shift: true,
                ..rune::Mods::default()
            },
        };
        assert!(is_set_poster_frame_key(&ev));
    }
}
