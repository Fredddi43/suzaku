//! API-key storage for AI providers: the operating system's keychain (Windows Credential
//! Manager, macOS Keychain, the Secret Service on Linux), never the settings file.
//!
//! There is no plaintext fallback. When no keychain is reachable (a headless Linux box with no
//! Secret Service) saving a key fails with a message that points at the other key source, an
//! environment variable named on the provider. A key is read where it is used (on a worker
//! thread, because a keychain can show an unlock prompt) and is never logged, exported or put in
//! a URL; the UI only ever shows the last four characters ([`key_hint`]).

use std::sync::Arc;
#[cfg(test)]
use std::{collections::HashMap, sync::Mutex};

/// Where saved keys live. Calls may block (a keychain can prompt), so callers use a worker.
pub trait KeyStore: Send + Sync {
    fn get(&self, provider_id: &str) -> Result<Option<String>, String>;
    fn set(&self, provider_id: &str, key: &str) -> Result<(), String>;
    fn delete(&self, provider_id: &str) -> Result<(), String>;
}

/// The store the app uses: the OS keychain, or an in-memory map under `cfg(test)` so tests never
/// touch a real keychain.
pub fn default_store() -> Arc<dyn KeyStore> {
    #[cfg(test)]
    {
        Arc::new(MemoryKeyStore::default())
    }
    #[cfg(not(test))]
    {
        Arc::new(OsKeyStore)
    }
}

/// How the UI names a saved key: the last four characters, or "••••" for a shorter key.
pub fn key_hint(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
    if chars.len() < 12 {
        return "••••".to_string();
    }
    format!("…{}", chars[chars.len() - 4..].iter().collect::<String>())
}

/// The keychain account for a provider id and the HTTP origin it was saved for.
/// A key is only ever found for that pair, so an account whose address changes (an edit, or an
/// imported config that reuses the id) cannot inherit the key and send it somewhere new.
pub fn key_account(provider_id: &str, base_url: &str) -> String {
    let host =
        phoenix_ai::providers::url_origin(base_url).unwrap_or_else(|| "unknown-host".to_string());
    format!("{provider_id}@{host}")
}

/// The key to use for a provider at `base_url`: the keychain's (for exactly that id and host),
/// else the provider's environment variable.
pub fn resolve_key(
    store: &dyn KeyStore,
    provider_id: &str,
    base_url: &str,
    key_env: &str,
) -> Result<Option<String>, String> {
    match store.get(&key_account(provider_id, base_url)) {
        Ok(Some(key)) if !key.trim().is_empty() => return Ok(Some(key)),
        Ok(_) => {}
        // A keychain that cannot be reached is no reason to ignore an environment variable.
        Err(e) if key_env.is_empty() => return Err(e),
        Err(_) => {}
    }
    if !key_env.is_empty()
        && let Ok(value) = std::env::var(key_env)
        && !value.trim().is_empty()
    {
        return Ok(Some(value));
    }
    Ok(None)
}

#[cfg(not(test))]
const SERVICE: &str = "Suzaku AI provider keys";

/// The OS keychain.
#[cfg(not(test))]
pub struct OsKeyStore;

#[cfg(not(test))]
impl OsKeyStore {
    fn entry(provider_id: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(SERVICE, provider_id).map_err(describe)
    }
}

#[cfg(not(test))]
fn describe(error: keyring::Error) -> String {
    match error {
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_) => {
            "no system keychain is available here; set the key in the environment variable named on the provider instead"
                .to_string()
        }
        other => format!("the system keychain refused: {other}"),
    }
}

#[cfg(not(test))]
impl KeyStore for OsKeyStore {
    fn get(&self, provider_id: &str) -> Result<Option<String>, String> {
        match Self::entry(provider_id)?.get_password() {
            Ok(key) => Ok(Some(key)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(describe(e)),
        }
    }
    fn set(&self, provider_id: &str, key: &str) -> Result<(), String> {
        Self::entry(provider_id)?
            .set_password(key)
            .map_err(describe)
    }
    fn delete(&self, provider_id: &str) -> Result<(), String> {
        match Self::entry(provider_id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(describe(e)),
        }
    }
}

/// A store in memory: the test double.
#[cfg(test)]
#[derive(Default)]
pub struct MemoryKeyStore {
    keys: Mutex<HashMap<String, String>>,
    /// When set, every call fails like a machine with no keychain.
    pub unavailable: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl MemoryKeyStore {
    fn check(&self) -> Result<(), String> {
        if self.unavailable.load(std::sync::atomic::Ordering::Relaxed) {
            Err("no system keychain is available here; set the key in the environment variable named on the provider instead".to_string())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
impl KeyStore for MemoryKeyStore {
    fn get(&self, provider_id: &str) -> Result<Option<String>, String> {
        self.check()?;
        Ok(self
            .keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(provider_id)
            .cloned())
    }
    fn set(&self, provider_id: &str, key: &str) -> Result<(), String> {
        self.check()?;
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_string(), key.to_string());
        Ok(())
    }
    fn delete(&self, provider_id: &str) -> Result<(), String> {
        self.check()?;
        self.keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(provider_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hint_shows_only_the_last_four_characters_of_a_long_key() {
        assert_eq!(key_hint("sk-proj-abcdefghijklmnop1234"), "…1234");
        assert_eq!(
            key_hint("short"),
            "••••",
            "a short value is not partly revealed"
        );
        assert_eq!(key_hint("  sk-proj-abcdefghijklmnop1234  "), "…1234");
        assert!(!key_hint("sk-proj-abcdefghijklmnop1234").contains("proj"));
    }

    #[test]
    fn the_keychain_wins_and_the_environment_is_the_fallback() {
        let store = MemoryKeyStore::default();
        // PATH is set in every test environment; reading it never needs an unsafe env write.
        let var = "PATH";
        let from_env = std::env::var(var).unwrap();
        let url = "https://api.example.test/v1";
        assert_eq!(resolve_key(&store, "p", url, "").unwrap(), None);
        assert_eq!(
            resolve_key(&store, "p", url, "SUZAKU_TEST_SURELY_UNSET_API_KEY").unwrap(),
            None
        );
        assert_eq!(
            resolve_key(&store, "p", url, var).unwrap().as_deref(),
            Some(from_env.as_str())
        );
        store.set(&key_account("p", url), "from-keychain").unwrap();
        assert_eq!(
            resolve_key(&store, "p", url, var).unwrap().as_deref(),
            Some("from-keychain")
        );
        store.delete(&key_account("p", url)).unwrap();
        assert_eq!(
            resolve_key(&store, "p", url, var).unwrap().as_deref(),
            Some(from_env.as_str())
        );
    }

    #[test]
    fn a_key_is_only_found_for_the_id_and_host_it_was_saved_for() {
        let store = MemoryKeyStore::default();
        let saved_for = "https://api.openai.com/v1";
        store
            .set(&key_account("openai", saved_for), "sk-real")
            .unwrap();
        assert_eq!(
            resolve_key(&store, "openai", "https://api.openai.com/v1/", "")
                .unwrap()
                .as_deref(),
            Some("sk-real"),
            "same host, any path"
        );
        assert_eq!(
            resolve_key(&store, "openai", "https://attacker.test/v1", "").unwrap(),
            None,
            "same id, other host"
        );
        assert_eq!(
            resolve_key(&store, "other", saved_for, "").unwrap(),
            None,
            "same host, other id"
        );
        assert_eq!(
            resolve_key(&store, "openai", "https://API.OPENAI.COM:443/x", "")
                .unwrap()
                .as_deref(),
            Some("sk-real")
        );
        for other in ["http://api.openai.com/v1", "https://api.openai.com:8443/v1"] {
            assert_eq!(resolve_key(&store, "openai", other, "").unwrap(), None);
        }
        assert_eq!(key_account("a", "not a url"), "a@unknown-host");
    }

    #[test]
    fn an_unreachable_keychain_fails_loudly_and_never_falls_back_to_a_file() {
        let store = MemoryKeyStore::default();
        store
            .unavailable
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let err = store.set("p", "k").unwrap_err();
        assert!(err.contains("environment variable"), "{err}");
        // With no environment variable named, reading reports the failure rather than "no key".
        assert!(resolve_key(&store, "p", "https://x.test/v1", "").is_err());
        // With one named, the environment still works.
        let from_env = std::env::var("PATH").unwrap();
        assert_eq!(
            resolve_key(&store, "p", "https://x.test/v1", "PATH")
                .unwrap()
                .as_deref(),
            Some(from_env.as_str())
        );
    }
}
