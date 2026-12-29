//! Always on Top, persisted window opacity, and transient click-through overlay for the main window.
//!
//! Rune hands the main window's [`rune::WindowHandle`] to `App::on_window` every time the native
//! window is created (at launch, and again after a hidden-to-tray window is recreated). The
//! handle is kept here so toolbar, View menu, shortcut, and tray handlers can update window
//! stacking, whole-window opacity (`0.2..=1.0`), and pointer pass-through.
//!
//! Platform notes:
//! - Windows: `WS_EX_LAYERED` + `SetLayeredWindowAttributes(LWA_ALPHA)` + `WS_EX_TRANSPARENT`.
//! - macOS: `NSWindow.alphaValue` + `NSWindow.ignoresMouseEvents`.
//! - Linux X11: `_NET_WM_WINDOW_OPACITY` (`CARDINAL`) + X11 SHAPE input region via `x11rb`.
//! - Linux Wayland: compositors ignore client-requested window opacity and always-on-top; overlay
//!   calls report unsupported cleanly without trapping pointer input.
//!
//! Click-through is intentionally never persisted and resets to `false` whenever the native
//! window is recreated or enters fullscreen.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Minimum allowed main-window opacity (20% so the window stays visible).
pub const MIN_OPACITY: f32 = 0.2;
/// Maximum allowed main-window opacity (100% fully opaque).
pub const MAX_OPACITY: f32 = 1.0;
/// Default main-window opacity.
pub const DEFAULT_OPACITY: f32 = 1.0;
/// Keyboard and View menu step size (10%).
pub const OPACITY_STEP: f32 = 0.1;

/// What the user chose for Always on Top (the saved preference), readable from `on_window`.
static DESIRED: AtomicBool = AtomicBool::new(false);
/// Persisted desired opacity (`0.2..=1.0`) stored as `f32::to_bits()`.
static DESIRED_OPACITY_BITS: AtomicU32 = AtomicU32::new(DEFAULT_OPACITY.to_bits());
/// Non-persisted runtime click-through overlay state.
static CLICK_THROUGH: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The main window's handle, set on the UI thread by [`on_window`].
    static HANDLE: RefCell<Option<rune::WindowHandle>> = const { RefCell::new(None) };
    /// Optional test override to simulate native backend outcomes (e.g. Wayland unsupported).
    #[cfg(test)]
    static TEST_APPLY_OVERRIDE: RefCell<Option<OverlayApplyResult>> = const { RefCell::new(None) };
}

/// Outcome of applying native window opacity or click-through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayApplyResult {
    /// Applied to the live native window.
    Applied,
    /// No native window exists yet (headless, minimized-to-tray, or unit test); stored for later.
    PendingWindow,
    /// The active windowing system does not support this overlay control (e.g. Wayland).
    Unsupported(&'static str),
    /// The native windowing API returned an error.
    Failed(String),
}

impl OverlayApplyResult {
    /// Whether the requested state took effect (immediately or queued for window creation).
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Applied | Self::PendingWindow)
    }
}

/// Clamps a requested window opacity to [`MIN_OPACITY`]..=[`MAX_OPACITY`]. Non-finite values
/// fall back to [`DEFAULT_OPACITY`].
pub fn clamp_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(MIN_OPACITY, MAX_OPACITY)
    } else {
        DEFAULT_OPACITY
    }
}

/// Converts a normalized opacity (`0.2..=1.0`) to an X11 `_NET_WM_WINDOW_OPACITY` `CARDINAL`.
#[cfg(any(target_os = "linux", test))]
pub fn opacity_to_x11_cardinal(opacity: f32) -> u32 {
    let clamped = clamp_opacity(opacity);
    (f64::from(clamped) * f64::from(u32::MAX))
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Current desired main-window opacity (`0.2..=1.0`).
pub fn desired_opacity() -> f32 {
    clamp_opacity(f32::from_bits(DESIRED_OPACITY_BITS.load(Ordering::SeqCst)))
}

/// Whether runtime mouse click-through is currently active.
pub fn is_click_through() -> bool {
    CLICK_THROUGH.load(Ordering::SeqCst)
}

/// Seeds the wanted state from the saved preferences before the window exists.
/// Click-through is never restored across restarts and always starts `false`.
pub fn init(always_on_top: bool, window_opacity: f32) {
    DESIRED.store(always_on_top, Ordering::SeqCst);
    DESIRED_OPACITY_BITS.store(clamp_opacity(window_opacity).to_bits(), Ordering::SeqCst);
    CLICK_THROUGH.store(false, Ordering::SeqCst);
}

/// `App::on_window`: remember the new native window, re-apply always-on-top and saved opacity,
/// and reset transient click-through to `false` so a recreated window never traps pointer input.
pub fn on_window(handle: &rune::WindowHandle) {
    HANDLE.with(|slot| *slot.borrow_mut() = Some(handle.clone()));
    CLICK_THROUGH.store(false, Ordering::SeqCst);
    if DESIRED.load(Ordering::SeqCst) {
        handle.set_always_on_top(true);
    }
    let opacity = desired_opacity();
    if opacity < MAX_OPACITY - f32::EPSILON {
        let _ = apply_native_overlay(handle, opacity, false);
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
/// caller off `Tx::set_full_screen`). Entering clears click-through so fullscreen never drops
/// pointer input, and makes the window topmost over the monitor so a topmost third-party taskbar
/// or dock cannot stay on top of it; leaving gives that back unless Always on Top is wanted and
/// cancels the delayed steps of an enter that is still running.
pub fn set_full_screen(tx: &mut rune::Tx, on: bool) {
    if on {
        let was_click_through = CLICK_THROUGH.swap(false, Ordering::SeqCst);
        if was_click_through {
            HANDLE.with(|slot| {
                if let Some(handle) = slot.borrow().as_ref() {
                    let _ = apply_native_overlay(handle, desired_opacity(), false);
                }
            });
        }
    }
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

/// Sets the wanted Always on Top state and applies it to the live window, if there is one.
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

/// Updates the desired main-window opacity (`0.2..=1.0`) and applies it to the live window.
pub fn apply_opacity(opacity: f32) -> OverlayApplyResult {
    let clamped = clamp_opacity(opacity);
    #[cfg(test)]
    if let Some(result) = TEST_APPLY_OVERRIDE.with(|slot| slot.borrow().clone()) {
        if result.is_accepted() {
            DESIRED_OPACITY_BITS.store(clamped.to_bits(), Ordering::SeqCst);
        }
        return result;
    }

    let click_through = is_click_through();
    let result = HANDLE.with(|slot| match slot.borrow().as_ref() {
        Some(handle) => apply_native_overlay(handle, clamped, click_through),
        None => OverlayApplyResult::PendingWindow,
    });
    if result.is_accepted() {
        DESIRED_OPACITY_BITS.store(clamped.to_bits(), Ordering::SeqCst);
    }
    result
}

/// Enables or disables runtime mouse click-through on the main window.
/// Turning click-through off always clears the stored flag even if the window is closed or
/// the platform reports unsupported. Turning it on only sets the flag when accepted.
pub fn apply_click_through(on: bool) -> OverlayApplyResult {
    #[cfg(test)]
    if let Some(result) = TEST_APPLY_OVERRIDE.with(|slot| slot.borrow().clone()) {
        if !on {
            CLICK_THROUGH.store(false, Ordering::SeqCst);
        } else if result.is_accepted() {
            CLICK_THROUGH.store(true, Ordering::SeqCst);
        }
        return result;
    }

    if !on {
        CLICK_THROUGH.store(false, Ordering::SeqCst);
        return HANDLE.with(|slot| match slot.borrow().as_ref() {
            Some(handle) => apply_native_overlay(handle, desired_opacity(), false),
            None => OverlayApplyResult::PendingWindow,
        });
    }

    let opacity = desired_opacity();
    let result = HANDLE.with(|slot| match slot.borrow().as_ref() {
        Some(handle) => apply_native_overlay(handle, opacity, true),
        None => OverlayApplyResult::PendingWindow,
    });
    if result.is_accepted() {
        CLICK_THROUGH.store(true, Ordering::SeqCst);
    } else {
        CLICK_THROUGH.store(false, Ordering::SeqCst);
    }
    result
}

/// Test hook: overrides the native overlay result on the current thread.
#[cfg(test)]
pub fn set_apply_override_for_test(result: Option<OverlayApplyResult>) {
    TEST_APPLY_OVERRIDE.with(|slot| *slot.borrow_mut() = result);
}

#[cfg(target_os = "windows")]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use rune::raw_window_handle::RawWindowHandle;
    match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::Win32(win32) => {
            match phoenix_media::win_overlay::apply_window_overlay(
                win32.hwnd.get(),
                opacity,
                click_through,
            ) {
                Ok(()) => OverlayApplyResult::Applied,
                Err(err) => OverlayApplyResult::Failed(err),
            }
        }
        _ => OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay require a Win32 window",
        ),
    }) {
        Ok(res) => res,
        Err(_) => OverlayApplyResult::PendingWindow,
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use objc2_app_kit::NSView;
    use rune::raw_window_handle::RawWindowHandle;

    match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::AppKit(appkit) => {
            let ns_view = appkit.ns_view.as_ptr().cast::<NSView>();
            // SAFETY: Rune invokes `on_window` and UI handlers on the main thread, and
            // `with_raw_handle` guarantees the underlying `NSView` is alive for this closure.
            let Some(ns_window) = (unsafe { &*ns_view }).window() else {
                return OverlayApplyResult::Failed(
                    "main window is not attached to an NSWindow".to_string(),
                );
            };
            ns_window.setAlphaValue(f64::from(opacity));
            ns_window.setIgnoresMouseEvents(click_through);
            OverlayApplyResult::Applied
        }
        _ => OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay require an AppKit window",
        ),
    }) {
        Ok(res) => res,
        Err(_) => OverlayApplyResult::PendingWindow,
    }
}

#[cfg(target_os = "linux")]
fn apply_native_overlay(
    handle: &rune::WindowHandle,
    opacity: f32,
    click_through: bool,
) -> OverlayApplyResult {
    use rune::raw_window_handle::RawWindowHandle;

    match handle.with_raw_handle(|raw| match raw.as_raw() {
        RawWindowHandle::Wayland(_) => OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay are not supported on Wayland",
        ),
        RawWindowHandle::Xlib(xlib) => {
            apply_x11_overlay(xlib.window as u32, opacity, click_through)
        }
        RawWindowHandle::Xcb(xcb) => apply_x11_overlay(xcb.window.get(), opacity, click_through),
        _ => OverlayApplyResult::Unsupported(
            "Window opacity and click-through overlay are only supported on X11 on Linux",
        ),
    }) {
        Ok(res) => res,
        Err(_) => OverlayApplyResult::PendingWindow,
    }
}

#[cfg(target_os = "linux")]
fn apply_x11_overlay(window: u32, opacity: f32, click_through: bool) -> OverlayApplyResult {
    use x11rb::connection::Connection;
    use x11rb::protocol::shape;
    use x11rb::protocol::xproto::{AtomEnum, ClipOrdering, ConnectionExt, PropMode};
    use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

    let Ok((conn, _screen_num)) = x11rb::connect(None) else {
        return OverlayApplyResult::Failed("could not connect to X11 display".to_string());
    };

    let opacity_atom = match conn
        .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.reply())
    {
        Ok(reply) => reply.atom,
        Err(err) => {
            return OverlayApplyResult::Failed(format!(
                "failed to intern _NET_WM_WINDOW_OPACITY: {err}"
            ));
        }
    };

    let prop_res = if opacity >= MAX_OPACITY - f32::EPSILON {
        conn.delete_property(window, opacity_atom)
    } else {
        let cardinal = opacity_to_x11_cardinal(opacity);
        conn.change_property32(
            PropMode::REPLACE,
            window,
            opacity_atom,
            AtomEnum::CARDINAL,
            &[cardinal],
        )
    };
    if let Err(err) = prop_res {
        return OverlayApplyResult::Failed(format!("failed to update X11 window opacity: {err}"));
    }

    let shape_available = shape::query_version(&conn)
        .map_err(x11rb::errors::ReplyError::from)
        .and_then(|cookie| cookie.reply())
        .is_ok();
    if click_through {
        if !shape_available {
            let _ = conn.flush();
            return OverlayApplyResult::Unsupported(
                "Click-through overlay requires the X11 SHAPE extension",
            );
        }
        if let Err(err) = shape::rectangles(
            &conn,
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        ) {
            return OverlayApplyResult::Failed(format!(
                "failed to set empty X11 input shape: {err}"
            ));
        }
    } else if shape_available
        && let Err(err) = shape::mask(
            &conn,
            shape::SO::SET,
            shape::SK::INPUT,
            window,
            0,
            0,
            x11rb::NONE,
        )
    {
        return OverlayApplyResult::Failed(format!("failed to restore X11 input shape: {err}"));
    }

    if let Err(err) = conn.flush() {
        return OverlayApplyResult::Failed(format!("failed to flush X11 overlay update: {err}"));
    }
    OverlayApplyResult::Applied
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn apply_native_overlay(
    _handle: &rune::WindowHandle,
    _opacity: f32,
    _click_through: bool,
) -> OverlayApplyResult {
    OverlayApplyResult::Unsupported(
        "Window opacity and click-through overlay are not supported on this platform",
    )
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
        init(false, DEFAULT_OPACITY);
        assert!(!DESIRED.load(Ordering::SeqCst));
        apply(true);
        assert!(DESIRED.load(Ordering::SeqCst));
        apply(false);
        assert!(!DESIRED.load(Ordering::SeqCst));
    }

    #[test]
    fn opacity_clamps_to_safe_bounds_and_converts_for_x11() {
        assert!((clamp_opacity(0.0) - MIN_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(-5.0) - MIN_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(0.65) - 0.65).abs() < f32::EPSILON);
        assert!((clamp_opacity(1.5) - MAX_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(f32::NAN) - DEFAULT_OPACITY).abs() < f32::EPSILON);
        assert!((clamp_opacity(f32::INFINITY) - DEFAULT_OPACITY).abs() < f32::EPSILON);

        assert_eq!(opacity_to_x11_cardinal(1.0), u32::MAX);
        assert_eq!(
            opacity_to_x11_cardinal(0.5),
            (f64::from(u32::MAX) * 0.5).round() as u32
        );
        assert_eq!(
            opacity_to_x11_cardinal(0.0),
            (f64::from(u32::MAX) * f64::from(MIN_OPACITY)).round() as u32
        );
    }

    #[test]
    fn init_and_apply_track_opacity_and_reset_click_through_safely() {
        set_apply_override_for_test(None);
        init(true, 0.05);
        assert!((desired_opacity() - MIN_OPACITY).abs() < f32::EPSILON);
        assert!(!is_click_through(), "init never restores click-through");

        assert_eq!(apply_opacity(0.75), OverlayApplyResult::PendingWindow);
        assert!((desired_opacity() - 0.75).abs() < f32::EPSILON);

        assert_eq!(apply_click_through(true), OverlayApplyResult::PendingWindow);
        assert!(is_click_through());

        // Unsupported platform never leaves click-through enabled.
        set_apply_override_for_test(Some(OverlayApplyResult::Unsupported("Wayland")));
        assert_eq!(
            apply_click_through(false),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(!is_click_through());
        assert_eq!(
            apply_click_through(true),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(
            !is_click_through(),
            "unsupported platform must not enable click-through"
        );
        assert_eq!(
            apply_opacity(0.5),
            OverlayApplyResult::Unsupported("Wayland")
        );
        assert!(
            (desired_opacity() - 0.75).abs() < f32::EPSILON,
            "unsupported platform leaves desired opacity unchanged"
        );
        set_apply_override_for_test(None);

        // Entering fullscreen clears click-through automatically.
        assert_eq!(apply_click_through(true), OverlayApplyResult::PendingWindow);
        assert!(is_click_through());
        let mut rt = rune::Runtime::new(
            (),
            |_: &(), _: &mut rune::Cx<()>| rune::el().key("fs-test"),
            (100.0, 100.0),
            rune::Env::new(true, 1.0),
        );
        rt.update(|_, tx| set_full_screen(tx, true));
        assert!(
            !is_click_through(),
            "entering fullscreen resets click-through"
        );
    }
}
