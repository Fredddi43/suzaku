//! `suzaku://` links the system opens with the app: the plugin directory's **Open in Suzaku**
//! (`suzaku://add-plugin-source?url=<https feed>`).
//!
//! A link can come from any web page, so it only fills in Settings → Plugins → Plugin Sources.
//! Nothing is fetched or added until the user presses **Add Source URL** there.
//!
//! macOS delivers links to an app bundle that declares the scheme (`CFBundleURLTypes`); Windows
//! and Linux start the program registered for the user ([`register_scheme`]) with the link as an
//! argument, which `rune::single_instance` hands to the running window.

use rune::{TextEdit, Tx};

use crate::overlays::Overlay;
use crate::state::{DesktopState, SettingsTab};

/// The URL scheme Suzaku answers to.
pub const SCHEME: &str = "suzaku";

/// The feed address in a `suzaku://add-plugin-source?url=…` link; `None` for every other link and
/// for a feed that is not a plain `https://` address. The address comes back normalized, so an
/// invisible or look-alike character shows up in its encoded form.
fn plugin_source_in(link: &str) -> Option<String> {
    let (scheme, rest) = link.trim().split_once("://")?;
    let action = rest.split(['?', '#']).next()?.trim_end_matches('/');
    if !scheme.eq_ignore_ascii_case(SCHEME) || !action.eq_ignore_ascii_case("add-plugin-source") {
        return None;
    }
    let url = crate::state::link_parameter(link, "url")?;
    if !phoenix_core::plugin_store::is_https_url_syntax(&url) {
        return None;
    }
    let feed = reqwest::Url::parse(url.trim()).ok()?;
    // `https://github.com@evil.example/` reads like another site.
    (feed.username().is_empty() && feed.password().is_none()).then(|| feed.to_string())
}

/// `App::on_open_url`: remembers a plugin source link and brings the window forward. Any other
/// link only gets a notice.
pub fn on_open_url(state: &mut DesktopState, link: &str, _tx: &mut Tx) {
    let Some(url) = plugin_source_in(link) else {
        toast(state, "Suzaku can't open that link");
        return;
    };
    state.plugin_store_ui.pending_source_link = Some(url);
    if !show_pending(state) && !state.library_is_opening() && !state.is_locked() {
        toast(
            state,
            if source_field_is_taken(state) {
                "Clear Source URL to see the plugin source you opened"
            } else {
                "Close what is open to see the plugin source you opened"
            },
        );
    }
    crate::tray_app::show_window();
}

fn toast(state: &mut DesktopState, text: &str) {
    state.status_toast_filter = None;
    state.status_toast = Some(text.to_string());
}

/// Whether Source URL holds something other than the waiting link.
fn source_field_is_taken(state: &DesktopState) -> bool {
    let store = &state.plugin_store_ui;
    let typed = store.source_url_edit.text.trim();
    !typed.is_empty() && Some(typed) != store.pending_source_link.as_deref()
}

/// Whether showing Settings → Plugins now would hide or lose what the user is doing: any web page
/// can open a link at any moment.
fn must_wait(state: &DesktopState) -> bool {
    state.library_is_opening()
        || state.is_locked()
        || state.dialog.is_some()
        || state.pairing_modal_open
        || state.viewer_open
        || state.smart_folder_editor_open
        || state.plugin_store_ui.busy_job.is_some()
        || state
            .open_overlays()
            .iter()
            .any(|overlay| *overlay != Overlay::Preferences)
        || source_field_is_taken(state)
}

/// Shows a remembered plugin source link in Settings → Plugins, or leaves it for a later poll
/// while [`must_wait`].
pub fn show_pending(state: &mut DesktopState) -> bool {
    if state.plugin_store_ui.pending_source_link.is_none() || must_wait(state) {
        return false;
    }
    let Some(url) = state.plugin_store_ui.pending_source_link.take() else {
        return false;
    };
    state.open_settings(SettingsTab::Plugins);
    state.plugin_store_ui.last_error = None;
    state.plugin_store_ui.source_url_edit = TextEdit::new(&url);
    let host = reqwest::Url::parse(&url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    toast(
        state,
        &format!("Plugin source from {host}: press Add Source URL to add it"),
    );
    true
}

/// Points `suzaku://` links at this program for the current user, off the UI thread. macOS reads
/// the scheme from the app bundle instead. A debug build leaves the installed app registered.
pub fn register_scheme() {
    #[cfg(any(windows, target_os = "linux"))]
    {
        if cfg!(debug_assertions) {
            return;
        }
        std::thread::spawn(|| {
            let registered = std::env::current_exe()
                .map_err(|e| e.to_string())
                .and_then(|exe| register_for_user(&exe));
            if let Err(e) = registered {
                eprintln!("Suzaku: suzaku:// links are not registered: {e}");
            }
        });
    }
}

#[cfg(windows)]
fn register_for_user(exe: &std::path::Path) -> Result<(), String> {
    let classes = windows_registry::CURRENT_USER
        .create(format!(r"Software\Classes\{SCHEME}"))
        .map_err(|e| e.to_string())?;
    classes
        .set_string("", "URL:Suzaku")
        .and_then(|()| classes.set_string("URL Protocol", ""))
        .map_err(|e| e.to_string())?;
    classes
        .create(r"shell\open\command")
        .and_then(|command| command.set_string("", format!("\"{}\" \"%1\"", exe.display())))
        .map_err(|e| e.to_string())
}

/// The file that starts this program again. An AppImage runs from a mount that is gone after it
/// exits, while the image itself stays. A program started from some other AppImage inherits that
/// one's variables, so they count only when `exe` lies in the mount.
#[cfg(target_os = "linux")]
fn program_path(
    exe: &std::path::Path,
    image: Option<std::ffi::OsString>,
    mount: Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    match (image, mount) {
        (Some(image), Some(mount)) if !mount.is_empty() && exe.starts_with(&mount) => image.into(),
        _ => exe.to_path_buf(),
    }
}

#[cfg(target_os = "linux")]
fn register_for_user(exe: &std::path::Path) -> Result<(), String> {
    // Debian and Flatpak already export a launcher. A sandbox path cannot be launched by the host.
    if crate::updates::managed_program(exe) {
        return Ok(());
    }
    let exe = program_path(
        exe,
        std::env::var_os("APPIMAGE"),
        std::env::var_os("APPDIR"),
    );
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".local/share")))
        .ok_or("no home folder")?;
    let entry = url_handler_entry(exe.to_str().ok_or("the program path is not UTF-8")?);
    let dir = data.join("applications");
    let path = dir.join(URL_HANDLER_FILE);
    if std::fs::read_to_string(&path).is_ok_and(|old| old == entry) {
        return Ok(());
    }
    phoenix_core::atomic_fs::write(
        &path,
        entry.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::DURABLE.create_parent(),
    )
    .map_err(|e| e.to_string())?;
    let status = std::process::Command::new("xdg-mime")
        .args([
            "default",
            URL_HANDLER_FILE,
            &format!("x-scheme-handler/{SCHEME}"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let failure = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.to_string(),
        Err(error) => error.to_string(),
    };
    // Without the entry the next start tries again.
    let _ = std::fs::remove_file(&path);
    Err(format!("xdg-mime: {failure}"))
}

#[cfg(target_os = "linux")]
const URL_HANDLER_FILE: &str = "jp.lipphardt.suzaku.url-handler.desktop";

/// A hidden desktop entry that starts `exe` with a clicked link.
#[cfg(target_os = "linux")]
fn url_handler_entry(exe: &str) -> String {
    // Desktop Entry quoting, twice: the quoted argument, then the string value's own backslashes.
    // A literal percent sign is doubled, because `%u` is the link.
    let mut quoted = String::with_capacity(exe.len() + 2);
    for c in exe.chars() {
        match c {
            '"' | '`' | '$' => quoted.extend(['\\', '\\', c]),
            '\\' => quoted.push_str(r"\\\\"),
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=Suzaku\nExec=\"{quoted}\" %u\nNoDisplay=true\n\
         MimeType=x-scheme-handler/{SCHEME};\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = "https://fredddi43.github.io/suzaku/plugins-source.json";

    fn link() -> String {
        // What website/src/plugins-directory.mjs `buildDeepLink` writes.
        format!(
            "suzaku://add-plugin-source?url={}",
            FEED.replace(':', "%3A").replace('/', "%2F")
        )
    }

    #[test]
    fn only_an_https_feed_is_taken_from_a_link() {
        assert_eq!(plugin_source_in(&link()).as_deref(), Some(FEED));
        assert_eq!(
            plugin_source_in("SUZAKU://Add-Plugin-Source/?x=1&url=https%3A%2F%2Fa.example%2Ff")
                .as_deref(),
            Some("https://a.example/f")
        );
        for bad in [
            "suzaku://add-plugin-source",
            "suzaku://add-plugin-source?url=",
            "suzaku://add-plugin-source?url=http%3A%2F%2Fa.example%2Ff.json",
            "suzaku://add-plugin-source?url=file%3A%2F%2F%2Fetc%2Fpasswd",
            "suzaku://add-plugin-source?url=https%3A%2F%2Fa.example%2F%0Af",
            "suzaku://add-plugin-source?url=https%3A%2F%2Fgithub.com%40evil.example%2Ff.json",
            "suzaku://pair?url=https%3A%2F%2Fa.example",
            "https://add-plugin-source?url=https%3A%2F%2Fa.example",
            "",
        ] {
            assert_eq!(plugin_source_in(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_link_fills_in_the_source_and_adds_nothing() {
        let mut state = DesktopState::default();
        let sources = state.plugin_store_ui.config.sources.len();
        on_open_url(&mut state, &link(), &mut Tx::default());
        assert!(state.settings_open);
        assert_eq!(state.settings_tab, SettingsTab::Plugins);
        assert_eq!(state.plugin_store_ui.source_url_edit.text, FEED);
        assert!(state.plugin_store_ui.busy_job.is_none(), "nothing runs yet");
        assert_eq!(state.plugin_store_ui.config.sources.len(), sources);
        assert!(state.plugin_store_ui.pending_source_link.is_none());
    }

    #[test]
    fn a_link_waits_for_an_open_dialog() {
        let mut state = DesktopState {
            dialog: Some(crate::dialogs::Dialog::SyncSources),
            ..DesktopState::default()
        };
        on_open_url(&mut state, &link(), &mut Tx::default());
        assert!(state.dialog.is_some() && !state.settings_open);
        state.dialog = None;
        assert!(show_pending(&mut state));
        assert_eq!(state.plugin_store_ui.source_url_edit.text, FEED);
        assert!(!show_pending(&mut state), "only once");
    }

    #[test]
    fn an_invisible_character_in_a_link_is_shown_encoded() {
        let link = "suzaku://add-plugin-source?url=https%3A%2F%2Fa.example%2F%E2%80%AEf";
        assert_eq!(
            plugin_source_in(link).as_deref(),
            Some("https://a.example/%E2%80%AEf")
        );
    }

    #[test]
    fn a_link_never_replaces_a_typed_source_or_closes_unsaved_work() {
        let typed = "https://mine.example/feed.json";
        let mut state = DesktopState::default();
        state.plugin_store_ui.source_url_edit = TextEdit::new(typed);
        on_open_url(&mut state, &link(), &mut Tx::default());
        assert_eq!(state.plugin_store_ui.source_url_edit.text, typed);
        assert!(state.status_toast.is_some(), "says that a link waits");
        state.plugin_store_ui.source_url_edit = TextEdit::new("");
        assert!(show_pending(&mut state));

        for busy in [
            |state: &mut DesktopState| state.pairing_modal_open = true,
            |state: &mut DesktopState| state.viewer_open = true,
            |state: &mut DesktopState| state.smart_folder_editor_open = true,
        ] {
            let mut state = DesktopState::default();
            busy(&mut state);
            on_open_url(&mut state, &link(), &mut Tx::default());
            assert!(!state.settings_open);
            assert!(
                state.pairing_modal_open || state.viewer_open || state.smart_folder_editor_open
            );
            assert!(state.plugin_store_ui.pending_source_link.is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_our_own_appimage_is_registered() {
        let path = |exe: &str| {
            program_path(
                std::path::Path::new(exe),
                Some("/home/u/App.AppImage".into()),
                Some("/tmp/.mount_x".into()),
            )
        };
        assert_eq!(
            path("/tmp/.mount_x/usr/bin/suzaku"),
            std::path::Path::new("/home/u/App.AppImage")
        );
        assert_eq!(
            path("/usr/bin/suzaku"),
            std::path::Path::new("/usr/bin/suzaku")
        );
    }

    #[test]
    fn an_unknown_link_changes_nothing_but_says_so() {
        let mut state = DesktopState::default();
        on_open_url(&mut state, "suzaku://delete-everything", &mut Tx::default());
        assert!(!state.settings_open);
        assert!(state.plugin_store_ui.source_url_edit.text.is_empty());
        assert!(state.status_toast.is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_desktop_entry_quotes_the_program_path() {
        let entry = url_handler_entry("/opt/My $uzaku 100%/suzaku");
        assert!(entry.contains("Exec=\"/opt/My \\\\$uzaku 100%%/suzaku\" %u\n"));
        assert!(entry.contains("MimeType=x-scheme-handler/suzaku;\n"));
    }
}
