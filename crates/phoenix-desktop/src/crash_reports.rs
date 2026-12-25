//! Settings → General → Crash Reports: the switch for `phoenix-crash`, off by default.

use std::path::PathBuf;

use rune::{El, text};

use crate::settings::{card as settings_card, setting_row, toggle_switch};
use crate::state::DesktopState;
use crate::theme::{PhoenixTheme, TYPE_SUBHEAD};

/// Starts crash reporting for the desktop process; see [`phoenix_crash::install`].
pub fn install() {
    phoenix_crash::install(
        phoenix_crash::Component::Desktop,
        crate::library::LiveLibrary::user_dir(),
    );
}

/// Where the choice is saved, only in a build that can send reports: a switch that does nothing
/// would mislead.
#[cfg(not(test))]
fn user_dir() -> Option<PathBuf> {
    phoenix_crash::available()
        .then(crate::library::LiveLibrary::user_dir)
        .flatten()
}

#[cfg(test)]
thread_local! {
    static USER_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn user_dir() -> Option<PathBuf> {
    USER_DIR.with_borrow(Clone::clone)
}

/// Words the Settings filter finds the card by, while it is shown.
pub fn search_terms() -> &'static str {
    if user_dir().is_some() {
        " crash reports sentry privacy"
    } else {
        ""
    }
}

pub fn card(state: &DesktopState, theme: &PhoenixTheme) -> Option<El> {
    let on = phoenix_crash::consent(&user_dir()?);
    let title = state.tr("settings.crash_reports_send");
    Some(
        settings_card(theme)
            .key("settings-crash-reports")
            .child(
                text(state.tr("settings.crash_reports"))
                    .font(TYPE_SUBHEAD)
                    .color(theme.text_primary),
            )
            .child(setting_row(
                title,
                state.tr("settings.crash_reports_desc"),
                toggle_switch("set-crash-reports", title, on, theme, toggle),
                theme,
            )),
    )
}

fn toggle(state: &mut DesktopState) {
    let Some(dir) = user_dir() else {
        return;
    };
    // The switch always shows the saved choice, so after a failure it is still right.
    if phoenix_crash::set_consent(&dir, !phoenix_crash::consent(&dir)).is_err() {
        state.status_toast = Some(state.tr("settings.save_failed").to_string());
    }
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;
    use crate::settings::settings_tab_matches;
    use crate::state::{ActiveView, SettingsTab};

    struct ScopedUserDir;

    impl ScopedUserDir {
        fn set(dir: Option<PathBuf>) -> Self {
            USER_DIR.set(dir);
            Self
        }
    }

    impl Drop for ScopedUserDir {
        fn drop(&mut self) {
            USER_DIR.set(None);
        }
    }

    fn general_settings() -> Runtime<DesktopState> {
        let mut state = crate::demo_state(true, ActiveView::SetDetail);
        state.open_settings(SettingsTab::General);
        let mut rt = Runtime::new(state, crate::view, (1440.0, 900.0), Env::new(true, 2.0));
        rt.frame(0.0);
        rt.frame(0.5);
        rt.frame(0.5);
        rt
    }

    fn rect_of(rt: &Runtime<DesktopState>, key: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.rect)
            .unwrap_or_else(|| panic!("missing element {key}"))
    }

    /// Wheels the settings body until `key` sits fully inside the scroll viewport.
    fn reveal(rt: &mut Runtime<DesktopState>, key: &str) -> [f32; 4] {
        let [sx, sy, sw, sh] = rect_of(rt, "settings-scroll");
        for _ in 0..80 {
            let r = rect_of(rt, key);
            if r[1] >= sy && r[1] + r[3] <= sy + sh {
                return r;
            }
            let dy = if r[1] < sy { 60.0 } else { -60.0 };
            rt.wheel_event(rune::WheelEvent::new(0.0, dy).at(sx + sw * 0.5, sy + sh * 0.5));
            rt.frame(0.5);
        }
        panic!("{key} never scrolled into view");
    }

    fn click_switch(rt: &mut Runtime<DesktopState>) {
        let [x, y, w, h] = reveal(rt, "set-crash-reports");
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn crash_reports_are_off_until_the_switch_is_pressed() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ScopedUserDir::set(Some(dir.path().to_path_buf()));
        let mut rt = general_settings();
        assert!(!phoenix_crash::consent(dir.path()));
        click_switch(&mut rt);
        assert!(rt.state.settings_open);
        assert!(phoenix_crash::consent(dir.path()));
        assert!(rt.state.status_toast.is_none());
        click_switch(&mut rt);
        assert!(rt.state.settings_open);
        assert!(!phoenix_crash::consent(dir.path()));
        assert!(settings_tab_matches(SettingsTab::General, "crash reports"));
    }

    #[test]
    fn a_build_that_cannot_send_reports_shows_no_switch() {
        let _guard = ScopedUserDir::set(None);
        assert!(general_settings().find("set-crash-reports").is_none());
        assert!(!settings_tab_matches(SettingsTab::General, "crash reports"));
    }

    #[test]
    fn save_failure_shows_toast_and_keeps_crash_reports_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(phoenix_crash::CONSENT_FILE)).unwrap();
        let _guard = ScopedUserDir::set(Some(dir.path().to_path_buf()));
        let mut rt = general_settings();
        click_switch(&mut rt);
        assert!(rt.state.settings_open);
        assert!(!phoenix_crash::consent(dir.path()));
        assert_eq!(
            rt.state.status_toast.as_deref(),
            Some(rt.state.tr("settings.save_failed"))
        );
    }
}
