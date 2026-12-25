//! Always on Top for the main window.
//!
//! Rune hands the main window's [`rune::WindowHandle`] to `App::on_window` every time the native
//! window is created (at launch, and again after a hidden-to-tray window is recreated). The
//! handle is kept here so the title-bar pin can flip the window level from a UI handler, and the
//! saved choice is re-applied on every creation, including the late creation of a window that
//! starts minimized to the tray.
//!
//! Platform notes: Windows, macOS and X11 honour the window level. Wayland compositors ignore
//! it (winit has no always-on-top there), so on Wayland the pin records the choice but the
//! compositor decides stacking.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the user chose (the saved preference), readable from the window-creation callback.
static DESIRED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The main window's handle, set on the UI thread by [`on_window`].
    static HANDLE: RefCell<Option<rune::WindowHandle>> = const { RefCell::new(None) };
}

/// Seeds the wanted state from the saved preferences before the window exists.
pub fn init(always_on_top: bool) {
    DESIRED.store(always_on_top, Ordering::SeqCst);
}

/// `App::on_window`: remember the new native window and apply the wanted level to it.
pub fn on_window(handle: &rune::WindowHandle) {
    HANDLE.with(|slot| *slot.borrow_mut() = Some(handle.clone()));
    if DESIRED.load(Ordering::SeqCst) {
        handle.set_always_on_top(true);
    }
}

/// Return to the main window from a detached viewer, even when hidden to the tray.
pub fn focus_library() {
    HANDLE.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            handle.show();
            handle.focus();
        }
    });
}

/// The raw `HWND` of the main window (`0` off Windows or before it exists).
fn main_hwnd() -> isize {
    use rune::raw_window_handle::RawWindowHandle;
    HANDLE.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|handle| {
                handle
                    .with_raw_handle(|raw| match raw.as_raw() {
                        RawWindowHandle::Win32(win32) => win32.hwnd.get(),
                        _ => 0,
                    })
                    .ok()
            })
            .unwrap_or(0)
    })
}

/// The one way the main window enters or leaves native fullscreen (a grep test keeps every other
/// caller off `Tx::set_full_screen`). Entering makes the window topmost over the monitor so a
/// topmost third-party taskbar or dock cannot stay on top of it; leaving gives that back unless
/// Always on Top is wanted and cancels the delayed steps of an enter that is still running.
/// Windows only; unverified on a device. No-op beyond `set_full_screen` elsewhere.
pub fn set_full_screen(tx: &mut rune::Tx, on: bool) {
    tx.set_full_screen(on);
    let keep = DESIRED.load(Ordering::SeqCst);
    if on {
        phoenix_media::win_fullscreen::schedule_enforce_fullscreen(main_hwnd(), keep);
    } else {
        phoenix_media::win_fullscreen::schedule_release_fullscreen(main_hwnd(), keep);
    }
}

/// Fullscreen of the detached viewer's own window: plain OS fullscreen, no stacking tweaks.
pub fn set_detached_full_screen(tx: &mut rune::Tx, on: bool) {
    tx.set_full_screen(on);
}

/// The main window was activated or deactivated (see `fullscreen_focus_changed`).
pub fn window_focus_changed(focused: bool) {
    phoenix_media::win_fullscreen::fullscreen_focus_changed(focused);
}

/// Sets the wanted state and applies it to the live window, if there is one.
pub fn apply(on: bool) {
    DESIRED.store(on, Ordering::SeqCst);
    // A window that is fullscreen right now must follow the change on its next Alt-Tab.
    phoenix_media::win_fullscreen::set_keep_topmost(on);
    HANDLE.with(|slot| {
        if let Some(handle) = slot.borrow().as_ref() {
            handle.set_always_on_top(on);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every main-window fullscreen change goes through [`set_full_screen`], so none can skip
    /// the topmost release; the detached viewer has its own wrapper.
    #[test]
    fn nothing_but_this_module_calls_set_full_screen_on_the_tx() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        sources(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        assert!(
            files
                .iter()
                .any(|p| p.components().any(|c| c.as_os_str() == "library")),
            "recurses"
        );
        for path in files {
            if path.file_name().and_then(|n| n.to_str()) == Some("window_pin.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (n, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") || code.starts_with("rt.") {
                    continue;
                }
                assert!(
                    !code.contains("tx.set_full_screen(")
                        && !code.contains("tx.toggle_full_screen("),
                    "{}:{} bypasses window_pin::set_full_screen",
                    path.display(),
                    n + 1
                );
            }
        }
    }

    #[test]
    fn the_wanted_state_follows_apply_even_without_a_window() {
        init(false);
        assert!(!DESIRED.load(Ordering::SeqCst));
        apply(true);
        assert!(DESIRED.load(Ordering::SeqCst));
        apply(false);
        assert!(!DESIRED.load(Ordering::SeqCst));
    }
}
