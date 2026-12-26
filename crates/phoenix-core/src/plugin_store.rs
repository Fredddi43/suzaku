//! Multi-source plugin store and repository source catalog model.
//!
//! Users can register multiple plugin source JSON feeds (`<data_dir>/plugin_sources.json`).
//! Adding a source populates the Plugin Store catalog **without** auto-installing any plugin
//! unless the user explicitly enables `auto_install_on_add` (default `false`) and confirms it.
//! When two or more enabled sources provide the same `plugin.id`, [`aggregate_store_catalog`]
//! groups every source's offer together so the user can pick which source to install or switch
//! from.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atomic_fs::{self, WriteOptions};

/// Current schema version for plugin source JSON catalogs.
pub const PLUGIN_SOURCE_SCHEMA_VERSION: u32 = 1;

/// Filename persisted atomically inside `<data_dir>/`.
pub const PLUGIN_SOURCES_FILENAME: &str = "plugin_sources.json";

/// Maximum number of configured plugin sources per user.
pub const MAX_PLUGIN_SOURCES: usize = 50;

/// Maximum serialized size accepted for a single source JSON catalog (2 MiB).
pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;

/// Maximum serialized size accepted when reading `<data_dir>/plugin_sources.json` (16 MiB).
pub const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of plugin entries accepted in a single source catalog.
pub const MAX_CATALOG_ENTRIES: usize = 500;

/// Maximum serialized size accepted for a single plugin manifest written to disk (1 MiB).
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Maximum length of a plugin or source slug identifier.
pub const MAX_SLUG_LEN: usize = 64;

/// Built-in plugin IDs shipped with Suzaku Desktop that external sources may never shadow,
/// overwrite, or uninstall. Suzaku ships zero bundled plugins out of the box; all official
/// plugins (`funscript`, `wd3-auto-tagger`, `comfyui-prompt-extractor`, `batch-curation-macros`)
/// are installed from public sources such as `Fredddi43/suzaku-plugins`.
pub const RESERVED_BUILTIN_PLUGIN_IDS: [&str; 0] = [];

/// Valid `PluginCapability` variant names recognized by Suzaku Desktop's `PluginManifest`.
const KNOWN_PLUGIN_CAPABILITIES: [&str; 10] = [
    "ThemeOverride",
    "ToolbarAction",
    "InspectorPanel",
    "ContextMenu",
    "AutoTagger",
    "BatchMacro",
    "CommandHook",
    "WasmModule",
    "DeviceControl",
    "RunnerPanel",
];

const MAX_NAME_LEN: usize = 200;
const MAX_VERSION_LEN: usize = 64;
const MAX_DESCRIPTION_LEN: usize = 4_000;
const MAX_CAPABILITIES_PER_ENTRY: usize = 32;
const MAX_PERMISSIONS_PER_ENTRY: usize = 64;
/// Maximum number of arguments (including program name) accepted in an action's `command` array.
pub const MAX_COMMAND_ARGS: usize = 64;
/// Maximum byte length of any single program/argument string in an action's `command` array.
pub const MAX_COMMAND_ARG_LEN: usize = 4_096;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when `id` matches one of Suzaku Desktop's built-in plugin identifiers.
pub fn is_reserved_builtin_plugin_id(id: &str) -> bool {
    RESERVED_BUILTIN_PLUGIN_IDS.contains(&id)
}

/// Validates a safe plugin slug matching `^[a-z0-9][a-z0-9_-]{0,63}$` (strict parity with
/// Suzaku Desktop's plugin loader and `registry/schema.json` — no dots, path separators, or
/// leading `-`/`_`).
pub fn is_valid_plugin_id(id: &str) -> bool {
    is_valid_slug(id)
}

/// Validates a safe source identifier slug matching `^[a-z0-9][a-z0-9_-]{0,63}$`.
pub fn is_valid_source_id(id: &str) -> bool {
    is_valid_slug(id)
}

fn is_valid_slug(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SLUG_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Returns `true` when `hash` is a 64-character ASCII hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Computes the lowercase 64-character hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Strictly verifies `bytes` against an optional declared `expected` SHA-256 hex digest.
///
/// - `None`: no digest declared; returns `Ok(())`.
/// - `Some(raw)`: rejects empty, whitespace-only, or syntactically invalid digests, then compares
///   case-insensitively against [`sha256_hex`].
pub fn verify_sha256(expected: Option<&str>, bytes: &[u8], plugin_id: &str) -> Result<(), String> {
    let Some(raw) = expected else {
        return Ok(());
    };
    let trimmed = raw.trim();
    if !is_valid_sha256_hex(trimmed) {
        return Err(format!(
            "plugin `{plugin_id}` sha256 must be a non-empty 64-character hex digest"
        ));
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(trimmed) {
        return Err(format!(
            "sha256 mismatch for plugin `{plugin_id}`: expected {trimmed}, got {actual}"
        ));
    }
    Ok(())
}

/// Validates a host `actions[].command` array for safety and well-formedness.
///
/// An empty slice means the action does not invoke a host command and is accepted.
/// Non-empty commands must have a non-empty program name without leading/trailing whitespace,
/// control characters, NUL bytes, leading `-` flag prefixes, or `..` path traversal segments,
/// and all arguments must be bounded and free of control characters / NUL bytes.
pub fn validate_action_command(cmd: &[String]) -> Result<(), String> {
    if cmd.is_empty() {
        return Ok(());
    }
    if cmd.len() > MAX_COMMAND_ARGS {
        return Err(format!(
            "plugin action `command` exceeds maximum of {MAX_COMMAND_ARGS} arguments"
        ));
    }
    let program = &cmd[0];
    if program.trim().is_empty() || program != program.trim() {
        return Err(
            "plugin action `command` program must be non-empty without leading or trailing whitespace"
                .to_string(),
        );
    }
    if program.len() > MAX_COMMAND_ARG_LEN {
        return Err(format!(
            "plugin action `command` program exceeds {MAX_COMMAND_ARG_LEN} bytes"
        ));
    }
    if program.starts_with('-') {
        return Err("plugin action `command` program must not start with `-`".to_string());
    }
    if program.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(
            "plugin action `command` program must not contain control or NUL characters"
                .to_string(),
        );
    }
    if program.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(
            "plugin action `command` program must not contain `..` path traversal segments"
                .to_string(),
        );
    }
    for (idx, arg) in cmd.iter().enumerate().skip(1) {
        if arg.len() > MAX_COMMAND_ARG_LEN {
            return Err(format!(
                "plugin action `command` argument {idx} exceeds {MAX_COMMAND_ARG_LEN} bytes"
            ));
        }
        if arg.chars().any(|c| c == '\0' || c.is_control()) {
            return Err(format!(
                "plugin action `command` argument {idx} must not contain control or NUL characters"
            ));
        }
    }
    Ok(())
}

/// One host OS command action extracted from a verified plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedHostCommand {
    pub action_id: String,
    pub action_label: String,
    pub command: Vec<String>,
}

/// Verified capabilities and host commands extracted directly from a validated `plugin.json`
/// manifest (never trusting self-reported catalog metadata alone).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedManifestSummary {
    pub plugin_id: String,
    pub name: String,
    pub version: String,
    pub capabilities: Vec<String>,
    pub host_commands: Vec<VerifiedHostCommand>,
    pub has_command_hook: bool,
}

/// Validates a `plugin.json` JSON object (capabilities, `theme_override`, `actions`, safe `.wasm`
/// paths, safe host `command` arrays, and explicit `CommandHook` capability requirement whenever
/// any action declares a non-empty `command`) and returns its [`VerifiedManifestSummary`].
pub fn inspect_plugin_manifest_value(value: &Value) -> Result<VerifiedManifestSummary, String> {
    let Some(obj) = value.as_object() else {
        return Err("plugin manifest must be a JSON object".to_string());
    };
    let plugin_id = obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let mut capabilities = Vec::new();
    if let Some(caps_val) = obj.get("capabilities") {
        let Some(caps) = caps_val.as_array() else {
            return Err("plugin manifest `capabilities` must be an array".to_string());
        };
        if caps.len() > MAX_CAPABILITIES_PER_ENTRY {
            return Err("plugin manifest declares too many capabilities".to_string());
        }
        for cap in caps {
            let Some(cap_name) = cap.as_str() else {
                return Err("plugin manifest capability entries must be strings".to_string());
            };
            if !KNOWN_PLUGIN_CAPABILITIES.contains(&cap_name) {
                return Err(format!(
                    "unknown plugin capability `{cap_name}` in manifest"
                ));
            }
            if !capabilities.iter().any(|existing| existing == cap_name) {
                capabilities.push(cap_name.to_string());
            }
        }
    }
    let has_command_hook_cap = capabilities.iter().any(|c| c == "CommandHook");

    if let Some(theme_val) = obj.get("theme_override")
        && !theme_val.is_null()
    {
        let Some(theme_obj) = theme_val.as_object() else {
            return Err("plugin manifest `theme_override` must be an object".to_string());
        };
        for (k, v) in theme_obj {
            if !v.is_null() && !v.is_string() {
                return Err(format!(
                    "plugin manifest `theme_override.{k}` must be a string or null"
                ));
            }
        }
    }

    let mut host_commands = Vec::new();
    if let Some(actions_val) = obj.get("actions") {
        let Some(actions) = actions_val.as_array() else {
            return Err("plugin manifest `actions` must be an array".to_string());
        };
        for act in actions {
            let Some(act_obj) = act.as_object() else {
                return Err("plugin manifest action entry must be an object".to_string());
            };
            for req_field in ["id", "label", "description"] {
                if !act_obj
                    .get(req_field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Err(format!(
                        "plugin manifest action is missing non-empty string `{req_field}`"
                    ));
                }
            }
            let action_id = act_obj["id"].as_str().unwrap_or_default().to_string();
            let action_label = act_obj["label"].as_str().unwrap_or_default().to_string();
            if let Some(wasm_val) = act_obj.get("wasm")
                && !wasm_val.is_null()
            {
                let Some(wasm_path) = wasm_val.as_str() else {
                    return Err("plugin manifest action `wasm` must be a string".to_string());
                };
                if !is_safe_relative_plugin_path(wasm_path) {
                    return Err(format!(
                        "plugin manifest action `wasm` path `{wasm_path}` is not a safe relative path"
                    ));
                }
            }
            if let Some(cmd_val) = act_obj.get("command")
                && !cmd_val.is_null()
            {
                let Some(cmd_arr) = cmd_val.as_array() else {
                    return Err("plugin manifest action `command` must be an array".to_string());
                };
                let mut cmd = Vec::with_capacity(cmd_arr.len());
                for item in cmd_arr {
                    let Some(s) = item.as_str() else {
                        return Err(
                            "plugin manifest action `command` entries must be strings".to_string()
                        );
                    };
                    cmd.push(s.to_string());
                }
                if !cmd.is_empty() {
                    if !has_command_hook_cap {
                        return Err(format!(
                            "plugin manifest action `{action_id}` declares a host `command` but manifest does not declare the `CommandHook` capability"
                        ));
                    }
                    validate_action_command(&cmd)?;
                    host_commands.push(VerifiedHostCommand {
                        action_id,
                        action_label,
                        command: cmd,
                    });
                }
            }
        }
    }

    Ok(VerifiedManifestSummary {
        plugin_id,
        name,
        version,
        has_command_hook: has_command_hook_cap || !host_commands.is_empty(),
        capabilities,
        host_commands,
    })
}

/// Returns `true` when `raw` looks like an `https://` URL without control characters or whitespace.
pub fn is_https_url_syntax(raw: &str) -> bool {
    is_scheme_url_syntax(raw, false)
}

/// Returns `true` when `raw` looks like an `http://` or `https://` URL without control characters
/// or whitespace.
fn is_http_or_https_url_syntax(raw: &str) -> bool {
    is_scheme_url_syntax(raw, true)
}

fn is_scheme_url_syntax(raw: &str, allow_http: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return false;
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if allow_http && let Some(r) = lower.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.is_empty()
}

/// Validates a relative path inside a plugin directory (e.g. a `.wasm` module reference).
fn is_safe_relative_plugin_path(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 512
        || raw.starts_with(['/', '\\'])
        || raw.contains('\\')
        || raw.contains(':')
        || raw.chars().any(|c| c.is_control())
    {
        return false;
    }
    raw.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Error returned by the shared, containment-checked disk install/uninstall helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskOpError {
    BadRequest(String),
    Forbidden(String),
    Internal(String),
}

impl fmt::Display for DiskOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(msg) | Self::Forbidden(msg) | Self::Internal(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DiskOpError {}

/// Plugin source JSON feed schema fetched from a configured repository URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSourceCatalog {
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default)]
    pub plugins: Vec<StorePluginEntry>,
}

/// One plugin entry advertised inside a [`PluginSourceCatalog`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorePluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_suzaku_version: Option<String>,
}

impl PluginSourceCatalog {
    /// Parses UTF-8 JSON bytes into a [`PluginSourceCatalog`] and validates every field and bound.
    pub fn parse_and_validate(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err("plugin source catalog is empty".to_string());
        }
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(format!(
                "plugin source catalog exceeds the {} byte limit",
                MAX_CATALOG_BYTES
            ));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|_| "plugin source catalog must be valid UTF-8 JSON".to_string())?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let catalog: Self = serde_json::from_str(text)
            .map_err(|err| format!("plugin source catalog is not valid JSON: {err}"))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Validates schema version, bounds, duplicate IDs, and every plugin entry.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != PLUGIN_SOURCE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported plugin source catalog version {} (expected {})",
                self.version, PLUGIN_SOURCE_SCHEMA_VERSION
            ));
        }
        let name = self.name.trim();
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err("plugin source catalog name must be 1..=200 characters".to_string());
        }
        if let Some(ref desc) = self.description
            && desc.len() > MAX_DESCRIPTION_LEN
        {
            return Err("plugin source catalog description is too long".to_string());
        }
        if let Some(ref homepage) = self.homepage
            && !homepage.trim().is_empty()
            && !is_http_or_https_url_syntax(homepage)
        {
            return Err("plugin source catalog homepage must be an http(s) URL".to_string());
        }
        if self.plugins.len() > MAX_CATALOG_ENTRIES {
            return Err(format!(
                "plugin source catalog contains {} entries (maximum is {})",
                self.plugins.len(),
                MAX_CATALOG_ENTRIES
            ));
        }

        let mut seen_ids = HashSet::with_capacity(self.plugins.len());
        for entry in &self.plugins {
            entry.validate()?;
            if !seen_ids.insert(entry.id.as_str()) {
                return Err(format!(
                    "plugin source catalog contains duplicate plugin id `{}`",
                    entry.id
                ));
            }
        }
        Ok(())
    }
}

impl StorePluginEntry {
    /// Validates an individual catalog plugin entry.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_plugin_id(&self.id) {
            return Err(format!(
                "invalid plugin id `{}` (must match ^[a-z0-9][a-z0-9_-]{{0,63}}$ with no dots or path traversal)",
                self.id
            ));
        }
        if is_reserved_builtin_plugin_id(&self.id) {
            return Err(format!(
                "plugin id `{}` is reserved by a built-in Suzaku plugin",
                self.id
            ));
        }
        if self.name.trim().is_empty() || self.name.len() > MAX_NAME_LEN {
            return Err(format!(
                "plugin `{}` has an empty or oversized name",
                self.id
            ));
        }
        if self.version.trim().is_empty() || self.version.len() > MAX_VERSION_LEN {
            return Err(format!(
                "plugin `{}` has an empty or oversized version",
                self.id
            ));
        }
        if self.description.len() > MAX_DESCRIPTION_LEN {
            return Err(format!(
                "plugin `{}` description exceeds maximum length",
                self.id
            ));
        }
        if self.author.len() > MAX_NAME_LEN {
            return Err(format!(
                "plugin `{}` author exceeds maximum length",
                self.id
            ));
        }
        if let Some(ref homepage) = self.homepage
            && !homepage.trim().is_empty()
            && !is_http_or_https_url_syntax(homepage)
        {
            return Err(format!(
                "plugin `{}` homepage must be an http(s) URL",
                self.id
            ));
        }
        if self.capabilities.len() > MAX_CAPABILITIES_PER_ENTRY {
            return Err(format!(
                "plugin `{}` declares too many capabilities",
                self.id
            ));
        }
        if self.permissions.len() > MAX_PERMISSIONS_PER_ENTRY {
            return Err(format!(
                "plugin `{}` declares too many permissions",
                self.id
            ));
        }
        let has_manifest_url = self
            .manifest_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let has_inline_manifest = self.manifest.is_some();
        if !has_manifest_url && !has_inline_manifest {
            return Err(format!(
                "plugin `{}` must provide either `manifest_url` or an inline `manifest`",
                self.id
            ));
        }
        if let Some(ref url) = self.manifest_url
            && !url.trim().is_empty()
            && !is_http_or_https_url_syntax(url)
        {
            return Err(format!(
                "plugin `{}` manifest_url must be an http(s) URL",
                self.id
            ));
        }
        if let Some(ref manifest) = self.manifest {
            let Some(obj) = manifest.as_object() else {
                return Err(format!(
                    "plugin `{}` inline manifest must be a JSON object",
                    self.id
                ));
            };
            if let Some(mid) = obj.get("id")
                && mid.as_str() != Some(self.id.as_str())
            {
                return Err(format!(
                    "plugin `{}` inline manifest id does not match catalog entry id",
                    self.id
                ));
            }
            inspect_plugin_manifest_value(manifest)
                .map_err(|err| format!("plugin `{}` inline manifest invalid: {err}", self.id))?;
        }
        if let Some(ref hash) = self.sha256
            && !is_valid_sha256_hex(hash.trim())
        {
            return Err(format!(
                "plugin `{}` sha256 must be a 64-character hex digest",
                self.id
            ));
        }
        if let Some(ref min_ver) = self.min_suzaku_version
            && min_ver.len() > MAX_VERSION_LEN
        {
            return Err(format!(
                "plugin `{}` min_suzaku_version exceeds maximum length",
                self.id
            ));
        }
        Ok(())
    }
}

/// Validates and normalizes a declarative `plugin.json` manifest before writing it into
/// `<data_dir>/plugins/<plugin_id>/plugin.json`, checking schema compatibility with Suzaku
/// Desktop's `PluginManifest` loader.
pub fn prepare_plugin_manifest_json(
    entry: &StorePluginEntry,
    fetched_manifest: Option<Value>,
) -> Result<Vec<u8>, String> {
    if !is_valid_plugin_id(&entry.id) {
        return Err(format!("invalid plugin id `{}`", entry.id));
    }
    if is_reserved_builtin_plugin_id(&entry.id) {
        return Err(format!(
            "plugin id `{}` is reserved by a built-in Suzaku plugin",
            entry.id
        ));
    }
    let raw = fetched_manifest
        .or_else(|| entry.manifest.clone())
        .ok_or_else(|| {
            format!(
                "plugin `{}` has neither a fetched manifest nor an inline manifest",
                entry.id
            )
        })?;
    let mut obj = match raw {
        Value::Object(map) => map,
        _ => return Err("plugin manifest must be a JSON object".to_string()),
    };

    match obj.get("id") {
        Some(Value::String(id)) if id == &entry.id => {}
        Some(_) => {
            return Err(format!(
                "plugin manifest id does not match expected id `{}`",
                entry.id
            ));
        }
        None => {
            obj.insert("id".to_string(), Value::String(entry.id.clone()));
        }
    }

    let ensure_str =
        |map: &mut serde_json::Map<String, Value>, key: &str, fallback: &str| match map.get(key) {
            Some(Value::String(s)) if !s.trim().is_empty() => Ok(()),
            Some(Value::String(_)) | None => {
                map.insert(key.to_string(), Value::String(fallback.to_string()));
                Ok(())
            }
            Some(_) => Err(format!("plugin manifest field `{key}` must be a string")),
        };
    ensure_str(&mut obj, "name", &entry.name)?;
    ensure_str(&mut obj, "version", &entry.version)?;
    ensure_str(&mut obj, "author", &entry.author)?;
    ensure_str(&mut obj, "description", &entry.description)?;

    let normalized = Value::Object(obj);
    inspect_plugin_manifest_value(&normalized)?;

    let pretty = serde_json::to_vec_pretty(&normalized)
        .map_err(|err| format!("failed to serialize plugin manifest: {err}"))?;
    if pretty.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "plugin manifest exceeds the {} byte limit",
            MAX_MANIFEST_BYTES
        ));
    }
    Ok(pretty)
}

fn ensure_regular_plugins_root(
    data_dir: &Path,
    create: bool,
) -> Result<Option<PathBuf>, DiskOpError> {
    let plugins_root = data_dir.join("plugins");
    match fs::symlink_metadata(&plugins_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(DiskOpError::Forbidden(
                    "plugins directory must be a regular directory".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !create {
                return Ok(None);
            }
            fs::create_dir_all(&plugins_root).map_err(|err| {
                DiskOpError::Internal(format!("failed to create plugins dir: {err}"))
            })?;
        }
        Err(err) => {
            return Err(DiskOpError::Internal(format!(
                "failed to inspect plugins dir: {err}"
            )));
        }
    }
    let canon_root = fs::canonicalize(&plugins_root).map_err(|err| {
        DiskOpError::Internal(format!("failed to canonicalize plugins dir: {err}"))
    })?;
    Ok(Some(canon_root))
}

fn verify_contained_child(canon_root: &Path, target: &Path) -> Result<PathBuf, DiskOpError> {
    let canon_target = fs::canonicalize(target).map_err(|err| {
        DiskOpError::Internal(format!("failed to canonicalize plugin dir: {err}"))
    })?;
    if canon_target.parent() != Some(canon_root)
        || !canon_target.starts_with(canon_root)
        || canon_target == canon_root
    {
        return Err(DiskOpError::Forbidden(
            "plugin directory escaped the plugins folder".to_string(),
        ));
    }
    Ok(canon_target)
}

fn unique_installing_dir(canon_root: &Path, tag: &str, plugin_id: &str) -> PathBuf {
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    // Prefix `.installing-` matches Suzaku Desktop's disk plugin scanner skip filter.
    canon_root.join(format!(
        ".installing-{tag}-{plugin_id}-{}-{seq}-{nanos}",
        std::process::id()
    ))
}

/// Atomically installs `manifest_bytes` into `<data_dir>/plugins/<plugin_id>/plugin.json` using
/// strict slug & reserved-ID validation, symlink refusal on `plugins/`, `<plugin_id>/`, and
/// `plugin.json`, canonical containment, and clean directory replacement so switching sources
/// never leaves stale sibling files from a previous source.
pub fn install_plugin_manifest_to_disk(
    data_dir: &Path,
    plugin_id: &str,
    manifest_bytes: &[u8],
) -> Result<PathBuf, DiskOpError> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(DiskOpError::BadRequest(format!(
            "invalid plugin id `{plugin_id}`"
        )));
    }
    if is_reserved_builtin_plugin_id(plugin_id) {
        return Err(DiskOpError::Forbidden(format!(
            "plugin id `{plugin_id}` is reserved by a built-in Suzaku plugin"
        )));
    }
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(DiskOpError::BadRequest(format!(
            "plugin manifest exceeds the {MAX_MANIFEST_BYTES} byte limit"
        )));
    }

    let canon_root = ensure_regular_plugins_root(data_dir, true)?
        .ok_or_else(|| DiskOpError::Internal("plugins directory unavailable".to_string()))?;
    let target_dir = canon_root.join(plugin_id);

    let target_exists = match fs::symlink_metadata(&target_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(DiskOpError::Forbidden(
                    "refusing to write into a symlinked or non-directory plugin path".to_string(),
                ));
            }
            let canon_target = verify_contained_child(&canon_root, &target_dir)?;
            let existing_manifest = canon_target.join("plugin.json");
            if let Ok(m_meta) = fs::symlink_metadata(&existing_manifest)
                && m_meta.file_type().is_symlink()
            {
                return Err(DiskOpError::Forbidden(
                    "refusing to overwrite a symlinked plugin.json".to_string(),
                ));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            return Err(DiskOpError::Internal(format!(
                "failed to inspect plugin dir: {err}"
            )));
        }
    };

    // Stage into a fresh `.installing-*` directory and swap cleanly so switching sources never
    // leaves stale sibling scripts/wasm files behind.
    let stage_dir = unique_installing_dir(&canon_root, "stage", plugin_id);
    fs::create_dir(&stage_dir)
        .map_err(|err| DiskOpError::Internal(format!("failed to create staging dir: {err}")))?;
    let staged_manifest = stage_dir.join("plugin.json");
    if let Err(err) = atomic_fs::write(&staged_manifest, manifest_bytes, WriteOptions::DURABLE) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(DiskOpError::Internal(format!(
            "failed to write staged plugin.json: {err}"
        )));
    }

    if target_exists {
        let backup_dir = unique_installing_dir(&canon_root, "old", plugin_id);
        if let Err(err) = fs::rename(&target_dir, &backup_dir) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(DiskOpError::Internal(format!(
                "failed to stage replacement of plugin directory: {err}"
            )));
        }
        if let Err(err) = fs::rename(&stage_dir, &target_dir) {
            // Roll back to the previous plugin directory on swap failure.
            let _ = fs::rename(&backup_dir, &target_dir);
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(DiskOpError::Internal(format!(
                "failed to commit plugin directory: {err}"
            )));
        }
        let _ = fs::remove_dir_all(&backup_dir);
    } else if let Err(err) = fs::rename(&stage_dir, &target_dir) {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(DiskOpError::Internal(format!(
            "failed to commit plugin directory: {err}"
        )));
    }

    let _ = atomic_fs::sync_directory(&canon_root);
    Ok(target_dir.join("plugin.json"))
}

/// Removes `<data_dir>/plugins/<plugin_id>` after strict slug, reserved-ID, symlink, and
/// canonical containment checks. Returns `Ok(true)` if removed, `Ok(false)` if absent.
pub fn uninstall_plugin_from_disk(data_dir: &Path, plugin_id: &str) -> Result<bool, DiskOpError> {
    if !is_valid_plugin_id(plugin_id) {
        return Err(DiskOpError::BadRequest(format!(
            "invalid plugin id `{plugin_id}`"
        )));
    }
    if is_reserved_builtin_plugin_id(plugin_id) {
        return Err(DiskOpError::Forbidden(format!(
            "plugin id `{plugin_id}` is reserved by a built-in Suzaku plugin"
        )));
    }
    let Some(canon_root) = ensure_regular_plugins_root(data_dir, false)? else {
        return Ok(false);
    };
    let target_dir = canon_root.join(plugin_id);
    match fs::symlink_metadata(&target_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DiskOpError::Forbidden(
                    "refusing to remove a symlinked plugin directory".to_string(),
                ));
            }
            if !meta.is_dir() {
                return Err(DiskOpError::BadRequest(
                    "plugin target path is not a directory".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(DiskOpError::Internal(format!(
                "failed to inspect plugin dir: {err}"
            )));
        }
    }

    let canon_target = verify_contained_child(&canon_root, &target_dir)?;
    fs::remove_dir_all(&canon_target).map_err(|err| {
        DiskOpError::Internal(format!("failed to remove plugin directory: {err}"))
    })?;
    Ok(true)
}

/// One user-configured plugin source feed stored in `<data_dir>/plugin_sources.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSourceRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub added_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fetched_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_catalog: Option<PluginSourceCatalog>,
}

/// Tracks which configured source a currently installed plugin came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginOrigin {
    pub source_id: String,
    pub source_name: String,
    pub version: String,
    pub installed_at_ms: i64,
}

fn default_config_version() -> u32 {
    PLUGIN_SOURCE_SCHEMA_VERSION
}

/// Persistent multi-source plugin configuration stored atomically at `<data_dir>/plugin_sources.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSourceConfig {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub sources: Vec<PluginSourceRecord>,
    #[serde(default)]
    pub installed_sources: BTreeMap<String, InstalledPluginOrigin>,
    /// Adding a source JSON populates the store only and NEVER auto-installs plugins unless
    /// the user explicitly turns this setting on (default `false`).
    #[serde(default)]
    pub auto_install_on_add: bool,
}

impl Default for PluginSourceConfig {
    fn default() -> Self {
        Self {
            version: PLUGIN_SOURCE_SCHEMA_VERSION,
            sources: Vec::new(),
            installed_sources: BTreeMap::new(),
            auto_install_on_add: false,
        }
    }
}

/// Canonical path to `<data_dir>/plugin_sources.json`.
pub fn plugin_sources_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PLUGIN_SOURCES_FILENAME)
}

fn quarantine_corrupt_config(path: &Path) -> Option<PathBuf> {
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let quarantine = path.with_file_name(format!(
        "plugin_sources.corrupt-{}-{seq}-{nanos}.json",
        std::process::id()
    ));
    if fs::rename(path, &quarantine).is_ok() {
        Some(quarantine)
    } else {
        None
    }
}

impl PluginSourceConfig {
    /// Validates loaded config invariants (`version`, max sources, source IDs/URLs, plugin IDs).
    pub fn validate(&self) -> Result<(), String> {
        if self.version != PLUGIN_SOURCE_SCHEMA_VERSION {
            return Err(format!(
                "unsupported plugin source config version {} (expected {})",
                self.version, PLUGIN_SOURCE_SCHEMA_VERSION
            ));
        }
        if self.sources.len() > MAX_PLUGIN_SOURCES {
            return Err(format!(
                "plugin source config has {} sources (maximum is {})",
                self.sources.len(),
                MAX_PLUGIN_SOURCES
            ));
        }
        let mut seen_ids = HashSet::with_capacity(self.sources.len());
        let mut seen_urls = HashSet::with_capacity(self.sources.len());
        for src in &self.sources {
            if !is_valid_source_id(&src.id) {
                return Err(format!("invalid source id `{}` in config", src.id));
            }
            if !seen_ids.insert(src.id.as_str()) {
                return Err(format!("duplicate source id `{}` in config", src.id));
            }
            if !is_http_or_https_url_syntax(&src.url) {
                return Err(format!("invalid source URL `{}` in config", src.url));
            }
            if !seen_urls.insert(src.url.trim()) {
                return Err(format!("duplicate source URL `{}` in config", src.url));
            }
            if let Some(ref cat) = src.cached_catalog {
                cat.validate()?;
            }
        }
        for (pid, origin) in &self.installed_sources {
            if !is_valid_plugin_id(pid) || is_reserved_builtin_plugin_id(pid) {
                return Err(format!(
                    "invalid or reserved installed plugin id `{pid}` in config"
                ));
            }
            if !is_valid_source_id(&origin.source_id) {
                return Err(format!(
                    "invalid installed origin source_id `{}` in config",
                    origin.source_id
                ));
            }
        }
        Ok(())
    }

    /// Loads `<data_dir>/plugin_sources.json`, refusing symlinks/non-regular files, bounding reads
    /// to [`MAX_CONFIG_BYTES`], validating invariants, and quarantining corrupt or oversized
    /// regular files so routes recover cleanly to [`Self::default`] instead of failing permanently.
    pub fn load_with_recovery(data_dir: &Path) -> Result<(Self, Option<PathBuf>), String> {
        let path = plugin_sources_path(data_dir);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Self::default(), None));
            }
            Err(err) => {
                return Err(format!(
                    "failed to inspect {}: {err}",
                    PLUGIN_SOURCES_FILENAME
                ));
            }
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "{} must be a regular file, not a symlink or directory",
                PLUGIN_SOURCES_FILENAME
            ));
        }
        if meta.len() > MAX_CONFIG_BYTES as u64 {
            let quarantined = quarantine_corrupt_config(&path);
            return Ok((Self::default(), quarantined));
        }

        let file = File::open(&path)
            .map_err(|err| format!("failed to open {}: {err}", PLUGIN_SOURCES_FILENAME))?;
        let mut raw_bytes = Vec::new();
        file.take((MAX_CONFIG_BYTES as u64).saturating_add(1))
            .read_to_end(&mut raw_bytes)
            .map_err(|err| format!("failed to read {}: {err}", PLUGIN_SOURCES_FILENAME))?;

        if raw_bytes.len() > MAX_CONFIG_BYTES {
            let quarantined = quarantine_corrupt_config(&path);
            return Ok((Self::default(), quarantined));
        }

        let parsed = std::str::from_utf8(&raw_bytes)
            .ok()
            .map(|text| text.strip_prefix('\u{feff}').unwrap_or(text))
            .and_then(|text| serde_json::from_str::<Self>(text).ok())
            .filter(|cfg| cfg.validate().is_ok());

        match parsed {
            Some(config) => Ok((config, None)),
            None => {
                let quarantined = quarantine_corrupt_config(&path);
                Ok((Self::default(), quarantined))
            }
        }
    }

    /// Loads `<data_dir>/plugin_sources.json` via [`Self::load_with_recovery`].
    pub fn load(data_dir: &Path) -> Result<Self, String> {
        let (config, _quarantined) = Self::load_with_recovery(data_dir)?;
        Ok(config)
    }

    /// Atomically persists `<data_dir>/plugin_sources.json` using crash-safe temp-file + rename,
    /// refusing to overwrite a symlinked destination.
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        self.validate()?;
        let path = plugin_sources_path(data_dir);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(format!(
                "refusing to overwrite non-regular {}",
                PLUGIN_SOURCES_FILENAME
            ));
        }
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("failed to serialize plugin source config: {err}"))?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "{} exceeds the {} byte limit",
                PLUGIN_SOURCES_FILENAME, MAX_CONFIG_BYTES
            ));
        }
        atomic_fs::write(&path, &bytes, WriteOptions::DURABLE.create_parent())
            .map_err(|err| format!("failed to save {}: {err}", PLUGIN_SOURCES_FILENAME))
    }

    /// Finds a configured source by its identifier.
    pub fn find_source(&self, source_id: &str) -> Option<&PluginSourceRecord> {
        self.sources.iter().find(|s| s.id == source_id)
    }

    /// Finds a mutable configured source by its identifier.
    pub fn find_source_mut(&mut self, source_id: &str) -> Option<&mut PluginSourceRecord> {
        self.sources.iter_mut().find(|s| s.id == source_id)
    }

    /// Finds a configured source by exact URL (trimmed).
    pub fn find_source_by_url(&self, url: &str) -> Option<&PluginSourceRecord> {
        let needle = url.trim();
        self.sources.iter().find(|s| s.url.trim() == needle)
    }

    /// Generates a unique, valid slug source id derived from `hint` (e.g. catalog name or URL).
    pub fn generate_source_id(&self, hint: &str) -> String {
        let mut base = String::new();
        let mut prev_sep = false;
        for ch in hint.chars() {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
                base.push(lower);
                prev_sep = false;
            } else if matches!(lower, '-' | '_' | ' ' | '.' | '/') && !base.is_empty() && !prev_sep
            {
                base.push('-');
                prev_sep = true;
            }
            if base.len() >= 48 {
                break;
            }
        }
        while base.ends_with(['-', '_']) {
            base.pop();
        }
        if base.is_empty() || !is_valid_source_id(&base) {
            base = "source".to_string();
        }
        if self.find_source(&base).is_none() {
            return base;
        }
        for n in 2u32..10_000 {
            let suffix = format!("-{n}");
            let prefix_len = MAX_SLUG_LEN.saturating_sub(suffix.len()).min(base.len());
            let mut candidate = base[..prefix_len].trim_end_matches(['-', '_']).to_string();
            if candidate.is_empty() {
                candidate = "source".to_string();
            }
            candidate.push_str(&suffix);
            if is_valid_source_id(&candidate) && self.find_source(&candidate).is_none() {
                return candidate;
            }
        }
        format!("source-{}", self.sources.len() + 1)
    }

    /// Adds a new source record while enforcing [`MAX_PLUGIN_SOURCES`] and uniqueness.
    pub fn add_source(&mut self, record: PluginSourceRecord) -> Result<(), String> {
        if self.sources.len() >= MAX_PLUGIN_SOURCES {
            return Err(format!(
                "cannot add more than {} plugin sources",
                MAX_PLUGIN_SOURCES
            ));
        }
        if !is_valid_source_id(&record.id) {
            return Err(format!("invalid source id `{}`", record.id));
        }
        if self.find_source(&record.id).is_some() {
            return Err(format!("plugin source `{}` already exists", record.id));
        }
        if self.find_source_by_url(&record.url).is_some() {
            return Err(format!(
                "plugin source URL `{}` is already added",
                record.url
            ));
        }
        self.sources.push(record);
        Ok(())
    }

    /// Removes a source record by id without touching already-installed plugins.
    pub fn remove_source(&mut self, source_id: &str) -> Option<PluginSourceRecord> {
        let idx = self.sources.iter().position(|s| s.id == source_id)?;
        Some(self.sources.remove(idx))
    }

    /// Enables or disables an existing source.
    pub fn set_source_enabled(
        &mut self,
        source_id: &str,
        enabled: bool,
    ) -> Result<&PluginSourceRecord, String> {
        let source = self
            .find_source_mut(source_id)
            .ok_or_else(|| format!("plugin source `{source_id}` not found"))?;
        source.enabled = enabled;
        Ok(source)
    }

    /// Looks up a specific `(source, entry)` offer for installing `plugin_id` from `source_id`.
    pub fn find_offer(
        &self,
        plugin_id: &str,
        source_id: &str,
    ) -> Option<(&PluginSourceRecord, &StorePluginEntry)> {
        let source = self.find_source(source_id)?;
        let catalog = source.cached_catalog.as_ref()?;
        let entry = catalog.plugins.iter().find(|p| p.id == plugin_id)?;
        Some((source, entry))
    }
}

/// One source's offer for a plugin ID inside [`AggregatedStorePlugin`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSourceOffer {
    pub source_id: String,
    pub source_name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    pub entry: StorePluginEntry,
}

/// A plugin aggregated across all enabled configured sources.
///
/// When 2 or more enabled sources provide the same `id`, `offers` contains every source's offer
/// so the UI and API let the user pick which source to install or switch from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregatedStorePlugin {
    pub id: String,
    pub name: String,
    pub description: String,
    pub offers: Vec<PluginSourceOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_from: Option<InstalledPluginOrigin>,
}

impl AggregatedStorePlugin {
    /// Returns `true` when two or more enabled sources provide this plugin ID.
    pub fn has_multiple_sources(&self) -> bool {
        self.offers.len() > 1
    }
}

/// Groups entries across all enabled sources by `plugin.id`, surfacing every duplicate-ID offer
/// alongside the current `installed_from` state.
pub fn aggregate_store_catalog(config: &PluginSourceConfig) -> Vec<AggregatedStorePlugin> {
    let mut grouped: BTreeMap<String, AggregatedStorePlugin> = BTreeMap::new();

    for source in config.sources.iter().filter(|s| s.enabled) {
        let Some(catalog) = source.cached_catalog.as_ref() else {
            continue;
        };
        let source_display_name = if source.name.trim().is_empty() {
            catalog.name.clone()
        } else {
            source.name.clone()
        };
        for entry in &catalog.plugins {
            if !is_valid_plugin_id(&entry.id) || is_reserved_builtin_plugin_id(&entry.id) {
                continue;
            }
            let offer = PluginSourceOffer {
                source_id: source.id.clone(),
                source_name: source_display_name.clone(),
                version: entry.version.clone(),
                sha256: entry.sha256.clone(),
                capabilities: entry.capabilities.clone(),
                permissions: entry.permissions.clone(),
                entry: entry.clone(),
            };
            grouped
                .entry(entry.id.clone())
                .and_modify(|agg| {
                    if agg.description.trim().is_empty() && !entry.description.trim().is_empty() {
                        agg.description = entry.description.clone();
                    }
                    agg.offers.push(offer.clone());
                })
                .or_insert_with(|| AggregatedStorePlugin {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    description: entry.description.clone(),
                    offers: vec![offer],
                    installed_from: config.installed_sources.get(&entry.id).cloned(),
                });
        }
    }

    grouped.into_values().collect()
}

/// Snapshot returned by `GET /api/plugins/store` and consumed by desktop Settings → Plugins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginStoreSnapshot {
    pub sources: Vec<PluginSourceRecord>,
    pub auto_install_on_add: bool,
    pub installed_sources: BTreeMap<String, InstalledPluginOrigin>,
    pub plugins: Vec<AggregatedStorePlugin>,
}

impl PluginStoreSnapshot {
    pub fn from_config(config: &PluginSourceConfig) -> Self {
        Self {
            sources: config.sources.clone(),
            auto_install_on_add: config.auto_install_on_add,
            installed_sources: config.installed_sources.clone(),
            plugins: aggregate_store_catalog(config),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_entry(id: &str, version: &str) -> StorePluginEntry {
        StorePluginEntry {
            id: id.to_string(),
            name: format!("Plugin {id}"),
            version: version.to_string(),
            description: format!("Description for {id}"),
            author: "Author".to_string(),
            homepage: Some("https://example.com/plugin".to_string()),
            capabilities: vec!["ToolbarAction".to_string()],
            permissions: vec!["library:read".to_string()],
            manifest_url: Some(format!("https://example.com/plugins/{id}/plugin.json")),
            manifest: None,
            sha256: Some("a".repeat(64)),
            min_suzaku_version: Some("0.1.0".to_string()),
        }
    }

    fn sample_catalog(name: &str, plugins: Vec<StorePluginEntry>) -> PluginSourceCatalog {
        PluginSourceCatalog {
            version: PLUGIN_SOURCE_SCHEMA_VERSION,
            name: name.to_string(),
            description: Some("Test catalog".to_string()),
            homepage: Some("https://example.com".to_string()),
            plugins,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "phoenix-plugin-store-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validates_safe_plugin_ids_and_rejects_dots_and_path_traversal() {
        for ok in [
            "a",
            "0",
            "my-plugin",
            "tagger_v2",
            "a0_-z9",
            &"a".repeat(64),
        ] {
            assert!(is_valid_plugin_id(ok), "expected valid id: {ok}");
        }
        for bad in [
            "",
            ".hidden",
            "..",
            "../evil",
            "foo/../bar",
            "foo..bar",
            "com.example.dotted",
            "foo.bar",
            "foo/bar",
            "foo\\bar",
            "trailing.",
            "-leading-dash",
            "_leading-underscore",
            "UpperCase",
            "has space",
            "has\0null",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_plugin_id(bad), "expected rejected id: {bad}");
        }
    }

    #[test]
    fn allows_previously_bundled_plugin_ids_while_enforcing_slug_security() {
        let dir = TempDir::new("unbundled");
        assert!(RESERVED_BUILTIN_PLUGIN_IDS.is_empty());
        for id in [
            "comfyui-prompt-extractor",
            "wd3-auto-tagger",
            "batch-curation-macros",
            "funscript",
        ] {
            assert!(!is_reserved_builtin_plugin_id(id));
            let entry = sample_entry(id, "1.0.0");
            entry
                .validate()
                .unwrap_or_else(|e| panic!("{id} must pass validate: {e}"));
            let bytes = prepare_plugin_manifest_json(&entry, Some(json!({ "id": id })))
                .unwrap_or_else(|e| panic!("{id} must pass prepare_plugin_manifest_json: {e}"));
            let installed = install_plugin_manifest_to_disk(&dir.0, id, &bytes)
                .unwrap_or_else(|e| panic!("{id} must install to disk: {e}"));
            assert!(installed.is_file());
            assert!(
                uninstall_plugin_from_disk(&dir.0, id)
                    .unwrap_or_else(|e| panic!("{id} must uninstall cleanly: {e}"))
            );
            assert!(!installed.exists());
        }
    }

    #[test]
    fn catalog_parse_and_validate_enforces_schema_and_bounds() {
        let valid = sample_catalog("Official", vec![sample_entry("tag-helper", "1.0.0")]);
        let bytes = serde_json::to_vec(&valid).unwrap();
        let parsed = PluginSourceCatalog::parse_and_validate(&bytes).unwrap();
        assert_eq!(parsed, valid);

        // Wrong schema version
        let mut wrong_ver = valid.clone();
        wrong_ver.version = 2;
        assert!(wrong_ver.validate().is_err());

        // Path traversal or dotted plugin ID
        assert!(
            sample_catalog("Evil", vec![sample_entry("../escape", "1.0.0")])
                .validate()
                .is_err()
        );
        assert!(
            sample_catalog("Dotted", vec![sample_entry("com.example.plug", "1.0.0")])
                .validate()
                .is_err()
        );

        // Duplicate plugin ID within one catalog
        let dup = sample_catalog(
            "Dup",
            vec![
                sample_entry("same-id", "1.0.0"),
                sample_entry("same-id", "2.0.0"),
            ],
        );
        assert!(dup.validate().is_err());

        // Oversized catalog bytes
        let oversized = vec![b' '; MAX_CATALOG_BYTES + 1];
        assert!(PluginSourceCatalog::parse_and_validate(&oversized).is_err());

        // Too many entries
        let many: Vec<_> = (0..=MAX_CATALOG_ENTRIES)
            .map(|i| sample_entry(&format!("p-{i}"), "1.0.0"))
            .collect();
        assert!(sample_catalog("TooMany", many).validate().is_err());

        // Invalid sha256
        let mut bad_hash = sample_entry("good-id", "1.0.0");
        bad_hash.sha256 = Some("not-a-sha256".to_string());
        assert!(bad_hash.validate().is_err());

        // Missing both manifest_url and inline manifest
        let mut no_manifest = sample_entry("good-id", "1.0.0");
        no_manifest.manifest_url = None;
        no_manifest.manifest = None;
        assert!(no_manifest.validate().is_err());

        // Non-http manifest_url
        let mut file_url = sample_entry("good-id", "1.0.0");
        file_url.manifest_url = Some("file:///etc/passwd".to_string());
        assert!(file_url.validate().is_err());
    }

    #[test]
    fn auto_install_on_add_defaults_to_false() {
        let cfg = PluginSourceConfig::default();
        assert!(!cfg.auto_install_on_add);

        let parsed: PluginSourceConfig = serde_json::from_str("{}").unwrap();
        assert!(!parsed.auto_install_on_add);
        assert_eq!(parsed.version, PLUGIN_SOURCE_SCHEMA_VERSION);
    }

    #[test]
    fn aggregates_duplicate_plugin_ids_across_enabled_sources() {
        let mut cfg = PluginSourceConfig::default();
        cfg.add_source(PluginSourceRecord {
            id: "official".to_string(),
            name: "Official Repo".to_string(),
            url: "https://official.example/plugins.json".to_string(),
            enabled: true,
            added_at_ms: 100,
            last_fetched_at_ms: Some(100),
            last_error: None,
            cached_catalog: Some(sample_catalog(
                "Official Repo",
                vec![
                    sample_entry("shared-plugin", "1.0.0"),
                    sample_entry("official-only", "0.5.0"),
                ],
            )),
        })
        .unwrap();
        cfg.add_source(PluginSourceRecord {
            id: "community".to_string(),
            name: "Community Feed".to_string(),
            url: "https://community.example/plugins.json".to_string(),
            enabled: true,
            added_at_ms: 200,
            last_fetched_at_ms: Some(200),
            last_error: None,
            cached_catalog: Some(sample_catalog(
                "Community Feed",
                vec![
                    sample_entry("shared-plugin", "1.2.0-beta"),
                    sample_entry("community-only", "2.0.0"),
                ],
            )),
        })
        .unwrap();
        cfg.add_source(PluginSourceRecord {
            id: "disabled-feed".to_string(),
            name: "Disabled Feed".to_string(),
            url: "https://disabled.example/plugins.json".to_string(),
            enabled: false,
            added_at_ms: 300,
            last_fetched_at_ms: Some(300),
            last_error: None,
            cached_catalog: Some(sample_catalog(
                "Disabled Feed",
                vec![
                    sample_entry("shared-plugin", "9.9.9"),
                    sample_entry("disabled-only", "1.0.0"),
                ],
            )),
        })
        .unwrap();
        cfg.installed_sources.insert(
            "shared-plugin".to_string(),
            InstalledPluginOrigin {
                source_id: "community".to_string(),
                source_name: "Community Feed".to_string(),
                version: "1.2.0-beta".to_string(),
                installed_at_ms: 250,
            },
        );

        let aggregated = aggregate_store_catalog(&cfg);
        let ids: Vec<&str> = aggregated.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["community-only", "official-only", "shared-plugin"]
        );

        let shared = aggregated
            .iter()
            .find(|p| p.id == "shared-plugin")
            .expect("shared plugin present");
        assert!(shared.has_multiple_sources());
        assert_eq!(shared.offers.len(), 2);
        assert_eq!(shared.offers[0].source_id, "official");
        assert_eq!(shared.offers[0].version, "1.0.0");
        assert_eq!(shared.offers[1].source_id, "community");
        assert_eq!(shared.offers[1].version, "1.2.0-beta");
        assert_eq!(
            shared.installed_from.as_ref().map(|o| o.source_id.as_str()),
            Some("community")
        );
    }

    #[test]
    fn atomic_persistence_round_trips_and_recovers_from_corrupt_or_oversized_config() {
        let dir = TempDir::new("persist");

        // Missing file loads cleanly as default with auto_install_on_add == false.
        let empty = PluginSourceConfig::load(&dir.0).unwrap();
        assert_eq!(empty, PluginSourceConfig::default());
        assert!(!empty.auto_install_on_add);

        let mut cfg = PluginSourceConfig::default();
        cfg.add_source(PluginSourceRecord {
            id: "alpha".to_string(),
            name: "Alpha Source".to_string(),
            url: "https://alpha.example/source.json".to_string(),
            enabled: true,
            added_at_ms: 1_000,
            last_fetched_at_ms: Some(1_000),
            last_error: None,
            cached_catalog: Some(sample_catalog(
                "Alpha Source",
                vec![sample_entry("alpha-tool", "1.0.0")],
            )),
        })
        .unwrap();
        cfg.installed_sources.insert(
            "alpha-tool".to_string(),
            InstalledPluginOrigin {
                source_id: "alpha".to_string(),
                source_name: "Alpha Source".to_string(),
                version: "1.0.0".to_string(),
                installed_at_ms: 2_000,
            },
        );
        cfg.save(&dir.0).unwrap();
        assert_eq!(PluginSourceConfig::load(&dir.0).unwrap(), cfg);

        // Corrupt JSON is quarantined and recovered cleanly to default.
        let path = plugin_sources_path(&dir.0);
        fs::write(&path, b"{ not valid json").unwrap();
        let (recovered, quarantined) = PluginSourceConfig::load_with_recovery(&dir.0).unwrap();
        assert_eq!(recovered, PluginSourceConfig::default());
        let q_path = quarantined.expect("corrupt config must be quarantined");
        assert!(q_path.exists());
        assert!(!path.exists());

        // Oversized config file is quarantined and recovered cleanly.
        let big = vec![b' '; MAX_CONFIG_BYTES + 16];
        fs::write(&path, big).unwrap();
        let (recovered, quarantined) = PluginSourceConfig::load_with_recovery(&dir.0).unwrap();
        assert_eq!(recovered, PluginSourceConfig::default());
        assert!(quarantined.expect("oversized config quarantined").exists());

        // Symlinked config file is strictly refused without modifying target.
        #[cfg(unix)]
        {
            let target = dir.0.join("secret.txt");
            fs::write(&target, b"do not touch").unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(PluginSourceConfig::load(&dir.0).is_err());
            assert!(cfg.save(&dir.0).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"do not touch");
        }
    }

    #[test]
    fn disk_install_replaces_stale_sibling_files_cleanly_on_source_switch() {
        let dir = TempDir::new("replace");
        let manifest_a =
            br#"{"id":"switcher","name":"A","version":"1.0.0","author":"A","description":"A"}"#;
        let path_a = install_plugin_manifest_to_disk(&dir.0, "switcher", manifest_a).unwrap();
        assert!(path_a.exists());

        // Plant a stale sibling file from an earlier install/source.
        let stale = dir.0.join("plugins/switcher/stale_hook.py");
        fs::write(&stale, b"print('old')").unwrap();
        assert!(stale.exists());

        let manifest_b =
            br#"{"id":"switcher","name":"B","version":"2.0.0","author":"B","description":"B"}"#;
        let path_b = install_plugin_manifest_to_disk(&dir.0, "switcher", manifest_b).unwrap();
        assert_eq!(fs::read(&path_b).unwrap(), manifest_b);
        assert!(
            !stale.exists(),
            "switching sources must replace the directory cleanly without stale sibling files"
        );
        assert!(uninstall_plugin_from_disk(&dir.0, "switcher").unwrap());
        assert!(!dir.0.join("plugins/switcher").exists());
    }

    #[test]
    fn prepare_manifest_validates_id_capabilities_and_wasm_paths() {
        let mut entry = sample_entry("macro-pack", "1.0.0");
        entry.manifest_url = None;
        entry.manifest = Some(json!({
            "id": "macro-pack",
            "capabilities": ["BatchMacro"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Runs macro",
                "wasm": "bin/mod.wasm"
            }]
        }));
        let bytes = prepare_plugin_manifest_json(&entry, None).unwrap();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(val["id"], json!("macro-pack"));
        assert_eq!(val["name"], json!("Plugin macro-pack"));

        // Mismatched id rejected
        let bad_id = json!({ "id": "other-plugin" });
        assert!(prepare_plugin_manifest_json(&entry, Some(bad_id)).is_err());

        // Unknown capability rejected
        let bad_cap = json!({ "id": "macro-pack", "capabilities": ["NotARealCapability"] });
        assert!(prepare_plugin_manifest_json(&entry, Some(bad_cap)).is_err());

        // Path traversal in wasm rejected
        let bad_wasm = json!({
            "id": "macro-pack",
            "actions": [{ "id": "a", "label": "A", "description": "D", "wasm": "../escape.wasm" }]
        });
        assert!(prepare_plugin_manifest_json(&entry, Some(bad_wasm)).is_err());
    }

    #[test]
    fn enforces_max_sources_and_source_removal_preserves_installed_origins() {
        let mut cfg = PluginSourceConfig::default();
        for i in 0..MAX_PLUGIN_SOURCES {
            cfg.add_source(PluginSourceRecord {
                id: format!("src-{i}"),
                name: format!("Source {i}"),
                url: format!("https://example.com/source-{i}.json"),
                enabled: true,
                added_at_ms: i as i64,
                last_fetched_at_ms: None,
                last_error: None,
                cached_catalog: None,
            })
            .unwrap();
        }
        assert!(
            cfg.add_source(PluginSourceRecord {
                id: "overflow".to_string(),
                name: "Overflow".to_string(),
                url: "https://example.com/overflow.json".to_string(),
                enabled: true,
                added_at_ms: 99,
                last_fetched_at_ms: None,
                last_error: None,
                cached_catalog: None,
            })
            .is_err()
        );
        cfg.installed_sources.insert(
            "kept-plugin".to_string(),
            InstalledPluginOrigin {
                source_id: "src-0".to_string(),
                source_name: "Source 0".to_string(),
                version: "1.0.0".to_string(),
                installed_at_ms: 500,
            },
        );
        assert!(cfg.remove_source("src-0").is_some());
        assert!(cfg.installed_sources.contains_key("kept-plugin"));
    }

    #[test]
    fn manifest_command_hooks_require_command_hook_capability_and_safe_commands() {
        let mut entry = sample_entry("host-helper", "1.0.0");
        entry.manifest_url = None;

        // Action declaring a host `command` without `CommandHook` in capabilities is rejected.
        let missing_cap = json!({
            "id": "host-helper",
            "capabilities": ["ToolbarAction"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Runs host script",
                "command": ["python3", "hook.py"]
            }]
        });
        let err = prepare_plugin_manifest_json(&entry, Some(missing_cap.clone())).unwrap_err();
        assert!(err.contains("CommandHook"), "unexpected error: {err}");

        // Inline manifest in catalog entry is rejected with the same rule.
        entry.manifest = Some(missing_cap);
        assert!(entry.validate().is_err());

        // Malformed / unsafe commands are rejected even when CommandHook is declared.
        for bad_cmd in [
            vec!["".to_string()],
            vec!["  python3".to_string()],
            vec!["-flag".to_string()],
            vec!["../bin/sh".to_string()],
            vec!["python3".to_string(), "bad\0arg".to_string()],
            vec!["python3".to_string(), "line1\nline2".to_string()],
            vec!["arg".to_string(); MAX_COMMAND_ARGS + 1],
        ] {
            assert!(
                validate_action_command(&bad_cmd).is_err(),
                "expected invalid command to be rejected: {bad_cmd:?}"
            );
        }

        // Valid manifest with CommandHook capability and safe command succeeds and reports summary.
        let valid_manifest = json!({
            "id": "host-helper",
            "capabilities": ["CommandHook", "ToolbarAction"],
            "actions": [{
                "id": "run",
                "label": "Run Helper",
                "description": "Runs verified helper script",
                "command": ["python3", "hook.py", "--mode", "fast"]
            }]
        });
        entry.manifest = Some(valid_manifest.clone());
        entry.validate().unwrap();
        let bytes = prepare_plugin_manifest_json(&entry, None).unwrap();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        let summary = inspect_plugin_manifest_value(&parsed).unwrap();
        assert!(summary.has_command_hook);
        assert_eq!(summary.host_commands.len(), 1);
        assert_eq!(
            summary.host_commands[0].command,
            vec!["python3", "hook.py", "--mode", "fast"]
        );
    }

    #[test]
    fn verify_sha256_strictly_rejects_empty_and_malformed_digests() {
        let payload = br#"{"id":"demo"}"#;
        let digest = sha256_hex(payload);

        assert!(verify_sha256(None, payload, "demo").is_ok());
        assert!(verify_sha256(Some(&digest), payload, "demo").is_ok());
        assert!(verify_sha256(Some(&digest.to_uppercase()), payload, "demo").is_ok());

        for bad in ["", "   ", "abc123", &"z".repeat(64), &"0".repeat(64)] {
            assert!(
                verify_sha256(Some(bad), payload, "demo").is_err(),
                "expected sha256 `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn parses_real_community_registry_plugins_source_json() {
        let bytes = include_bytes!("../../../website/plugins-source.json");
        let catalog = PluginSourceCatalog::parse_and_validate(bytes)
            .expect("website/plugins-source.json must parse and validate cleanly");
        assert_eq!(catalog.version, PLUGIN_SOURCE_SCHEMA_VERSION);
        assert!(
            !catalog.plugins.is_empty(),
            "community registry catalog should advertise plugins"
        );
    }
}
