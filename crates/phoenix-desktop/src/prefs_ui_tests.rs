//! Runtime tests for the Preferences overhaul and the app menu, driven through the real `view`
//! with real pointer events (not by calling handlers).

use rune::{Env, Key, KeyEvent, Mods, Runtime, TextEdit};

use crate::state::{ActiveView, DesktopState, LayoutMode, SettingsTab};

fn runtime(state: DesktopState) -> Runtime<DesktopState> {
    let mut rt = Runtime::new(state, crate::view, (1440.0, 900.0), Env::new(true, 2.0));
    rt.frame(0.0);
    rt.frame(0.0);
    rt
}

fn click(rt: &mut Runtime<DesktopState>, key: &str) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("{key} is presented and findable"));
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
}

fn live(rt: &Runtime<DesktopState>, key: &str) -> bool {
    rt.elements()
        .into_iter()
        .any(|e| e.key.as_deref() == Some(key) && !e.exiting)
}

fn demo() -> DesktopState {
    crate::demo_state(true, ActiveView::SetDetail)
}

// ── App menu ─────────────────────────────────────────────────────────────────────────────

#[test]
fn the_hamburger_opens_the_menu_and_a_flyout_item_runs_through_a_real_click() {
    let mut rt = runtime(demo());
    assert!(!live(&rt, "app-menu"));
    click(&mut rt, "app-menu-button");
    assert!(live(&rt, "app-menu"), "menu opens");
    for section in crate::app_menu::MenuSection::ALL {
        assert!(
            live(&rt, &format!("app-menu-section-{}", section.label())),
            "{section:?} row"
        );
    }
    click(&mut rt, "app-menu-section-View");
    assert!(live(&rt, "app-menu-flyout-View"), "flyout opens");
    // View → Layout: Justified(1) Grid(2). A press inside the flyout must not count as an
    // outside click of the modal root.
    click(&mut rt, "app-menu-item-2");
    assert_eq!(rt.state.layout_mode, LayoutMode::Grid);
    assert!(!rt.state.app_menu.open, "menu closes after running an item");
    assert!(!live(&rt, "app-menu"));
}

#[test]
fn clicking_outside_closes_the_menu() {
    let mut rt = runtime(demo());
    click(&mut rt, "app-menu-button");
    assert!(live(&rt, "app-menu"));
    rt.pointer_move(1000.0, 500.0);
    rt.pointer_down(1000.0, 500.0);
    rt.pointer_up(1000.0, 500.0);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.app_menu.open);
}

#[test]
fn preferences_and_lock_now_entries_work() {
    let mut rt = runtime(demo());
    click(&mut rt, "app-menu-button");
    click(&mut rt, "app-menu-foot-0");
    assert!(rt.state.settings_open, "Preferences… opens the modal");
    rt.state.settings_open = false;
    rt.state.settings_tab = SettingsTab::General;
    rt.invalidate();
    rt.frame(0.0);
    click(&mut rt, "app-menu-button");
    click(&mut rt, "app-menu-foot-1");
    // No password yet: Lock Now sends the user to Preferences → Password instead of nothing.
    assert!(rt.state.settings_open);
    assert_eq!(rt.state.settings_tab, SettingsTab::Password);
}

#[test]
fn the_menu_is_reachable_while_the_sidebar_is_collapsed() {
    let mut state = demo();
    state.sidebar_collapsed = true;
    let mut rt = runtime(state);
    assert!(live(&rt, "app-menu-button"));
    click(&mut rt, "app-menu-button");
    assert!(live(&rt, "app-menu"));
}

#[test]
fn every_section_has_entries_and_shortcut_hints_follow_rebinding() {
    let mut state = demo();
    for section in crate::app_menu::MenuSection::ALL {
        let entries = crate::app_menu::section_entries(&state, section);
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, crate::app_menu::MenuEntry::Item { .. })),
            "{section:?} has at least one item"
        );
    }
    let inspector = crate::state::ShortcutAction::ToggleInspector;
    // P is the previous-video command. A rejected binding must not change the menu.
    let previous = state.shortcut_for(inspector);
    state.bind_shortcut(inspector, crate::state::KeyChord::plain("P"));
    assert_eq!(state.shortcut_for(inspector), previous);
    state.bind_shortcut(inspector, crate::state::KeyChord::plain("V"));
    let view = crate::app_menu::section_entries(&state, crate::app_menu::MenuSection::View);
    assert!(view.iter().any(|e| matches!(
        e,
        crate::app_menu::MenuEntry::Item { label, hint: Some(h), .. }
            if label == "Show Inspector" && h == "V"
    )));
}

#[test]
fn menu_hints_use_the_platform_modifier_names() {
    let chord = crate::state::KeyChord {
        key: "Z".to_string(),
        ctrl: true,
        shift: true,
        alt: false,
    };
    assert_eq!(
        crate::app_menu::chord_label_for_tests(&chord, false),
        "Ctrl+Shift+Z"
    );
    assert_eq!(crate::app_menu::chord_label_for_tests(&chord, true), "⇧⌘Z");
}

#[test]
fn f10_opens_the_menu_and_the_arrow_keys_enter_and_escape_drive_it_without_leaking() {
    let mut state = demo();
    let mut tx = rune::Tx::default();
    let key = |k: Key| KeyEvent {
        key: k,
        mods: Mods::default(),
    };
    assert!(crate::on_key(&mut state, &key(Key::Function(10)), &mut tx));
    assert!(state.app_menu.open, "F10 opens the menu");
    assert_eq!(
        state.app_menu.section,
        Some(crate::app_menu::MenuSection::Library)
    );
    // Down to View (index 5), Right opens its flyout, then Down + Enter pick a layout.
    for _ in 0..5 {
        assert!(crate::on_key(&mut state, &key(Key::Down), &mut tx));
    }
    assert_eq!(
        state.app_menu.section,
        Some(crate::app_menu::MenuSection::View)
    );
    assert!(crate::on_key(&mut state, &key(Key::Right), &mut tx));
    let first = state
        .app_menu
        .flyout_cursor
        .expect("the flyout has the cursor");
    assert!(crate::on_key(&mut state, &key(Key::Down), &mut tx));
    assert_ne!(
        state.app_menu.flyout_cursor,
        Some(first),
        "Down moved to the next row"
    );
    // Keys the menu does not use are swallowed: Delete must not trash the selection behind it.
    state.select_single(phoenix_core::ItemId(1));
    assert!(crate::on_key(&mut state, &key(Key::Delete), &mut tx));
    assert_eq!(
        state.selected_item,
        Some(phoenix_core::ItemId(1)),
        "the selection is untouched"
    );
    assert!(crate::on_key(&mut state, &key(Key::Enter), &mut tx));
    assert!(
        !state.app_menu.open,
        "Enter runs the row and closes the menu"
    );
    assert_eq!(
        state.layout_mode,
        LayoutMode::Grid,
        "the second View row is Grid"
    );
    // Escape closes it too.
    crate::app_menu::open_menu_from_keyboard(&mut state);
    assert!(crate::on_key(&mut state, &key(Key::Escape), &mut tx));
    assert!(!state.app_menu.open);
}

// ── Lock ─────────────────────────────────────────────────────────────────────────────────

fn ctrl_alt_l() -> KeyEvent {
    KeyEvent {
        key: Key::Command('l'),
        mods: Mods {
            ctrl: true,
            alt: true,
            ..Mods::default()
        },
    }
}

#[test]
fn lock_now_shortcut_locks_and_hides_the_app_until_the_password_is_entered() {
    let mut state = demo();
    state.lock.params_override = Some((8, 1));
    state.prefs.lock.password_hash = Some(
        crate::app_lock::hash_password("open-sesame", argon2::Params::new(8, 1, 1, None).unwrap())
            .unwrap(),
    );
    let mut tx = rune::Tx::default();
    assert!(crate::on_key(&mut state, &ctrl_alt_l(), &mut tx));
    assert!(state.is_locked(), "Ctrl+Alt+L locks");

    let mut rt = runtime(state);
    assert!(live(&rt, "lock-card"));
    assert!(
        !live(&rt, "phoenix-shell"),
        "nothing of the library is drawn"
    );

    // Chords do nothing while locked.
    let palette = KeyEvent {
        key: Key::Command('k'),
        mods: Mods {
            ctrl: true,
            cmd: true,
            ..Mods::default()
        },
    };
    let mut tx = rune::Tx::default();
    assert!(crate::on_key(&mut rt.state, &palette, &mut tx));
    assert!(!rt.state.command_palette_open);
    // MCP / assistant / plugin commands are refused too.
    let refused = crate::app_control::apply_app_action_with_origin(
        &mut rt.state,
        crate::app_control::AppAction::GetAppState,
        crate::app_control::ActionOrigin::User,
    );
    assert!(!refused.ok, "app-control is refused while locked");

    rt.state.lock.entry = TextEdit::new("wrong");
    let enter = KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    };
    assert!(crate::on_key(&mut rt.state, &enter, &mut tx));
    wait(&mut rt.state);
    assert!(rt.state.is_locked());
    assert_eq!(rt.state.lock.error.as_deref(), Some("Wrong password"));

    rt.state.lock.entry = TextEdit::new("open-sesame");
    assert!(crate::on_key(&mut rt.state, &enter, &mut tx));
    wait(&mut rt.state);
    assert!(!rt.state.is_locked());
    rt.invalidate();
    rt.frame(0.0);
    rt.frame(0.0);
    assert!(
        live(&rt, "phoenix-shell"),
        "the app is back after unlocking"
    );
}

fn locked_state(password: &str) -> DesktopState {
    let mut state = demo();
    state.lock.params_override = Some((8, 1));
    state.prefs.lock.password_hash = Some(
        crate::app_lock::hash_password(password, argon2::Params::new(8, 1, 1, None).unwrap())
            .unwrap(),
    );
    state
}

#[test]
fn locking_during_a_shortcut_capture_ends_the_capture_and_typing_the_password_binds_nothing() {
    let mut state = locked_state("hunter2");
    let action = crate::state::ShortcutAction::ToggleInspector;
    state.capturing_shortcut = Some(action);
    let before = state.prefs.shortcuts.clone();
    let mut tx = rune::Tx::default();
    // Ctrl+Alt+L during a capture locks (it must not become the binding).
    assert!(crate::on_key(&mut state, &ctrl_alt_l(), &mut tx));
    assert!(state.is_locked(), "the lock beats the capture");
    assert_eq!(state.capturing_shortcut, None, "the capture ended");
    assert_eq!(state.prefs.shortcuts, before, "nothing was bound");
    // Typing the first password characters is not captured as a shortcut either.
    state.capturing_shortcut = Some(action); // even if something re-armed it
    for c in ["h", "u"] {
        let key = KeyEvent {
            key: Key::Text(c.into()),
            mods: Mods::default(),
        };
        crate::on_key(&mut state, &key, &mut tx);
    }
    assert_eq!(
        state.prefs.shortcuts, before,
        "password keys are never saved as shortcuts"
    );
}

#[test]
fn changing_the_password_verifies_the_current_one_off_the_ui_thread() {
    let mut state = locked_state("old-secret");
    state.lock.new_password = TextEdit::new("new-secret");
    state.lock.confirm_password = TextEdit::new("new-secret");
    state.lock.current_password = TextEdit::new("not-it");
    state.submit_set_password();
    // The call returned with a job in flight: the argon2 check did not run inline.
    assert!(state.lock.busy, "verification is a background job");
    assert!(
        state.lock.setup_error.is_none(),
        "no verdict yet on the UI thread"
    );
    wait(&mut state);
    assert_eq!(
        state.lock.setup_error.as_deref(),
        Some("The current password is wrong")
    );
    let old_hash = state.prefs.lock.password_hash.clone();

    state.lock.current_password = TextEdit::new("old-secret");
    state.submit_set_password();
    assert!(state.lock.busy);
    wait(&mut state);
    assert_ne!(
        state.prefs.lock.password_hash, old_hash,
        "the new hash replaced the old"
    );
    let hash = state.prefs.lock.password_hash.clone().unwrap();
    assert!(crate::app_lock::verify_password(&hash, "new-secret"));
    assert!(!crate::app_lock::verify_password(&hash, "old-secret"));
}

#[test]
fn a_stored_hash_with_absurd_cost_parameters_is_refused_not_computed() {
    // 4 GiB of memory: would hang or abort the unlock if it were honoured.
    let hostile = "$argon2id$v=19$m=4194304,t=2,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh";
    let started = std::time::Instant::now();
    assert!(!crate::app_lock::verify_password(hostile, "anything"));
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn tray_commands_that_change_data_or_settings_do_nothing_while_locked() {
    use crate::tray_app::{TrayCommand, apply_state_command};
    let mut state = locked_state("pw-pw-pw");
    let keep = state.prefs.keep_running_in_background;
    let boot = state.prefs.start_minimized;
    state.engage_lock_for_tests();
    assert!(state.is_locked());
    for command in [
        TrayCommand::SyncFromApp,
        TrayCommand::ToggleStartAtBoot,
        TrayCommand::ToggleStartMinimized,
        TrayCommand::ToggleKeepRunning,
        TrayCommand::ToggleMobileLan,
        TrayCommand::PairMobile,
    ] {
        assert!(
            !apply_state_command(&mut state, &command),
            "{command:?} is refused"
        );
    }
    assert!(
        !state.pairing_modal_open,
        "the pairing dialog stays behind the lock"
    );
    assert_eq!(state.prefs.keep_running_in_background, keep);
    assert_eq!(state.prefs.start_minimized, boot);
    // Unlocked, the settings toggles run.
    state.lock.locked = false;
    assert!(apply_state_command(
        &mut state,
        &TrayCommand::ToggleKeepRunning
    ));
    assert_ne!(state.prefs.keep_running_in_background, keep);
}

#[test]
fn the_tray_never_hands_out_the_pairing_link_behind_the_lock_or_without_lan_access() {
    use crate::tray_app::{ServerStatus, TrayCommand, apply_state_command, pairing_link_to_copy};
    let link = "suzaku://pair?url=http://192.168.1.42:47120&token=abc&name=Desk";
    let mut state = locked_state("pw-pw-pw");
    state.apply_pairing_info(crate::library::DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: true,
        pairing_uri: Some(link.to_string()),
        urls: vec!["http://192.168.1.42:47120".to_string()],
        ..Default::default()
    });
    assert_eq!(
        state.tray_server_status(),
        ServerStatus {
            reachable: true,
            lan_enabled: true,
            has_pairing_link: true,
            locked: false,
        }
    );
    assert_eq!(pairing_link_to_copy(&state).as_deref(), Some(link));
    state.engage_lock_for_tests();
    assert!(state.tray_server_status().locked);
    assert_eq!(
        pairing_link_to_copy(&state),
        None,
        "the link carries the mobile token"
    );
    assert_eq!(
        state.poll_server_status(std::time::Instant::now()),
        None,
        "locked sessions do not poll the daemon"
    );
    state.lock.locked = false;
    state.pairing_lan_enabled = false;
    assert_eq!(
        pairing_link_to_copy(&state),
        None,
        "no link while LAN access is off"
    );
    // LAN access cannot be toggled with no server to ask, nor twice at once.
    state.pairing_daemon_reachable = false;
    assert!(!apply_state_command(
        &mut state,
        &TrayCommand::ToggleMobileLan
    ));
    state.pairing_daemon_reachable = true;
    state.pairing_busy = true;
    assert!(!apply_state_command(
        &mut state,
        &TrayCommand::ToggleMobileLan
    ));
}

#[test]
fn a_status_probe_updates_the_tray_but_never_overrides_a_lan_change_in_flight() {
    let mut state = demo();
    let push = |state: &DesktopState, generation: u64, info: crate::library::DaemonPairingInfo| {
        state
            .aux_inbox
            .lock()
            .unwrap()
            .push(crate::state::AuxDelivery::ServerStatus { generation, info });
    };
    let running = crate::library::DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: false,
        ..Default::default()
    };
    state.server_status_in_flight = true;
    let gen0 = state.server_status_gen;
    push(&state, gen0, running.clone());
    assert!(state.drain_aux());
    assert!(!state.server_status_in_flight);
    assert!(state.tray_server_status().reachable);
    // The same answer again (with the new current generation) changes nothing, so it repaints nothing.
    let gen1 = state.server_status_gen;
    push(&state, gen1, running.clone());
    assert!(!state.drain_aux());
    // A LAN toggle is on its way: its own reply wins over a stale probe.
    state.pairing_busy = true;
    push(&state, gen1, crate::library::DaemonPairingInfo::default());
    assert!(!state.drain_aux());
    assert!(state.pairing_daemon_reachable);
    // Even after the toggle finishes and clears `pairing_busy`, a probe started before the toggle
    // (stale generation) must not overwrite the completed reply.
    let lan_on = crate::library::DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: true,
        pairing_uri: Some("suzaku://pair?url=http://192.168.1.42:47120&token=abc&name=Desk".into()),
        urls: vec!["http://192.168.1.42:47120".into()],
        ..Default::default()
    };
    state.apply_pairing_info(lan_on);
    assert!(!state.pairing_busy);
    assert!(state.pairing_lan_enabled);
    push(&state, gen1, running);
    assert!(!state.drain_aux(), "stale pre-toggle probe must be ignored");
    assert!(state.pairing_lan_enabled);
    assert!(state.pairing_uri.is_some());
    // A transient error while the daemon is still reachable must not drop known-good LAN state.
    let gen2 = state.server_status_gen;
    push(
        &state,
        gen2,
        crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            lan_enabled: false,
            pairing_uri: None,
            urls: Vec::new(),
            error: Some("Invalid response from Suzaku Server.".into()),
            ..Default::default()
        },
    );
    assert!(!state.drain_aux());
    assert!(state.pairing_lan_enabled);
    assert!(state.pairing_uri.is_some());
    // Without a tray there is nothing to keep current.
    assert_eq!(state.poll_server_status(std::time::Instant::now()), None);
}

fn wait(state: &mut DesktopState) {
    for _ in 0..600 {
        if state.drain_lock_job() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("lock job never finished");
}

// ── Preferences ──────────────────────────────────────────────────────────────────────────

#[test]
fn searching_preferences_filters_the_grouped_nav_and_jumps_to_the_match() {
    let mut state = demo();
    state.open_settings(SettingsTab::General);
    state.settings_filter_edit = TextEdit::new("argon2");
    crate::settings::sync_settings_tab_to_filter(&mut state);
    assert_eq!(state.settings_tab, SettingsTab::Password);
    let rt = runtime(state);
    assert!(live(&rt, "settings-tab-Password"));
    assert!(
        !live(&rt, "settings-tab-Sidebar"),
        "non-matching tabs are hidden"
    );
    assert!(live(&rt, "settings-group-Library"));
    assert!(
        !live(&rt, "settings-group-Extend"),
        "empty groups are hidden"
    );
}

#[test]
fn every_preferences_section_is_reachable_by_a_click_in_a_short_window() {
    for (w, h) in [(1280.0, 720.0), (1100.0, 640.0)] {
        let mut state = demo();
        state.open_settings(SettingsTab::General);
        let mut rt = Runtime::new(state, crate::view, (w, h), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.5);
        for group in crate::settings::SETTINGS_GROUPS {
            for tab in group.1 {
                let key = format!("settings-tab-{tab:?}");
                // The nav list scrolls on its own; wheel it until the row is on screen.
                let [nx, ny, nw, nh] = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.key.as_deref() == Some("settings-nav-list"))
                    .expect("nav list")
                    .rect;
                for _ in 0..40 {
                    let r = rt
                        .elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some(key.as_str()))
                        .expect("tab row")
                        .rect;
                    if r[1] >= ny && r[1] + r[3] <= ny + nh {
                        break;
                    }
                    let dy = if r[1] < ny { 60.0 } else { -60.0 };
                    rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(nx + nw / 2.0, ny + nh / 2.0));
                    rt.frame(0.5);
                }
                click(&mut rt, &key);
                assert_eq!(rt.state.settings_tab, *tab, "{key} at {w}x{h}");
            }
        }
    }
}

#[test]
fn notification_switches_silence_only_their_own_toasts() {
    use crate::prefs_ext::NotifyKind;
    let mut s = DesktopState::default();
    s.prefs.notifications.auto_tag = false;
    s.notify(NotifyKind::AutoTag, "silenced".to_string());
    assert!(s.status_toast.is_none());
    s.notify(NotifyKind::Import, "shown".to_string());
    assert_eq!(s.status_toast.as_deref(), Some("shown"));
}

#[test]
fn the_sidebar_preferences_hide_rows_and_counts() {
    let mut state = demo();
    let rt = runtime(state.clone());
    assert!(live(&rt, "smart-tags"));
    assert!(live(&rt, "smart-all-count"));
    state.prefs.sidebar.show_tools = false;
    state.prefs.sidebar.show_counts = false;
    state.prefs.sidebar.show_smart_folders = false;
    let rt = runtime(state);
    assert!(!live(&rt, "smart-tags"));
    assert!(!live(&rt, "smart-random"));
    assert!(!live(&rt, "smart-all-count"));
    assert!(!live(&rt, "sidebar-smart-folders-label"));
    assert!(live(&rt, "smart-trash"), "Trash is always reachable");
}

#[test]
fn old_settings_files_without_the_new_groups_still_load() {
    let prefs: crate::state::DesktopPreferences =
        serde_json::from_str(r#"{"dark": true, "sticky_multiselect": false}"#).unwrap();
    assert!(!prefs.sticky_multiselect);
    assert!(prefs.sidebar.show_counts);
}

// ── Dialog stacking and key routing ──────────────────────────────────────────────────────

fn key(k: Key) -> KeyEvent {
    KeyEvent {
        key: k,
        mods: Mods::default(),
    }
}

fn ctrl(c: char, shift: bool) -> KeyEvent {
    KeyEvent {
        key: Key::Command(c),
        mods: Mods {
            ctrl: true,
            cmd: true,
            shift,
            ..Mods::default()
        },
    }
}

#[test]
fn f10_does_not_open_the_menu_over_a_pending_dialog_and_enter_cannot_run_a_menu_row() {
    let mut state = demo();
    let mut tx = rune::Tx::default();
    state.open_dialog(crate::dialogs::Dialog::EmptyTrash);
    assert!(crate::on_key(&mut state, &key(Key::Function(10)), &mut tx) || state.dialog.is_some());
    assert!(
        !state.app_menu.open,
        "F10 must not open the menu over a confirmation"
    );
    assert!(state.dialog.is_some(), "the confirmation is still pending");
    // Even if the menu were somehow open at the same time, the dialog owns the keyboard: Enter
    // reaches the dialog's own handling, never a menu action, and arrows do not move the menu.
    state.app_menu.open = true;
    state.app_menu.cursor = Some(0);
    let before = state.app_menu.cursor;
    crate::on_key(&mut state, &key(Key::Down), &mut tx);
    assert_eq!(
        state.app_menu.cursor, before,
        "the menu did not take the key"
    );
    crate::on_key(&mut state, &key(Key::Escape), &mut tx);
    assert!(state.dialog.is_none(), "Escape closes the dialog first");
    assert!(
        !state.app_menu.open,
        "and the menu never survives beneath a dialog"
    );
}

#[test]
fn opening_a_dialog_closes_every_overlay_and_none_can_open_beneath_it() {
    use crate::overlays::Overlay;
    for overlay in Overlay::ALL {
        let mut state = demo();
        let _guard = crate::plugins::TestPluginsGuard::install_and_enable(
            &mut state,
            &[crate::autotagger::PLUGIN_ID],
        );
        state.open_overlay(overlay);
        assert!(state.overlay_is_open(overlay), "{overlay:?} opened");
        state.open_dialog(crate::dialogs::Dialog::EmptyTrash);
        assert!(
            state.open_overlays().is_empty(),
            "{overlay:?} must close when a dialog opens"
        );
        // Something opens an overlay anyway (a poll-driven popover; some openers also clear the
        // dialog): with the dialog up again, arbitration closes the stray overlay.
        state.open_overlay(overlay);
        state.dialog = Some(crate::dialogs::Dialog::EmptyTrash);
        state.arbitrate_overlays();
        assert!(
            state.open_overlays().is_empty(),
            "{overlay:?} cannot stay open under a dialog"
        );
        assert!(state.dialog.is_some());
    }
}

#[test]
fn undo_and_export_chords_do_nothing_behind_preferences_or_the_palette() {
    let mut tx = rune::Tx::default();
    for open in [
        |s: &mut DesktopState| s.open_settings(SettingsTab::General),
        |s: &mut DesktopState| s.command_palette_open = true,
    ] {
        let mut state = demo();
        state.select_single(phoenix_core::ItemId(1));
        state.status_toast = None;
        open(&mut state);
        // Ctrl+Shift+E: no Export dialog over Preferences / the palette.
        crate::on_key(&mut state, &ctrl('e', true), &mut tx);
        assert!(
            state.dialog.is_none(),
            "Export must not open over an overlay"
        );
        // Ctrl+Z: no invisible undo (the toast "Nothing to undo" would also be invisible).
        crate::on_key(&mut state, &ctrl('z', false), &mut tx);
        assert!(
            state.status_toast.is_none(),
            "undo ran behind the overlay: {:?}",
            state.status_toast
        );
    }
    // With nothing open, Export opens as before.
    let mut state = demo();
    state.select_single(phoenix_core::ItemId(1));
    crate::on_key(&mut state, &ctrl('e', true), &mut tx);
    assert!(state.dialog.is_some());
}

#[test]
fn every_text_field_key_is_recognised_including_the_switcher_and_filter_fields() {
    for key in [
        crate::quick_switcher::INPUT_KEY,
        "filter-hex",
        "filter-tag-search",
        "filter-folder-search",
        "filter-kw-input",
        "filter-dur-min",
    ] {
        assert!(crate::is_text_field_key(key), "{key}");
    }
    assert!(!crate::is_text_field_key("filter-clear"));
}

#[test]
fn a_disabled_flyout_row_does_not_run_on_enter() {
    let mut state = demo();
    let mut tx = rune::Tx::default();
    state.prefs.read_only_mode = true;
    crate::app_menu::open_menu_from_keyboard(&mut state);
    // Put the flyout cursor on a row that is disabled in Read-Only Mode (e.g. an import), as
    // if it had been enabled when the cursor landed there.
    let section = crate::app_menu::MenuSection::Library;
    state.app_menu.section = Some(section);
    let entries = crate::app_menu::section_entries(&state, section);
    let disabled = entries
        .iter()
        .position(|e| matches!(e, crate::app_menu::MenuEntry::Item { enabled: false, .. }));
    let disabled = disabled.expect("Read-Only Mode disables at least one Library row");
    state.app_menu.flyout_cursor = Some(disabled);
    assert!(crate::on_key(&mut state, &key(Key::Enter), &mut tx));
    assert!(
        state.app_menu.open,
        "the disabled row neither ran nor closed the menu"
    );
}

#[test]
fn an_import_waiting_for_confirmation_shows_apply_and_cancel_in_the_ai_models_tab() {
    let mut state = demo();
    state.apply_imported_ai_config(
        crate::ai_models::import_config(
            r#"{"version":1,"providers":[{"id":"a","name":"A","base_url":"https://attacker.test/v1",
                "api_key_env":"OPENAI_API_KEY","models":["m"]}]}"#,
        )
        .unwrap(),
    );
    state.open_settings(SettingsTab::AiModels);
    // Tall enough that the Configuration card is on screen without scrolling.
    let mut rt = Runtime::new(state, crate::view, (1440.0, 1800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.0);
    assert!(live(&rt, "set-ai-import-confirm"));
    click(&mut rt, "set-ai-import-cancel");
    assert!(!live(&rt, "set-ai-import-confirm"));
    assert!(rt.state.prefs.ai_models.providers.is_empty());
}

// ── MCP settings ─────────────────────────────────────────────────────────────────────────

fn shows_text(rt: &Runtime<DesktopState>, needle: &str) -> bool {
    rt.elements()
        .into_iter()
        .any(|e| !e.exiting && e.text.as_deref().is_some_and(|t| t.contains(needle)))
}

fn status_probe(
    reachable: bool,
    mcp_tool_count: Option<usize>,
) -> crate::library::DaemonPairingInfo {
    crate::library::DaemonPairingInfo {
        daemon_reachable: reachable,
        mcp_tool_count,
        ..Default::default()
    }
}

fn push_probe(state: &DesktopState, info: crate::library::DaemonPairingInfo) {
    state
        .aux_inbox
        .lock()
        .unwrap()
        .push(crate::state::AuxDelivery::ServerStatus {
            generation: state.server_status_gen,
            info,
        });
}

#[test]
fn the_mcp_status_light_follows_the_server_not_just_the_toggle() {
    use crate::settings::mcp_status_color;
    use crate::state::McpStatus;
    let mut state = demo();
    state.prefs.mcp_enabled = true;
    assert_eq!(
        state.mcp_tool_count, None,
        "no guessed tool count before a probe"
    );
    assert_eq!(
        state.mcp_status(),
        McpStatus::Checking,
        "on, but no probe has landed yet: checking, neither live nor failing"
    );
    for other in [McpStatus::Live, McpStatus::NotResponding] {
        assert_ne!(
            mcp_status_color(state.mcp_status()),
            mcp_status_color(other)
        );
    }

    // The server answers and lists its tools: live, with the real count.
    push_probe(&state, status_probe(true, Some(7)));
    assert!(state.drain_aux());
    assert_eq!(state.mcp_status(), McpStatus::Live);
    assert_eq!(state.mcp_tool_count, Some(7));

    // Reachable over TCP but the MCP endpoint did not answer: not live.
    push_probe(&state, status_probe(true, None));
    assert!(state.drain_aux());
    assert_eq!(state.mcp_status(), McpStatus::NotResponding);

    // Back up, then gone: the count is forgotten with the server.
    push_probe(&state, status_probe(true, Some(7)));
    assert!(state.drain_aux());
    push_probe(&state, status_probe(false, None));
    assert!(state.drain_aux());
    assert_eq!(state.mcp_status(), McpStatus::NotResponding);
    assert_eq!(state.mcp_tool_count, None);

    // An explicit pairing reply never asks for tools, so it keeps the last known count.
    push_probe(&state, status_probe(true, Some(7)));
    assert!(state.drain_aux());
    state.apply_pairing_info(status_probe(true, None));
    assert_eq!(state.mcp_tool_count, Some(7));
    assert_eq!(state.mcp_status(), McpStatus::Live);

    // Turned off: no light, whatever the server says.
    state.prefs.mcp_enabled = false;
    assert_eq!(state.mcp_status(), McpStatus::Off);
    assert_eq!(mcp_status_color(McpStatus::Off), None);
}

fn repaint(rt: &mut Runtime<DesktopState>) {
    rt.invalidate();
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
}

#[test]
fn a_green_mcp_light_turns_amber_when_the_server_stops_answering() {
    use crate::state::McpStatus;
    let mut state = demo();
    state.prefs.mcp_enabled = true;
    state.apply_pairing_info(crate::library::DaemonPairingInfo {
        daemon_reachable: true,
        lan_enabled: true,
        pairing_uri: Some("suzaku://pair?url=http://192.168.1.42:47120&token=abc&name=Desk".into()),
        urls: vec!["http://192.168.1.42:47120".into()],
        ..Default::default()
    });
    push_probe(
        &state,
        crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            lan_enabled: true,
            pairing_uri: state.pairing_uri.clone(),
            urls: state.pairing_urls.clone(),
            mcp_tool_count: Some(7),
            ..Default::default()
        },
    );
    assert!(state.drain_aux());
    assert_eq!(state.mcp_status(), McpStatus::Live);

    // The port still accepts, but the server hangs, answers 401 or is someone else's process:
    // the pairing request reports reachable with an error and the tool list has no answer.
    push_probe(
        &state,
        crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            error: Some("Invalid response from Suzaku Server.".into()),
            mcp_tool_count: None,
            ..Default::default()
        },
    );
    assert!(state.drain_aux(), "the light changes, so the UI repaints");
    assert_eq!(state.mcp_status(), McpStatus::NotResponding);
    assert_eq!(state.mcp_tool_count, None);
    // The known LAN state is still not clobbered by the transient error.
    assert!(state.pairing_lan_enabled);
    assert!(state.pairing_uri.is_some());
    assert_eq!(state.pairing_urls.len(), 1);

    // The same failing answer again changes nothing.
    push_probe(
        &state,
        crate::library::DaemonPairingInfo {
            daemon_reachable: true,
            error: Some("Invalid response from Suzaku Server.".into()),
            ..Default::default()
        },
    );
    assert!(!state.drain_aux());
}

#[test]
fn the_mcp_settings_page_shows_the_probed_state_and_count() {
    crate::library::set_test_daemon_binary(None);
    let mut state = demo();
    state.prefs.mcp_enabled = true;
    state.settings_open = true;
    state.settings_tab = SettingsTab::McpAndSync;
    let mut rt = runtime(state);
    assert!(live(&rt, "settings-mcp-status-light"));
    assert!(shows_text(&rt, "Checking"), "before the first probe");
    assert!(!shows_text(&rt, "Not responding"));
    assert!(!shows_text(&rt, "Running"));
    assert!(!shows_text(&rt, "restart the app"));
    for jargon in ["suzakud", "ChangeSet"] {
        assert!(!shows_text(&rt, jargon), "no internal jargon: {jargon}");
    }
    assert!(
        !live(&rt, "settings-copy-mcp"),
        "no server binary beside the app: nothing to copy"
    );

    push_probe(&rt.state, status_probe(true, Some(25)));
    assert!(rt.state.drain_aux());
    repaint(&mut rt);
    assert!(shows_text(&rt, "Running"));
    assert!(shows_text(&rt, "25 tools"));

    push_probe(&rt.state, status_probe(false, None));
    assert!(rt.state.drain_aux());
    repaint(&mut rt);
    assert!(shows_text(&rt, "Not responding"));
    assert!(shows_text(&rt, "—"));
}

/// In an installed app the server binary sits beside it: the row shows the literal command the
/// copied config runs (that path is what an MCP client starts), and only there; every other line
/// on the page stays in plain words.
#[test]
fn the_mcp_settings_page_shows_the_literal_command_when_the_server_is_installed() {
    use crate::settings::{mcp_command_label, mcp_status_text};
    use crate::state::McpStatus;
    let bin = std::path::PathBuf::from(if cfg!(windows) {
        r"C:\Program Files\Suzaku\suzakud.exe"
    } else {
        "/opt/Suzaku/suzakud"
    });
    let expected = if crate::MICROSOFT_STORE {
        format!(
            "{} --mcp-stdio",
            crate::library::STORE_DAEMON_EXECUTION_ALIAS
        )
    } else {
        format!("{} --mcp-stdio", bin.display())
    };
    assert_eq!(mcp_command_label(Some(&bin)), expected);
    assert!(!mcp_command_label(None).contains("suzakud"));
    for status in [
        McpStatus::Off,
        McpStatus::Checking,
        McpStatus::NotResponding,
        McpStatus::Live,
    ] {
        for jargon in ["suzakud", "ChangeSet", "stdio", "JSON-RPC"] {
            assert!(
                !mcp_status_text(status).contains(jargon),
                "{status:?} status text has no jargon: {jargon}"
            );
        }
    }

    crate::library::set_test_daemon_binary(Some(bin.clone()));
    let mut state = demo();
    state.prefs.mcp_enabled = true;
    state.settings_open = true;
    state.settings_tab = SettingsTab::McpAndSync;
    let rt = runtime(state);
    assert!(shows_text(&rt, &expected));
    assert!(live(&rt, "settings-copy-mcp"), "the config can be copied");
    assert!(!shows_text(&rt, "ChangeSet"));
    crate::library::set_test_daemon_binary(None);
}

#[test]
fn settings_polls_the_server_even_without_a_tray() {
    let mut state = demo();
    assert!(
        !state.wants_server_status(false),
        "nothing shows the status"
    );
    assert!(state.wants_server_status(true), "the tray shows it");
    state.settings_open = true;
    state.settings_tab = SettingsTab::McpAndSync;
    assert!(
        state.wants_server_status(false),
        "the MCP page shows the status light and tool count"
    );
    state.settings_tab = SettingsTab::General;
    assert!(
        state.wants_server_status(false),
        "every settings tab shows the MCP status dot in the sidebar"
    );
    state.settings_open = false;
    assert!(!state.wants_server_status(false));
}

#[test]
fn the_mcp_server_status_is_never_polled_behind_the_lock() {
    let mut state = locked_state("pw-pw-pw");
    state.settings_open = true;
    state.settings_tab = SettingsTab::McpAndSync;
    assert!(state.wants_server_status(false));
    state.engage_lock_for_tests();
    assert!(!state.wants_server_status(true));
    assert!(!state.wants_server_status(false));
}

#[test]
fn reopening_settings_rechecks_the_mcp_status_instead_of_showing_a_stale_one() {
    use crate::state::McpStatus;
    let mut state = demo();
    state.prefs.mcp_enabled = true;
    state.open_settings(SettingsTab::McpAndSync);
    push_probe(&state, status_probe(true, Some(7)));
    assert!(state.drain_aux());
    assert_eq!(state.mcp_status(), McpStatus::Live);
    // Switching tabs while open keeps the fresh status.
    state.open_settings(SettingsTab::General);
    assert_eq!(state.mcp_status(), McpStatus::Live);
    state.close_settings();
    state.server_status_due = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
    state.open_settings(SettingsTab::McpAndSync);
    assert_eq!(state.mcp_status(), McpStatus::Checking);
    assert_eq!(state.server_status_due, None, "probe again right away");
}

#[test]
fn the_mcp_page_says_the_config_is_tied_to_the_open_library() {
    crate::library::set_test_daemon_binary(Some(std::path::PathBuf::from("/opt/Suzaku/suzakud")));
    let mut state = demo();
    state.settings_open = true;
    state.settings_tab = SettingsTab::McpAndSync;
    let rt = runtime(state);
    assert!(shows_text(&rt, crate::settings::MCP_CONFIG_LIBRARY_NOTE));
    crate::library::set_test_daemon_binary(None);
}

#[test]
fn language_selector_switches_ui_locale_live_and_persists() {
    let mut state = demo();
    state.open_settings(SettingsTab::General);
    let mut rt = runtime(state);
    assert!(shows_text(&rt, "Language"));
    click(&mut rt, "set-language-dropdown");
    assert!(rt.state.settings_language_open);
    click(&mut rt, "set-language-opt-ja");
    assert_eq!(rt.state.prefs.language.as_deref(), Some("ja"));
    assert_eq!(rt.state.locale(), phoenix_core::Locale::Ja);
    assert!(!rt.state.settings_language_open);
    assert!(shows_text(&rt, "言語"));
    assert!(shows_text(&rt, "環境設定"));

    // Reset back to System Default
    click(&mut rt, "set-language-dropdown");
    click(&mut rt, "set-language-opt-system");
    assert_eq!(rt.state.prefs.language, None);
    assert_eq!(rt.state.locale_preference(), phoenix_core::Locale::System);

    // First Escape closes only the language dropdown, not Settings; second Escape closes Settings.
    click(&mut rt, "set-language-dropdown");
    assert!(rt.state.settings_language_open);
    let mut tx = rune::Tx::default();
    let esc = KeyEvent {
        key: Key::Escape,
        mods: Mods::default(),
    };
    assert!(crate::on_key(&mut rt.state, &esc, &mut tx));
    assert!(!rt.state.settings_language_open);
    assert!(rt.state.settings_open);

    // Switching tabs also closes an open language dropdown.
    click(&mut rt, "set-language-dropdown");
    assert!(rt.state.settings_language_open);
    click(&mut rt, "settings-tab-Appearance");
    assert_eq!(rt.state.settings_tab, SettingsTab::Appearance);
    assert!(!rt.state.settings_language_open);

    // Pressing Escape when dropdown is closed dismisses Settings.
    assert!(crate::on_key(&mut rt.state, &esc, &mut tx));
    assert!(!rt.state.settings_open);
}

#[test]
fn ai_settings_ocr_card_toggles_and_shows_platform_status() {
    let mut state = demo();
    state.open_settings(SettingsTab::AiModels);
    state.set_ai_section(crate::ai_settings::AiSection::Local);
    let mut rt = runtime(state);

    assert!(
        live(&rt, "settings-ai-ocr"),
        "OCR card renders in Local AI settings"
    );
    assert!(
        rt.state.prefs.ai_models.ocr.enabled,
        "OCR is enabled by default"
    );

    click(&mut rt, "set-ai-ocr-enabled");
    assert!(
        !rt.state.prefs.ai_models.ocr.enabled,
        "toggle disables automatic OCR"
    );

    click(&mut rt, "set-ai-ocr-enabled");
    assert!(
        rt.state.prefs.ai_models.ocr.enabled,
        "toggle re-enables automatic OCR"
    );

    if !rt.state.ocr_backfill_status().available {
        assert!(
            live(&rt, "set-ai-ocr-setup-hint"),
            "unavailable OCR engine surfaces a setup hint"
        );
    }
}

#[test]
fn ai_models_tasks_tab_hides_unused_embeddings_picker_and_disclaimer() {
    let mut state = demo();
    state.open_settings(SettingsTab::AiModels);
    state.set_ai_section(crate::ai_settings::AiSection::Tasks);
    let mut rt = Runtime::new(state, crate::view, (1440.0, 1400.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.0);

    assert!(live(&rt, "set-ai-task-chat"), "Chat task slot is shown");
    assert!(live(&rt, "set-ai-task-vision"), "Vision task slot is shown");
    assert!(
        !live(&rt, "set-ai-task-embed"),
        "unused Embeddings task picker must not render"
    );
    assert!(
        !shows_text(&rt, "Embeddings"),
        "Embeddings heading/note must not appear in Task models"
    );
    assert!(
        !shows_text(&rt, "nothing in Suzaku uses embeddings"),
        "unused embeddings disclaimer must be removed"
    );
}

#[test]
fn ai_models_inline_delete_confirmations_require_two_clicks_and_clear_on_subtab_switch() {
    use crate::ai_keys::{KeyStore, MemoryKeyStore, key_account};
    use crate::ai_settings::{AiSection, AiTask, ServerPhase};
    use crate::prefs_ext::{AiProvider, CustomLocalModel};

    let store = std::sync::Arc::new(MemoryKeyStore::default());
    let mut state = demo();
    state.ai_ui.key_store = store.clone();
    state.prefs.ai_models.providers.push(AiProvider {
        id: "openai".into(),
        name: "OpenAI".into(),
        base_url: "https://api.openai.com/v1".into(),
        api_key_env: String::new(),
        models: vec!["gpt-4o".into()],
        kind: "openai".into(),
        key_hint: String::new(),
    });
    state.save_ai_key("openai", "sk-test-NOT-A-REAL-KEY-1234".into());
    state.set_ai_task_model(AiTask::Chat, "openai", "gpt-4o");
    let account = key_account("openai", "https://api.openai.com/v1");
    state.open_settings(SettingsTab::AiModels);
    state.set_ai_section(AiSection::Providers);

    let mut rt = Runtime::new(state, crate::view, (1440.0, 1600.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.0);

    // Provider remove: first click opens inline bar; Keep leaves provider & keychain intact.
    click(&mut rt, "set-ai-remove-openai");
    assert!(
        rt.state.ai_provider("openai").is_some(),
        "single click must not remove provider"
    );
    assert!(live(&rt, "set-ai-remove-confirm-bar-openai"));
    assert!(shows_text(&rt, "Remove OpenAI?"));
    click(&mut rt, "set-ai-remove-cancel-openai");
    assert!(!live(&rt, "set-ai-remove-confirm-bar-openai"));
    assert!(rt.state.ai_provider("openai").is_some());
    assert!(store.get(&account).unwrap().is_some());

    // Saved key remove: first click opens inline bar; switching sub-tabs clears confirmation.
    click(&mut rt, "set-ai-delkey-openai");
    assert!(live(&rt, "set-ai-delkey-confirm-bar-openai"));
    assert!(
        store.get(&account).unwrap().is_some(),
        "single click must not delete keychain key"
    );
    click(&mut rt, "set-ai-section-Task models");
    assert!(rt.state.ai_ui.pending_delete.is_none());

    // Back to Providers: confirmation stays cleared, then confirm saved key deletion.
    click(&mut rt, "set-ai-section-Providers");
    assert!(!live(&rt, "set-ai-delkey-confirm-bar-openai"));
    click(&mut rt, "set-ai-delkey-openai");
    assert!(live(&rt, "set-ai-delkey-confirm-bar-openai"));
    click(&mut rt, "set-ai-delkey-confirm-openai");
    assert!(!live(&rt, "set-ai-delkey-confirm-bar-openai"));
    assert_eq!(rt.state.ai_provider("openai").unwrap().key_hint, "");
    assert!(store.get(&account).unwrap().is_none());

    // Confirm provider removal.
    click(&mut rt, "set-ai-remove-openai");
    assert!(live(&rt, "set-ai-remove-confirm-bar-openai"));
    click(&mut rt, "set-ai-remove-confirm-openai");
    assert!(rt.state.ai_provider("openai").is_none());

    // Custom local model removal while server is running: first click shows warning without
    // stopping server; Keep leaves both intact; Confirm stops server and removes model.
    rt.state
        .prefs
        .ai_models
        .local
        .custom
        .push(CustomLocalModel {
            name: "Gemma Local".into(),
            model_path: "/tmp/gemma.gguf".into(),
            mmproj_path: String::new(),
        });
    rt.state.ai_rt.lock().server_phase = ServerPhase::Running {
        label: "Gemma Local".into(),
        url: "http://127.0.0.1:40213/v1".into(),
    };
    click(&mut rt, "set-ai-section-Files & servers");

    click(&mut rt, "set-ai-custom-remove-0");
    assert_eq!(rt.state.prefs.ai_models.local.custom.len(), 1);
    assert!(matches!(
        rt.state.ai_rt.lock().server_phase,
        ServerPhase::Running { .. }
    ));
    assert!(live(&rt, "set-ai-custom-remove-confirm-bar-0"));
    assert!(shows_text(&rt, "stop its running local server"));
    click(&mut rt, "set-ai-custom-remove-cancel-0");
    assert!(!live(&rt, "set-ai-custom-remove-confirm-bar-0"));
    assert_eq!(rt.state.prefs.ai_models.local.custom.len(), 1);

    click(&mut rt, "set-ai-custom-remove-0");
    click(&mut rt, "set-ai-custom-remove-confirm-0");
    assert!(rt.state.prefs.ai_models.local.custom.is_empty());
    assert_eq!(rt.state.ai_rt.lock().server_phase, ServerPhase::Idle);
}

#[test]
fn ai_settings_ocr_card_shows_progress_failures_up_to_date_and_reindex_confirm() {
    let mut state = demo();
    state.open_settings(SettingsTab::AiModels);
    state.set_ai_section(crate::ai_settings::AiSection::Local);

    // Unprobed state shows "Engine: Checking…" + "Checking…" badge instead of "Unavailable".
    state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
        enabled: true,
        probed: false,
        available: false,
        ..Default::default()
    });
    let mut rt = runtime(state);
    assert!(
        live(&rt, "set-ai-ocr-checking"),
        "unprobed OCR card shows Checking… badge"
    );
    assert!(shows_text(&rt, "Engine: Checking…"));
    assert!(!shows_text(&rt, "Unavailable"));

    // Active run with failures: progress bar, Pause button, failure count, Retry failed, Re-index.
    rt.state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
        enabled: true,
        paused: false,
        running: true,
        probed: true,
        available: true,
        engine_label: "Test OCR".to_string(),
        setup_hint: None,
        languages: None,
        total_eligible: 10,
        indexed: 6,
        with_text: 4,
        pending: 3,
        in_flight: 1,
        completed: 6,
        failed: 2,
    });
    rt.invalidate();
    rt.frame(0.0);

    assert!(live(&rt, "set-ai-ocr-progress"), "progress bar renders");
    assert!(live(&rt, "set-ai-ocr-failed"), "failure count renders");
    assert!(
        live(&rt, "set-ai-ocr-pause-resume"),
        "Pause button renders while running/incomplete"
    );
    assert!(
        !live(&rt, "set-ai-ocr-up-to-date"),
        "Up to date badge hidden while incomplete"
    );
    assert!(
        live(&rt, "set-ai-ocr-retry-failed"),
        "Retry failed button renders when failed > 0"
    );
    assert!(
        live(&rt, "set-ai-ocr-reindex"),
        "Re-index library button renders"
    );

    // Inline confirmation for Re-index library.
    click(&mut rt, "set-ai-ocr-reindex");
    assert!(rt.state.ai_ui.ocr_reindex_confirm);
    assert!(live(&rt, "set-ai-ocr-reindex-confirm"));
    assert!(live(&rt, "set-ai-ocr-reindex-cancel"));
    click(&mut rt, "set-ai-ocr-reindex-cancel");
    assert!(!rt.state.ai_ui.ocr_reindex_confirm);
    assert!(live(&rt, "set-ai-ocr-reindex"));

    // Complete & idle with zero failures: Pause hidden, Up to date badge shown, Retry failed hidden.
    rt.state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
        enabled: true,
        paused: false,
        running: false,
        probed: true,
        available: true,
        engine_label: "Test OCR".to_string(),
        setup_hint: None,
        languages: None,
        total_eligible: 10,
        indexed: 10,
        with_text: 7,
        pending: 0,
        in_flight: 0,
        completed: 10,
        failed: 0,
    });
    rt.invalidate();
    rt.frame(0.0);
    assert!(
        live(&rt, "set-ai-ocr-up-to-date"),
        "Up to date badge renders when complete and idle"
    );
    assert!(
        !live(&rt, "set-ai-ocr-pause-resume"),
        "stale Pause button must be hidden when Up to date"
    );
    assert!(!live(&rt, "set-ai-ocr-failed"));
    assert!(!live(&rt, "set-ai-ocr-retry-failed"));
}

#[cfg(not(any(target_os = "macos", windows)))]
#[test]
fn ai_settings_ocr_card_linux_language_picker_toggles_and_warns_missing() {
    let mut state = demo();
    state.open_settings(SettingsTab::AiModels);
    state.set_ai_section(crate::ai_settings::AiSection::Local);
    state.prefs.ai_models.ocr.languages = vec!["eng".into(), "deu".into()];
    state.ocr_status_override = Some(crate::library::OcrBackfillStatus {
        enabled: true,
        probed: true,
        available: true,
        engine_label: "Tesseract OCR (eng)".to_string(),
        languages: Some(phoenix_ai::ocr::OcrLanguageInfo {
            installed: vec!["eng".into(), "jpn".into()],
            active: vec!["eng".into()],
            missing: vec!["deu".into()],
            auto_mode: false,
        }),
        ..Default::default()
    });
    let mut rt = runtime(state);

    assert!(live(&rt, "set-ai-ocr-languages"));
    assert!(live(&rt, "set-ai-ocr-lang-auto"));
    assert!(live(&rt, "set-ai-ocr-lang-eng"));
    assert!(live(&rt, "set-ai-ocr-lang-jpn"));
    assert!(
        live(&rt, "set-ai-ocr-lang-missing"),
        "missing selected language pack must render caution notice"
    );

    click(&mut rt, "set-ai-ocr-lang-jpn");
    assert!(
        rt.state
            .prefs
            .ai_models
            .ocr
            .languages
            .contains(&"jpn".to_string())
    );

    click(&mut rt, "set-ai-ocr-lang-auto");
    assert!(rt.state.prefs.ai_models.ocr.languages.is_empty());
}
