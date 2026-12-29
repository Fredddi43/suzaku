//! Native macOS `NSWindow` opacity and mouse click-through helper.
//!
//! Applies `NSWindow::setAlphaValue` and `NSWindow::setIgnoresMouseEvents` via an `NSView`
//! handle obtained from `raw-window-handle` on the main thread. No-op on non-macOS targets.

/// Applies normalized opacity (`0.2..=1.0`, non-finite falls back to `1.0`) and mouse
/// click-through to the `NSWindow` owning the `NSView` at `ns_view_addr`.
///
/// The caller must invoke this on the macOS main thread while `ns_view_addr` points to a live
/// `NSView` (as guaranteed inside `rune::WindowHandle::with_raw_handle`). Calls off the main
/// thread or with a null/misaligned handle return `Err` without touching AppKit.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn apply_ns_view_overlay(
    ns_view_addr: usize,
    opacity: f32,
    click_through: bool,
) -> Result<(), String> {
    use objc2_app_kit::NSView;

    // AppKit requires main-thread execution; `pthread_main_np` is the same macOS check used by
    // `objc2::MainThreadMarker::new()`.
    unsafe extern "C" {
        fn pthread_main_np() -> std::ffi::c_int;
    }
    // SAFETY: `pthread_main_np` is provided by libSystem and safe to call from any thread.
    if unsafe { pthread_main_np() } != 1 {
        return Err("apply_ns_view_overlay must be called on the macOS main thread".to_string());
    }

    if ns_view_addr == 0 {
        return Err("missing NSView handle".to_string());
    }
    let ns_view = ns_view_addr as *const NSView;
    if !ns_view.is_aligned() {
        return Err("misaligned NSView handle".to_string());
    }
    let clamped = if opacity.is_finite() {
        opacity.clamp(0.2, 1.0)
    } else {
        1.0
    };
    // SAFETY: Verified non-null on the macOS main thread; caller invokes this inside
    // `WindowHandle::with_raw_handle` while the underlying AppKit `NSView` is alive.
    let Some(ns_window) = (unsafe { &*ns_view }).window() else {
        return Err("main window is not attached to an NSWindow".to_string());
    };
    ns_window.setAlphaValue(f64::from(clamped));
    ns_window.setIgnoresMouseEvents(click_through);
    Ok(())
}

/// No-op stub on non-macOS targets.
#[cfg(not(target_os = "macos"))]
pub fn apply_ns_view_overlay(
    _ns_view_addr: usize,
    _opacity: f32,
    _click_through: bool,
) -> Result<(), String> {
    Ok(())
}
