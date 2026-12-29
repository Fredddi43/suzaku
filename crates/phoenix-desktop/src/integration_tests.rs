//! Cross-feature tests: the app menu and the command palette reach the Quick Switcher, Actions,
//! View & Layout, Always on Top, image search and the viewer's rotate / flip / crop through the
//! same actions the toolbar buttons and shortcuts run, with the live (rebindable) shortcut
//! shown next to each entry.

use rune::{Env, Key, KeyEvent, Mods, Runtime};

use crate::app_menu::{MenuEntry, MenuSection, section_entries};
use crate::command_palette::{PaletteAction, rank_palette_entries};
use crate::header_menus::HeaderMenu;
use crate::state::{ActiveView, DesktopState, KeyChord, ShortcutAction};

/// A menu hint as this platform writes it: `Ctrl+Shift+K`, or `⇧⌘K` on macOS.
fn hint(chord: &KeyChord) -> String {
    crate::app_menu::chord_label_for_tests(chord, cfg!(target_os = "macos"))
}

fn runtime(state: DesktopState) -> Runtime<DesktopState> {
    let mut rt = Runtime::new(state, crate::view, (1440.0, 900.0), Env::new(true, 2.0));
    // The app's key handler, as `AppSpec` installs it in the real window.
    rt.on_key = Some(crate::on_key);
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

fn demo() -> DesktopState {
    crate::demo_state(true, ActiveView::SetDetail)
}

/// The docked viewer pane on an image: the app menu stays reachable (the lightbox covers it).
fn viewer_demo() -> DesktopState {
    let mut state = demo();
    state.viewer_pane_open = true;
    state
}

fn press(rt: &mut Runtime<DesktopState>, key: Key, mods: Mods) {
    rt.key(KeyEvent { key, mods });
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
}

/// `(index, hint, enabled, checked)` of the entry labelled `label` in `section`.
fn entry(
    state: &DesktopState,
    section: MenuSection,
    label: &str,
) -> (usize, Option<String>, bool, Option<bool>) {
    section_entries(state, section)
        .iter()
        .enumerate()
        .find_map(|(i, e)| match e {
            MenuEntry::Item {
                label: l,
                hint,
                enabled,
                checked,
                ..
            } if l == label => Some((i, hint.clone(), *enabled, *checked)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{section:?} has an entry {label:?}"))
}

/// Opens the hamburger, the `section` flyout, and clicks the entry labelled `label`.
fn run_entry(rt: &mut Runtime<DesktopState>, section: MenuSection, label: &str) {
    let (index, _, enabled, _) = entry(&rt.state, section, label);
    assert!(enabled, "{label} is enabled");
    click(rt, "app-menu-button");
    click(rt, &format!("app-menu-section-{}", section.label()));
    click(rt, &format!("app-menu-item-{index}"));
    assert!(
        !rt.state.app_menu.open,
        "{label}: the menu closes after running"
    );
}

fn palette_titles(state: &DesktopState) -> Vec<String> {
    rank_palette_entries(state)
        .into_iter()
        .map(|e| e.title)
        .collect()
}

// ── View ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn always_on_top_is_a_checked_toggle_in_the_view_menu() {
    let mut rt = runtime(demo());
    let (_, hint, _, checked) = entry(&rt.state, MenuSection::View, "Always on Top");
    assert_eq!((hint, checked), (None, Some(false)));
    run_entry(&mut rt, MenuSection::View, "Always on Top");
    assert!(rt.state.prefs.always_on_top, "the pin is on");
    assert_eq!(
        entry(&rt.state, MenuSection::View, "Always on Top").3,
        Some(true),
        "the menu shows it checked"
    );
    run_entry(&mut rt, MenuSection::View, "Always on Top");
    assert!(!rt.state.prefs.always_on_top, "a second click turns it off");
}

#[test]
fn overlay_opacity_and_click_through_appear_in_the_view_menu() {
    crate::window_pin::set_apply_override_for_test(Some(
        crate::window_pin::OverlayApplyResult::Applied,
    ));
    crate::window_pin::set_overlay_supported_for_test(Some(true));
    crate::tray_app::set_tray_live_for_test(Some(true));
    let mut rt = runtime(demo());
    let (_, ct_hint, _, ct_checked) = entry(&rt.state, MenuSection::View, "Click-Through Overlay");
    assert_eq!(ct_checked, Some(false));
    assert_eq!(
        ct_hint.as_deref(),
        Some(hint(&rt.state.shortcut_for(ShortcutAction::ToggleClickThrough)).as_str())
    );
    run_entry(&mut rt, MenuSection::View, "Click-Through Overlay");
    assert!(rt.state.click_through);
    assert_eq!(
        entry(&rt.state, MenuSection::View, "Click-Through Overlay").3,
        Some(true)
    );
    run_entry(&mut rt, MenuSection::View, "Decrease Window Opacity");
    assert!((rt.state.prefs.window_opacity - 0.9).abs() < 1e-4);
    run_entry(&mut rt, MenuSection::View, "Increase Window Opacity");
    assert!((rt.state.prefs.window_opacity - 1.0).abs() < 1e-4);
    run_entry(&mut rt, MenuSection::View, "Click-Through Overlay");
    assert!(!rt.state.click_through);

    // Unsupported platform disables overlay View menu items cleanly (L2).
    crate::window_pin::set_overlay_supported_for_test(Some(false));
    assert!(!entry(&rt.state, MenuSection::View, "Click-Through Overlay").2);
    assert!(!entry(&rt.state, MenuSection::View, "Increase Window Opacity").2);
    assert!(!entry(&rt.state, MenuSection::View, "Decrease Window Opacity").2);
    crate::window_pin::set_overlay_supported_for_test(None);
    crate::tray_app::set_tray_live_for_test(None);
    crate::window_pin::set_apply_override_for_test(None);
}

#[test]
fn view_and_layout_opens_the_popover_from_the_menu() {
    let mut rt = runtime(demo());
    assert_eq!(rt.state.filter_ui.menu, None);
    run_entry(&mut rt, MenuSection::View, "View & Layout…");
    assert_eq!(rt.state.filter_ui.menu, Some(HeaderMenu::View));
    assert!(rt.presented("view-menu").is_some(), "the popover is drawn");
}

#[test]
fn column_labels_say_more_and_fewer_and_match_the_shortcuts() {
    let mut state = demo();
    state.grid_columns = 5;
    state.grid_columns_manual = true;
    let (_, more_hint, _, _) = entry(&state, MenuSection::View, "More Columns");
    let (_, fewer_hint, _, _) = entry(&state, MenuSection::View, "Fewer Columns");
    assert_eq!(
        more_hint.as_deref(),
        Some(hint(&state.shortcut_for(ShortcutAction::GridMoreColumns)).as_str())
    );
    assert_eq!(
        fewer_hint.as_deref(),
        Some(hint(&state.shortcut_for(ShortcutAction::GridFewerColumns)).as_str())
    );
    assert_eq!(
        more_hint.as_deref(),
        Some(hint(&KeyChord::ctrl("=")).as_str()),
        "plus = more columns"
    );
    assert_eq!(
        fewer_hint.as_deref(),
        Some(hint(&KeyChord::ctrl("-")).as_str()),
        "minus = fewer columns"
    );

    let mut rt = runtime(state);
    run_entry(&mut rt, MenuSection::View, "More Columns");
    assert_eq!(crate::grid::active_columns(&rt.state), 6);
    run_entry(&mut rt, MenuSection::View, "Fewer Columns");
    run_entry(&mut rt, MenuSection::View, "Fewer Columns");
    assert_eq!(crate::grid::active_columns(&rt.state), 4);
}

#[test]
fn the_column_shortcuts_step_the_columns_and_follow_a_rebinding() {
    let mut state = demo();
    state.grid_columns = 5;
    state.grid_columns_manual = true;
    let mut rt = runtime(state);
    let ctrl = Mods {
        ctrl: true,
        cmd: true,
        ..Mods::default()
    };
    press(&mut rt, Key::Command('='), ctrl);
    assert_eq!(
        crate::grid::active_columns(&rt.state),
        6,
        "Ctrl+= adds a column"
    );
    press(&mut rt, Key::Command('-'), ctrl);
    press(&mut rt, Key::Command('-'), ctrl);
    assert_eq!(
        crate::grid::active_columns(&rt.state),
        4,
        "Ctrl+- removes columns"
    );
    let ctrl_shift = Mods {
        shift: true,
        ..ctrl
    };
    press(&mut rt, Key::Command('+'), ctrl_shift);
    assert_eq!(
        crate::grid::active_columns(&rt.state),
        5,
        "Ctrl+Plus adds a column too"
    );
    rt.state
        .bind_shortcut(ShortcutAction::GridMoreColumns, KeyChord::ctrl("9"));
    assert_eq!(
        entry(&rt.state, MenuSection::View, "More Columns")
            .1
            .as_deref(),
        Some(hint(&KeyChord::ctrl("9")).as_str())
    );
    press(&mut rt, Key::Command('9'), ctrl);
    assert_eq!(
        crate::grid::active_columns(&rt.state),
        6,
        "the rebound key adds a column"
    );
    // Under the lightbox the grid is hidden: the keys leave its columns alone.
    rt.state.viewer_open = true;
    press(&mut rt, Key::Command('9'), ctrl);
    press(&mut rt, Key::Command('-'), ctrl);
    assert_eq!(crate::grid::active_columns(&rt.state), 6);
}

// ── Find ─────────────────────────────────────────────────────────────────────────────────

#[test]
fn find_menu_opens_the_quick_switcher_with_its_live_shortcut() {
    let mut rt = runtime(demo());
    assert_eq!(
        entry(&rt.state, MenuSection::Find, "Quick Switcher…")
            .1
            .as_deref(),
        Some(hint(&KeyChord::ctrl("J")).as_str())
    );
    run_entry(&mut rt, MenuSection::Find, "Quick Switcher…");
    assert!(rt.state.quick_switcher.open);
    // A rebinding shows up in the menu.
    rt.state.quick_switcher.open = false;
    rt.state
        .bind_shortcut(ShortcutAction::QuickSwitcher, KeyChord::ctrl("G"));
    assert_eq!(
        entry(&rt.state, MenuSection::Find, "Quick Switcher…")
            .1
            .as_deref(),
        Some(hint(&KeyChord::ctrl("G")).as_str())
    );
}

#[test]
fn find_menu_opens_search_by_image_and_find_similar_needs_a_library_and_a_selection() {
    let mut rt = runtime(demo());
    // The demo has no live library: image search entries are present but disabled.
    assert!(!entry(&rt.state, MenuSection::Find, "Search by Image…").2);
    assert!(!entry(&rt.state, MenuSection::Find, "Find Similar to Selection").2);

    // The palette runs the same actions: Search by Image opens its popover ...
    crate::command_palette::apply_palette_action(&mut rt.state, PaletteAction::SearchByImage);
    assert_eq!(rt.state.filter_ui.menu, Some(HeaderMenu::ImageSearch));
    // ... and Find Similar starts a search for the selected item (here: reports no library).
    rt.state.selected_item = Some(phoenix_core::ItemId(3));
    crate::command_palette::apply_palette_action(&mut rt.state, PaletteAction::FindSimilar);
    assert!(
        rt.state
            .filter_ui
            .image_note
            .as_deref()
            .is_some_and(|n| n.contains("library")),
        "{:?}",
        rt.state.filter_ui.image_note
    );
}

#[test]
fn search_by_image_opens_on_screen_even_when_the_search_field_has_no_image_button() {
    // A narrow window with the inspector docked leaves the search field too small for its image
    // button: the popover must still be drawn, inside the window.
    for (w, h) in [(1440.0, 900.0), (960.0, 640.0), (900.0, 700.0)] {
        let mut state = crate::demo_state(true, ActiveView::AllItems);
        state.filter_bar_open = true;
        state.inspector_open = true;
        let mut rt = Runtime::new(state, crate::view, (w, h), Env::new(true, 2.0));
        rt.on_key = Some(crate::on_key);
        rt.frame(0.0);
        rt.frame(0.0);
        if w < 1000.0 {
            assert!(
                rt.presented("header-image-search").is_none(),
                "{w}: this width has no image button, which is the case under test"
            );
        }
        rt.update(|s, _| {
            crate::command_palette::apply_palette_action(s, PaletteAction::SearchByImage);
        });
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0);
        let (rect, _) = rt
            .presented("image-search-menu")
            .unwrap_or_else(|| panic!("{w}x{h}: the Search by Image panel is drawn"));
        assert!(
            rect[2] > 200.0 && rect[3] > 100.0,
            "{w}x{h}: real size, got {rect:?}"
        );
        assert!(
            rect[0] >= -0.5
                && rect[1] >= -0.5
                && rect[0] + rect[2] <= w + 0.5
                && rect[1] + rect[3] <= h + 0.5,
            "{w}x{h}: the panel lies inside the window, got {rect:?}"
        );
        assert!(rt.presented("image-search-choose").is_some());
    }
}

#[test]
fn the_app_menu_groups_share_one_label_line() {
    let mut state = demo();
    state.app_menu.open = true;
    let mut rt = runtime(state);
    rt.frame(1.0);
    let label_x = |label: &str| {
        rt.elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some(label) && !e.exiting)
            .unwrap_or_else(|| panic!("{label} is drawn"))
            .rect[0]
    };
    let top = label_x("Library");
    for foot in ["Preferences…", "Lock Now", "About Suzaku", "Quit"] {
        assert!(
            (label_x(foot) - top).abs() < 0.5,
            "{foot} starts at {} but the section labels start at {top}",
            label_x(foot)
        );
    }
}

#[test]
fn the_about_description_is_centred_under_the_centred_title() {
    let mut state = demo();
    state.app_menu.about_open = true;
    let mut rt = runtime(state);
    rt.frame(1.0);
    let card = rt.presented("about-card").expect("about card").0;
    let card_mid = card[0] + card[2] / 2.0;
    for key in ["about-name", "about-version"] {
        let r = rt.presented(key).unwrap_or_else(|| panic!("{key}")).0;
        assert!(
            (r[0] + r[2] / 2.0 - card_mid).abs() < 1.5,
            "{key} is centred"
        );
    }
    // The description spans the card's content width (its lines are centred inside it).
    let d = rt.presented("about-description").expect("description").0;
    assert!(
        (d[0] + d[2] / 2.0 - card_mid).abs() < 1.5,
        "its box is centred on the card"
    );
}

#[test]
fn the_action_editor_scrolls_clear_of_its_footer() {
    let mut state = crate::demo_state(true, ActiveView::AllItems);
    crate::scene_actions_editor(&mut state);
    let mut rt = runtime(state);
    rt.frame(0.5);
    rt.frame(0.5);
    let scroll = rt.presented("actions-scroll").expect("editor body").0;
    rt.wheel_event(
        rune::WheelEvent::new(0.0, -100_000.0)
            .at(scroll[0] + scroll[2] / 2.0, scroll[1] + scroll[3] / 2.0),
    );
    rt.frame(0.5);
    let scroll = rt.presented("actions-scroll").expect("editor body").0;
    let pad = rt.presented("actions-editor-end-pad").expect("end pad").0;
    assert!(pad[3] >= 20.0 - 0.5, "{pad:?}");
    assert!(
        pad[1] + pad[3] <= scroll[1] + scroll[3] + 0.5,
        "scrolled to the end the pad is on screen: {pad:?} in {scroll:?}"
    );
    // The last row ("Shortcut") ends at least the pad above the footer.
    let footer = rt.presented("actions-footer").expect("footer").0;
    assert!(footer[1] - pad[1] >= 20.0 - 0.5, "{pad:?} {footer:?}");
}

/// The "Add a step" chips used to sit at the end of the scrolling body, where the footer cut
/// the last row in half. They are pinned above the footer now: every chip is whole and clear of
/// both the scrolling body and the footer, scrolled or not.
#[test]
fn the_add_a_step_chips_are_never_cut_by_the_footer() {
    for (w, h) in [(1440.0, 900.0), (1100.0, 760.0)] {
        let mut state = crate::demo_state(true, ActiveView::AllItems);
        crate::scene_actions_editor(&mut state);
        let mut rt = Runtime::new(state, crate::view, (w, h), Env::new(true, 2.0));
        rt.on_key = Some(crate::on_key);
        rt.frame(0.5);
        rt.frame(0.5);
        let scroll = rt.presented("actions-scroll").expect("editor body").0;
        let strip = rt.presented("actions-add-strip").expect("pinned strip").0;
        let footer = rt.presented("actions-footer").expect("footer").0;
        assert!(
            scroll[1] + scroll[3] <= strip[1] + 0.5,
            "{w}: strip below the body"
        );
        assert!(
            strip[1] + strip[3] <= footer[1] + 0.5,
            "{w}: strip above the footer"
        );
        let mut chips = 0;
        for e in rt.elements() {
            let Some(key) = e.key.as_deref() else {
                continue;
            };
            if e.exiting
                || !key.starts_with("actions-add-")
                || key == "actions-add-strip"
                || key == "actions-add-step"
            {
                continue;
            }
            chips += 1;
            assert!(
                e.rect[1] >= strip[1] - 0.5 && e.rect[1] + e.rect[3] <= strip[1] + strip[3] + 0.5,
                "{w}: chip {key} {:?} is cut by the strip {strip:?}",
                e.rect
            );
        }
        assert!(chips >= 10, "{w}: the step chips are drawn ({chips})");
    }
}

#[test]
fn every_colour_swatch_has_a_rim_that_reads_on_the_popover_in_both_themes() {
    for dark in [true, false] {
        let mut state = crate::demo_state(dark, ActiveView::AllItems);
        state.filter_bar_open = true;
        state.open_filter_popover(crate::filter_ui::FilterKind::Color, "filter-chip-color");
        let mut rt = runtime(state);
        rt.frame(0.5);
        rt.frame(0.5);
        let panel_fill = if dark { 0.09 } else { 0.99 };
        let lum = |c: rune::Color| 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b;
        let mut seen = 0;
        for e in rt.elements() {
            let Some(key) = e.key.as_deref() else {
                continue;
            };
            if !(key.starts_with("filter-palette-") || key.starts_with("filter-color-"))
                || !key.ends_with("-dot")
            {
                continue;
            }
            seen += 1;
            let rim = e.border_color.unwrap_or_else(|| panic!("{key} has a rim"));
            let over = panel_fill * (1.0 - rim.a) + lum(rim) * rim.a;
            assert!(
                (over - panel_fill).abs() >= 0.2,
                "dark={dark}: {key}'s rim ({rim:?}) does not stand out from the panel"
            );
        }
        assert!(seen >= 10, "dark={dark}: the swatches are drawn ({seen})");
    }
}

#[test]
fn the_folder_pill_is_opaque_and_stays_inside_the_panel_at_every_width() {
    for (w, h) in [(1440.0, 900.0), (960.0, 640.0)] {
        for dark in [true, false] {
            let mut state = crate::demo_state(dark, ActiveView::SetDetail);
            state.inspector_open = true;
            let mut rt = Runtime::new(state, crate::view, (w, h), Env::new(true, 2.0));
            rt.on_key = Some(crate::on_key);
            rt.frame(0.0);
            rt.frame(1.0);
            let pill = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("creator-nav") && !e.exiting)
                .unwrap_or_else(|| panic!("{w}: the sibling pill is drawn"));
            assert!(
                pill.fill.a >= 0.99,
                "{w} dark={dark}: rows behind the pill must not read through it ({:?})",
                pill.fill
            );
            let panel = rt.presented("main-panel").expect("main panel").0;
            assert!(
                pill.rect[0] >= panel[0] - 0.5
                    && pill.rect[0] + pill.rect[2] <= panel[0] + panel[2] + 0.5,
                "{w}: the pill {:?} stays inside the grid panel {panel:?}",
                pill.rect
            );
            assert!(
                pill.rect[2] < panel[2],
                "{w}: it floats, it is not a full-width band"
            );
        }
    }
}

// ── Organize ─────────────────────────────────────────────────────────────────────────────

#[test]
fn organize_menu_opens_actions_with_its_shortcut() {
    let mut rt = runtime(demo());
    assert_eq!(
        entry(&rt.state, MenuSection::Organize, "Actions…")
            .1
            .as_deref(),
        Some(hint(&KeyChord::ctrl_shift("K")).as_str())
    );
    run_entry(&mut rt, MenuSection::Organize, "Actions…");
    assert!(rt.state.actions.open);
}

// ── Edit: image tools ────────────────────────────────────────────────────────────────────

#[test]
fn image_tools_are_disabled_until_an_image_is_open_in_the_viewer() {
    let closed = demo();
    for label in [
        "Rotate Right",
        "Rotate Left",
        "Flip Horizontally",
        "Flip Vertically",
        "Crop…",
        "Reset Image Edits",
    ] {
        assert!(
            !entry(&closed, MenuSection::Edit, label).2,
            "{label} is disabled"
        );
    }
    let open = viewer_demo();
    for label in [
        "Rotate Right",
        "Rotate Left",
        "Flip Horizontally",
        "Flip Vertically",
        "Crop…",
        "Reset Image Edits",
    ] {
        assert!(
            entry(&open, MenuSection::Edit, label).2,
            "{label} is enabled"
        );
    }
}

#[test]
fn image_tools_run_the_real_viewer_edits_and_show_their_shortcuts() {
    let mut rt = runtime(viewer_demo());
    let id = rt.state.selected_item.expect("an item is open");
    for (label, action) in [
        ("Rotate Right", ShortcutAction::RotateImage),
        ("Rotate Left", ShortcutAction::RotateImageLeft),
        ("Flip Horizontally", ShortcutAction::FlipHorizontal),
        ("Flip Vertically", ShortcutAction::FlipVertical),
        ("Crop…", ShortcutAction::CropImage),
        ("Reset Image Edits", ShortcutAction::ResetImageEdits),
    ] {
        assert_eq!(
            entry(&rt.state, MenuSection::Edit, label).1,
            Some(hint(&rt.state.shortcut_for(action))),
            "{label}"
        );
    }

    run_entry(&mut rt, MenuSection::Edit, "Rotate Right");
    assert_eq!(
        rt.state.item_edit(id).turns,
        1,
        "rotated one quarter turn right"
    );
    run_entry(&mut rt, MenuSection::Edit, "Rotate Left");
    assert_eq!(rt.state.item_edit(id).turns, 0, "and back");
    run_entry(&mut rt, MenuSection::Edit, "Flip Horizontally");
    assert!(rt.state.item_edit(id).flip_h);
    run_entry(&mut rt, MenuSection::Edit, "Flip Vertically");
    let edit = rt.state.item_edit(id);
    assert!(
        edit.turns == 2 && !edit.flip_h,
        "a vertical flip is a half turn plus a flip: {edit:?}"
    );
    run_entry(&mut rt, MenuSection::Edit, "Reset Image Edits");
    assert!(
        rt.state.item_edit(id).is_identity(),
        "reset removes every edit"
    );
    run_entry(&mut rt, MenuSection::Edit, "Crop…");
    assert!(rt.state.active_crop().is_some(), "the crop session is open");
    // The crop box is drawn on the lightbox stage, so the menu opens the lightbox first.
    assert!(rt.state.viewer_open, "the lightbox opened for the crop");
    assert!(
        rt.presented("crop-overlay").is_some(),
        "the crop box is on screen"
    );
    assert!(rt.presented("crop-apply").is_some(), "and can be applied");
}

// ── Command palette ──────────────────────────────────────────────────────────────────────

#[test]
fn the_palette_lists_every_cross_feature_command() {
    let titles = palette_titles(&demo());
    for expected in [
        "Open Quick Switcher",
        "Actions",
        "View & Layout",
        "Toggle Always on Top",
        "Search by Image",
        "Find Similar to Selection",
        "More Columns",
        "Fewer Columns",
        "Rotate Image Right",
        "Rotate Image Left",
        "Flip Image Horizontally",
        "Flip Image Vertically",
        "Crop Image",
        "Reset Image Edits",
    ] {
        assert!(
            titles.iter().any(|t| t == expected),
            "the palette is missing {expected:?}"
        );
    }
}

#[test]
fn palette_image_commands_edit_the_viewer_image_or_explain_why_not() {
    let mut state = demo();
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::RotateImageCw);
    assert!(
        state
            .status_toast
            .as_deref()
            .is_some_and(|t| t.contains("Open an image in the viewer")),
        "{:?}",
        state.status_toast
    );
    let mut state = viewer_demo();
    let id = state.selected_item.expect("selected");
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::RotateImageCw);
    assert_eq!(state.item_edit(id).turns, 1);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::FlipImageHorizontal);
    assert!(state.item_edit(id).flip_h);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::CropImage);
    assert!(state.active_crop().is_some());
    assert!(
        state.viewer_open,
        "the crop box lives on the lightbox stage"
    );
}

#[test]
fn palette_runs_view_layout_zoom_pin_and_the_overlays() {
    let mut state = demo();
    state.grid_columns = 6;
    state.grid_columns_manual = true;
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::GridMoreColumns);
    assert_eq!(crate::grid::active_columns(&state), 7);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::GridFewerColumns);
    assert_eq!(crate::grid::active_columns(&state), 6);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::OpenViewLayout);
    assert_eq!(state.filter_ui.menu, Some(HeaderMenu::View));
    // Running it again keeps the popover open instead of toggling it shut.
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::OpenViewLayout);
    assert_eq!(state.filter_ui.menu, Some(HeaderMenu::View));
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::ToggleAlwaysOnTop);
    assert!(state.prefs.always_on_top);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::WindowOpacityDown);
    assert!((state.prefs.window_opacity - 0.9).abs() < 1e-4);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::WindowOpacityUp);
    assert!((state.prefs.window_opacity - 1.0).abs() < 1e-4);
    crate::window_pin::set_apply_override_for_test(Some(
        crate::window_pin::OverlayApplyResult::Applied,
    ));
    crate::tray_app::set_tray_live_for_test(Some(true));
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::ToggleClickThrough);
    assert!(state.click_through);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::ToggleClickThrough);
    assert!(!state.click_through);
    crate::tray_app::set_tray_live_for_test(None);
    crate::window_pin::set_apply_override_for_test(None);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::OpenActions);
    assert!(state.actions.open);
    crate::command_palette::apply_palette_action(&mut state, PaletteAction::OpenQuickSwitcher);
    assert!(state.quick_switcher.open);
}

// ── Crop readout ─────────────────────────────────────────────────────────────────────────

#[test]
fn the_crop_readout_reports_the_items_real_source_pixels() {
    // A 4000 × 6000 item: the box opens on the full source size and a 3:2 preset reports real
    // source pixels (the demo snapshot's "480 × 320" is its 480 × 720 sample photo, whose
    // dimensions the scene writes onto the item, not a scaling of the readout).
    let mut state = viewer_demo();
    let id = state.selected_item.expect("selected");
    state.patch_item(id, |item| {
        item.width = 4000;
        item.height = 6000;
    });
    assert!(state.begin_crop());
    let session = state.active_crop().expect("crop is open");
    assert_eq!(session.bounds, (4000.0, 6000.0));
    assert_eq!(session.pixel_size(), (4000, 6000));
    state.crop_set_aspect(crate::crop_geom::AspectPreset::ThreeTwo);
    let readout = state.active_crop().expect("crop").pixel_size();
    assert_eq!(readout, (4000, 2666), "3:2 across the full width");
    // The readout is exactly what the render produces (the rounding of the stored crop, not a
    // separately rounded box), so it never differs from the exported file by a pixel.
    assert!(state.crop_apply());
    assert_eq!(state.item_edit(id).output_size(4000, 6000), readout);
}
