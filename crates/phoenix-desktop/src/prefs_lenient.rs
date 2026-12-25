//! Tolerant loading of `desktop_settings.json`.
//!
//! A settings file written by a newer (or older) build may hold a value this build cannot
//! parse: an enum variant added later, a shortcut action that no longer exists. A strict parse
//! would fail the whole file and fall back to defaults, which then get saved over everything
//! (including the password hash). Instead, loading falls back to a *per-field* merge: each field
//! the file sets is tried on its own on top of the defaults and kept when the result still
//! parses; a field that does not parse (one level of nesting deep, so `sidebar.folder_sort`
//! rather than all of `sidebar`) keeps its default. Collections keyed by enums drop only the
//! entries they cannot read.
//!
//! The original file is copied aside before it is next saved over, so nothing is lost for good:
//! `desktop_settings.json.bak` (never overwritten) and up to four later, different copies
//! (`.bak.1`…`.bak.4`, oldest rotated out). Entries a `map`/`vec` helper skipped count as a drop
//! even when the strict parse succeeded. A UTF-8 BOM or a UTF-16 file (Notepad's "Unicode") is
//! decoded before parsing. A file that exists but cannot be read, or cannot be backed up, is
//! never saved over for the rest of the session ([`block_saves`]), and a password lock that did
//! not survive loading raises a notice ([`take_notice`]) shown as a toast at launch.
//!
//! Older builds parse some enums strictly, so what this build writes keeps those fields
//! readable for them: see `DesktopPreferences::to_file_json` (`shortcuts_v2`).

use std::cell::Cell;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

/// Deepest nesting level tried field by field (`root.group.field.sub`).
const MAX_DEPTH: usize = 3;

thread_local! {
    /// Entries `map`/`btree_map`/`vec` dropped on this thread since the last [`parse`] began. A
    /// strict parse that "succeeds" only because a helper skipped entries still lost data, so
    /// [`parse`] reports it like any other drop (and the caller backs the file up).
    static DROPPED_ENTRIES: Cell<usize> = const { Cell::new(0) };
}

fn note_dropped_entry() {
    DROPPED_ENTRIES.with(|c| c.set(c.get() + 1));
}

/// A file as text: UTF-8 (a leading BOM is removed), or UTF-16 with a BOM (what Windows Notepad
/// calls "Unicode"). Invalid UTF-8 is decoded lossily; the flag says so. A BOM used to make the
/// whole file "not JSON", which opened the app unlocked with defaults.
pub fn decode_text(bytes: &[u8]) -> (String, bool) {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return (String::from_utf16_lossy(&units), false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return (String::from_utf16_lossy(&units), false);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_string(), false),
        Err(_) => (String::from_utf8_lossy(bytes).into_owned(), true),
    }
}

/// Sets `root[path] = file`, keeping it when `valid(root)` still holds; otherwise restores the
/// previous value and, for two objects, retries each key of `file` on its own.
fn graft(
    root: &mut Value,
    path: &mut Vec<String>,
    file: &Value,
    valid: &dyn Fn(&Value) -> bool,
    depth: usize,
) {
    let previous = {
        let Some(slot) = slot_mut(root, path) else {
            return;
        };
        let previous = slot.clone();
        *slot = file.clone();
        previous
    };
    if valid(root) {
        return;
    }
    if let Some(slot) = slot_mut(root, path) {
        *slot = previous.clone();
    }
    if depth < MAX_DEPTH
        && let (Value::Object(_), Value::Object(entries)) = (&previous, file)
    {
        for (key, value) in entries {
            path.push(key.clone());
            graft(root, path, value, valid, depth + 1);
            path.pop();
        }
    }
}

/// The value at `path` inside `root`, creating missing object levels.
fn slot_mut<'a>(root: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut cursor = root;
    for key in path {
        let Value::Object(map) = cursor else {
            return None;
        };
        cursor = map.entry(key.clone()).or_insert(Value::Null);
    }
    Some(cursor)
}

/// Parses `raw` as `T`, falling back to a per-field merge over `T::default()` when a strict
/// parse fails. `None` when `raw` is not a JSON object at all. The flag says whether anything
/// had to be dropped.
pub fn parse<T>(raw: &str) -> Option<(T, bool)>
where
    T: DeserializeOwned + serde::Serialize + Default,
{
    let raw = raw.trim_start_matches('\u{feff}');
    DROPPED_ENTRIES.with(|c| c.set(0));
    if let Ok(strict) = serde_json::from_str::<T>(raw) {
        let dropped = DROPPED_ENTRIES.with(|c| c.replace(0)) > 0;
        return Some((strict, dropped));
    }
    let file: Value = serde_json::from_str(raw).ok()?;
    if !file.is_object() {
        return None;
    }
    let mut root = serde_json::to_value(T::default()).ok()?;
    let valid = |v: &Value| serde_json::from_value::<T>(v.clone()).is_ok();
    graft(&mut root, &mut Vec::new(), &file, &valid, 0);
    serde_json::from_value::<T>(root).ok().map(|t| (t, true))
}

/// Keeps the entries of a map that parse and drops the rest (an unknown enum key from another
/// build, say). For `#[serde(deserialize_with = "…::map")]`.
pub fn map<'de, D, K, V>(deserializer: D) -> Result<HashMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: DeserializeOwned + Eq + Hash,
    V: DeserializeOwned,
{
    let raw = Map::<String, Value>::deserialize(deserializer)?;
    let mut out = HashMap::new();
    for (key, value) in raw {
        let mut one = Map::new();
        one.insert(key, value);
        match serde_json::from_value::<HashMap<K, V>>(Value::Object(one)) {
            Ok(entry) => out.extend(entry),
            Err(_) => note_dropped_entry(),
        }
    }
    Ok(out)
}

/// [`map`] for a `BTreeMap`.
pub fn btree_map<'de, D, K, V>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: DeserializeOwned + Ord + Eq + Hash,
    V: DeserializeOwned,
{
    Ok(map::<D, K, V>(deserializer)?.into_iter().collect())
}

/// Keeps the elements of a list that parse and drops the rest.
pub fn vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Vec::<Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|v| {
            let parsed = serde_json::from_value(v).ok();
            if parsed.is_none() {
                note_dropped_entry();
            }
            parsed
        })
        .collect())
}

/// Backups kept per settings file: `.bak` (the oldest, usually the last good file) plus
/// `.bak.1`..`.bak.4` (older ones rotate out).
const BACKUP_SLOTS: usize = 5;

fn backup_name(path: &Path, slot: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(if slot == 0 {
        ".bak".to_string()
    } else {
        format!(".bak.{slot}")
    });
    PathBuf::from(name)
}

/// Copies `path` aside so a file we could not fully read survives the next save. An existing
/// backup is never overwritten: the first copy is `.bak`, later different ones `.bak.1`…`.bak.4`
/// (the oldest of those rotates out). A copy identical to a kept one is not repeated (a launch
/// that reads the same unreadable file twice keeps one backup). Returns where the file is kept,
/// or `None` when it could not be copied.
pub fn back_up(path: &Path) -> Option<PathBuf> {
    let content = std::fs::read(path).ok()?;
    for slot in 0..BACKUP_SLOTS {
        let candidate = backup_name(path, slot);
        match std::fs::read(&candidate) {
            Ok(existing) if existing == content => return Some(candidate),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let target = (0..BACKUP_SLOTS)
        .map(|slot| backup_name(path, slot))
        .find(|candidate| !candidate.exists());
    let target = match target {
        Some(target) => target,
        None => {
            // All slots used: drop `.bak.1`, shift the rest down, write into the last slot.
            for slot in 2..BACKUP_SLOTS {
                let _ = std::fs::rename(backup_name(path, slot), backup_name(path, slot - 1));
            }
            backup_name(path, BACKUP_SLOTS - 1)
        }
    };
    std::fs::write(&target, content).ok().map(|()| target)
}

/// `(file, lifted by setting a new password)`.
static BLOCKED_SAVES: Mutex<Vec<(PathBuf, bool)>> = Mutex::new(Vec::new());

/// Refuses every later save to `path` this session. Used when the file exists but could not be
/// read (or backed up), or held a password lock that did not load: writing defaults over it
/// would destroy what is in there, the lock included. With `lifted_by_new_password`, the user
/// choosing a new password in Preferences ends the block ([`unblock_saves_after_new_password`]):
/// the lost lock is replaced on purpose and a backup of the old file exists.
pub fn block_saves(path: &Path, lifted_by_new_password: bool) {
    if let Ok(mut blocked) = BLOCKED_SAVES.lock() {
        match blocked.iter_mut().find(|(p, _)| p == path) {
            // Never loosen an existing block.
            Some((_, lifted)) => *lifted &= lifted_by_new_password,
            None => blocked.push((path.to_path_buf(), lifted_by_new_password)),
        }
    }
}

pub fn saves_blocked(path: &Path) -> bool {
    BLOCKED_SAVES
        .lock()
        .map(|blocked| blocked.iter().any(|(p, _)| p == path))
        .unwrap_or(true)
}

/// Whether saves to `path` are refused and a new password does not lift that: the file exists
/// but could not be read (or backed up), so nothing, a password included, can be stored in it.
pub fn saves_blocked_for_good(path: &Path) -> bool {
    BLOCKED_SAVES
        .lock()
        .map(|blocked| blocked.iter().any(|(p, lifted)| p == path && !*lifted))
        .unwrap_or(true)
}

/// Forgets every block on `path` (before the file is read again, which re-blocks it when it
/// still cannot be read).
pub fn unblock_all(path: &Path) {
    if let Ok(mut blocked) = BLOCKED_SAVES.lock() {
        blocked.retain(|(p, _)| p != path);
    }
}

/// The user set a new password: lifts a block that a lost lock caused (and only that kind).
pub fn unblock_saves_after_new_password(path: &Path) {
    if let Ok(mut blocked) = BLOCKED_SAVES.lock() {
        blocked.retain(|(p, lifted)| !(p == path && *lifted));
    }
}

static LOAD_NOTICE: Mutex<Option<String>> = Mutex::new(None);

/// Records something the user must be told about the settings file, to be shown once the window
/// is up ([`take_notice`]). The newest wins.
pub fn set_notice(text: String) {
    if let Ok(mut slot) = LOAD_NOTICE.lock() {
        *slot = Some(text);
    }
}

#[cfg_attr(test, allow(dead_code))]
pub fn take_notice() -> Option<String> {
    LOAD_NOTICE.lock().ok().and_then(|mut slot| slot.take())
}

#[cfg(test)]
mod tests {
    use crate::state::{DesktopPreferences, ListColumn, ShortcutAction};

    const HASH: &str =
        "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGFzaGhh";

    /// A settings file as an older build wrote it: none of the later groups exist.
    const OLD_BUILD_FILE: &str = r##"{
        "dark": false, "theme_preset": "MidnightSlate", "accent_hex": "#ff8800", "card_radius": 6.0,
        "read_only_mode": true,
        "recent_libraries": ["/data/Cosplay.library"],
        "shortcuts": {"ToggleInspector": {"key": "P", "ctrl": false, "shift": false, "alt": false}},
        "sticky_multiselect": false, "include_subfolders": false,
        "list_columns": ["Name", "Dimensions", "Size"]
    }"##;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("suzaku-lenient-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_older_builds_file_loads_unchanged() {
        let dir = tmp("old");
        let path = dir.join("desktop_settings.json");
        std::fs::write(&path, OLD_BUILD_FILE).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert!(!prefs.dark && prefs.read_only_mode && !prefs.sticky_multiselect);
        assert_eq!(prefs.accent_hex, "#ff8800");
        assert_eq!(prefs.recent_libraries, ["/data/Cosplay.library"]);
        assert!(
            prefs
                .shortcuts
                .contains_key(&ShortcutAction::ToggleInspector)
        );
        assert!(
            !dir.join("desktop_settings.json.bak").exists(),
            "nothing to rescue"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unknown_enum_value_or_shortcut_key_does_not_reset_the_rest_or_the_password() {
        let dir = tmp("future");
        let path = dir.join("desktop_settings.json");
        let future = format!(
            r##"{{
            "dark": false, "accent_hex": "#00ff00", "read_only_mode": true,
            "theme_preset": "SolarFlare9000",
            "shortcuts": {{
                "ToggleInspector": {{"key": "P"}},
                "SomeFutureAction": {{"key": "Z", "ctrl": true}}
            }},
            "list_columns": ["Name", "WarpFactor", "Size"],
            "sidebar": {{"show_counts": false, "folder_sort": "Shuffled", "show_pinned": false}},
            "lock": {{"password_hash": "{HASH}", "lock_on_hide": "sometimes"}},
            "auto_import": {{"folders": [{{"path": "/in", "enabled": true}}]}},
            "a_key_from_the_future": {{"x": 1}}
        }}"##
        );
        std::fs::write(&path, &future).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        // The password survives, as does every field that did parse.
        assert_eq!(prefs.lock.password_hash.as_deref(), Some(HASH));
        assert!(!prefs.lock.lock_on_hide, "only the bad field falls back");
        assert!(!prefs.dark && prefs.read_only_mode);
        assert_eq!(prefs.accent_hex, "#00ff00");
        assert!(!prefs.sidebar.show_counts && !prefs.sidebar.show_pinned);
        assert_eq!(
            prefs.sidebar.folder_sort,
            crate::prefs_ext::FolderTreeSort::Manual,
            "the unreadable enum keeps its default"
        );
        assert_eq!(prefs.auto_import.folders.len(), 1);
        assert_eq!(
            prefs.shortcuts.len(),
            1,
            "only the unknown action is dropped"
        );
        assert_eq!(
            prefs.list_columns,
            [ListColumn::Name, ListColumn::Size],
            "unknown column dropped, order kept"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            future,
            "the original is kept aside before anything saves over it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_that_is_not_json_gives_defaults_but_is_kept_as_a_backup() {
        let dir = tmp("torn");
        let path = dir.join("desktop_settings.json");
        std::fs::write(&path, r#"{"dark": fal"#).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert_eq!(prefs.card_radius, DesktopPreferences::default().card_radius);
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            r#"{"dark": fal"#
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn with_hash(extra: &str) -> String {
        format!(r#"{{"dark": false, "lock": {{"password_hash": "{HASH}"}}{extra}}}"#)
    }

    #[test]
    fn a_utf8_bom_does_not_lose_the_password_lock() {
        let dir = tmp("bom");
        let path = dir.join("desktop_settings.json");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(with_hash("").as_bytes());
        std::fs::write(&path, bytes).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert_eq!(prefs.lock.password_hash.as_deref(), Some(HASH));
        assert!(!prefs.dark);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_utf16_file_from_notepad_loads_too() {
        let dir = tmp("utf16");
        let path = dir.join("desktop_settings.json");
        let mut bytes = vec![0xFF, 0xFE];
        for unit in with_hash("").encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert_eq!(prefs.lock.password_hash.as_deref(), Some(HASH));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wrong_typed_password_hash_is_backed_up_and_warned_about() {
        let dir = tmp("badhash");
        let path = dir.join("desktop_settings.json");
        std::fs::write(
            &path,
            r#"{"dark": false, "lock": {"password_hash": 12345}}"#,
        )
        .unwrap();
        let (prefs, notes) = DesktopPreferences::load_with_notes(&path);
        assert!(prefs.lock.password_hash.is_none());
        assert!(dir.join("desktop_settings.json.bak").exists());
        let notice = notes.join(" ");
        assert!(
            notice.contains("password lock") && notice.contains(".bak"),
            "{notice}"
        );
        // The lost lock must not be erased from the live file by the next save (the launch
        // reconcile saves), and the original stays byte for byte.
        let before = std::fs::read(&path).unwrap();
        prefs.save_to(&path);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the file was saved over"
        );
        // Choosing a new password on purpose ends the block.
        super::unblock_saves_after_new_password(&path);
        prefs.save_to(&path);
        assert_ne!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_torn_file_that_held_a_lock_warns_and_keeps_the_original() {
        let dir = tmp("tornlock");
        let path = dir.join("desktop_settings.json");
        let torn = format!(r#"{{"lock": {{"password_hash": "{HASH}"}}, "dark": fal"#);
        std::fs::write(&path, &torn).unwrap();
        let (prefs, notes) = DesktopPreferences::load_with_notes(&path);
        assert!(prefs.lock.password_hash.is_none());
        assert!(!notes.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            torn
        );
        // Not saved over at launch: the live file keeps the torn text with the hash in it.
        prefs.save_to(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), torn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn backups_never_overwrite_an_earlier_one_and_are_capped() {
        let dir = tmp("rotate");
        let path = dir.join("desktop_settings.json");
        for n in 0..8 {
            std::fs::write(&path, format!("{{\"n\": {n}")).unwrap();
            assert!(super::back_up(&path).is_some());
            // The same content again is not copied twice.
            assert!(super::back_up(&path).is_some());
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            r#"{"n": 0"#,
            "the first backup is kept for good"
        );
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
            .collect();
        assert_eq!(kept.len(), 5);
        let newest = std::fs::read_to_string(dir.join("desktop_settings.json.bak.4")).unwrap();
        assert_eq!(newest, r#"{"n": 7"#, "the latest copy is always kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unreadable_settings_file_is_never_saved_over() {
        let dir = tmp("unreadable");
        // A directory where the file should be: `read` fails with an error other than NotFound.
        let path = dir.join("desktop_settings.json");
        std::fs::create_dir_all(&path).unwrap();
        let (prefs, notes) = DesktopPreferences::load_with_notes(&path);
        assert!(prefs.lock.password_hash.is_none());
        assert!(super::saves_blocked(&path));
        assert!(notes.join(" ").contains("could not be read"));
        // A new password does not lift this kind of block (the file may hold other settings).
        super::unblock_saves_after_new_password(&path);
        assert!(super::saves_blocked(&path));
        // Saving is refused, so the entry is untouched (it would be replaced by a file).
        prefs.save_to(&path);
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_file_is_a_normal_first_run_and_saves() {
        let dir = tmp("firstrun");
        let path = dir.join("desktop_settings.json");
        let prefs = DesktopPreferences::load_from(&path);
        assert!(!super::saves_blocked(&path));
        prefs.save_to(&path);
        assert!(path.is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dropped_list_and_map_entries_are_backed_up_even_when_the_parse_is_strict() {
        let dir = tmp("dropped");
        let path = dir.join("desktop_settings.json");
        // Parses strictly (the helpers skip what they do not know) yet loses an entry.
        let file = r#"{"list_columns": ["Name", "WarpFactor", "Size"], "shortcuts": {"FutureAction": {"key": "Z"}}}"#;
        std::fs::write(&path, file).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert_eq!(prefs.list_columns, [ListColumn::Name, ListColumn::Size]);
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            file
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The `ShortcutAction` of `d858214` and older, strict like their `DesktopPreferences`.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
    enum OlderShortcutAction {
        OpenViewer,
        ToggleViewerPane,
        DetachViewer,
        ToggleFullscreen,
        ToggleInspector,
        ToggleAssistant,
        ToggleCaptions,
        ToggleFavorite,
        QuickMove,
        ToggleLoupe,
        ToggleTheme,
        RotateImage,
        FlipHorizontal,
        ToggleSlideshow,
        CommandPalette,
        ToggleFilterBar,
        OpenSettings,
        ImportFiles,
        FocusSearch,
    }

    #[test]
    fn the_saved_file_stays_readable_for_the_previous_builds_strict_parse() {
        let mut prefs = DesktopPreferences::default();
        let chord = |key: &str| crate::state::KeyChord {
            key: key.to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        };
        prefs
            .shortcuts
            .insert(ShortcutAction::ToggleInspector, chord("P"));
        // What a swap with a newer action leaves behind, plus the newer actions' own bindings.
        prefs
            .shortcuts
            .insert(ShortcutAction::PickColor, chord("K"));
        prefs
            .shortcuts
            .insert(ShortcutAction::QuickSwitcher, chord("J"));
        prefs
            .shortcuts
            .insert(ShortcutAction::GridMoreColumns, chord("Q"));
        prefs.lock.password_hash = Some(HASH.to_string());
        let json = prefs.to_file_json().unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let strict: std::collections::BTreeMap<OlderShortcutAction, crate::state::KeyChord> =
            serde_json::from_value(value["shortcuts"].clone())
                .expect("the previous build parses `shortcuts` without error");
        assert_eq!(strict.len(), 1);
        // The newer bindings are not lost: this build reads them back from `shortcuts_v2`.
        assert_eq!(value["shortcuts_v2"].as_object().unwrap().len(), 3);
        let back = DesktopPreferences::from_json(&json).unwrap();
        assert_eq!(back.shortcuts, prefs.shortcuts);
        assert_eq!(back.lock.password_hash.as_deref(), Some(HASH));
    }

    #[test]
    fn shortcuts_round_trip_through_a_saved_file() {
        let dir = tmp("v2roundtrip");
        let path = dir.join("desktop_settings.json");
        let mut prefs = DesktopPreferences::default();
        prefs.shortcuts.insert(
            ShortcutAction::CropImage,
            crate::state::KeyChord {
                key: "X".into(),
                ctrl: false,
                shift: true,
                alt: false,
            },
        );
        prefs.save_to(&path);
        let loaded = DesktopPreferences::load_from(&path);
        assert_eq!(loaded.shortcuts, prefs.shortcuts);
        assert!(
            !dir.join("desktop_settings.json.bak").exists(),
            "a clean file needs no backup"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unknown_action_in_shortcuts_v2_is_backed_up() {
        let dir = tmp("v2dropped");
        let path = dir.join("desktop_settings.json");
        let file =
            r#"{"shortcuts_v2": {"ActionFromTheFuture": {"key": "Z"}, "CropImage": {"key": "X"}}}"#;
        std::fs::write(&path, file).unwrap();
        let prefs = DesktopPreferences::load_from(&path);
        assert!(prefs.shortcuts.contains_key(&ShortcutAction::CropImage));
        assert_eq!(
            std::fs::read_to_string(dir.join("desktop_settings.json.bak")).unwrap(),
            file
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rebinding_back_to_a_default_is_never_refused_by_a_reserved_chord() {
        // F2 / F10 / F11 and the plus alias are reserved for the window: no action may default
        // to one, or its default binding could not be restored.
        for action in ShortcutAction::ALL {
            let chord = action.default_chord();
            assert!(
                crate::shortcut_registry::builtin_owner(&chord).is_none(),
                "{action:?} defaults to {chord:?}, which belongs to the window"
            );
        }
    }
}
