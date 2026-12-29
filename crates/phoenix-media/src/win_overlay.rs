//! Native Windows layered-window opacity and mouse click-through helper.
//!
//! Uses `WS_EX_LAYERED`, `SetLayeredWindowAttributes(LWA_ALPHA)`, and `WS_EX_TRANSPARENT` on the
//! main window's `HWND`. No-op on non-Windows targets.

/// `WS_EX_TRANSPARENT` bit value (matches `windows_sys::Win32::UI::WindowsAndMessaging`).
#[cfg(any(target_os = "windows", test))]
const EX_TRANSPARENT: u32 = 0x0000_0020;
/// `WS_EX_LAYERED` bit value (matches `windows_sys::Win32::UI::WindowsAndMessaging`).
#[cfg(any(target_os = "windows", test))]
const EX_LAYERED: u32 = 0x0008_0000;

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

/// Computes the target `GWL_EXSTYLE` bits and whether `WS_EX_LAYERED` is needed for `(alpha, click_through)`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn compute_target_ex_style(
    current_ex: u32,
    alpha: u8,
    click_through: bool,
) -> (u32, bool) {
    let needs_layered = alpha < 255 || click_through;
    if needs_layered {
        let mut next = current_ex | EX_LAYERED;
        if click_through {
            next |= EX_TRANSPARENT;
        } else {
            next &= !EX_TRANSPARENT;
        }
        (next, true)
    } else {
        (current_ex & !(EX_LAYERED | EX_TRANSPARENT), false)
    }
}

/// Returns `true` when the live window's `GWL_EXSTYLE` or `LWA_ALPHA` byte has drifted from the
/// desired `(alpha, click_through)` (for example after winit's `apply_diff` rewrote extended
/// styles on Always on Top, fullscreen, or maximize/restore transitions).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn needs_reconcile(
    current_ex: u32,
    current_alpha: Option<u8>,
    target_alpha: u8,
    click_through: bool,
) -> bool {
    let (expected_ex, needs_layered) =
        compute_target_ex_style(current_ex, target_alpha, click_through);
    if current_ex != expected_ex {
        return true;
    }
    if needs_layered {
        return current_alpha != Some(target_alpha);
    }
    false
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod imp {
    use windows_sys::Win32::Foundation::{GetLastError, HWND, SetLastError};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowThreadProcessId,
        IsWindow, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongPtrW, WS_EX_LAYERED,
        WS_EX_TRANSPARENT,
    };

    const _: () = {
        assert!(super::EX_LAYERED == WS_EX_LAYERED);
        assert!(super::EX_TRANSPARENT == WS_EX_TRANSPARENT);
    };

    fn validate_owned_hwnd(raw_hwnd: isize) -> Option<HWND> {
        if raw_hwnd == 0 {
            return None;
        }
        let hwnd = raw_hwnd as HWND;
        // SAFETY: `IsWindow` and `GetWindowThreadProcessId` only inspect the handle value.
        unsafe {
            if IsWindow(hwnd) == 0 {
                return None;
            }
            let mut pid: u32 = 0;
            let tid = GetWindowThreadProcessId(hwnd, &mut pid);
            if tid == 0 || pid != GetCurrentProcessId() {
                return None;
            }
        }
        Some(hwnd)
    }

    fn get_window_ex_style(hwnd: HWND) -> Result<u32, String> {
        // SAFETY: `hwnd` was validated as a live window belonging to this process; clearing
        // `SetLastError(0)` before `GetWindowLongPtrW` distinguishes a real `0` style from error.
        unsafe {
            SetLastError(0);
            let raw = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if raw == 0 {
                let err = GetLastError();
                if err != 0 {
                    return Err(format!(
                        "GetWindowLongPtrW(GWL_EXSTYLE) failed with Win32 error {err}"
                    ));
                }
            }
            Ok(raw as u32)
        }
    }

    pub fn apply_window_overlay(
        raw_hwnd: isize,
        opacity: f32,
        click_through: bool,
    ) -> Result<(), String> {
        let Some(hwnd) = validate_owned_hwnd(raw_hwnd) else {
            return Err("window handle is no longer valid".to_string());
        };
        let alpha = super::opacity_to_alpha_byte(opacity);
        let current_ex = get_window_ex_style(hwnd)?;

        // SAFETY: `hwnd` is a validated live window belonging to this process, called on the UI thread.
        unsafe {
            let (next_ex, needs_layered) =
                super::compute_target_ex_style(current_ex, alpha, click_through);
            if needs_layered {
                if next_ex != current_ex {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
                }
                if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) == 0 {
                    // Roll back the style mutation so `WS_EX_TRANSPARENT` is never leaked on error.
                    if next_ex != current_ex {
                        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, current_ex as isize);
                    }
                    return Err("SetLayeredWindowAttributes failed".to_string());
                }
            } else if (current_ex & (WS_EX_LAYERED | WS_EX_TRANSPARENT)) != 0 {
                if (current_ex & WS_EX_LAYERED) != 0 {
                    let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                }
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
            }
        }
        Ok(())
    }

    pub fn reconcile_window_overlay(
        raw_hwnd: isize,
        opacity: f32,
        click_through: bool,
    ) -> Result<bool, String> {
        let Some(hwnd) = validate_owned_hwnd(raw_hwnd) else {
            return Ok(false);
        };
        let target_alpha = super::opacity_to_alpha_byte(opacity);
        let current_ex = get_window_ex_style(hwnd)?;
        // SAFETY: `hwnd` is a validated live window belonging to this process.
        let current_alpha = unsafe {
            if (current_ex & WS_EX_LAYERED) != 0 {
                let mut byte: u8 = 0;
                let mut flags: u32 = 0;
                if GetLayeredWindowAttributes(hwnd, std::ptr::null_mut(), &mut byte, &mut flags)
                    != 0
                    && (flags & LWA_ALPHA) != 0
                {
                    Some(byte)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if !super::needs_reconcile(current_ex, current_alpha, target_alpha, click_through) {
            return Ok(false);
        }
        apply_window_overlay(raw_hwnd, opacity, click_through)?;
        Ok(true)
    }
}

/// Applies whole-window opacity (`0.2..=1.0`) and mouse click-through (`WS_EX_TRANSPARENT`) to
/// `hwnd` on Windows. Rolls back `GWL_EXSTYLE` if `SetLayeredWindowAttributes` fails. No-op
/// returning `Ok(())` off Windows.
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

/// Idempotently reconciles `hwnd`'s `WS_EX_LAYERED`, `WS_EX_TRANSPARENT`, and `LWA_ALPHA` against
/// `(opacity, click_through)` after winit `apply_diff` style rewrites. Returns `Ok(true)` if the
/// styles had drifted and were re-applied. No-op returning `Ok(false)` off Windows.
pub fn reconcile_window_overlay(
    hwnd: isize,
    opacity: f32,
    click_through: bool,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        imp::reconcile_window_overlay(hwnd, opacity, click_through)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hwnd, opacity, click_through);
        Ok(false)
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

    #[test]
    fn style_computation_and_reconcile_detect_winit_drift() {
        let base: u32 = 0x0000_0100; // arbitrary unrelated ex-style bit
        let (layered_only, layered) = compute_target_ex_style(base, 128, false);
        assert!(layered);
        assert_eq!(layered_only, base | EX_LAYERED);

        let (layered_ct, layered) = compute_target_ex_style(base, 255, true);
        assert!(layered);
        assert_eq!(layered_ct, base | EX_LAYERED | EX_TRANSPARENT);

        let (cleared, layered) = compute_target_ex_style(layered_ct, 255, false);
        assert!(!layered);
        assert_eq!(cleared, base);

        // Idempotent when already matching.
        assert!(!needs_reconcile(base, None, 255, false));
        assert!(!needs_reconcile(layered_only, Some(128), 128, false));
        assert!(!needs_reconcile(layered_ct, Some(255), 255, true));

        // Drift after winit strips WS_EX_LAYERED or WS_EX_TRANSPARENT, or alpha differs.
        assert!(needs_reconcile(base, None, 128, false));
        assert!(needs_reconcile(base, None, 255, true));
        assert!(needs_reconcile(layered_only, Some(255), 128, false));
        assert!(needs_reconcile(layered_only, None, 128, false));
        assert!(needs_reconcile(layered_ct, Some(255), 255, false));
    }
}
