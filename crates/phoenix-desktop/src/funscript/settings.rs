//! Funscript plugin settings: the Handy Application ID and connection key, the Intiface address
//! and latency. Kept in their own file in Suzaku's data folder (`funscript_settings.json`,
//! owner-only permissions where the OS has them), **not** in the preferences: preferences are
//! shown in Settings, exported and handed to plugin hooks, and these are credentials.
//!
//! The file is read once on a background thread and written by a background thread after a short
//! delay, so neither ever blocks the UI.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::buttplug::DEFAULT_URL;

/// Longest latency compensation accepted.
pub const MAX_LATENCY_MS: i32 = 1_000;

include!(concat!(env!("OUT_DIR"), "/handy_builtin.rs"));

fn decode_masked_id(data: &[u8], mask: &[u8]) -> Option<String> {
    if data.is_empty() || data.len() != mask.len() {
        return None;
    }
    let decoded: Vec<u8> = data.iter().zip(mask.iter()).map(|(&d, &m)| d ^ m).collect();
    let text = String::from_utf8(decoded).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Official build-time Handy API v3 Application ID injected at release build time, if any.
/// Never persisted to `funscript_settings.json` or displayed in plaintext UI fields.
pub fn builtin_application_id() -> Option<&'static str> {
    static BUILTIN: OnceLock<Option<String>> = OnceLock::new();
    BUILTIN
        .get_or_init(|| decode_masked_id(BUILTIN_APP_ID_DATA, BUILTIN_APP_ID_MASK))
        .as_deref()
}

/// Whether this binary ships with a built-in Handy API v3 Application ID.
pub fn has_builtin_application_id() -> bool {
    builtin_application_id().is_some()
}

fn resolve_application_id_with(override_id: &str, builtin: Option<&str>) -> String {
    let trimmed = override_id.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    builtin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_default()
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Handy API v3 Application ID (user.handyfeeling.com → API tokens).
    pub handy_application_id: String,
    /// The 5+ character key shown on the device.
    pub handy_connection_key: String,
    /// Intiface Central websocket address.
    pub intiface_url: String,
    /// Time a command takes to act on the device, compensated by sending commands earlier.
    pub latency_ms: i32,
    /// Optional watched folder for `.funscript` files and `.zip` script packs (empty = disabled).
    pub watch_folder: String,
    /// When true, remove standalone `.funscript` or pure-funscript `.zip` files from `watch_folder`
    /// after verified ingestion into `funscript_pool`. Default `false` keeps source files untouched.
    pub remove_source_after_import: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            handy_application_id: String::new(),
            handy_connection_key: String::new(),
            intiface_url: DEFAULT_URL.to_string(),
            latency_ms: 0,
            watch_folder: String::new(),
            remove_source_after_import: false,
        }
    }
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hidden = |s: &str| if s.is_empty() { "<empty>" } else { "<hidden>" };
        f.debug_struct("Settings")
            .field("handy_application_id", &hidden(&self.handy_application_id))
            .field("handy_connection_key", &hidden(&self.handy_connection_key))
            .field("intiface_url", &self.intiface_url)
            .field("latency_ms", &self.latency_ms)
            .field("watch_folder", &self.watch_folder)
            .field(
                "remove_source_after_import",
                &self.remove_source_after_import,
            )
            .finish()
    }
}

impl Settings {
    /// Trims and bounds every field.
    pub fn normalized(mut self) -> Self {
        self.handy_application_id = self.handy_application_id.trim().to_string();
        self.handy_connection_key = self.handy_connection_key.trim().to_string();
        self.intiface_url = self.intiface_url.trim().to_string();
        if self.intiface_url.is_empty() {
            self.intiface_url = DEFAULT_URL.to_string();
        }
        self.latency_ms = self.latency_ms.clamp(-MAX_LATENCY_MS, MAX_LATENCY_MS);
        self.watch_folder = self.watch_folder.trim().to_string();
        self
    }

    /// Effective Handy API v3 Application ID: user override if entered, otherwise the
    /// compile-time built-in ID (if this build includes one).
    pub fn effective_handy_application_id(&self) -> String {
        resolve_application_id_with(&self.handy_application_id, builtin_application_id())
    }

    fn handy_ready_with(&self, builtin: Option<&str>) -> bool {
        !resolve_application_id_with(&self.handy_application_id, builtin).is_empty()
            && super::handy::valid_connection_key(&self.handy_connection_key)
    }

    pub fn handy_ready(&self) -> bool {
        self.handy_ready_with(builtin_application_id())
    }
}

struct Shared {
    settings: Settings,
    /// A background read was started.
    loading: bool,
    /// The background read has finished (the file was read or does not exist).
    loaded: bool,
    /// The user changed something since the read began (the read must not overwrite it).
    touched: bool,
    dirty: bool,
    writer_running: bool,
    write_ok: Option<bool>,
}

fn shared() -> &'static Mutex<Shared> {
    static S: OnceLock<Mutex<Shared>> = OnceLock::new();
    S.get_or_init(|| {
        Mutex::new(Shared {
            settings: Settings::default(),
            loading: false,
            loaded: false,
            touched: false,
            dirty: false,
            writer_running: false,
            write_ok: None,
        })
    })
}

fn path() -> Option<PathBuf> {
    crate::library::LiveLibrary::user_dir().map(|d| d.join("funscript_settings.json"))
}

/// The current settings. The first call starts the background read; until it lands this is the
/// defaults.
pub fn get() -> Settings {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    if !g.loading {
        g.loading = true;
        std::thread::spawn(|| {
            let read = path()
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
                .map(Settings::normalized);
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(read) = read
                && !g.touched
            {
                g.settings = read;
            }
            g.loaded = true;
        });
    }
    g.settings.clone()
}

/// Whether the background read has finished (the defaults are only placeholders before that).
pub fn loaded() -> bool {
    let _ = get();
    shared().lock().unwrap_or_else(|e| e.into_inner()).loaded
}

/// Replaces the settings and saves them in the background.
pub fn set(new: Settings) {
    let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
    g.settings = new.normalized();
    g.touched = true;
    g.dirty = true;
    g.write_ok = None;
    if g.writer_running {
        return;
    }
    g.writer_running = true;
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_millis(600));
            let snapshot = {
                let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
                if !g.dirty {
                    g.writer_running = false;
                    return;
                }
                g.dirty = false;
                g.settings.clone()
            };
            let ok = path().is_some_and(|p| write_private(&p, &snapshot));
            let mut g = shared().lock().unwrap_or_else(|e| e.into_inner());
            if !g.dirty {
                g.write_ok = Some(ok);
                g.writer_running = false;
                return;
            }
        }
    });
}

/// Result of the latest save, once the writer has replaced the settings file.
pub fn write_result() -> Option<bool> {
    shared().lock().unwrap_or_else(|e| e.into_inner()).write_ok
}

fn write_private(path: &std::path::Path, settings: &Settings) -> bool {
    let Ok(json) = serde_json::to_vec_pretty(settings) else {
        return false;
    };
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    // Exclusively created `0600` temp file (never a pre-existing one or a symlink), fsynced,
    // renamed into place, directory fsynced.
    phoenix_core::atomic_fs::write(
        path,
        &json,
        phoenix_core::atomic_fs::WriteOptions::DURABLE.private(),
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_shows_the_keys() {
        let s = Settings {
            handy_application_id: "APPSECRET".into(),
            handy_connection_key: "KEYSECRET".into(),
            ..Settings::default()
        };
        let text = format!("{s:?}");
        assert!(
            !text.contains("APPSECRET") && !text.contains("KEYSECRET"),
            "{text}"
        );
        assert!(text.contains("<hidden>"));
    }

    #[test]
    fn normalizing_trims_and_bounds() {
        let s = Settings {
            handy_application_id: "  id  ".into(),
            handy_connection_key: " abcde ".into(),
            intiface_url: "   ".into(),
            latency_ms: 99_999,
            watch_folder: "  /tmp/scripts  ".into(),
            remove_source_after_import: false,
        }
        .normalized();
        assert_eq!(s.handy_application_id, "id");
        assert_eq!(s.intiface_url, DEFAULT_URL);
        assert_eq!(s.latency_ms, MAX_LATENCY_MS);
        assert_eq!(s.watch_folder, "/tmp/scripts");
        assert!(!s.remove_source_after_import);
        assert!(s.handy_ready());
        assert!(!Settings::default().handy_ready());
    }

    #[test]
    fn a_file_with_missing_fields_still_loads() {
        let s: Settings = serde_json::from_str(r#"{"handy_connection_key":"abcde"}"#).unwrap();
        assert_eq!(s.intiface_url, DEFAULT_URL);
        assert_eq!(s.handy_connection_key, "abcde");
    }

    #[cfg(unix)]
    #[test]
    fn the_settings_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("suzaku-fs-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("funscript_settings.json");
        assert!(write_private(&file, &Settings::default()));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn masked_builtin_id_round_trips_and_rejects_empty_or_mismatched() {
        let plain = b"test-app-id-1234";
        let mask: Vec<u8> = (0..plain.len())
            .map(|i| (i as u8).wrapping_mul(37) ^ 0x5a)
            .collect();
        let data: Vec<u8> = plain
            .iter()
            .zip(mask.iter())
            .map(|(&p, &m)| p ^ m)
            .collect();
        assert_eq!(
            decode_masked_id(&data, &mask).as_deref(),
            Some("test-app-id-1234")
        );
        assert_eq!(decode_masked_id(&[], &[]), None);
        assert_eq!(decode_masked_id(&data[..4], &mask), None);
    }

    #[test]
    fn effective_application_id_prefers_user_override_then_builtin() {
        assert_eq!(
            resolve_application_id_with("  user-key  ", Some("builtin-key")),
            "user-key"
        );
        assert_eq!(
            resolve_application_id_with("   ", Some("builtin-key")),
            "builtin-key"
        );
        assert_eq!(resolve_application_id_with("", None), "");

        let key_only = Settings {
            handy_application_id: String::new(),
            handy_connection_key: "abcde".into(),
            ..Settings::default()
        };
        assert!(key_only.handy_ready_with(Some("builtin-key")));
        assert!(!key_only.handy_ready_with(None));
        assert!(!Settings::default().handy_ready_with(Some("builtin-key")));
    }
}
