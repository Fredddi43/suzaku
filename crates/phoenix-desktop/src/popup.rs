//! Rune hosts native menus on Windows and macOS. On other desktop hosts,
//! mount the same menu in the window so the callbacks and selection rules agree.
use std::rc::Rc;

use rune::{El, PointerPress, PopupEntry, PopupMenu, PopupMenuRequest, Tx};
use rune_kit::{Kit, Menu, MenuEntry, MenuItem, PaletteSeed, PopupRowMetrics};

use crate::{DesktopState, PhoenixTheme};

/// Compact desktop context-menu row height (matches native macOS/Windows menus
/// and keeps the full item action list visible without clipping inside standard
/// 800 px viewports).
const POPUP_ROW_HEIGHT: f32 = 24.0;

pub const DETACHED: &str = "suzaku-detached-viewer";

pub fn receive(state: &mut DesktopState, request: PopupMenuRequest, _: &mut Tx) {
    state.popup = Some(request);
}

pub fn dismiss(state: &mut DesktopState, tx: &mut Tx) {
    if state.popup.take().is_some() {
        tx.resolve_popup_menu(None);
    }
}

fn mount(window: El, theme: &PhoenixTheme, menu: Menu) -> El {
    let mut kit = Kit::from_palette(PaletteSeed {
        bg: theme.surface_elevated,
        fg: theme.text_primary,
        accent: theme.accent,
    });
    kit.metrics.popup_row = Some(PopupRowMetrics {
        height: POPUP_ROW_HEIGHT,
        ..PopupRowMetrics::kit(&kit)
    });
    let mut layer = Vec::new();
    menu.modal_secondary_repost(true).build(&kit, &mut layer);
    window.children(layer)
}

pub fn main_view(window: El, state: &DesktopState) -> El {
    let Some(req) = &state.popup else {
        return window;
    };
    let theme =
        crate::plugins::apply_plugin_theme_overrides(state, PhoenixTheme::from_state(state));
    let menu = Menu::from_popup_menu("file-popup", req, |s: &mut DesktopState, picked, tx| {
        s.popup = None;
        tx.resolve_popup_menu(picked);
    })
    .min_width(req.min_width().max(212.0));
    mount(window, &theme, menu)
}

// SharedWindowSpec has no on_popup_menu hook. Retain just this window's
// file menu in shared state and render its two one-level submenus in place.
type Pick = Rc<dyn Fn(&mut DesktopState, Option<&str>, &mut Tx)>;

#[derive(Clone)]
pub struct DetachedPopup {
    menu: PopupMenu,
    at: PointerPress,
    submenu: Option<usize>,
    pick: Pick,
}

pub fn file_menu(
    state: &mut DesktopState,
    tx: &mut Tx,
    menu: PopupMenu,
    at: PointerPress,
    pick: impl Fn(&mut DesktopState, Option<&str>, &mut Tx) + 'static,
) {
    if !rune::popup_menu_supported() && tx.window_key() == Some(DETACHED) {
        state.detached_popup = Some(DetachedPopup {
            menu,
            at,
            submenu: None,
            pick: Rc::new(pick),
        });
    } else {
        tx.popup_menu(menu, at, pick);
    }
}

fn choice(item: &rune::PopupItem) -> MenuItem {
    let id = item.id().to_string();
    let mut row = MenuItem::new(item.title())
        .key(format!("viewer-popup-item-{id}"))
        .disabled(!item.is_enabled());
    if item.is_checked() {
        row = row.checked(true);
    }
    row.on_select_tx(move |s: &mut DesktopState, tx: &mut Tx| {
        if let Some(popup) = s.detached_popup.take() {
            (popup.pick)(s, Some(&id), tx);
        }
    })
}

pub fn detached_view(window: El, state: &DesktopState, theme: &PhoenixTheme) -> El {
    let Some(open) = &state.detached_popup else {
        return window;
    };
    let mut menu = Menu::new("viewer-popup")
        .label("File actions")
        .at(open.at.x, open.at.y)
        .min_width(212.0)
        .open(true)
        .on_close(|state: &mut DesktopState| state.detached_popup = None);
    for (index, entry) in open.menu.entries().iter().enumerate() {
        menu = match entry {
            PopupEntry::Item(row) => menu.item(choice(row)),
            PopupEntry::Submenu {
                title,
                enabled,
                menu: child,
                ..
            } => {
                let entries = child
                    .entries()
                    .iter()
                    .map(|entry| match entry {
                        PopupEntry::Item(row) => MenuEntry::item(choice(row)),
                        _ => MenuEntry::Separator,
                    })
                    .collect();
                let row = MenuItem::new(title)
                    .key(format!("viewer-popup-sub-{index}"))
                    .disabled(!enabled)
                    .submenu(entries, open.submenu == Some(index))
                    .on_submenu(move |s: &mut DesktopState, show| {
                        if let Some(popup) = &mut s.detached_popup {
                            if show {
                                popup.submenu = Some(index);
                            } else if popup.submenu == Some(index) {
                                popup.submenu = None;
                            }
                        }
                    })
                    .on_select(move |s: &mut DesktopState| {
                        if let Some(popup) = &mut s.detached_popup {
                            popup.submenu = Some(index);
                        }
                    });
                menu.item(row)
            }
            _ => menu.separator(),
        };
    }
    mount(window, theme, menu)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActiveView, demo_state};
    use rune::{App, AppSpec, Env, Key, KeyEvent, Runtime};

    fn settle(rt: &mut Runtime<DesktopState>) {
        rt.frame(0.0);
        rt.frame(0.25);
    }

    fn press(rt: &mut Runtime<DesktopState>, key: &str, right: bool) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("missing {key}"));
        if right {
            rt.secondary_down(x, y);
            rt.secondary_up(x, y);
        } else {
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
        }
        settle(rt);
    }

    fn grid() -> Runtime<DesktopState> {
        let size = (1100.0, 800.0);
        let spec = AppSpec {
            on_key: Some(crate::on_key),
            ..AppSpec::new(
                "File actions",
                size,
                || demo_state(true, ActiveView::AllItems),
                crate::view,
            )
        };
        let mut rt = App::new(spec)
            .on_popup_menu(receive)
            .in_window_popup_menus(true)
            .headless_runtime(size, Env::new(true, 1.0));
        settle(&mut rt);
        rt
    }

    #[test]
    fn card_and_viewer_menus_take_input_and_escape_preserves_viewer() {
        let mut rt = grid();
        press(&mut rt, "item-card-0", true);
        let id = rt.state.selected_item.unwrap();
        for name in ["reveal", "open-with", "default-app", "trash"] {
            assert!(
                rt.find(&format!("file-popup-item-{name}")).is_some(),
                "{name}"
            );
        }
        press(&mut rt, "file-popup-item-open", false);
        assert!(rt.state.popup.is_none() && rt.state.viewer_open);
        press(&mut rt, "viewer-media", true);
        assert!(rt.find("file-popup-item-open").is_none());
        assert!(rt.find("file-popup-item-reveal").is_some());
        rt.key(KeyEvent::from(Key::Escape));
        settle(&mut rt);
        assert!(rt.state.popup.is_none() && rt.state.viewer_open);
        let old = rt.state.store.get_by_id(id).unwrap().favourite;
        press(&mut rt, "viewer-media", true);
        press(&mut rt, "file-popup-item-favourite", false);
        assert_eq!(rt.state.store.get_by_id(id).unwrap().favourite, !old);
        press(&mut rt, "viewer-media", true);
        press(&mut rt, "file-popup-sub-5", false);
        press(&mut rt, "file-popup-item-rate-4", false);
        assert_eq!(rt.state.store.get_by_id(id).unwrap().rating, 4);
        press(&mut rt, "viewer-media", true);
        press(&mut rt, "file-popup-item-trash", false);
        assert!(!rt.state.store.contains(id));
        assert!(rt.state.viewer_open && rt.state.popup.is_none());
        assert!(rt.state.undo_last_edit());
        assert!(rt.state.store.contains(id));
    }

    #[test]
    fn viewer_trash_and_undo_round_trip_through_the_database() {
        let mut rt = grid();
        let (lib, dir) = crate::library::tests::seeded_library("popup-trash-undo");
        let lib = std::sync::Arc::new(lib);
        rt.state = DesktopState {
            live_library: Some(lib.clone()),
            active_view: ActiveView::AllItems,
            ..DesktopState::default()
        };
        rt.state.refresh_live_query();
        rt.invalidate();
        settle(&mut rt);
        press(&mut rt, "item-card-0", true);
        let id = rt.state.selected_item.unwrap();
        let next = rt.state.store.id_at(1).unwrap();
        press(&mut rt, "file-popup-item-open", false);
        press(&mut rt, "viewer-media", true);
        press(&mut rt, "file-popup-item-trash", false);
        assert_eq!(lib.trashed_ids(), vec![id]);
        assert_eq!(rt.state.selected_item, Some(next));
        assert!(rt.state.store.get_by_id(next).is_some());
        assert!(rt.state.undo_last_edit());
        assert!(lib.trashed_ids().is_empty());
        assert!(rt.state.store.contains(id));
        drop(rt);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn menu_stays_inside_the_viewport_and_does_not_act_after_a_library_switch() {
        let mut rt = grid();
        press(&mut rt, "item-card-0", true);
        let id = rt.state.selected_item.unwrap();
        rt.set_viewport((640.0, 360.0), 1.0);
        settle(&mut rt);
        let [x, y, w, h] = rt.presented("file-popup-menu").expect("clamped popup").0;
        assert!(
            x >= 0.0 && y >= 0.0 && x + w <= 641.0 && y + h <= 361.0,
            "{x} {y} {w} {h}"
        );
        rt.set_viewport((1100.0, 800.0), 1.0);
        settle(&mut rt);
        rt.state.live_library = Some(crate::state::test_adopted_eagle_library("popup-switch"));
        press(&mut rt, "file-popup-item-trash", false);
        assert!(rt.state.store.contains(id));
    }

    #[test]
    fn detached_window_routes_submenus_to_the_clicked_file() {
        if rune::popup_menu_supported() {
            return;
        }
        let mut state = demo_state(true, ActiveView::AllItems);
        state.viewer_detached = true;
        let id = state.selected_item.unwrap();
        let mut rt = Runtime::new(
            state,
            crate::viewer::detached_viewer_view,
            (1120.0, 780.0),
            Env::new(true, 1.0),
        );
        rt.set_window_key(Some(DETACHED));
        settle(&mut rt);
        press(&mut rt, "viewer-media", true);
        assert!(rt.state.detached_popup.is_some());
        assert!(rt.state.popup.is_none());
        for name in ["reveal", "open-with", "default-app", "trash"] {
            assert!(
                rt.find(&format!("viewer-popup-item-{name}")).is_some(),
                "{name}"
            );
        }
        press(&mut rt, "viewer-popup-sub-5", false);
        press(&mut rt, "viewer-popup-item-rate-2", false);
        assert_eq!(rt.state.store.get_by_id(id).unwrap().rating, 2);
        assert!(rt.state.detached_popup.is_none());
        press(&mut rt, "viewer-media", true);
        rt.key(KeyEvent::from(Key::Escape));
        settle(&mut rt);
        assert!(rt.state.detached_popup.is_none() && rt.state.viewer_detached);
    }
}
