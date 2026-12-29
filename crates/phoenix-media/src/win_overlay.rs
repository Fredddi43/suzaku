//! Native Windows layered-window opacity and mouse click-through helper.
//!
//! Uses `WS_EX_LAYERED`, `SetLayeredWindowAttributes(LWA_ALPHA)`, and `WS_EX_TRANSPARENT` on the
//! main window's `HWND`. No-op on non-Windows targets.

/// Converts a normalized opacity (`0.2..=1.0`, non-finite falls back to `1.0`) to a Win32
/// `SetLayeredWindowAttributes` alpha byte (`51..=255`).
pub fn opacity_to_alpha_byte(opacity: f32) -> u8 {
    let clamped = if opacity.is_finite() {
        opacity.clamp(0.2, 1.0)
    } else {
        1.0
    };
    (clamped * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod imp {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, IsWindow, LWA_ALPHA, SetLayeredWindowAttributes,
        SetWindowLongPtrW, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };

    pub fn apply_window_overlay(
        raw_hwnd: isize,
        opacity: f32,
        click_through: bool,
    ) -> Result<(), String> {
        let hwnd = raw_hwnd as HWND;
        // SAFETY: `IsWindow` validates that `hwnd` refers to a live window handle.
        if raw_hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
            return Err("window handle is no longer valid".to_string());
        }
        let alpha = super::opacity_to_alpha_byte(opacity);
        let needs_layered = alpha < 255 || click_through;

        // SAFETY: `hwnd` is a validated live window belonging to this process, called on the UI thread.
        unsafe {
            let current_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if needs_layered {
                let mut next_ex = current_ex | WS_EX_LAYERED;
                if click_through {
                    next_ex |= WS_EX_TRANSPARENT;
                } else {
                    next_ex &= !WS_EX_TRANSPARENT;
                }
                if next_ex != current_ex {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
                }
                if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
                    return Err("SetLayeredWindowAttributes failed".to_string());
                }
            } else if (current_ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)) != 0 {
                if (current_ex & WS_EX_LAYERED) != 0 {
                    let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                }
                let next_ex = current_ex & !(WS_EX_LAYERED | WS_EX_TRANSPARENT);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
            }
        }
        Ok(())
    }
}

/// Applies whole-window opacity (`0.2..=1.0`) and mouse click-through (`WS_EX_TRANSPARENT`) to
/// `hwnd` on Windows. No-op returning `Ok(())` off Windows.
pub fn apply_window_overlay(hwnd: isize, opacity: f32, click_through: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        imp::apply_window_overlay(hwnd, opacity, click_through)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, opacity, click_through);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opacity_maps_to_expected_win32_alpha_bytes() {
        assert_eq!(opacity_to_alpha_byte(1.0), 255);
        assert_eq!(opacity_to_alpha_byte(1.5), 255);
        assert_eq!(opacity_to_alpha_byte(f32::NAN), 255);
        assert_eq!(opacity_to_alpha_byte(0.2), 51);
        assert_eq!(opacity_to_alpha_byte(0.0), 51);
        assert_eq!(opacity_to_alpha_byte(0.5), 128);
    }
}
