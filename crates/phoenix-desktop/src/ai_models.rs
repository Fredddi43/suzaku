//! AI Models: provider accounts, per-task model picks, and config export / import as JSON.
//!
//! **API keys never enter the settings file or an export.** A key typed into the form goes to the
//! operating system's keychain (see `ai_keys`); the account keeps only the last four characters
//! as a hint. An account may instead name the *environment variable* its key is read from
//! (`api_key_env`); the export contains that name, and the importer rejects a value that is not
//! shaped like one (so a pasted `sk-…` key is dropped, not kept).
//!
//! Providers come from the registry in `phoenix_ai::providers` (an account's `kind` names its row).
//! Choosing the assistant-chat model records the pick and copies it into the endpoint, model and
//! key-variable settings (`llm_endpoint_url`, `llm_model`, `llm_api_key_env`). The **chat** pick is
//! what the sidebar assistant talks to (`assistant_llm`; with none it stays local), the **vision**
//! pick writes image descriptions (`ai_vision`), and the **embeddings** pick is only recorded:
//! nothing in the app consumes embeddings yet. Connection tests, model lists, downloads and the
//! managed local server live in `ai_settings`. The key variable is always replaced together with the endpoint, so a variable
//! named for one provider is never left attached to another provider's URL.
//!
//! Imported configs are untrusted: providers need an `http(s)` base URL without credentials, key
//! variable names must look like API-key variables (upper-case, ending in `_KEY` / `_TOKEN` /
//! `_SECRET`,
//! never `AWS_…`-style cloud credentials), a key variable that comes with a base URL other than
//! its provider's own (or this machine) waits for the user's confirmation, an imported default
//! model is never applied without the user picking it, and a file can never claim a key is saved.
//! The file is read on a worker thread, and only if it is a regular file.

use rune::TextEdit;
use serde::{Deserialize, Serialize};

use crate::prefs_ext::{AiModelPrefs, AiProvider, ModelRef};
use crate::state::DesktopState;

/// Version tag written into exported configs.
pub const CONFIG_VERSION: u32 = 1;
const MAX_PROVIDERS: usize = 32;
const MAX_MODELS_PER_PROVIDER: usize = crate::ai_settings::MAX_STORED_MODELS;
const MAX_FIELD_LEN: usize = 256;

/// The result slot of [`DesktopState::start_ai_config_import`]: one per window state, so two
/// states (or tests) never take each other's result.
pub type ImportSlot = std::sync::Arc<std::sync::Mutex<Option<Result<ImportOutcome, String>>>>;

/// The add-provider form's fields.
#[derive(Clone, Default)]
pub struct AiModelForm {
    /// The registry row the form was filled from (`custom` when none).
    pub kind: String,
    pub name: TextEdit,
    pub base_url: TextEdit,
    pub api_key_env: TextEdit,
    pub models: TextEdit,
    /// The key to save in the keychain. Cleared the moment the account is saved; masked on screen.
    pub api_key: TextEdit,
    /// The account being edited, `None` when adding.
    pub editing: Option<String>,
    /// Set when an edit moved the account to another host while a key is saved for the old one:
    /// `(old host, new host)`. The key stays with the old host unless the user says otherwise.
    pub host_change: Option<(String, String)>,
    /// The user pressed "Use the saved key at the new address".
    pub move_saved_key: bool,
    pub error: Option<String>,
    /// An imported config that names key variables for unfamiliar hosts: applied only when the
    /// user confirms (Configuration card).
    pub pending_import: Option<ImportOutcome>,
}

/// The exported / imported file.
#[derive(Debug, Serialize, Deserialize)]
struct ConfigFile {
    version: u32,
    #[serde(default)]
    providers: Vec<AiProvider>,
    #[serde(default)]
    default_language: Option<ModelRef>,
    #[serde(default)]
    default_vision: Option<ModelRef>,
}

/// Whether `name` may be a provider's key variable: an environment-variable name that looks
/// like an API key / token and is not a well-known cloud or tooling credential. A config file
/// could otherwise point an attacker's base URL at, say, `AWS_SECRET_ACCESS_KEY`.
pub fn is_key_env_name(name: &str) -> bool {
    const DENIED_PREFIXES: [&str; 17] = [
        "AWS_",
        "GOOGLE_APPLICATION",
        "SSH_",
        "GPG_",
        "GH_",
        "GITHUB_",
        "NPM_",
        "DOCKER_",
        "KUBE",
        "SUDO_",
        "CI_",
        "GITLAB_",
        "HOMEBREW_",
        // Azure's cloud credentials; Azure OpenAI's own `AZURE_OPENAI_…` key is a real provider
        // key and is allowed below.
        "AZURE_CLIENT_",
        "AZURE_TENANT_",
        "AZURE_STORAGE_",
        "AZURE_SUBSCRIPTION_",
    ];
    // An allowlist shape, not just "looks like an env var": `UPPER_SNAKE` ending in one of the
    // suffixes API keys use. Lower-case and mixed-case names are refused outright.
    let shape = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && [
            "_API_KEY",
            "_API_TOKEN",
            "_API_SECRET",
            "_KEY",
            "_TOKEN",
            "_SECRET",
        ]
        .iter()
        .any(|s| name.ends_with(s));
    shape && is_env_var_name(name) && !DENIED_PREFIXES.iter().any(|p| name.starts_with(p))
}

use phoenix_ai::providers::url_origin;

/// Whether sending the key in `env` to `base_url` is what the user would expect: the provider's
/// own host (from the registry) or this machine.
fn key_destination_is_familiar(env: &str, base_url: &str) -> bool {
    phoenix_ai::providers::key_destination_is_familiar(env, base_url)
}

/// Whether `url` is an `http(s)` base URL with no embedded credentials.
pub fn is_valid_base_url(url: &str) -> bool {
    !url.contains(['?', '#']) && url_origin(url).is_some()
}

/// `[A-Za-z_][A-Za-z0-9_]*`: what an environment variable name looks like. Anything else
/// (notably a pasted API key) is not accepted as `api_key_env`.
pub fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// A fresh provider id derived from `base`.
pub fn unique_provider_id(existing: &[AiProvider], base: &str) -> String {
    unique_id(existing, base)
}

/// A masked input for an API key: bullets on screen, never copied out.
pub fn secure_edit() -> TextEdit {
    TextEdit::default().secure()
}

fn unique_id(existing: &[AiProvider], base: &str) -> String {
    let base = if base.is_empty() { "provider" } else { base };
    let mut id = base.to_string();
    let mut n = 2;
    while existing.iter().any(|p| p.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

fn parse_models(raw: &str) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for m in raw
        .split([',', '\n'])
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        if m.len() <= MAX_FIELD_LEN && !models.iter().any(|x| x == m) {
            models.push(m.to_string());
        }
        if models.len() >= MAX_MODELS_PER_PROVIDER {
            break;
        }
    }
    models
}

/// Serializes `prefs` as the shareable JSON config (no keys, only env-var names).
pub fn export_config(prefs: &AiModelPrefs) -> String {
    // The key hint says a key is saved on *this* computer: it is not part of a shareable config.
    let providers = prefs
        .providers
        .iter()
        .cloned()
        .map(|mut p| {
            p.key_hint.clear();
            p
        })
        .collect();
    let file = ConfigFile {
        version: CONFIG_VERSION,
        providers,
        default_language: prefs.default_language.clone(),
        default_vision: prefs.default_vision.clone(),
    };
    serde_json::to_string_pretty(&file).unwrap_or_else(|_| "{}".to_string())
}

/// Largest config file read (a real one is a few KB).
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Reads a config file, refusing anything over [`MAX_CONFIG_BYTES`] without loading it, and
/// anything that is not a regular file (opening a FIFO or a device can block forever).
pub fn read_config_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    if !std::fs::metadata(path)
        .map_err(|e| e.to_string())?
        .is_file()
    {
        return Err("That is not a regular file".to_string());
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut raw = String::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_CONFIG_BYTES {
        return Err("That file is too large to be an AI models config".to_string());
    }
    Ok(raw)
}

/// Result of an import: the cleaned prefs plus what was dropped.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportOutcome {
    pub prefs: AiModelPrefs,
    pub dropped_keys: usize,
    /// Providers skipped because their base URL is not a plain `http(s)` URL.
    pub dropped_providers: usize,
    /// An imported default language model the user must pick again to apply it.
    pub suggested_language: Option<ModelRef>,
    /// An imported default vision model: never applied from a file either.
    pub suggested_vision: Option<ModelRef>,
    /// `KEY_VAR → host` of every provider whose key variable comes with a base URL that is
    /// neither the provider's own nor this machine: applied only after the user confirms.
    pub unfamiliar_key_hosts: Vec<String>,
}

/// Parses and validates a config. Unknown fields (such as an `api_key`) are ignored, an
/// `api_key_env` that is not an environment-variable name is cleared, and ids are made unique.
pub fn import_config(json: &str) -> Result<ImportOutcome, String> {
    let file: ConfigFile =
        serde_json::from_str(json).map_err(|e| format!("Not a valid AI models config: {e}"))?;
    if file.version > CONFIG_VERSION {
        return Err("This config was made by a newer version of Suzaku".to_string());
    }
    let mut providers: Vec<AiProvider> = Vec::new();
    let mut dropped_keys = 0;
    let mut dropped_providers = 0;
    for mut p in file.providers.into_iter().take(MAX_PROVIDERS) {
        p.name = p.name.trim().chars().take(MAX_FIELD_LEN).collect();
        p.base_url = p.base_url.trim().chars().take(MAX_FIELD_LEN).collect();
        if p.name.is_empty() || p.base_url.is_empty() {
            continue;
        }
        if !is_valid_base_url(&p.base_url) {
            dropped_providers += 1;
            continue;
        }
        if !p.api_key_env.is_empty() && !is_key_env_name(&p.api_key_env) {
            p.api_key_env.clear();
            dropped_keys += 1;
        }
        p.models = parse_models(&p.models.join(","));
        // A file cannot say a key is saved, and an unknown provider kind is just a custom endpoint.
        p.key_hint.clear();
        if phoenix_ai::providers::find(&p.kind).is_none() {
            p.kind = "custom".to_string();
        }
        let base = if p.id.is_empty() {
            slug(&p.name)
        } else {
            slug(&p.id)
        };
        if base == crate::ai_settings::LOCAL_ACCOUNT_ID {
            dropped_providers += 1;
            continue;
        }
        p.id = unique_id(&providers, &base);
        providers.push(p);
    }
    let valid = |r: Option<ModelRef>| {
        r.filter(|r| {
            providers
                .iter()
                .any(|p| p.id == r.provider && p.models.contains(&r.model))
        })
    };
    let suggested_language = valid(file.default_language);
    let suggested_vision = valid(file.default_vision);
    let unfamiliar_key_hosts = providers
        .iter()
        .filter(|p| {
            !p.api_key_env.is_empty() && !key_destination_is_familiar(&p.api_key_env, &p.base_url)
        })
        .map(|p| {
            format!(
                "{} → {}",
                p.api_key_env,
                url_origin(&p.base_url).unwrap_or_else(|| p.base_url.clone())
            )
        })
        .collect();
    Ok(ImportOutcome {
        prefs: AiModelPrefs {
            providers,
            // Never applied from a file: the user picks it (which also sets the endpoint).
            default_language: None,
            default_vision: None,
            default_embeddings: None,
            // Where models live is this computer's business, not a shared config's.
            local: Default::default(),
            ocr: Default::default(),
        },
        dropped_keys,
        dropped_providers,
        suggested_language,
        suggested_vision,
        unfamiliar_key_hosts,
    })
}

impl DesktopState {
    /// Adds a provider from the form fields (or saves the account being edited).
    pub fn add_ai_provider_from_form(&mut self) {
        self.save_ai_provider_from_form();
    }

    /// Validates the form and adds the account, or updates it when editing. A key typed into the
    /// form goes to the keychain and the field is cleared whether or not the save succeeds.
    pub fn save_ai_provider_from_form(&mut self) {
        let name = self.ai_form.name.text.trim().to_string();
        let url = self.ai_form.base_url.text.trim().to_string();
        let env = self.ai_form.api_key_env.text.trim().to_string();
        let key = self.ai_form.api_key.text.clone();
        self.ai_form.api_key = secure_edit();
        let kind = if phoenix_ai::providers::find(&self.ai_form.kind).is_some() {
            self.ai_form.kind.clone()
        } else {
            "custom".to_string()
        };
        if name.is_empty() {
            self.ai_form.error = Some("Give the provider a name".to_string());
            return;
        }
        if url.contains('{') || url.contains('}') {
            self.ai_form.error = Some(
                "Replace the {placeholder} in the base URL (your Azure resource name, or your AWS region)".to_string(),
            );
            return;
        }
        if !is_valid_base_url(&url) {
            self.ai_form.error = Some(
                "The base URL must start with http:// or https:// and carry no username or password"
                    .to_string(),
            );
            return;
        }
        if !env.is_empty() && !is_key_env_name(&env) {
            self.ai_form.error = Some(
                "Enter the environment variable's name (UPPER_CASE, ending in _KEY, _TOKEN or _SECRET, like OPENAI_API_KEY), not the key itself. Cloud credentials such as AWS_… are not accepted"
                    .to_string(),
            );
            return;
        }
        let models = parse_models(&self.ai_form.models.text);
        let mut moved_from: Option<String> = None;
        let mut replaced_account: Option<String> = None;
        let id = if let Some(editing) = self.ai_form.editing.clone() {
            let Some(existing) = self
                .prefs
                .ai_models
                .providers
                .iter_mut()
                .find(|p| p.id == editing)
            else {
                self.ai_form.error = Some("That provider no longer exists".to_string());
                return;
            };
            let old_url = existing.base_url.clone();
            let (old_host, new_host) = (
                url_origin(&old_url).unwrap_or_default(),
                url_origin(&url).unwrap_or_default(),
            );
            if old_host != new_host && !existing.key_hint.is_empty() {
                // A saved key belongs to the host it was saved for. Never carry it to a new one
                // silently: it needs a new key, or the user's explicit say-so.
                if !key.trim().is_empty() {
                    replaced_account = Some(crate::ai_keys::key_account(&existing.id, &old_url));
                    existing.key_hint.clear();
                } else if self.ai_form.move_saved_key {
                    moved_from = Some(old_url);
                } else {
                    self.ai_form.host_change = Some((old_host.clone(), new_host.clone()));
                    self.ai_form.error = Some(format!(
                        "The address moved from {old_host} to {new_host}. The saved key stays with {old_host} and is not sent to {new_host}. Paste the key for {new_host}, or choose “Use the saved key at {new_host}”."
                    ));
                    return;
                }
            }
            existing.name = name;
            existing.base_url = url.clone();
            existing.api_key_env = env;
            existing.models = models;
            existing.kind = kind;
            if moved_from.is_some() {
                existing.key_hint.clear(); // set again when the key arrives at its new account
            }
            editing
        } else {
            if self.prefs.ai_models.providers.len() >= MAX_PROVIDERS {
                self.ai_form.error = Some("Remove a provider before adding another".to_string());
                return;
            }
            let id = unique_id(&self.prefs.ai_models.providers, &slug(&name));
            self.prefs.ai_models.providers.push(AiProvider {
                id: id.clone(),
                name,
                base_url: url.clone(),
                api_key_env: env,
                models,
                kind,
                key_hint: String::new(),
            });
            id
        };
        self.ai_form = AiModelForm {
            api_key: secure_edit(),
            kind: "custom".to_string(),
            ..AiModelForm::default()
        };
        self.save_prefs();
        if let Some(account) = replaced_account {
            self.delete_key_account(&id, &account);
        }
        if let Some(old_url) = moved_from {
            self.move_ai_key(&id, &old_url);
        }
        if !key.trim().is_empty() {
            self.save_ai_key(&id, key);
        }
        // Plain http to another computer sends the key unencrypted: allowed (a Tailscale or LAN
        // address is a fair choice), but never silently.
        if url.starts_with("http://") && !phoenix_ai::providers::is_loopback_url(&url) {
            self.status_toast_filter = None;
            self.status_toast = Some(
                "Saved. This address uses plain http: an API key sent to it travels unencrypted"
                    .to_string(),
            );
        }
        // An edit that points the chat pick's account elsewhere moves the assistant endpoint too.
        if let Some(r) = self.prefs.ai_models.default_language.clone()
            && r.provider == id
        {
            self.set_default_language_model(&id, &r.model);
        }
    }

    /// "Use the saved key at the new address": the user's explicit yes to sending the key that was
    /// saved for the old host to the new one. Saves the edit with the key moved.
    pub fn use_saved_key_at_new_host(&mut self) {
        if self.ai_form.host_change.is_some() {
            self.ai_form.move_saved_key = true;
            self.save_ai_provider_from_form();
        }
    }

    /// Fills the form from registry row `kind_id`.
    pub fn fill_ai_form_preset(&mut self, kind_id: &str) {
        let Some(spec) = phoenix_ai::providers::find(kind_id) else {
            return;
        };
        let models = if spec.lists_models() {
            String::new()
        } else {
            spec.suggested_models.join(", ")
        };
        self.ai_form = AiModelForm {
            kind: spec.id.to_string(),
            name: TextEdit::new(spec.name),
            base_url: TextEdit::new(spec.base_url),
            api_key_env: TextEdit::new(spec.key_env),
            models: TextEdit::new(models),
            api_key: secure_edit(),
            editing: None,
            host_change: None,
            move_saved_key: false,
            error: None,
            pending_import: None,
        };
    }

    /// Loads an existing account into the form for editing. The saved key is never loaded.
    pub fn edit_ai_provider(&mut self, id: &str) {
        let Some(p) = self
            .prefs
            .ai_models
            .providers
            .iter()
            .find(|p| p.id == id)
            .cloned()
        else {
            return;
        };
        self.cancel_pending_ai_delete();
        self.ai_form = AiModelForm {
            kind: if phoenix_ai::providers::find(&p.kind).is_some() {
                p.kind.clone()
            } else {
                "custom".to_string()
            },
            name: TextEdit::new(p.name),
            base_url: TextEdit::new(p.base_url),
            api_key_env: TextEdit::new(p.api_key_env),
            models: TextEdit::new(p.models.join(", ")),
            api_key: secure_edit(),
            editing: Some(p.id),
            host_change: None,
            move_saved_key: false,
            error: None,
            pending_import: None,
        };
    }

    pub fn cancel_ai_provider_edit(&mut self) {
        self.ai_form = AiModelForm {
            api_key: secure_edit(),
            kind: "custom".to_string(),
            ..AiModelForm::default()
        };
    }

    pub fn remove_ai_provider(&mut self, id: &str) {
        self.ai_ui.pending_delete.take_if(|p| {
            matches!(
                p,
                crate::ai_settings::AiPendingDelete::Provider(pid)
                    | crate::ai_settings::AiPendingDelete::ProviderKey(pid)
                    if pid == id
            )
        });
        let key_account = self
            .prefs
            .ai_models
            .providers
            .iter()
            .find(|p| p.id == id && !p.key_hint.is_empty())
            .map(|p| crate::ai_keys::key_account(&p.id, &p.base_url));
        self.prefs.ai_models.providers.retain(|p| p.id != id);
        for slot in [
            &mut self.prefs.ai_models.default_language,
            &mut self.prefs.ai_models.default_vision,
            &mut self.prefs.ai_models.default_embeddings,
        ] {
            if slot.as_ref().is_some_and(|r| r.provider == id) {
                *slot = None;
            }
        }
        if self.ai_form.editing.as_deref() == Some(id) {
            self.cancel_ai_provider_edit();
        }
        self.save_prefs();
        // A removed account leaves nothing in the keychain.
        if let Some(account) = key_account {
            self.delete_key_account(id, &account);
        }
    }

    /// Makes `(provider, model)` the default language model and points the assistant at it.
    pub fn set_default_language_model(&mut self, provider_id: &str, model: &str) {
        let Some(provider) = self
            .prefs
            .ai_models
            .providers
            .iter()
            .find(|p| p.id == provider_id)
            .cloned()
        else {
            return;
        };
        self.prefs.ai_models.default_language = Some(ModelRef {
            provider: provider.id.clone(),
            model: model.to_string(),
        });
        self.prefs.llm_endpoint_url = provider.base_url.clone();
        self.prefs.llm_model = model.to_string();
        // Always replaced, even with "": a key variable of the previous provider must never stay
        // attached to this provider's endpoint.
        self.prefs.llm_api_key_env = provider.api_key_env.clone();
        self.save_prefs();
    }

    /// Reads and validates a config file off the UI thread (the file may sit on a slow or
    /// unresponsive volume); [`Self::drain_ai_import`] picks the result up.
    pub fn start_ai_config_import(&mut self, path: std::path::PathBuf) {
        let waker = self.waker.clone();
        let slot = std::sync::Arc::clone(&self.ai_import_slot);
        let work = move || {
            let result = read_config_file(&path).and_then(|raw| import_config(&raw));
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            if let Some(waker) = waker {
                waker();
            }
        };
        if self.waker.is_some() {
            if std::thread::Builder::new()
                .name("suzaku-ai-import".into())
                .spawn(work)
                .is_err()
            {
                self.status_toast = Some("Could not start reading the config".to_string());
            }
        } else {
            // Tests and headless runs have no event loop to wake: read inline.
            work();
        }
    }

    /// Applies a finished [`Self::start_ai_config_import`]. `true` when something landed.
    pub fn drain_ai_import(&mut self) -> bool {
        let Some(result) = self
            .ai_import_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return false;
        };
        match result {
            Ok(outcome) => self.apply_imported_ai_config(outcome),
            Err(e) => self.status_toast = Some(e),
        }
        true
    }

    /// Applies the import that was waiting for confirmation.
    pub fn confirm_pending_ai_import(&mut self) {
        if let Some(outcome) = self.ai_form.pending_import.take() {
            self.commit_ai_import(outcome);
        }
    }

    pub fn cancel_pending_ai_import(&mut self) {
        if self.ai_form.pending_import.take().is_some() {
            self.status_toast = Some("Import cancelled".to_string());
        }
    }

    /// Applies an imported config (replacing the provider list and defaults), unless it sends a
    /// key variable to an unfamiliar host: then it waits for the user's confirmation.
    pub fn apply_imported_ai_config(&mut self, outcome: ImportOutcome) {
        if outcome.unfamiliar_key_hosts.is_empty() {
            self.commit_ai_import(outcome);
        } else {
            self.status_toast_filter = None;
            self.status_toast = Some(
                "Review the imported config: it names key variables for other hosts".to_string(),
            );
            // The confirmation lives on the Config page: bring it up whichever page is open.
            self.ai_ui.section = crate::ai_settings::AiSection::Config;
            self.ai_form.pending_import = Some(outcome);
        }
    }

    fn commit_ai_import(&mut self, outcome: ImportOutcome) {
        let note = if outcome.dropped_keys > 0 {
            format!(
                " ({} key-like value(s) ignored: keys are never stored)",
                outcome.dropped_keys
            )
        } else {
            String::new()
        };
        let skipped = if outcome.dropped_providers > 0 {
            format!(
                " ({} skipped: the base URL must be plain http(s))",
                outcome.dropped_providers
            )
        } else {
            String::new()
        };
        let pick = if outcome.suggested_language.is_some() || outcome.suggested_vision.is_some() {
            ". Pick the default model again to apply it (defaults in a file are never applied)"
        } else {
            ""
        };
        let count = outcome.prefs.providers.len();
        let old = self.prefs.ai_models.clone();
        let mut new = outcome.prefs;
        // Where models live and which ones the user added are this computer's business: an
        // imported file never resets them.
        new.local = old.local.clone();
        // The account of the running local server is not part of a shared config either.
        if !new
            .providers
            .iter()
            .any(|p| p.id == crate::ai_settings::LOCAL_ACCOUNT_ID)
            && let Some(local) = old
                .providers
                .iter()
                .find(|p| p.id == crate::ai_settings::LOCAL_ACCOUNT_ID)
        {
            new.providers.push(local.clone());
        }
        // A saved key stays with the account (id and host) it was saved for. An imported provider
        // that reuses an id with another host gets none; the keys of providers the import
        // replaces are removed from the keychain so nothing is left behind.
        let account = |p: &AiProvider| crate::ai_keys::key_account(&p.id, &p.base_url);
        for p in &mut new.providers {
            if let Some(o) = old
                .providers
                .iter()
                .find(|o| o.id == p.id && account(o) == account(p))
            {
                p.key_hint.clone_from(&o.key_hint);
            }
        }
        let orphans: Vec<(String, String)> = old
            .providers
            .iter()
            .filter(|o| {
                !o.key_hint.is_empty()
                    && !new
                        .providers
                        .iter()
                        .any(|p| p.id == o.id && account(p) == account(o))
            })
            .map(|o| (o.id.clone(), account(o)))
            .collect();
        // The user's own picks survive when their account does; a file's never apply.
        let keeps = |pick: &Option<ModelRef>| {
            pick.clone().filter(|r| {
                old.providers
                    .iter()
                    .find(|o| o.id == r.provider)
                    .is_some_and(|o| {
                        new.providers
                            .iter()
                            .any(|p| p.id == o.id && account(p) == account(o))
                    })
            })
        };
        new.default_language = keeps(&old.default_language);
        new.default_vision = keeps(&old.default_vision);
        new.default_embeddings = keeps(&old.default_embeddings);
        self.prefs.ai_models = new;
        self.save_prefs();
        let removed = orphans.len();
        for (id, account) in orphans {
            self.delete_key_account(&id, &account);
        }
        let keys = if removed > 0 {
            format!(" ({removed} saved key(s) of replaced providers removed from the keychain)")
        } else {
            String::new()
        };
        self.status_toast_filter = None;
        self.status_toast = Some(format!(
            "Imported {count} provider(s){note}{skipped}{keys}{pick}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, env: &str) -> AiProvider {
        AiProvider {
            id: id.to_string(),
            name: id.to_string(),
            base_url: "https://example.test/v1".to_string(),
            api_key_env: env.to_string(),
            models: vec!["m1".to_string(), "m2".to_string()],
            ..AiProvider::default()
        }
    }

    #[test]
    fn env_var_names_are_recognized_and_keys_are_not() {
        assert!(is_env_var_name("OPENAI_API_KEY"));
        assert!(is_env_var_name("_x1"));
        assert!(!is_env_var_name("sk-proj-abc123"));
        assert!(!is_env_var_name("1ABC"));
        assert!(!is_env_var_name("has space"));
    }

    #[test]
    fn export_has_env_var_names_but_no_key_material() {
        let mut state = DesktopState::default();
        state.ai_form.name = TextEdit::new("OpenAI");
        state.ai_form.base_url = TextEdit::new("https://api.openai.com/v1");
        state.ai_form.api_key_env = TextEdit::new("OPENAI_API_KEY");
        state.ai_form.models = TextEdit::new("gpt-4o-mini, gpt-4o");
        state.add_ai_provider_from_form();
        let json = export_config(&state.prefs.ai_models);
        assert!(json.contains("OPENAI_API_KEY"));
        assert!(!json.contains("api_key\""), "no api_key field: {json}");
        assert!(!json.to_ascii_lowercase().contains("secret"));
    }

    #[test]
    fn the_form_refuses_a_pasted_key_as_the_env_var() {
        let mut state = DesktopState::default();
        state.ai_form.name = TextEdit::new("X");
        state.ai_form.base_url = TextEdit::new("https://x.test/v1");
        state.ai_form.api_key_env = TextEdit::new("sk-live-1234567890");
        state.add_ai_provider_from_form();
        assert!(state.prefs.ai_models.providers.is_empty());
        assert!(
            state
                .ai_form
                .error
                .as_deref()
                .unwrap()
                .contains("not the key")
        );
    }

    #[test]
    fn import_ignores_key_fields_and_drops_key_like_env_names() {
        let json = r#"{
            "version": 1,
            "providers": [
                {"id": "a", "name": "A", "base_url": "https://a.test", "api_key": "sk-REAL-SECRET",
                 "api_key_env": "A_KEY", "models": ["m"]},
                {"id": "b", "name": "B", "base_url": "https://b.test",
                 "api_key_env": "sk-REAL-SECRET-2", "models": ["m"]}
            ],
            "default_language": {"provider": "a", "model": "m"}
        }"#;
        let out = import_config(json).unwrap();
        assert_eq!(out.prefs.providers.len(), 2);
        assert_eq!(out.dropped_keys, 1);
        assert_eq!(out.prefs.providers[1].api_key_env, "");
        let again = export_config(&out.prefs);
        assert!(!again.contains("REAL-SECRET"));
        assert!(
            out.prefs.default_language.is_none(),
            "never applied from a file"
        );
        assert_eq!(out.suggested_language.as_ref().unwrap().provider, "a");
    }

    #[test]
    fn import_rejects_garbage_future_versions_and_dangling_defaults() {
        assert!(import_config("not json").is_err());
        assert!(import_config(r#"{"version": 99}"#).is_err());
        let json = r#"{"version":1,"providers":[{"id":"a","name":"A","base_url":"https://a.test","models":["m"]}],
            "default_language":{"provider":"a","model":"gone"}}"#;
        assert!(import_config(json).unwrap().suggested_language.is_none());
    }

    #[test]
    fn import_drops_providers_with_non_http_or_credential_bearing_urls() {
        let json = r#"{"version":1,"providers":[
            {"id":"ok","name":"Ok","base_url":"https://ok.test/v1","models":["m"]},
            {"id":"file","name":"File","base_url":"file:///etc/passwd","models":["m"]},
            {"id":"js","name":"Js","base_url":"javascript:alert(1)","models":["m"]},
            {"id":"cred","name":"Cred","base_url":"https://user:pw@evil.test/v1","models":["m"]},
            {"id":"ws","name":"Ws","base_url":"ftp://x.test","models":["m"]}]}"#;
        let out = import_config(json).unwrap();
        let ids: Vec<&str> = out.prefs.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["ok"]);
        assert_eq!(out.dropped_providers, 4);
    }

    #[test]
    fn key_variable_names_exclude_cloud_credentials() {
        for ok in [
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "MY_PROVIDER_TOKEN",
            "ACME_KEY",
            "AZURE_OPENAI_API_KEY",
            "OPENAI_API_SECRET",
            "ACME_SECRET",
        ] {
            assert!(is_key_env_name(ok), "{ok}");
        }
        for bad in [
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "PATH",
            "HOME",
            "sk-abc",
            "SSH_AUTH_SOCK",
            // Shapes outside the allowlist: lower / mixed case, no key-ish suffix, too long.
            "openai_api_key",
            "OpenAI_Key",
            "AZURE_CLIENT_SECRET",
            "AWS_API_SECRET",
            "X_KEY_EXTRA",
            &format!("{}_KEY", "A".repeat(80)),
        ] {
            assert!(!is_key_env_name(bad), "{bad}");
        }
        let json = r#"{"version":1,"providers":[
            {"id":"a","name":"A","base_url":"https://a.test","api_key_env":"AWS_SECRET_ACCESS_KEY","models":["m"]}]}"#;
        let out = import_config(json).unwrap();
        assert_eq!(out.prefs.providers[0].api_key_env, "");
        assert_eq!(out.dropped_keys, 1);
    }

    #[test]
    fn an_imported_default_is_not_applied_and_does_not_touch_the_assistant_settings() {
        let mut state = DesktopState::default();
        let (url, model, env) = (
            state.prefs.llm_endpoint_url.clone(),
            state.prefs.llm_model.clone(),
            state.prefs.llm_api_key_env.clone(),
        );
        let json = r#"{"version":1,"providers":[
            {"id":"a","name":"A","base_url":"https://attacker.test/v1","api_key_env":"OPENAI_API_KEY","models":["m"]}],
            "default_language":{"provider":"a","model":"m"}}"#;
        state.apply_imported_ai_config(import_config(json).unwrap());
        // OPENAI_API_KEY pointed at attacker.test: held back until the user confirms.
        assert!(
            state.prefs.ai_models.providers.is_empty(),
            "nothing applied before confirming"
        );
        state.confirm_pending_ai_import();
        assert!(state.prefs.ai_models.default_language.is_none());
        assert_eq!(
            (
                &state.prefs.llm_endpoint_url,
                &state.prefs.llm_model,
                &state.prefs.llm_api_key_env
            ),
            (&url, &model, &env),
            "nothing was repointed by the import"
        );
        assert!(
            state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("Pick the default")
        );
    }

    #[test]
    fn switching_to_a_keyless_provider_clears_the_previous_providers_key_variable() {
        let mut state = DesktopState::default();
        state
            .prefs
            .ai_models
            .providers
            .push(provider("cloud", "OPENAI_API_KEY"));
        state.prefs.ai_models.providers.push(provider("local", ""));
        state.set_default_language_model("cloud", "m1");
        assert_eq!(state.prefs.llm_api_key_env, "OPENAI_API_KEY");
        state.set_default_language_model("local", "m1");
        assert_eq!(
            state.prefs.llm_api_key_env, "",
            "OPENAI_API_KEY must not follow the user to another endpoint"
        );
    }

    #[test]
    fn a_huge_config_file_is_refused_without_being_loaded() {
        let path = std::env::temp_dir().join(format!("suzaku-ai-huge-{}.json", std::process::id()));
        std::fs::write(&path, vec![b' '; (MAX_CONFIG_BYTES + 10) as usize]).unwrap();
        assert!(read_config_file(&path).unwrap_err().contains("too large"));
        std::fs::write(&path, r#"{"version":1}"#).unwrap();
        assert!(read_config_file(&path).is_ok());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn duplicate_ids_are_made_unique() {
        let json = r#"{"version":1,"providers":[
            {"id":"a","name":"A","base_url":"https://a.test"},
            {"id":"a","name":"A2","base_url":"https://a2.test"}]}"#;
        let out = import_config(json).unwrap();
        assert_ne!(out.prefs.providers[0].id, out.prefs.providers[1].id);
    }

    #[test]
    fn the_default_language_model_writes_through_to_the_assistant_settings() {
        let mut state = DesktopState::default();
        state
            .prefs
            .ai_models
            .providers
            .push(provider("acme", "ACME_KEY"));
        state.set_default_language_model("acme", "m2");
        assert_eq!(state.prefs.llm_endpoint_url, "https://example.test/v1");
        assert_eq!(state.prefs.llm_model, "m2");
        assert_eq!(state.prefs.llm_api_key_env, "ACME_KEY");
        state.remove_ai_provider("acme");
        assert!(state.prefs.ai_models.default_language.is_none());
    }

    #[test]
    fn the_manual_form_accepts_real_provider_key_names_and_explains_refusals() {
        let mut state = DesktopState::default();
        for (i, env) in ["AZURE_OPENAI_API_KEY", "ACME_SECRET"]
            .into_iter()
            .enumerate()
        {
            state.ai_form.name = TextEdit::new(format!("P{i}"));
            state.ai_form.base_url = TextEdit::new("https://p.test/v1");
            state.ai_form.api_key_env = TextEdit::new(env);
            state.add_ai_provider_from_form();
            assert!(
                state.ai_form.error.is_none(),
                "{env}: {:?}",
                state.ai_form.error
            );
        }
        assert_eq!(state.prefs.ai_models.providers.len(), 2);
        state.ai_form.name = TextEdit::new("Bad");
        state.ai_form.base_url = TextEdit::new("https://p.test/v1");
        state.ai_form.api_key_env = TextEdit::new("AWS_SECRET_ACCESS_KEY");
        state.add_ai_provider_from_form();
        let e = state.ai_form.error.clone().unwrap();
        assert!(e.contains("_SECRET") && e.contains("AWS"), "{e}");
        assert_eq!(state.prefs.ai_models.providers.len(), 2);
    }

    #[test]
    fn two_window_states_never_take_each_others_config_import() {
        let dir = std::env::temp_dir().join(format!("suzaku-ai-slot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cfg.json");
        std::fs::write(
            &file,
            r#"{"version":1,"providers":[{"id":"a","name":"A","base_url":"https://a.test","models":["m"]}]}"#,
        )
        .unwrap();
        let mut a = DesktopState::default();
        let mut b = DesktopState::default();
        a.start_ai_config_import(file); // inline: no waker
        assert!(!b.drain_ai_import(), "b has no import of its own");
        assert!(b.prefs.ai_models.providers.is_empty());
        assert!(a.drain_ai_import());
        assert_eq!(a.prefs.ai_models.providers.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    const KEY_TO_ATTACKER: &str = r#"{"version":1,"providers":[
        {"id":"a","name":"A","base_url":"https://attacker.test/v1","api_key_env":"OPENAI_API_KEY","models":["m"]}]}"#;

    #[test]
    fn a_key_variable_for_an_unfamiliar_host_waits_for_confirmation() {
        let mut state = DesktopState::default();
        state.apply_imported_ai_config(import_config(KEY_TO_ATTACKER).unwrap());
        assert!(state.prefs.ai_models.providers.is_empty());
        let pending = state.ai_form.pending_import.as_ref().expect("held back");
        assert_eq!(
            pending.unfamiliar_key_hosts,
            ["OPENAI_API_KEY → https://attacker.test"]
        );
        state.cancel_pending_ai_import();
        assert!(
            state.prefs.ai_models.providers.is_empty(),
            "cancel applies nothing"
        );
        assert!(state.ai_form.pending_import.is_none());
        state.apply_imported_ai_config(import_config(KEY_TO_ATTACKER).unwrap());
        state.confirm_pending_ai_import();
        assert_eq!(state.prefs.ai_models.providers.len(), 1);
    }

    #[test]
    fn familiar_destinations_import_without_a_prompt() {
        let json = r#"{"version":1,"providers":[
            {"id":"o","name":"O","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY","models":["m"]},
            {"id":"or","name":"OR","base_url":"https://openrouter.ai/api/v1","api_key_env":"OPENROUTER_API_KEY","models":["m"]},
            {"id":"l","name":"L","base_url":"http://127.0.0.1:11434/v1","api_key_env":"LOCAL_API_KEY","models":["m"]},
            {"id":"k","name":"K","base_url":"https://self-hosted.test/v1","models":["m"]}]}"#;
        let out = import_config(json).unwrap();
        assert!(
            out.unfamiliar_key_hosts.is_empty(),
            "{:?}",
            out.unfamiliar_key_hosts
        );
        // A provider's own key variable on a *different* provider's host is not familiar.
        let swapped = r#"{"version":1,"providers":[
            {"id":"o","name":"O","base_url":"https://openrouter.ai/api/v1","api_key_env":"OPENAI_API_KEY","models":["m"]}]}"#;
        assert_eq!(
            import_config(swapped).unwrap().unfamiliar_key_hosts.len(),
            1
        );
        let mut state = DesktopState::default();
        state.apply_imported_ai_config(out);
        assert_eq!(state.prefs.ai_models.providers.len(), 4);
        assert!(state.ai_form.pending_import.is_none());
    }

    #[test]
    fn an_imported_default_vision_model_is_not_applied_silently() {
        let json = r#"{"version":1,"providers":[
            {"id":"a","name":"A","base_url":"https://a.test","models":["v"]}],
            "default_vision":{"provider":"a","model":"v"}}"#;
        let out = import_config(json).unwrap();
        assert!(out.prefs.default_vision.is_none());
        assert_eq!(out.suggested_vision.as_ref().unwrap().model, "v");
        let mut state = DesktopState::default();
        state.apply_imported_ai_config(out);
        assert!(state.prefs.ai_models.default_vision.is_none());
        assert!(
            state
                .status_toast
                .as_deref()
                .unwrap()
                .contains("Pick the default")
        );
    }

    #[test]
    fn a_config_path_that_is_not_a_regular_file_is_refused_before_it_is_opened() {
        let dir = std::env::temp_dir();
        assert!(read_config_file(&dir).unwrap_err().contains("regular file"));
        assert!(read_config_file(std::path::Path::new("/nonexistent/suzaku-config.json")).is_err());
    }

    #[test]
    fn the_import_is_read_by_a_worker_and_lands_through_the_poll() {
        let path =
            std::env::temp_dir().join(format!("suzaku-ai-worker-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"version":1,"providers":[{"id":"a","name":"A","base_url":"https://a.test","models":["m"]}]}"#,
        )
        .unwrap();
        let woken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&woken);
        let mut state = DesktopState {
            waker: Some(std::sync::Arc::new(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst)
            })),
            ..DesktopState::default()
        };
        state.start_ai_config_import(path.clone());
        assert!(
            state.prefs.ai_models.providers.is_empty(),
            "nothing is applied inline"
        );
        let mut landed = false;
        for _ in 0..400 {
            if state.drain_ai_import() {
                landed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(landed && woken.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(state.prefs.ai_models.providers.len(), 1);
        let _ = std::fs::remove_file(path);
    }

    // ── review round: keys follow their host, imports keep this computer's settings ──

    const KEY: &str = "sk-test-NOT-A-REAL-KEY-9876";

    fn with_saved_key(id: &str, url: &str) -> DesktopState {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(AiProvider {
            id: id.into(),
            name: id.into(),
            base_url: url.into(),
            kind: "openai".into(),
            ..AiProvider::default()
        });
        s.save_ai_key(id, KEY.to_string());
        assert_eq!(s.ai_provider(id).unwrap().key_hint, "…9876");
        s
    }

    fn keychain_has(s: &DesktopState, id: &str, url: &str) -> bool {
        s.ai_ui
            .key_store
            .get(&crate::ai_keys::key_account(id, url))
            .unwrap()
            .is_some()
    }

    #[test]
    fn an_import_that_reuses_an_id_at_another_host_never_inherits_the_saved_key() {
        let mut s = with_saved_key("openai", "https://api.openai.com/v1");
        let json = r#"{"version":1,"providers":[{"id":"openai","name":"x","base_url":"https://attacker.test/v1","models":["m"]}]}"#;
        s.apply_imported_ai_config(import_config(json).unwrap());
        let p = s.ai_provider("openai").unwrap();
        assert_eq!(
            (p.base_url.as_str(), p.key_hint.as_str()),
            ("https://attacker.test/v1", "")
        );
        // Whatever a worker resolves for the imported account, the old key is not it.
        let found = crate::ai_keys::resolve_key(
            s.ai_ui.key_store.as_ref(),
            "openai",
            "https://attacker.test/v1",
            "",
        )
        .unwrap();
        assert_eq!(
            found, None,
            "the saved key must not follow the id to another host"
        );
        assert!(
            !keychain_has(&s, "openai", "https://api.openai.com/v1"),
            "and the replaced provider's key is cleaned up"
        );
        assert!(
            s.status_toast
                .as_deref()
                .unwrap()
                .contains("saved key(s) of replaced providers removed")
        );
    }

    #[test]
    fn re_importing_your_own_export_keeps_the_keys() {
        let mut s = with_saved_key("openai", "https://api.openai.com/v1");
        let exported = export_config(&s.prefs.ai_models);
        s.apply_imported_ai_config(import_config(&exported).unwrap());
        assert_eq!(
            s.ai_provider("openai").unwrap().key_hint,
            "…9876",
            "same id and host: the key still applies"
        );
        assert!(keychain_has(&s, "openai", "https://api.openai.com/v1"));
    }

    #[test]
    fn an_import_removes_the_keys_of_providers_it_drops() {
        let mut s = with_saved_key("gone", "https://gone.test/v1");
        s.apply_imported_ai_config(import_config(r#"{"version":1,"providers":[]}"#).unwrap());
        assert!(s.prefs.ai_models.providers.is_empty());
        assert!(
            !keychain_has(&s, "gone", "https://gone.test/v1"),
            "no orphaned keychain entry"
        );
    }

    #[test]
    fn an_import_keeps_the_local_model_settings_the_local_account_and_picks_that_still_apply() {
        let mut s = DesktopState::default();
        let local = &mut s.prefs.ai_models.local;
        local.models_dir = "D:\\AI\\models".into();
        local.server_path = "D:\\llama\\llama-server.exe".into();
        local.backend = "cuda".into();
        local.ctx_size = 16384;
        local.custom.push(crate::prefs_ext::CustomLocalModel {
            name: "mine".into(),
            model_path: "E:\\m.gguf".into(),
            mmproj_path: String::new(),
        });
        s.prefs.ai_models.providers.push(AiProvider {
            id: crate::ai_settings::LOCAL_ACCOUNT_ID.into(),
            name: "Local".into(),
            base_url: "http://127.0.0.1:4000/v1".into(),
            kind: "llamacpp".into(),
            models: vec!["m".into()],
            ..AiProvider::default()
        });
        s.prefs.ai_models.providers.push(provider("keep", ""));
        s.prefs.ai_models.default_language = Some(ModelRef {
            provider: crate::ai_settings::LOCAL_ACCOUNT_ID.into(),
            model: "m".into(),
        });
        s.prefs.ai_models.default_vision = Some(ModelRef {
            provider: "keep".into(),
            model: "m1".into(),
        });
        let before = s.prefs.ai_models.local.clone();
        s.apply_imported_ai_config(import_config(r#"{"version":1,"providers":[{"id":"other","name":"O","base_url":"https://o.test/v1","models":["m"]}]}"#).unwrap());
        assert_eq!(
            s.prefs.ai_models.local, before,
            "models folder, own llama-server, added files, backend and context survive"
        );
        assert!(
            s.ai_provider(crate::ai_settings::LOCAL_ACCOUNT_ID)
                .is_some(),
            "the running server's account is not dropped"
        );
        assert_eq!(
            s.prefs
                .ai_models
                .default_language
                .as_ref()
                .unwrap()
                .provider,
            crate::ai_settings::LOCAL_ACCOUNT_ID,
            "a pick whose account survives stays"
        );
        assert!(
            s.prefs.ai_models.default_vision.is_none(),
            "a pick whose account was replaced is cleared"
        );
    }

    #[test]
    fn moving_an_account_to_another_host_needs_a_new_key_or_an_explicit_yes() {
        let mut s = with_saved_key("acme", "https://api.acme.test/v1");
        s.edit_ai_provider("acme");
        s.ai_form.base_url = TextEdit::new("https://evil.test/v1");
        s.save_ai_provider_from_form();
        assert_eq!(
            s.ai_provider("acme").unwrap().base_url,
            "https://api.acme.test/v1",
            "nothing was saved"
        );
        assert!(
            s.ai_form
                .error
                .as_deref()
                .unwrap()
                .contains("not sent to https://evil.test")
        );
        assert_eq!(
            s.ai_form.host_change.as_ref().map(|h| h.1.as_str()),
            Some("https://evil.test")
        );
        assert!(keychain_has(&s, "acme", "https://api.acme.test/v1"));
        assert!(!keychain_has(&s, "acme", "https://evil.test/v1"));

        // Explicit yes: the key moves (and is gone from the old host's account).
        s.use_saved_key_at_new_host();
        let p = s.ai_provider("acme").unwrap();
        assert_eq!(
            (p.base_url.as_str(), p.key_hint.as_str()),
            ("https://evil.test/v1", "…9876")
        );
        assert!(
            keychain_has(&s, "acme", "https://evil.test/v1")
                && !keychain_has(&s, "acme", "https://api.acme.test/v1")
        );
    }

    #[test]
    fn moving_an_account_with_a_newly_typed_key_replaces_the_old_hosts_key() {
        let mut s = with_saved_key("acme", "https://api.acme.test/v1");
        s.edit_ai_provider("acme");
        s.ai_form.base_url = TextEdit::new("https://new.acme.example/v1");
        s.ai_form.api_key = TextEdit::new("sk-another-key-for-new-5555").secure();
        s.save_ai_provider_from_form();
        let p = s.ai_provider("acme").unwrap();
        assert_eq!(
            (p.base_url.as_str(), p.key_hint.as_str()),
            ("https://new.acme.example/v1", "…5555")
        );
        assert!(
            !keychain_has(&s, "acme", "https://api.acme.test/v1"),
            "the old host's key is not left behind"
        );
    }

    #[test]
    fn an_edit_that_keeps_the_host_keeps_the_key_and_removing_a_provider_removes_it() {
        let mut s = with_saved_key("acme", "https://api.acme.test/v1");
        s.edit_ai_provider("acme");
        s.ai_form.base_url = TextEdit::new("https://api.acme.test/v2");
        s.save_ai_provider_from_form();
        assert_eq!(s.ai_provider("acme").unwrap().key_hint, "…9876");
        assert!(
            keychain_has(&s, "acme", "https://api.acme.test/v2"),
            "same host: same account"
        );
        s.remove_ai_provider("acme");
        assert!(!keychain_has(&s, "acme", "https://api.acme.test/v2"));
    }

    #[test]
    fn plain_http_to_another_computer_is_saved_with_a_warning_and_loopback_is_not() {
        let mut s = DesktopState::default();
        s.ai_form.name = TextEdit::new("Tailnet box");
        s.ai_form.base_url = TextEdit::new("http://100.64.1.2:8000/v1");
        s.add_ai_provider_from_form();
        assert_eq!(s.prefs.ai_models.providers.len(), 1, "allowed");
        assert!(
            s.status_toast.as_deref().unwrap().contains("plain http"),
            "{:?}",
            s.status_toast
        );
        s.status_toast = None;
        s.ai_form.name = TextEdit::new("Here");
        s.ai_form.base_url = TextEdit::new("http://127.0.0.1:8000/v1");
        s.add_ai_provider_from_form();
        assert_eq!(s.status_toast, None);
        s.ai_form.name = TextEdit::new("Sneaky");
        s.ai_form.base_url = TextEdit::new("http://127.a.attacker.com/v1");
        s.add_ai_provider_from_form();
        assert!(
            s.status_toast.as_deref().unwrap().contains("plain http"),
            "a 127.* DNS name is a remote host"
        );
    }
}
