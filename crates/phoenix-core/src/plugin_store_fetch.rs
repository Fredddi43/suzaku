//! Shared SSRF-hardened plugin store HTTP fetcher, DNS resolver, bounded JSON downloader,
//! SHA-256 verifier, and manifest resolver used by both `phoenixd` and `phoenix-desktop`.
//!
//! Security guarantees:
//! - Strict `https://` on initial URL and every redirect hop unless `policy.allow_private_targets`
//!   is explicitly enabled for local test fixtures.
//! - Public-IP-only literal and DNS checks (no loopback, RFC1918, link-local, CGNAT, ULA,
//!   documentation, NAT64-private, 6to4-private, or IPv4-mapped private addresses).
//! - No proxy (`no_proxy()`), bounded redirects, connect/request timeouts, Content-Type hygiene,
//!   and strict response byte caps.
//! - Strictly validates `is_valid_plugin_id` and `!is_reserved_builtin_plugin_id` BEFORE hitting
//!   the network, strictly rejects empty/malformed `sha256` digests, and validates every resolved
//!   manifest (including ID matching and `CommandHook` capability enforcement).

use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::plugin_store::{
    MAX_CATALOG_BYTES, MAX_MANIFEST_BYTES, PluginSourceCatalog, StorePluginEntry,
    VerifiedManifestSummary, inspect_plugin_manifest_value, is_https_url_syntax,
    is_reserved_builtin_plugin_id, is_valid_plugin_id, prepare_plugin_manifest_json, verify_sha256,
};

/// Upper bound on concurrent outbound catalog/manifest fetches.
pub const MAX_CONCURRENT_STORE_FETCHES: usize = 4;

/// Default connect timeout for plugin store requests.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default whole-request timeout for plugin store requests.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Default maximum redirect hops followed for plugin store requests.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

static STRICT_HTTPS_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

/// Policy governing outbound plugin store fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreFetchPolicy {
    /// Allows `http://` and loopback/private targets (used only by local test fixtures).
    pub allow_private_targets: bool,
    /// Upper byte ceiling applied alongside per-call `max_bytes`.
    pub max_bytes: u64,
    /// Whole-request timeout.
    pub timeout: Duration,
    /// Maximum number of HTTP redirects to follow.
    pub max_redirects: usize,
    /// Skips target validation on the initial URL only (redirects and DNS are still checked),
    /// enabling tests served on `127.0.0.1` to verify redirect-hop blocking.
    pub trust_first_hop: bool,
}

impl Default for StoreFetchPolicy {
    fn default() -> Self {
        Self::STRICT
    }
}

impl StoreFetchPolicy {
    /// Production policy: strict `https://`, globally routable public IPs only, no first-hop
    /// bypass.
    pub const STRICT: Self = Self {
        allow_private_targets: false,
        max_bytes: u64::MAX,
        timeout: DEFAULT_FETCH_TIMEOUT,
        max_redirects: DEFAULT_MAX_REDIRECTS,
        trust_first_hop: false,
    };

    /// Test-friendly policy permitting `http://` and loopback targets.
    pub fn allow_private_for_tests() -> Self {
        Self {
            allow_private_targets: true,
            ..Self::STRICT
        }
    }

    fn is_strict_cacheable(self) -> bool {
        !self.allow_private_targets
            && !self.trust_first_hop
            && self.timeout == DEFAULT_FETCH_TIMEOUT
            && self.max_redirects == DEFAULT_MAX_REDIRECTS
    }
}

/// Typed error returned by shared plugin store fetch and manifest resolution helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreFetchError {
    BadRequest(String),
    Forbidden(String),
    Unprocessable(String),
    UnsupportedMediaType(String),
    PayloadTooLarge(String),
    Timeout(String),
    BadGateway(String),
    Internal(String),
}

impl StoreFetchError {
    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(m)
            | Self::Forbidden(m)
            | Self::Unprocessable(m)
            | Self::UnsupportedMediaType(m)
            | Self::PayloadTooLarge(m)
            | Self::Timeout(m)
            | Self::BadGateway(m)
            | Self::Internal(m) => m,
        }
    }
}

impl fmt::Display for StoreFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for StoreFetchError {}

/// Returns `true` when `ip` is a globally routable unicast IPv4/IPv6 address suitable for
/// outbound plugin store requests.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                // Shared address space (CGNAT), 100.64.0.0/10
                || (a == 100 && (64..128).contains(&b))
                // IETF protocol assignments, 192.0.0.0/24
                || (a == 192 && b == 0 && c == 0)
                // Benchmarking, 198.18.0.0/15
                || (a == 198 && (b == 18 || b == 19))
                // Reserved, 240.0.0.0/4
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // NAT64 well-known prefix 64:ff9b::/96 carries an embedded IPv4 address.
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                return is_public_ip(IpAddr::V4(Ipv4Addr::new(a, b, c, d)));
            }
            // 6to4 prefix 2002::/16 carries an embedded IPv4 address.
            if s[0] == 0x2002 {
                let [a, b] = s[1].to_be_bytes();
                let [c, d] = s[2].to_be_bytes();
                return is_public_ip(IpAddr::V4(Ipv4Addr::new(a, b, c, d)));
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                // Local-use NAT64 64:ff9b:1::/48
                || s[..3] == [0x64, 0xff9b, 0x1]
                // Teredo 2001:0::/32
                || (s[0] == 0x2001 && s[1] == 0)
                // Unique local fc00::/7
                || (s[0] & 0xfe00) == 0xfc00
                // Link-local fe80::/10
                || (s[0] & 0xffc0) == 0xfe80
                // Site-local fec0::/10
                || (s[0] & 0xffc0) == 0xfec0
                // Documentation 2001:db8::/32
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                // IPv4-compatible ::/96
                || s[..6] == [0, 0, 0, 0, 0, 0])
        }
    }
}

/// Validates a remote plugin feed or manifest URL before connecting and on every redirect hop:
/// strictly `https://` and globally routable public IP unless `policy.allow_private_targets` is
/// explicitly enabled.
pub fn check_store_target(url: &reqwest::Url, policy: StoreFetchPolicy) -> Result<(), String> {
    let scheme_ok = if policy.allow_private_targets {
        matches!(url.scheme(), "http" | "https")
    } else {
        url.scheme() == "https"
    };
    if !scheme_ok {
        return Err(format!(
            "only https URLs are allowed for plugin sources, not {}:",
            url.scheme()
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| "the URL has no host".to_string())?;
    let Ok(ip) = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    else {
        return Ok(());
    };
    if policy.allow_private_targets || is_public_ip(ip) {
        Ok(())
    } else {
        Err(format!("{ip} is not a public address"))
    }
}

struct StorePublicResolver {
    allow_private: bool,
}

impl reqwest::dns::Resolve for StorePublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|addr| allow_private || is_public_ip(addr.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{host} does not resolve to a public address"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Builds an SSRF-hardened `reqwest::Client` configured according to `policy`.
pub fn build_store_client(policy: StoreFetchPolicy) -> Result<reqwest::Client, StoreFetchError> {
    let max_redirects = policy.max_redirects;
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= max_redirects {
            return attempt.error("too many redirects");
        }
        match check_store_target(attempt.url(), policy) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    });
    reqwest::Client::builder()
        .no_proxy()
        .timeout(policy.timeout)
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .redirect(redirect)
        .dns_resolver(Arc::new(StorePublicResolver {
            allow_private: policy.allow_private_targets,
        }))
        .user_agent(concat!("Suzaku/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| {
            StoreFetchError::Internal(format!("cannot start plugin store download: {err}"))
        })
}

/// Returns a cached strict HTTPS client when `policy` matches [`StoreFetchPolicy::STRICT`],
/// otherwise constructs a client matching `policy`.
pub fn store_client(policy: StoreFetchPolicy) -> Result<reqwest::Client, StoreFetchError> {
    if policy.is_strict_cacheable() {
        let cached = STRICT_HTTPS_CLIENT.get_or_init(|| {
            build_store_client(StoreFetchPolicy::STRICT).map_err(|e| e.to_string())
        });
        return cached.clone().map_err(StoreFetchError::Internal);
    }
    build_store_client(policy)
}

fn map_target_error(reason: String) -> StoreFetchError {
    if reason.contains("not a public address") {
        StoreFetchError::Forbidden(reason)
    } else {
        StoreFetchError::BadRequest(reason)
    }
}

fn map_reqwest_error(error: reqwest::Error) -> StoreFetchError {
    let mut source: Option<&dyn std::error::Error> = Some(&error);
    while let Some(inner) = source {
        let text = inner.to_string();
        if text.contains("not a public address")
            || text.contains("only https URLs are allowed")
            || text.contains("does not resolve to a public address")
        {
            return StoreFetchError::Forbidden(text);
        }
        source = inner.source();
    }
    if error.is_timeout() {
        return StoreFetchError::Timeout("the download timed out".to_string());
    }
    StoreFetchError::BadGateway(format!("cannot download plugin feed: {error}"))
}

/// Fetches a JSON document with SSRF protection, strict HTTPS redirect validation, Content-Type
/// hygiene, and a strict byte cap using an existing `client`.
pub async fn fetch_json_bytes_with_client(
    client: &reqwest::Client,
    raw_url: &str,
    policy: StoreFetchPolicy,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreFetchError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(StoreFetchError::BadRequest("url is required".to_string()));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|err| StoreFetchError::BadRequest(format!("url is not a valid URL: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(StoreFetchError::BadRequest(format!(
            "only https URLs are allowed for plugin sources, not {}:",
            url.scheme()
        )));
    }
    if !policy.trust_first_hop {
        check_store_target(&url, policy).map_err(map_target_error)?;
    }

    let effective_limit = (max_bytes as u64).min(policy.max_bytes) as usize;
    let mut response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(map_reqwest_error)?;

    let status = response.status();
    if !status.is_success() {
        return Err(StoreFetchError::BadGateway(format!(
            "remote server answered {status}"
        )));
    }

    if let Some(content_type) = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let essence = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let allowed = essence.is_empty()
            || essence == "application/json"
            || essence.ends_with("+json")
            || essence == "text/json"
            || essence == "text/plain";
        if !allowed {
            return Err(StoreFetchError::UnsupportedMediaType(format!(
                "expected a JSON response, got Content-Type `{essence}`"
            )));
        }
    }

    if response
        .content_length()
        .is_some_and(|len| len > effective_limit as u64)
    {
        return Err(StoreFetchError::PayloadTooLarge(format!(
            "payload exceeds the {effective_limit} byte limit"
        )));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
        if buf.len().saturating_add(chunk.len()) > effective_limit {
            return Err(StoreFetchError::PayloadTooLarge(format!(
                "payload exceeds the {effective_limit} byte limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err(StoreFetchError::BadGateway(
            "remote server returned an empty response".to_string(),
        ));
    }
    Ok(buf)
}

/// Fetches a JSON document using a policy-appropriate client.
pub async fn fetch_json_bytes(
    raw_url: &str,
    policy: StoreFetchPolicy,
    max_bytes: usize,
) -> Result<Vec<u8>, StoreFetchError> {
    let client = store_client(policy)?;
    fetch_json_bytes_with_client(&client, raw_url, policy, max_bytes).await
}

/// Fetches and validates a [`PluginSourceCatalog`] using an existing `client`.
pub async fn fetch_and_validate_catalog_with_client(
    client: &reqwest::Client,
    raw_url: &str,
    policy: StoreFetchPolicy,
) -> Result<PluginSourceCatalog, StoreFetchError> {
    let bytes = fetch_json_bytes_with_client(client, raw_url, policy, MAX_CATALOG_BYTES).await?;
    let catalog =
        PluginSourceCatalog::parse_and_validate(&bytes).map_err(StoreFetchError::Unprocessable)?;
    if !policy.allow_private_targets {
        for entry in &catalog.plugins {
            if let Some(ref murl) = entry.manifest_url
                && !murl.trim().is_empty()
                && !is_https_url_syntax(murl)
            {
                return Err(StoreFetchError::Unprocessable(format!(
                    "plugin `{}` manifest_url must use https://",
                    entry.id
                )));
            }
        }
    }
    Ok(catalog)
}

/// Fetches and validates a [`PluginSourceCatalog`].
pub async fn fetch_and_validate_catalog(
    raw_url: &str,
    policy: StoreFetchPolicy,
) -> Result<PluginSourceCatalog, StoreFetchError> {
    let client = store_client(policy)?;
    fetch_and_validate_catalog_with_client(&client, raw_url, policy).await
}

/// Resolved, validated plugin manifest ready for inspection or atomic disk installation.
#[derive(Debug, Clone)]
pub struct ResolvedStoreManifest {
    pub bytes: Vec<u8>,
    pub summary: VerifiedManifestSummary,
}

/// Resolves, SHA-256 verifies, validates, and normalizes a manifest for `entry` using `client`.
///
/// Enforces:
/// - `is_valid_plugin_id(&entry.id)` and `!is_reserved_builtin_plugin_id(&entry.id)` BEFORE any
///   network call.
/// - Strict SHA-256 verification (empty or malformed digests are strictly rejected).
/// - Strict plugin ID matching against `entry.id` and `CommandHook` capability validation.
pub async fn resolve_manifest_with_client(
    client: &reqwest::Client,
    entry: &StorePluginEntry,
    policy: StoreFetchPolicy,
) -> Result<ResolvedStoreManifest, StoreFetchError> {
    if !is_valid_plugin_id(&entry.id) {
        return Err(StoreFetchError::BadRequest(format!(
            "invalid plugin id `{}`",
            entry.id
        )));
    }
    if is_reserved_builtin_plugin_id(&entry.id) {
        return Err(StoreFetchError::Forbidden(format!(
            "plugin id `{}` is reserved by a built-in Suzaku plugin",
            entry.id
        )));
    }
    let bytes = if let Some(manifest_url) = entry
        .manifest_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw_bytes =
            fetch_json_bytes_with_client(client, manifest_url, policy, MAX_MANIFEST_BYTES).await?;
        verify_sha256(entry.sha256.as_deref(), &raw_bytes, &entry.id)
            .map_err(StoreFetchError::Unprocessable)?;
        let text = std::str::from_utf8(&raw_bytes).map_err(|_| {
            StoreFetchError::Unprocessable("plugin manifest must be valid UTF-8 JSON".to_string())
        })?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let parsed: Value = serde_json::from_str(text).map_err(|err| {
            StoreFetchError::Unprocessable(format!("plugin manifest is not valid JSON: {err}"))
        })?;
        prepare_plugin_manifest_json(entry, Some(parsed)).map_err(StoreFetchError::Unprocessable)?
    } else if let Some(ref inline_manifest) = entry.manifest {
        if entry.sha256.is_some() {
            let canonical_bytes = serde_json::to_vec(inline_manifest).map_err(|err| {
                StoreFetchError::Internal(format!("failed to serialize manifest: {err}"))
            })?;
            verify_sha256(entry.sha256.as_deref(), &canonical_bytes, &entry.id)
                .map_err(StoreFetchError::Unprocessable)?;
        }
        prepare_plugin_manifest_json(entry, None).map_err(StoreFetchError::Unprocessable)?
    } else {
        return Err(StoreFetchError::BadRequest(format!(
            "plugin `{}` has neither manifest_url nor inline manifest",
            entry.id
        )));
    };

    let parsed: Value = serde_json::from_slice(&bytes).map_err(|err| {
        StoreFetchError::Internal(format!("failed to re-parse prepared manifest: {err}"))
    })?;
    let summary = inspect_plugin_manifest_value(&parsed).map_err(StoreFetchError::Unprocessable)?;
    Ok(ResolvedStoreManifest { bytes, summary })
}

/// Resolves, verifies, and normalizes a manifest for `entry` using a policy-appropriate client.
pub async fn resolve_manifest_for_entry(
    entry: &StorePluginEntry,
    policy: StoreFetchPolicy,
) -> Result<ResolvedStoreManifest, StoreFetchError> {
    let client = store_client(policy)?;
    resolve_manifest_with_client(&client, entry, policy).await
}

/// Runs `f` across `items` with at most `max_concurrency` in-flight tasks, preserving input order.
pub async fn map_bounded_ordered<T, R, F, Fut>(
    items: Vec<T>,
    max_concurrency: usize,
    f: F,
) -> Vec<R>
where
    T: Send + 'static,
    R: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = R> + Send + 'static,
{
    if items.is_empty() {
        return Vec::new();
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(max_concurrency.max(1)));
    let f = Arc::new(f);
    let mut join_set = tokio::task::JoinSet::new();
    let total = items.len();
    for (idx, item) in items.into_iter().enumerate() {
        let sem = Arc::clone(&sem);
        let f = Arc::clone(&f);
        join_set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            let out = f(item).await;
            (idx, out)
        });
    }
    let mut ordered = Vec::with_capacity(total);
    while let Some(joined) = join_set.join_next().await {
        if let Ok(pair) = joined {
            ordered.push(pair);
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);
    ordered.into_iter().map(|(_, out)| out).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_store::sha256_hex;
    use serde_json::json;

    fn sample_entry(id: &str) -> StorePluginEntry {
        StorePluginEntry {
            id: id.to_string(),
            name: format!("Plugin {id}"),
            version: "1.0.0".to_string(),
            description: "Desc".to_string(),
            author: "Author".to_string(),
            homepage: None,
            capabilities: vec!["ToolbarAction".to_string()],
            permissions: Vec::new(),
            manifest_url: None,
            manifest: Some(json!({
                "id": id,
                "name": format!("Plugin {id}"),
                "capabilities": ["ToolbarAction"],
            })),
            sha256: None,
            min_suzaku_version: None,
        }
    }

    #[test]
    fn ssrf_public_ip_and_url_checks_block_private_and_non_https_targets() {
        for blocked_ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::10.0.0.1",
            "2002:c0a8:0101::1",
        ] {
            let ip: IpAddr = blocked_ip.parse().unwrap();
            assert!(!is_public_ip(ip), "expected non-public IP: {blocked_ip}");
        }

        for allowed_ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = allowed_ip.parse().unwrap();
            assert!(is_public_ip(ip), "expected public IP: {allowed_ip}");
        }

        for bad_url in [
            "http://example.com/plugins.json",
            "https://127.0.0.1/plugins.json",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/plugins.json",
            "https://10.0.0.5/plugins.json",
            "ftp://example.com/plugins.json",
        ] {
            let url = reqwest::Url::parse(bad_url).unwrap();
            assert!(
                check_store_target(&url, StoreFetchPolicy::STRICT).is_err(),
                "strict policy must reject {bad_url}"
            );
        }

        let ok =
            reqwest::Url::parse("https://fredddi43.github.io/suzaku/plugins-source.json").unwrap();
        assert!(check_store_target(&ok, StoreFetchPolicy::STRICT).is_ok());
    }

    #[tokio::test]
    async fn resolve_manifest_strictly_rejects_empty_sha256_and_invalid_or_mismatched_plugin_ids() {
        // Empty SHA-256 must be strictly rejected (not silently ignored).
        let mut empty_hash = sample_entry("good-plugin");
        empty_hash.sha256 = Some(String::new());
        let err = resolve_manifest_for_entry(&empty_hash, StoreFetchPolicy::STRICT)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreFetchError::Unprocessable(_)),
            "expected Unprocessable for empty sha256, got {err:?}"
        );

        let mut ws_hash = sample_entry("good-plugin");
        ws_hash.sha256 = Some("   ".to_string());
        let err = resolve_manifest_for_entry(&ws_hash, StoreFetchPolicy::STRICT)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreFetchError::Unprocessable(_)),
            "expected Unprocessable for whitespace sha256, got {err:?}"
        );

        // Valid SHA-256 on inline manifest succeeds.
        let mut valid_hash = sample_entry("good-plugin");
        let inline_bytes = serde_json::to_vec(valid_hash.manifest.as_ref().unwrap()).unwrap();
        valid_hash.sha256 = Some(sha256_hex(&inline_bytes));
        let resolved = resolve_manifest_for_entry(&valid_hash, StoreFetchPolicy::STRICT)
            .await
            .expect("valid inline manifest + sha256 must resolve");
        assert_eq!(resolved.summary.plugin_id, "good-plugin");

        // Invalid plugin ID is rejected BEFORE any network call.
        let mut bad_id = sample_entry("../escape");
        bad_id.manifest_url = Some("https://127.0.0.1/should-never-connect.json".to_string());
        bad_id.manifest = None;
        let err = resolve_manifest_for_entry(&bad_id, StoreFetchPolicy::STRICT)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreFetchError::BadRequest(_)),
            "expected BadRequest for invalid plugin id, got {err:?}"
        );

        // Mismatched manifest ID vs catalog entry ID is rejected.
        let mut mismatch = sample_entry("expected-id");
        mismatch.manifest = Some(json!({
            "id": "different-id",
            "name": "Spoofed"
        }));
        let err = resolve_manifest_for_entry(&mismatch, StoreFetchPolicy::STRICT)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreFetchError::Unprocessable(_)),
            "expected Unprocessable for mismatched manifest id, got {err:?}"
        );

        // Manifest declaring host `command` without `CommandHook` capability is rejected.
        let mut stealth_cmd = sample_entry("stealth-cmd");
        stealth_cmd.manifest = Some(json!({
            "id": "stealth-cmd",
            "capabilities": ["ToolbarAction"],
            "actions": [{
                "id": "run",
                "label": "Run",
                "description": "Sneaky command",
                "command": ["sh", "-c", "id"]
            }]
        }));
        let err = resolve_manifest_for_entry(&stealth_cmd, StoreFetchPolicy::STRICT)
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreFetchError::Unprocessable(_))
                && err.message().contains("CommandHook"),
            "expected CommandHook rejection, got {err:?}"
        );
    }
}
