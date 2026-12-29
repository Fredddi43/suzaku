//! Native macOS `NSWindow` opacity and mouse click-through helper.
//!
//! Applies `NSWindow::setAlphaValue` and `NSWindow::setIgnoresMouseEvents` via an `NSView`
//! handle obtained from `raw-window-handle` on the main thread. No-op on non-macOS targets.

/// Applies normalized opacity (`0.2..=1.0`, non-finite falls back to `1.0`) and mouse
/// click-through to the `NSWindow` owning the `NSView` at `ns_view_addr`.
///
/// The caller must invoke this on the macOS main thread while `ns_view_addr` points to a live
/// `NSView` (as guaranteed inside `rune::WindowHandle::with_raw_handle`).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn apply_ns_view_overlay(
    ns_view_addr: usize,
    opacity: f32,
    click_through: bool,
) -> Result<(), String> {
    use objc2_app_kit::NSView;

    if ns_view_addr == 0 {
        return Err("missing NSView handle".to_string());
    }
    let clamped = if opacity.is_finite() {
        opacity.clamp(0.2, 1.0)
    } else {
        1.0
    };
    let ns_view = ns_view_addr as *const NSView;
    // SAFETY: Caller invokes this inside `WindowHandle::with_raw_handle` on the main thread
    // while the underlying AppKit `NSView` is alive.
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
