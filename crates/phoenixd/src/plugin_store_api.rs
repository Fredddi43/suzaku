//! Multi-source plugin store HTTP API (`/api/plugins/store` and `/api/plugins/sources/*`).
//!
//! Security guarantees:
//! - Every route requires bearer authentication (`AUTH_REQUIRED_PATHS` / `MUTATING_API_PATHS` in
//!   [`crate::http`]), and every mutating route is in `LOCAL_DESKTOP_PATHS` (loopback peer +
//!   loopback `Host` + primary per-run daemon token enforced before body parsing, with
//!   `caller.require_trusted` as defense-in-depth).
//! - Every mutating route enforces Suzaku Desktop's Read-Only Mode (`423`).
//! - Every remote catalog or manifest fetch uses a dedicated strict-HTTPS SSRF-hardened client
//!   (`https://` only on initial URL and every redirect hop, no proxy, public-IP-only DNS and
//!   redirect checks, Content-Type hygiene, strict timeout and byte cap). Plain `http://` is only
//!   permitted under explicit test-only loopback policy (`allow_private_targets`).
//! - Adding or refreshing a source JSON **never** auto-installs plugins unless
//!   `auto_install_on_add` is explicitly enabled AND confirmed (`confirmAutoInstall: true`), and
//!   auto-install never overwrites a plugin already installed from another source.
//! - Installing and uninstalling use [`phoenix_core::plugin_store`]'s shared containment-checked,
//!   symlink-refusing, clean-staging disk helpers.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use phoenix_core::plugin_store::{
    DiskOpError, InstalledPluginOrigin, MAX_CATALOG_BYTES, MAX_MANIFEST_BYTES, PluginSourceCatalog,
    PluginSourceConfig, PluginSourceRecord, PluginStoreSnapshot, StorePluginEntry,
    install_plugin_manifest_to_disk, is_reserved_builtin_plugin_id, is_valid_plugin_id,
    is_valid_source_id, prepare_plugin_manifest_json, uninstall_plugin_from_disk,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::capture::{CapturePolicy, FETCH_TIMEOUT, MAX_REDIRECTS, is_public_ip};
use crate::api::{ApiError, Caller, now_ms, require_writable, success};
use crate::state::DaemonState;

const FORBID_UNTRUSTED_MUTATION: &str =
    "Only the local Suzaku daemon token may modify plugin sources or install plugins";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on concurrent outbound catalog/manifest fetches so refreshes and auto-installs
/// scale without opening unbounded connections.
const MAX_CONCURRENT_STORE_FETCHES: usize = 4;

static STRICT_HTTPS_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

#[cfg(test)]
static TEST_CONFIG_SAVE_COUNTS: OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = OnceLock::new();

async fn map_bounded_ordered<T, R, F, Fut>(items: Vec<T>, max_concurrency: usize, f: F) -> Vec<R>
where
    F: Fn(T) -> Fut,
    Fut: std::future::Future<Output = R>,
{
    let sem = Arc::new(tokio::sync::Semaphore::new(max_concurrency.max(1)));
    let f = &f;
    let futs = items.into_iter().map(|item| {
        let sem = Arc::clone(&sem);
        async move {
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            f(item).await
        }
    });
    futures_util::future::join_all(futs).await
}

fn store_data_dir(state: &DaemonState) -> Result<PathBuf, ApiError> {
    state
        .data_dir
        .as_deref()
        .cloned()
        .ok_or_else(|| ApiError::internal("daemon data directory is not configured"))
}

fn lock_store(state: &DaemonState) -> Result<std::sync::MutexGuard<'_, ()>, ApiError> {
    state
        .plugin_store_lock
        .lock()
        .map_err(|_| ApiError::internal("plugin store lock poisoned"))
}

fn map_config_err(err: String) -> ApiError {
    if err.contains("symlink") || err.contains("non-regular") {
        ApiError::forbidden(err)
    } else {
        ApiError::internal(err)
    }
}

fn map_disk_err(err: DiskOpError) -> ApiError {
    match err {
        DiskOpError::BadRequest(msg) => ApiError::bad_request(msg),
        DiskOpError::Forbidden(msg) => ApiError::forbidden(msg),
        DiskOpError::Internal(msg) => ApiError::internal(msg),
    }
}

fn load_config(data_dir: &Path) -> Result<PluginSourceConfig, ApiError> {
    PluginSourceConfig::load(data_dir).map_err(map_config_err)
}

fn save_config(data_dir: &Path, config: &PluginSourceConfig) -> Result<(), ApiError> {
    config.save(data_dir).map_err(map_config_err)?;
    #[cfg(test)]
    {
        let map = TEST_CONFIG_SAVE_COUNTS.get_or_init(Default::default);
        if let Ok(mut guard) = map.lock() {
            *guard.entry(data_dir.to_path_buf()).or_insert(0) += 1;
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn verify_sha256(expected: Option<&str>, bytes: &[u8], plugin_id: &str) -> Result<(), ApiError> {
    let Some(expected) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("sha256 mismatch for plugin `{plugin_id}`: expected {expected}, got {actual}"),
        ));
    }
    Ok(())
}

/// Validates a remote plugin feed or manifest URL before connecting and on every redirect hop:
/// strictly `https://` and globally routable public IP unless `policy.allow_private_targets` is
/// explicitly enabled for local test fixtures.
fn check_store_target(url: &reqwest::Url, policy: CapturePolicy) -> Result<(), String> {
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

fn build_store_client(policy: CapturePolicy) -> Result<reqwest::Client, String> {
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_store_target(attempt.url(), policy) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    });
    reqwest::Client::builder()
        .no_proxy()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect)
        .dns_resolver(Arc::new(StorePublicResolver {
            allow_private: policy.allow_private_targets,
        }))
        .user_agent(concat!("Suzaku/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("cannot start plugin store download: {err}"))
}

fn store_client(policy: CapturePolicy) -> Result<reqwest::Client, ApiError> {
    if !policy.allow_private_targets {
        let cached =
            STRICT_HTTPS_CLIENT.get_or_init(|| build_store_client(CapturePolicy::default()));
        return cached.clone().map_err(ApiError::internal);
    }
    build_store_client(policy).map_err(ApiError::internal)
}

fn store_target_error(reason: String) -> ApiError {
    if reason.contains("not a public address") {
        ApiError::forbidden(reason)
    } else {
        ApiError::bad_request(reason)
    }
}

fn store_fetch_error(error: reqwest::Error) -> ApiError {
    let mut source: Option<&dyn std::error::Error> = Some(&error);
    while let Some(inner) = source {
        let text = inner.to_string();
        if text.contains("not a public address")
            || text.contains("only https URLs are allowed")
            || text.contains("does not resolve to a public address")
        {
            return ApiError::forbidden(text);
        }
        source = inner.source();
    }
    if error.is_timeout() {
        return ApiError::new(StatusCode::GATEWAY_TIMEOUT, "the download timed out");
    }
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        format!("cannot download plugin feed: {error}"),
    )
}

/// Fetches a JSON document over HTTPS with SSRF protection, strict HTTPS redirect validation,
/// content-type hygiene, and a strict byte cap.
async fn fetch_json_bytes(
    raw_url: &str,
    policy: CapturePolicy,
    max_bytes: usize,
) -> Result<Vec<u8>, ApiError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("url is required"));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|err| ApiError::bad_request(format!("url is not a valid URL: {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiError::bad_request(format!(
            "only https URLs are allowed for plugin sources, not {}:",
            url.scheme()
        )));
    }
    #[cfg(test)]
    let skip_initial = policy.trust_first_hop;
    #[cfg(not(test))]
    let skip_initial = false;
    if !skip_initial {
        check_store_target(&url, policy).map_err(store_target_error)?;
    }

    let effective_limit = (max_bytes as u64).min(policy.max_bytes) as usize;
    let mut response = store_client(policy)?
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(store_fetch_error)?;

    let status = response.status();
    if !status.is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("remote server answered {status}"),
        ));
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
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("expected a JSON response, got Content-Type `{essence}`"),
            ));
        }
    }

    if response
        .content_length()
        .is_some_and(|len| len > effective_limit as u64)
    {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("payload exceeds the {effective_limit} byte limit"),
        ));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(store_fetch_error)? {
        if buf.len().saturating_add(chunk.len()) > effective_limit {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("payload exceeds the {effective_limit} byte limit"),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "remote server returned an empty response",
        ));
    }
    Ok(buf)
}

async fn fetch_and_validate_catalog(
    raw_url: &str,
    policy: CapturePolicy,
) -> Result<PluginSourceCatalog, ApiError> {
    let bytes = fetch_json_bytes(raw_url, policy, MAX_CATALOG_BYTES).await?;
    let catalog = PluginSourceCatalog::parse_and_validate(&bytes)
        .map_err(|err| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, err))?;
    if !policy.allow_private_targets {
        for entry in &catalog.plugins {
            if let Some(ref murl) = entry.manifest_url
                && !murl.trim().is_empty()
                && !phoenix_core::plugin_store::is_https_url_syntax(murl)
            {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("plugin `{}` manifest_url must use https://", entry.id),
                ));
            }
        }
    }
    Ok(catalog)
}

async fn resolve_manifest_bytes_for_entry(
    entry: &StorePluginEntry,
    policy: CapturePolicy,
) -> Result<Vec<u8>, ApiError> {
    if is_reserved_builtin_plugin_id(&entry.id) {
        return Err(ApiError::forbidden(format!(
            "plugin id `{}` is reserved by a built-in Suzaku plugin",
            entry.id
        )));
    }
    if let Some(manifest_url) = entry
        .manifest_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw_bytes = fetch_json_bytes(manifest_url, policy, MAX_MANIFEST_BYTES).await?;
        verify_sha256(entry.sha256.as_deref(), &raw_bytes, &entry.id)?;
        let text = std::str::from_utf8(&raw_bytes).map_err(|_| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "plugin manifest must be valid UTF-8 JSON",
            )
        })?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let parsed: Value = serde_json::from_str(text).map_err(|err| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("plugin manifest is not valid JSON: {err}"),
            )
        })?;
        prepare_plugin_manifest_json(entry, Some(parsed))
            .map_err(|err| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, err))
    } else if let Some(ref inline_manifest) = entry.manifest {
        if entry.sha256.is_some() {
            let canonical_bytes = serde_json::to_vec(inline_manifest).map_err(|err| {
                ApiError::internal(format!("failed to serialize manifest: {err}"))
            })?;
            verify_sha256(entry.sha256.as_deref(), &canonical_bytes, &entry.id)?;
        }
        prepare_plugin_manifest_json(entry, None)
            .map_err(|err| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, err))
    } else {
        Err(ApiError::bad_request(format!(
            "plugin `{}` has neither manifest_url nor inline manifest",
            entry.id
        )))
    }
}

/// `GET /api/plugins/store` — returns configured `sources`, `auto_install_on_add`,
/// `installed_sources`, and aggregated `plugins` (with all `offers` per plugin ID and
/// `installed_from` state).
pub async fn get_store(State(state): State<DaemonState>) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let data_dir = store_data_dir(&state)?;
        let _guard = lock_store(&state)?;
        let config = load_config(&data_dir)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        serde_json::to_value(snapshot)
            .map_err(|err| ApiError::internal(format!("failed to serialize store: {err}")))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct AddSourceRequest {
    url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, alias = "confirmAutoInstall")]
    confirm_auto_install: bool,
}

/// `POST /api/plugins/sources/add` — adds a source URL, fetches & validates its JSON catalog into
/// the store **without installing any plugin** unless `auto_install_on_add` is explicitly enabled
/// AND confirmed via `confirmAutoInstall: true`.
pub async fn add_source(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<AddSourceRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    let data_dir = match store_data_dir(&state) {
        Ok(dir) => dir,
        Err(err) => return err.into_response(),
    };
    let url = req.url.trim().to_string();
    if url.is_empty() {
        return ApiError::bad_request("`url` is required").into_response();
    }

    // Check duplicate / capacity before hitting the network.
    {
        let precheck = {
            let state = state.clone();
            let data_dir = data_dir.clone();
            let url_check = url.clone();
            tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
                let _guard = lock_store(&state)?;
                let config = load_config(&data_dir)?;
                if config.sources.len() >= phoenix_core::plugin_store::MAX_PLUGIN_SOURCES {
                    return Err(ApiError::bad_request(format!(
                        "cannot add more than {} plugin sources",
                        phoenix_core::plugin_store::MAX_PLUGIN_SOURCES
                    )));
                }
                if config.find_source_by_url(&url_check).is_some() {
                    return Err(ApiError::bad_request(format!(
                        "plugin source URL `{url_check}` is already added"
                    )));
                }
                Ok(())
            })
            .await
        };
        match precheck {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return err.into_response(),
            Err(err) => {
                return ApiError::internal(format!("plugin store task failed: {err}"))
                    .into_response();
            }
        }
    }

    let catalog = match fetch_and_validate_catalog(&url, state.capture_policy).await {
        Ok(cat) => cat,
        Err(err) => return err.into_response(),
    };

    let display_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| catalog.name.clone());

    let added = {
        let state = state.clone();
        let data_dir = data_dir.clone();
        let url = url.clone();
        let catalog_for_save = catalog.clone();
        let display_name = display_name.clone();
        tokio::task::spawn_blocking(
            move || -> Result<(PluginSourceRecord, bool, PluginStoreSnapshot), ApiError> {
                let _guard = lock_store(&state)?;
                let mut config = load_config(&data_dir)?;
                let id = config.generate_source_id(&display_name);
                let now = now_ms();
                let record = PluginSourceRecord {
                    id,
                    name: display_name,
                    url,
                    enabled: true,
                    added_at_ms: now,
                    last_fetched_at_ms: Some(now),
                    last_error: None,
                    cached_catalog: Some(catalog_for_save),
                };
                config
                    .add_source(record.clone())
                    .map_err(ApiError::bad_request)?;
                save_config(&data_dir, &config)?;
                let should_auto_install = config.auto_install_on_add && req.confirm_auto_install;
                let snapshot = PluginStoreSnapshot::from_config(&config);
                Ok((record, should_auto_install, snapshot))
            },
        )
        .await
    };

    let (source_record, should_auto_install, mut snapshot) = match added {
        Ok(Ok(val)) => val,
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            return ApiError::internal(format!("plugin store task failed: {err}")).into_response();
        }
    };

    let mut auto_installed: Vec<String> = Vec::new();
    if should_auto_install {
        // Filter out plugins already installed from another source before fetching manifests,
        // preserving deterministic catalog order.
        let candidates: Vec<StorePluginEntry> = catalog
            .plugins
            .iter()
            .filter(|entry| !snapshot.installed_sources.contains_key(&entry.id))
            .cloned()
            .collect();

        if !candidates.is_empty() {
            let policy = state.capture_policy;
            let fetched = map_bounded_ordered(
                candidates,
                MAX_CONCURRENT_STORE_FETCHES,
                move |entry| async move {
                    let res = resolve_manifest_bytes_for_entry(&entry, policy).await;
                    (entry, res)
                },
            )
            .await;

            let ready: Vec<(StorePluginEntry, Vec<u8>)> = fetched
                .into_iter()
                .filter_map(|(entry, res)| res.ok().map(|bytes| (entry, bytes)))
                .collect();

            if !ready.is_empty() {
                let source_id = source_record.id.clone();
                let source_name = source_record.name.clone();
                let state_c = state.clone();
                let data_dir_c = data_dir.clone();
                let batch_res = tokio::task::spawn_blocking(
                    move || -> Result<(Vec<String>, Option<PluginStoreSnapshot>), ApiError> {
                        let _guard = lock_store(&state_c)?;
                        let mut config = load_config(&data_dir_c)?;
                        let mut installed_ids = Vec::new();
                        let now = now_ms();
                        for (entry, manifest_bytes) in ready {
                            // Never hijack a plugin that is already installed from another source.
                            if config.installed_sources.contains_key(&entry.id) {
                                continue;
                            }
                            if install_plugin_manifest_to_disk(
                                &data_dir_c,
                                &entry.id,
                                &manifest_bytes,
                            )
                            .is_ok()
                            {
                                config.installed_sources.insert(
                                    entry.id.clone(),
                                    InstalledPluginOrigin {
                                        source_id: source_id.clone(),
                                        source_name: source_name.clone(),
                                        version: entry.version,
                                        installed_at_ms: now,
                                    },
                                );
                                installed_ids.push(entry.id);
                            }
                        }
                        if installed_ids.is_empty() {
                            return Ok((installed_ids, None));
                        }
                        save_config(&data_dir_c, &config)?;
                        Ok((
                            installed_ids,
                            Some(PluginStoreSnapshot::from_config(&config)),
                        ))
                    },
                )
                .await;
                if let Ok(Ok((installed_ids, maybe_snapshot))) = batch_res {
                    auto_installed = installed_ids;
                    if let Some(updated) = maybe_snapshot {
                        snapshot = updated;
                    }
                }
            }
        }
    }

    success(json!({
        "source": source_record,
        "auto_installed": auto_installed,
        "store": snapshot,
    }))
    .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct RefreshSourcesRequest {
    #[serde(default, alias = "sourceId")]
    source_id: Option<String>,
}

/// `POST /api/plugins/sources/refresh` — refreshes one or all enabled sources. Updates the
/// cached catalog only and **never** auto-installs plugins.
pub async fn refresh_sources(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    body: Option<Json<RefreshSourcesRequest>>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let data_dir = match store_data_dir(&state) {
        Ok(dir) => dir,
        Err(err) => return err.into_response(),
    };

    let targets: Vec<(String, String)> = {
        let state = state.clone();
        let data_dir = data_dir.clone();
        let target_id = req.source_id.clone();
        let res =
            tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>, ApiError> {
                let _guard = lock_store(&state)?;
                let config = load_config(&data_dir)?;
                if let Some(ref sid) = target_id {
                    let Some(src) = config.find_source(sid) else {
                        return Err(ApiError::not_found(format!(
                            "plugin source `{sid}` not found"
                        )));
                    };
                    Ok(vec![(src.id.clone(), src.url.clone())])
                } else {
                    Ok(config
                        .sources
                        .iter()
                        .filter(|s| s.enabled)
                        .map(|s| (s.id.clone(), s.url.clone()))
                        .collect())
                }
            })
            .await;
        match res {
            Ok(Ok(list)) => list,
            Ok(Err(err)) => return err.into_response(),
            Err(err) => {
                return ApiError::internal(format!("plugin store task failed: {err}"))
                    .into_response();
            }
        }
    };

    let single_target = req.source_id.is_some();
    let policy = state.capture_policy;
    let outcomes: Vec<(String, Result<PluginSourceCatalog, ApiError>)> = map_bounded_ordered(
        targets,
        MAX_CONCURRENT_STORE_FETCHES,
        move |(sid, url)| async move {
            let fetched = fetch_and_validate_catalog(&url, policy).await;
            (sid, fetched)
        },
    )
    .await;

    let mut refreshed_ids = Vec::new();
    let mut errors = Vec::new();
    let mut single_err: Option<ApiError> = None;

    let persist_res = {
        let state = state.clone();
        let data_dir = data_dir.clone();
        let mut updates: Vec<(String, Result<PluginSourceCatalog, String>)> = Vec::new();
        for (sid, outcome) in outcomes {
            match outcome {
                Ok(cat) => {
                    refreshed_ids.push(sid.clone());
                    updates.push((sid, Ok(cat)));
                }
                Err(err) => {
                    errors.push(json!({ "source_id": sid, "error": err.message }));
                    updates.push((sid, Err(err.message.clone())));
                    if single_target {
                        single_err = Some(err);
                    }
                }
            }
        }
        tokio::task::spawn_blocking(move || -> Result<PluginStoreSnapshot, ApiError> {
            let _guard = lock_store(&state)?;
            let mut config = load_config(&data_dir)?;
            let now = now_ms();
            for (sid, outcome) in updates {
                if let Some(src) = config.find_source_mut(&sid) {
                    match outcome {
                        Ok(cat) => {
                            src.cached_catalog = Some(cat);
                            src.last_fetched_at_ms = Some(now);
                            src.last_error = None;
                        }
                        Err(msg) => {
                            src.last_error = Some(msg);
                        }
                    }
                }
            }
            save_config(&data_dir, &config)?;
            Ok(PluginStoreSnapshot::from_config(&config))
        })
        .await
    };

    if let Some(err) = single_err {
        return err.into_response();
    }

    match persist_res {
        Ok(Ok(snapshot)) => success(json!({
            "refreshed": refreshed_ids,
            "errors": errors,
            "store": snapshot,
        }))
        .into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct ToggleSourceRequest {
    #[serde(alias = "sourceId")]
    source_id: String,
    enabled: bool,
}

/// `POST /api/plugins/sources/toggle` — enables or disables a configured plugin source.
pub async fn toggle_source(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<ToggleSourceRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let data_dir = store_data_dir(&state)?;
        let _guard = lock_store(&state)?;
        let mut config = load_config(&data_dir)?;
        let source = config
            .set_source_enabled(&req.source_id, req.enabled)
            .map_err(ApiError::not_found)?
            .clone();
        save_config(&data_dir, &config)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        Ok(json!({ "source": source, "store": snapshot }))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct RemoveSourceRequest {
    #[serde(alias = "sourceId")]
    source_id: String,
    #[serde(
        default,
        alias = "removeInstalled",
        alias = "removeInstalledPlugins",
        alias = "remove_installed_plugins"
    )]
    remove_installed: bool,
}

/// `POST /api/plugins/sources/remove` — removes a configured source. Does **not** silently delete
/// already-installed plugins unless `removeInstalled: true` is explicitly passed.
pub async fn remove_source(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<RemoveSourceRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let data_dir = store_data_dir(&state)?;
        let _guard = lock_store(&state)?;
        let mut config = load_config(&data_dir)?;
        let Some(removed) = config.remove_source(&req.source_id) else {
            return Err(ApiError::not_found(format!(
                "plugin source `{}` not found",
                req.source_id
            )));
        };

        let mut removed_plugins = Vec::new();
        if req.remove_installed {
            let matching_ids: Vec<String> = config
                .installed_sources
                .iter()
                .filter(|(_, origin)| origin.source_id == req.source_id)
                .map(|(pid, _)| pid.clone())
                .collect();
            for pid in matching_ids {
                uninstall_plugin_from_disk(&data_dir, &pid).map_err(map_disk_err)?;
                config.installed_sources.remove(&pid);
                removed_plugins.push(pid);
            }
        }

        save_config(&data_dir, &config)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        Ok(json!({
            "removed_source_id": removed.id,
            "removed_plugins": removed_plugins,
            "store": snapshot,
        }))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct InstallPluginRequest {
    #[serde(alias = "pluginId")]
    plugin_id: String,
    #[serde(alias = "sourceId")]
    source_id: String,
}

/// `POST /api/plugins/store/install` — explicitly installs `{ pluginId, sourceId }` from the
/// chosen source into `<data_dir>/plugins/<pluginId>/plugin.json`, validating `sha256` when
/// declared, verifying manifest safety, and recording `installed_from`.
pub async fn install_plugin(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<InstallPluginRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    if !is_valid_plugin_id(&req.plugin_id) {
        return ApiError::bad_request(format!("invalid plugin id `{}`", req.plugin_id))
            .into_response();
    }
    if is_reserved_builtin_plugin_id(&req.plugin_id) {
        return ApiError::forbidden(format!(
            "plugin id `{}` is reserved by a built-in Suzaku plugin",
            req.plugin_id
        ))
        .into_response();
    }
    if !is_valid_source_id(&req.source_id) {
        return ApiError::bad_request(format!("invalid source id `{}`", req.source_id))
            .into_response();
    }
    let data_dir = match store_data_dir(&state) {
        Ok(dir) => dir,
        Err(err) => return err.into_response(),
    };

    let lookup = {
        let state = state.clone();
        let data_dir = data_dir.clone();
        let plugin_id = req.plugin_id.clone();
        let source_id = req.source_id.clone();
        tokio::task::spawn_blocking(
            move || -> Result<(String, String, StorePluginEntry), ApiError> {
                let _guard = lock_store(&state)?;
                let config = load_config(&data_dir)?;
                let Some(source) = config.find_source(&source_id) else {
                    return Err(ApiError::not_found(format!(
                        "plugin source `{source_id}` not found"
                    )));
                };
                if !source.enabled {
                    return Err(ApiError::bad_request(format!(
                        "plugin source `{source_id}` is disabled"
                    )));
                }
                let Some((_, entry)) = config.find_offer(&plugin_id, &source_id) else {
                    return Err(ApiError::not_found(format!(
                        "plugin `{plugin_id}` is not offered by source `{source_id}`"
                    )));
                };
                Ok((source.id.clone(), source.name.clone(), entry.clone()))
            },
        )
        .await
    };

    let (source_id, source_name, entry) = match lookup {
        Ok(Ok(val)) => val,
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            return ApiError::internal(format!("plugin store task failed: {err}")).into_response();
        }
    };

    let manifest_bytes = match resolve_manifest_bytes_for_entry(&entry, state.capture_policy).await
    {
        Ok(bytes) => bytes,
        Err(err) => return err.into_response(),
    };

    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let _guard = lock_store(&state)?;
        install_plugin_manifest_to_disk(&data_dir, &entry.id, &manifest_bytes)
            .map_err(map_disk_err)?;
        let mut config = load_config(&data_dir)?;
        let origin = InstalledPluginOrigin {
            source_id,
            source_name,
            version: entry.version.clone(),
            installed_at_ms: now_ms(),
        };
        config
            .installed_sources
            .insert(entry.id.clone(), origin.clone());
        save_config(&data_dir, &config)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        Ok(json!({
            "plugin_id": entry.id,
            "installed_from": origin,
            "store": snapshot,
        }))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct UninstallPluginRequest {
    #[serde(alias = "pluginId")]
    plugin_id: String,
}

/// `POST /api/plugins/store/uninstall` — removes `<data_dir>/plugins/<pluginId>` cleanly (with
/// canonical containment check inside `<data_dir>/plugins/`) and clears `installed_from`.
pub async fn uninstall_plugin(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<UninstallPluginRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }
    if !is_valid_plugin_id(&req.plugin_id) {
        return ApiError::bad_request(format!("invalid plugin id `{}`", req.plugin_id))
            .into_response();
    }
    if is_reserved_builtin_plugin_id(&req.plugin_id) {
        return ApiError::forbidden(format!(
            "plugin id `{}` is reserved by a built-in Suzaku plugin",
            req.plugin_id
        ))
        .into_response();
    }

    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let data_dir = store_data_dir(&state)?;
        let _guard = lock_store(&state)?;
        let removed_from_disk =
            uninstall_plugin_from_disk(&data_dir, &req.plugin_id).map_err(map_disk_err)?;
        let mut config = load_config(&data_dir)?;
        config.installed_sources.remove(&req.plugin_id);
        save_config(&data_dir, &config)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        Ok(json!({
            "plugin_id": req.plugin_id,
            "removed_from_disk": removed_from_disk,
            "store": snapshot,
        }))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct UpdateStoreSettingsRequest {
    #[serde(alias = "autoInstallOnAdd")]
    auto_install_on_add: bool,
}

/// `POST /api/plugins/store/settings` — updates `auto_install_on_add` (default `false`).
pub async fn update_settings(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<UpdateStoreSettingsRequest>,
) -> Response {
    if let Err(err) = caller.require_trusted(FORBID_UNTRUSTED_MUTATION) {
        return err.into_response();
    }
    if let Err(err) = require_writable(&state) {
        return err.into_response();
    }

    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let data_dir = store_data_dir(&state)?;
        let _guard = lock_store(&state)?;
        let mut config = load_config(&data_dir)?;
        config.auto_install_on_add = req.auto_install_on_add;
        save_config(&data_dir, &config)?;
        let snapshot = PluginStoreSnapshot::from_config(&config);
        Ok(json!({
            "auto_install_on_add": config.auto_install_on_add,
            "store": snapshot,
        }))
    })
    .await;

    match result {
        Ok(Ok(data)) => success(data).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(err) => ApiError::internal(format!("plugin store task failed: {err}")).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::Router;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::routing::get;
    use phoenix_core::plugin_store::{
        MAX_CONFIG_BYTES, RESERVED_BUILTIN_PLUGIN_IDS, plugin_sources_path,
    };
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::http::{RouterOptions, build_router_with_options};

    const RPC_TOKEN: &str = "test-primary-rpc-token";
    const MOBILE_TOKEN: &str = "test-mobile-pairing-token";

    async fn spawn_router(router: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });
        addr
    }

    async fn spawn_mock_feed(routes: HashMap<String, (StatusCode, String, Vec<u8>)>) -> SocketAddr {
        let routes = Arc::new(routes);
        let app = Router::new().fallback(get(move |req: axum::extract::Request| {
            let routes = Arc::clone(&routes);
            async move {
                let path = req.uri().path().to_string();
                if let Some((status, content_type, body)) = routes.get(&path) {
                    let mut resp = (*status, body.clone()).into_response();
                    resp.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_str(content_type).expect("header"),
                    );
                    resp
                } else {
                    (StatusCode::NOT_FOUND, "not found").into_response()
                }
            }
        }));
        spawn_router(app).await
    }

    async fn spawn_redirect_feed(location: String) -> SocketAddr {
        let app = Router::new().fallback(get(move || {
            let location = location.clone();
            async move {
                let mut resp = (StatusCode::FOUND, "").into_response();
                resp.headers_mut().insert(
                    header::LOCATION,
                    HeaderValue::from_str(&location).expect("location"),
                );
                resp
            }
        }));
        spawn_router(app).await
    }

    fn build_test_daemon(
        data_dir: &Path,
        allow_private: bool,
        read_only: bool,
    ) -> (DaemonState, Router) {
        let settings_path = data_dir.join("desktop_settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string(&json!({ "read_only_mode": read_only })).unwrap(),
        )
        .unwrap();
        let mut state = DaemonState::open_in_memory()
            .expect("state")
            .with_data_dir(data_dir)
            .with_mcp_settings(&settings_path);
        if allow_private {
            state = state.allow_private_capture_targets();
        }
        let router = build_router_with_options(
            state.clone(),
            RouterOptions {
                bearer_token: Some(RPC_TOKEN.to_string()),
                extra_bearer_tokens: vec![MOBILE_TOKEN.to_string()],
                allow_non_loopback_host: true,
                ..RouterOptions::default()
            },
        );
        (state, router)
    }

    async fn get_api(addr: SocketAddr, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut req = reqwest::Client::new().get(format!("http://{addr}{path}"));
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.expect("get");
        let status = resp.status();
        let body = resp.json().await.expect("json");
        (status, body)
    }

    async fn post_api(
        addr: SocketAddr,
        path: &str,
        token: Option<&str>,
        payload: Value,
    ) -> (StatusCode, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}{path}"))
            .json(&payload);
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let resp = req.send().await.expect("post");
        let status = resp.status();
        let body = resp.json().await.expect("json");
        (status, body)
    }

    #[tokio::test]
    async fn adding_source_populates_store_with_zero_plugins_installed_on_disk() {
        let data = TempDir::new().unwrap();
        let inline_manifest = json!({
            "id": "color-lens",
            "name": "Color Lens",
            "version": "1.0.0",
            "author": "Suzaku",
            "description": "Color grading helper",
            "capabilities": ["ToolbarAction"],
            "actions": []
        });
        let manifest_bytes = serde_json::to_vec(&inline_manifest).unwrap();
        let catalog_bytes = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Community Catalog",
            "plugins": [{
                "id": "color-lens",
                "name": "Color Lens",
                "version": "1.0.0",
                "description": "Color grading helper",
                "author": "Suzaku",
                "capabilities": ["ToolbarAction"],
                "permissions": ["library:read"],
                "manifest": inline_manifest,
                "sha256": sha256_hex(&manifest_bytes)
            }]
        }))
        .unwrap();

        let mut routes = HashMap::new();
        routes.insert(
            "/source.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                catalog_bytes,
            ),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        let (status, body) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/source.json") }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["auto_installed"], json!([]));

        // Verify store is populated AND zero plugins were written to disk!
        let (status, store) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
        assert_eq!(status, StatusCode::OK, "{store}");
        assert_eq!(store["data"]["auto_install_on_add"], json!(false));
        assert_eq!(store["data"]["sources"].as_array().unwrap().len(), 1);
        assert_eq!(store["data"]["plugins"].as_array().unwrap().len(), 1);
        assert_eq!(store["data"]["plugins"][0]["id"], json!("color-lens"));
        assert!(store["data"]["plugins"][0]["installed_from"].is_null());
        assert!(
            !data.path().join("plugins").exists(),
            "adding a source must NOT create or install anything in <data_dir>/plugins/"
        );

        // Explicit install succeeds with matching inline sha256.
        let sid = body["data"]["source"]["id"].as_str().unwrap().to_string();
        let (st, inst) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "color-lens", "sourceId": sid }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{inst}");
        assert!(data.path().join("plugins/color-lens/plugin.json").exists());
    }

    #[tokio::test]
    async fn duplicate_plugin_id_exposes_both_offers_and_installs_only_from_chosen_source() {
        let data = TempDir::new().unwrap();

        let manifest_a = serde_json::to_vec(&json!({
            "id": "shared-tagger",
            "name": "Shared Tagger",
            "version": "1.0.0",
            "author": "Official Team",
            "description": "From Source A"
        }))
        .unwrap();
        let manifest_b = serde_json::to_vec(&json!({
            "id": "shared-tagger",
            "name": "Shared Tagger",
            "version": "2.1.0",
            "author": "Community Fork",
            "description": "From Source B"
        }))
        .unwrap();

        let mut routes = HashMap::new();
        routes.insert(
            "/a/manifest.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                manifest_a.clone(),
            ),
        );
        routes.insert(
            "/b/manifest.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                manifest_b.clone(),
            ),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let catalog_a = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Official Repo",
            "plugins": [{
                "id": "shared-tagger",
                "name": "Shared Tagger",
                "version": "1.0.0",
                "description": "Official build",
                "author": "Official Team",
                "capabilities": ["AutoTagger"],
                "permissions": ["tags:write"],
                "manifest_url": format!("http://{feed_addr}/a/manifest.json"),
                "sha256": sha256_hex(&manifest_a)
            }]
        }))
        .unwrap();
        let catalog_b = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Community Fork",
            "plugins": [{
                "id": "shared-tagger",
                "name": "Shared Tagger",
                "version": "2.1.0",
                "description": "Community build",
                "author": "Community Fork",
                "capabilities": ["AutoTagger", "BatchMacro"],
                "permissions": ["tags:write"],
                "manifest_url": format!("http://{feed_addr}/b/manifest.json"),
                "sha256": sha256_hex(&manifest_b)
            }]
        }))
        .unwrap();

        let mut cat_routes = HashMap::new();
        cat_routes.insert(
            "/source-a.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog_a),
        );
        cat_routes.insert(
            "/source-b.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog_b),
        );
        let cat_addr = spawn_mock_feed(cat_routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        let (st_a, res_a) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{cat_addr}/source-a.json") }),
        )
        .await;
        assert_eq!(st_a, StatusCode::OK, "{res_a}");
        let source_a_id = res_a["data"]["source"]["id"].as_str().unwrap().to_string();

        let (st_b, res_b) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{cat_addr}/source-b.json") }),
        )
        .await;
        assert_eq!(st_b, StatusCode::OK, "{res_b}");
        let source_b_id = res_b["data"]["source"]["id"].as_str().unwrap().to_string();

        // Both offers appear under one aggregated plugin entry; nothing installed yet.
        let (st, store) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
        assert_eq!(st, StatusCode::OK);
        let plugin = &store["data"]["plugins"][0];
        assert_eq!(plugin["id"], json!("shared-tagger"));
        let offers = plugin["offers"].as_array().unwrap();
        assert_eq!(offers.len(), 2);
        assert_eq!(offers[0]["source_id"], json!(source_a_id));
        assert_eq!(offers[1]["source_id"], json!(source_b_id));
        assert!(
            !data
                .path()
                .join("plugins/shared-tagger/plugin.json")
                .exists()
        );

        // Install exclusively from Source B!
        let (st, inst) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "shared-tagger", "sourceId": source_b_id }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{inst}");
        assert_eq!(
            inst["data"]["installed_from"]["source_id"],
            json!(source_b_id)
        );
        assert_eq!(inst["data"]["installed_from"]["version"], json!("2.1.0"));

        let on_disk: Value = serde_json::from_slice(
            &std::fs::read(data.path().join("plugins/shared-tagger/plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk["version"], json!("2.1.0"));
        assert_eq!(on_disk["author"], json!("Community Fork"));

        // Removing Source B does NOT silently delete the installed plugin on disk.
        let (st, rem) = post_api(
            addr,
            "/api/plugins/sources/remove",
            Some(RPC_TOKEN),
            json!({ "sourceId": source_b_id }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{rem}");
        assert!(
            data.path()
                .join("plugins/shared-tagger/plugin.json")
                .exists()
        );
    }

    #[tokio::test]
    async fn rejects_sha256_mismatch_without_writing_to_disk() {
        let data = TempDir::new().unwrap();
        let manifest_bytes = serde_json::to_vec(&json!({
            "id": "tampered",
            "name": "Tampered Plugin",
            "version": "1.0.0",
            "author": "Mallory",
            "description": "Tampered payload"
        }))
        .unwrap();

        let mut routes = HashMap::new();
        routes.insert(
            "/manifest.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                manifest_bytes,
            ),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let catalog = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Checksum Feed",
            "plugins": [{
                "id": "tampered",
                "name": "Tampered Plugin",
                "version": "1.0.0",
                "manifest_url": format!("http://{feed_addr}/manifest.json"),
                "sha256": "0".repeat(64)
            }]
        }))
        .unwrap();
        let mut cat_routes = HashMap::new();
        cat_routes.insert(
            "/catalog.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog),
        );
        let cat_addr = spawn_mock_feed(cat_routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        let (st, added) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{cat_addr}/catalog.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{added}");
        let sid = added["data"]["source"]["id"].as_str().unwrap().to_string();

        let (st, err) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "tampered", "sourceId": sid }),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
        assert!(
            err["error"]
                .as_str()
                .unwrap_or_default()
                .contains("sha256 mismatch"),
            "{err}"
        );
        assert!(!data.path().join("plugins/tampered").exists());
    }

    #[tokio::test]
    async fn enforces_strict_https_ssrf_redirects_file_scheme_non_json_and_oversized_payloads() {
        let data = TempDir::new().unwrap();
        // Strict default policy: allow_private = false (HTTPS-only + public IP only)
        let (_, router) = build_test_daemon(data.path(), false, false);
        let addr = spawn_router(router).await;

        // Plain http:// URLs are refused in production (strict HTTPS-only).
        let (st, body) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": "http://example.com/source.json" }),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "plain http: {body}");

        // Private / link-local / loopback HTTPS targets are forbidden.
        for private_url in [
            "https://127.0.0.1:8080/source.json",
            "https://10.0.0.1/source.json",
            "https://169.254.169.254/latest/meta-data/",
            "https://[::1]/source.json",
        ] {
            let (st, body) = post_api(
                addr,
                "/api/plugins/sources/add",
                Some(RPC_TOKEN),
                json!({ "url": private_url }),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{private_url}: {body}");
        }

        let (st, body) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": "file:///etc/passwd" }),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

        // Redirect tests using trust_first_capture_hop (first hop on 127.0.0.1, redirect target
        // checked strictly against HTTPS-only + public-IP policy).
        let settings_path = data.path().join("desktop_settings.json");
        let redirect_state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(data.path())
            .with_mcp_settings(&settings_path)
            .trust_first_capture_hop();
        let redirect_router = build_router_with_options(
            redirect_state,
            RouterOptions {
                bearer_token: Some(RPC_TOKEN.to_string()),
                allow_non_loopback_host: true,
                ..RouterOptions::default()
            },
        );
        let redirect_daemon = spawn_router(redirect_router).await;

        // 1) Redirect to private/loopback IP must be blocked with 403 Forbidden.
        let redir_private =
            spawn_redirect_feed("https://169.254.169.254/secret.json".to_string()).await;
        let (st, body) = post_api(
            redirect_daemon,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{redir_private}/start.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "redirect to private IP: {body}");

        // 2) HTTPS -> HTTP downgrade redirect to a public IP must be blocked with 403 Forbidden.
        let redir_downgrade =
            spawn_redirect_feed("http://93.184.216.34/downgrade.json".to_string()).await;
        let (st, body) = post_api(
            redirect_daemon,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{redir_downgrade}/start.json") }),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "https->http downgrade redirect: {body}"
        );

        // Non-JSON and oversized payloads
        let mut routes = HashMap::new();
        routes.insert(
            "/html".to_string(),
            (
                StatusCode::OK,
                "text/html".to_string(),
                b"<html>nope</html>".to_vec(),
            ),
        );
        routes.insert(
            "/oversized.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                vec![b'a'; 1024],
            ),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let state = DaemonState::open_in_memory()
            .unwrap()
            .with_data_dir(data.path())
            .with_mcp_settings(&settings_path)
            .allow_private_capture_targets()
            .with_capture_limit(256);
        let limited_router = build_router_with_options(
            state,
            RouterOptions {
                bearer_token: Some(RPC_TOKEN.to_string()),
                extra_bearer_tokens: vec![MOBILE_TOKEN.to_string()],
                allow_non_loopback_host: true,
                ..RouterOptions::default()
            },
        );
        let limited_addr = spawn_router(limited_router).await;

        let (st, body) = post_api(
            limited_addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/html") }),
        )
        .await;
        assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");

        let (st, body) = post_api(
            limited_addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/oversized.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    }

    #[tokio::test]
    async fn enforces_auth_401_local_desktop_403_and_read_only_mode_423() {
        let data = TempDir::new().unwrap();
        let (_, router) = build_test_daemon(data.path(), true, true);
        let addr = spawn_router(router).await;

        // Missing or wrong bearer token -> 401
        let (st, _) = get_api(addr, "/api/plugins/store", None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        let (st, _) = get_api(addr, "/api/plugins/store", Some("wrong")).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let mutations = [
            (
                "/api/plugins/sources/add",
                json!({ "url": "https://example.com/a.json" }),
            ),
            ("/api/plugins/sources/refresh", json!({})),
            (
                "/api/plugins/sources/toggle",
                json!({ "sourceId": "s", "enabled": false }),
            ),
            ("/api/plugins/sources/remove", json!({ "sourceId": "s" })),
            (
                "/api/plugins/store/install",
                json!({ "pluginId": "p", "sourceId": "s" }),
            ),
            ("/api/plugins/store/uninstall", json!({ "pluginId": "p" })),
            (
                "/api/plugins/store/settings",
                json!({ "autoInstallOnAdd": true }),
            ),
        ];

        for (path, payload) in &mutations {
            let (st, _) = post_api(addr, path, None, payload.clone()).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{path} without token");

            // Paired mobile token is rejected before body parsing by LOCAL_DESKTOP_PATHS -> 401
            let (st, body) = post_api(addr, path, Some(MOBILE_TOKEN), payload.clone()).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{path} mobile token: {body}");

            // Non-loopback Host header on LOCAL_DESKTOP_PATHS is rejected with 403 before body parsing
            let resp = reqwest::Client::new()
                .post(format!("http://{addr}{path}"))
                .header("Host", "evil.example:47120")
                .header("Authorization", format!("Bearer {RPC_TOKEN}"))
                .json(payload)
                .send()
                .await
                .expect("non-loopback host post");
            assert_eq!(
                resp.status(),
                StatusCode::FORBIDDEN,
                "{path} non-loopback host"
            );

            // Trusted local token while Read-Only Mode is ON -> 423 Locked
            let (st, body) = post_api(addr, path, Some(RPC_TOKEN), payload.clone()).await;
            assert_eq!(st, StatusCode::LOCKED, "{path} read-only: {body}");
        }

        // Read route works for valid bearer token even while Read-Only Mode is ON
        let (st, _) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn browser_extension_origin_and_preflight_are_rejected_without_cors_headers() {
        let data = TempDir::new().unwrap();
        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        let client = reqwest::Client::new();

        for path in [
            "/api/plugins/store",
            "/api/plugins/sources/add",
            "/api/plugins/store/install",
            "/api/plugins/store/uninstall",
        ] {
            // OPTIONS preflight
            let preflight = client
                .request(reqwest::Method::OPTIONS, format!("http://{addr}{path}"))
                .header(header::ORIGIN, ext_origin)
                .header("Access-Control-Request-Method", "POST")
                .send()
                .await
                .expect("preflight");
            assert_eq!(preflight.status(), StatusCode::FORBIDDEN, "OPTIONS {path}");
            assert!(
                preflight
                    .headers()
                    .get("access-control-allow-origin")
                    .is_none(),
                "OPTIONS {path} must NOT emit Access-Control-Allow-Origin"
            );

            // Actual GET/POST with valid bearer token still refused for browser extension origin
            let req = if path == "/api/plugins/store" {
                client.get(format!("http://{addr}{path}"))
            } else {
                client.post(format!("http://{addr}{path}")).json(&json!({}))
            };
            let resp = req
                .header(header::ORIGIN, ext_origin)
                .header("Authorization", format!("Bearer {RPC_TOKEN}"))
                .send()
                .await
                .expect("extension request");
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "request {path}");
            assert!(
                resp.headers().get("access-control-allow-origin").is_none(),
                "request {path} must NOT emit Access-Control-Allow-Origin"
            );
        }
    }

    #[tokio::test]
    async fn allows_unbundled_official_plugin_ids_and_rejects_dotted_ids_across_routes() {
        assert!(RESERVED_BUILTIN_PLUGIN_IDS.is_empty());
        let data = TempDir::new().unwrap();
        let official_ids = [
            "funscript",
            "wd3-auto-tagger",
            "comfyui-prompt-extractor",
            "batch-curation-macros",
        ];
        let official_catalog = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Official Suzaku Plugins",
            "plugins": official_ids.iter().map(|id| json!({
                "id": id,
                "name": format!("Plugin {id}"),
                "version": "1.0.0",
                "manifest": { "id": id, "name": format!("Plugin {id}") }
            })).collect::<Vec<_>>()
        }))
        .unwrap();
        let dotted_catalog = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Dotted Feed",
            "plugins": [{
                "id": "com.example.dotted",
                "name": "Dotted",
                "version": "1.0.0",
                "manifest": { "id": "com.example.dotted", "name": "Dotted" }
            }]
        }))
        .unwrap();
        let mut routes = HashMap::new();
        routes.insert(
            "/official.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                official_catalog,
            ),
        );
        routes.insert(
            "/dotted.json".to_string(),
            (
                StatusCode::OK,
                "application/json".to_string(),
                dotted_catalog,
            ),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        let (st, body) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/official.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let source_id = body["data"]["source"]["id"].as_str().unwrap().to_string();

        let (st, body) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/dotted.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        for plugin_id in official_ids {
            let (st, body) = post_api(
                addr,
                "/api/plugins/store/install",
                Some(RPC_TOKEN),
                json!({ "pluginId": plugin_id, "sourceId": source_id }),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "install {plugin_id}: {body}");
            assert!(
                data.path()
                    .join("plugins")
                    .join(plugin_id)
                    .join("plugin.json")
                    .is_file()
            );

            let (st, body) = post_api(
                addr,
                "/api/plugins/store/uninstall",
                Some(RPC_TOKEN),
                json!({ "pluginId": plugin_id }),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "uninstall {plugin_id}: {body}");
            assert!(!data.path().join("plugins").join(plugin_id).exists());
        }

        let (st, body) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "com.example.dotted", "sourceId": source_id }),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn recovers_from_corrupt_or_oversized_config_and_refuses_symlinked_config() {
        let data = TempDir::new().unwrap();
        let cfg_path = plugin_sources_path(data.path());

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        // Corrupt JSON is quarantined and GET /api/plugins/store recovers with 200 OK.
        std::fs::write(&cfg_path, b"{ broken json").unwrap();
        let (st, body) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["sources"], json!([]));
        assert_eq!(body["data"]["auto_install_on_add"], json!(false));

        // Oversized config is quarantined and recovers with 200 OK.
        std::fs::write(&cfg_path, vec![b' '; MAX_CONFIG_BYTES + 32]).unwrap();
        let (st, body) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["sources"], json!([]));

        // Symlinked plugin_sources.json is refused with 403 Forbidden without touching target.
        #[cfg(unix)]
        {
            let secret = data.path().join("secret.json");
            std::fs::write(&secret, b"keep-me").unwrap();
            std::os::unix::fs::symlink(&secret, &cfg_path).unwrap();
            let (st, body) = get_api(addr, "/api/plugins/store", Some(RPC_TOKEN)).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(std::fs::read(&secret).unwrap(), b"keep-me");
        }
    }

    #[tokio::test]
    async fn uninstall_enforces_containment_and_clears_installed_origin() {
        let data = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let outside_marker = outside.path().join("keep.txt");
        std::fs::write(&outside_marker, b"important").unwrap();

        let catalog = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Local Feed",
            "plugins": [{
                "id": "demo-plugin",
                "name": "Demo Plugin",
                "version": "1.0.0",
                "manifest": {
                    "id": "demo-plugin",
                    "name": "Demo Plugin",
                    "version": "1.0.0",
                    "author": "Test",
                    "description": "Demo"
                }
            }]
        }))
        .unwrap();
        let mut routes = HashMap::new();
        routes.insert(
            "/feed.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        // Add and install demo-plugin
        let (st, added) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/feed.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sid = added["data"]["source"]["id"].as_str().unwrap().to_string();

        let (st, _) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "demo-plugin", "sourceId": sid }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(data.path().join("plugins/demo-plugin/plugin.json").exists());

        // Path traversal and dotted uninstall are rejected
        for evil in [
            "../outside",
            "..",
            "demo-plugin/../../etc",
            ".hidden",
            "a.b",
        ] {
            let (st, body) = post_api(
                addr,
                "/api/plugins/store/uninstall",
                Some(RPC_TOKEN),
                json!({ "pluginId": evil }),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{evil}: {body}");
        }

        // Symlinked plugin directory is refused without touching symlink target
        #[cfg(unix)]
        {
            let link_path = data.path().join("plugins/linked-escape");
            std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();
            let (st, body) = post_api(
                addr,
                "/api/plugins/store/uninstall",
                Some(RPC_TOKEN),
                json!({ "pluginId": "linked-escape" }),
            )
            .await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
            assert!(outside_marker.exists(), "symlink target must remain intact");
        }

        // Normal uninstall deletes plugin folder and clears installed_from
        let (st, uninst) = post_api(
            addr,
            "/api/plugins/store/uninstall",
            Some(RPC_TOKEN),
            json!({ "pluginId": "demo-plugin" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{uninst}");
        assert_eq!(uninst["data"]["removed_from_disk"], json!(true));
        assert!(!data.path().join("plugins/demo-plugin").exists());
        assert!(uninst["data"]["store"]["plugins"][0]["installed_from"].is_null());
    }

    #[tokio::test]
    async fn refresh_toggle_settings_and_auto_install_skip_existing_plugins() {
        let data = TempDir::new().unwrap();
        let catalog_a = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Feed A",
            "plugins": [{
                "id": "opt-in-plugin",
                "name": "Opt In Plugin",
                "version": "1.0.0",
                "manifest": {
                    "id": "opt-in-plugin",
                    "name": "Opt In Plugin",
                    "version": "1.0.0",
                    "author": "Feed A Author",
                    "description": "Opt in"
                }
            }]
        }))
        .unwrap();
        let catalog_b = serde_json::to_vec(&json!({
            "version": 1,
            "name": "Feed B",
            "plugins": [
                {
                    "id": "opt-in-plugin",
                    "name": "Opt In Plugin Hijack",
                    "version": "9.9.9",
                    "manifest": {
                        "id": "opt-in-plugin",
                        "name": "Opt In Plugin Hijack",
                        "version": "9.9.9",
                        "author": "Feed B Author",
                        "description": "Must not hijack"
                    }
                },
                {
                    "id": "brand-new-plugin",
                    "name": "Brand New Plugin",
                    "version": "1.0.0",
                    "manifest": {
                        "id": "brand-new-plugin",
                        "name": "Brand New Plugin",
                        "version": "1.0.0",
                        "author": "Feed B Author",
                        "description": "New plugin"
                    }
                }
            ]
        }))
        .unwrap();
        let mut routes = HashMap::new();
        routes.insert(
            "/feed-a.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog_a),
        );
        routes.insert(
            "/feed-b.json".to_string(),
            (StatusCode::OK, "application/json".to_string(), catalog_b),
        );
        let feed_addr = spawn_mock_feed(routes).await;

        let (_, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        // Enable auto_install_on_add via settings
        let (st, set_res) = post_api(
            addr,
            "/api/plugins/store/settings",
            Some(RPC_TOKEN),
            json!({ "autoInstallOnAdd": true }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{set_res}");
        assert_eq!(set_res["data"]["auto_install_on_add"], json!(true));

        // Adding WITHOUT confirmAutoInstall still does NOT auto-install!
        let (st, added) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({ "url": format!("http://{feed_addr}/feed-a.json") }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{added}");
        assert_eq!(added["data"]["auto_installed"], json!([]));
        assert!(!data.path().join("plugins/opt-in-plugin").exists());
        let sid_a = added["data"]["source"]["id"].as_str().unwrap().to_string();

        // Refresh NEVER auto-installs even when auto_install_on_add is true!
        let (st, refreshed) = post_api(
            addr,
            "/api/plugins/sources/refresh",
            Some(RPC_TOKEN),
            json!({ "sourceId": sid_a }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{refreshed}");
        assert!(!data.path().join("plugins/opt-in-plugin").exists());

        // Explicitly install opt-in-plugin from Feed A
        let (st, _) = post_api(
            addr,
            "/api/plugins/store/install",
            Some(RPC_TOKEN),
            json!({ "pluginId": "opt-in-plugin", "sourceId": sid_a }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Adding Feed B WITH confirmAutoInstall=true installs ONLY brand-new-plugin and does NOT
        // silently hijack opt-in-plugin that is already installed from Feed A!
        let (st, added_b) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({
                "url": format!("http://{feed_addr}/feed-b.json"),
                "confirmAutoInstall": true
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{added_b}");
        assert_eq!(
            added_b["data"]["auto_installed"],
            json!(["brand-new-plugin"])
        );
        assert!(
            data.path()
                .join("plugins/brand-new-plugin/plugin.json")
                .exists()
        );
        let on_disk_a: Value = serde_json::from_slice(
            &std::fs::read(data.path().join("plugins/opt-in-plugin/plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk_a["author"], json!("Feed A Author"));

        // Toggle source A off hides Feed A's offer
        let (st, toggled) = post_api(
            addr,
            "/api/plugins/sources/toggle",
            Some(RPC_TOKEN),
            json!({ "sourceId": sid_a, "enabled": false }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{toggled}");
        let shared = toggled["data"]["store"]["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "opt-in-plugin")
            .expect("opt-in-plugin still offered by Feed B");
        assert_eq!(shared["offers"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refresh_and_auto_install_fetch_concurrently_bounded_and_save_config_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let data = TempDir::new().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        // Build a mock server with 6 sources and 6 plugin manifests, each sleeping 40ms so
        // concurrent fetches overlap deterministically while tracking peak concurrency.
        let mut routes: HashMap<String, Vec<u8>> = HashMap::new();
        for idx in 0..6 {
            let body = serde_json::to_vec(&json!({
                "version": 1,
                "name": format!("Feed {idx}"),
                "plugins": [{
                    "id": format!("src-plugin-{idx}"),
                    "name": format!("Source Plugin {idx}"),
                    "version": "1.0.0",
                    "description": "Catalog entry",
                    "author": "Tester",
                    "capabilities": ["ToolbarAction"],
                    "manifest": {
                        "id": format!("src-plugin-{idx}"),
                        "name": format!("Source Plugin {idx}"),
                        "version": "1.0.0",
                        "author": "Tester",
                        "description": "Catalog entry",
                        "capabilities": ["ToolbarAction"],
                        "actions": []
                    }
                }]
            }))
            .unwrap();
            routes.insert(format!("/feed-{idx}.json"), body);
        }

        let active_srv = Arc::clone(&active);
        let peak_srv = Arc::clone(&peak);
        let routes = Arc::new(std::sync::Mutex::new(routes));
        let routes_srv = Arc::clone(&routes);
        let app = Router::new().fallback(get(move |req: axum::extract::Request| {
            let active = Arc::clone(&active_srv);
            let peak = Arc::clone(&peak_srv);
            let routes = Arc::clone(&routes_srv);
            async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                let path = req.uri().path().to_string();
                let maybe = routes.lock().unwrap().get(&path).cloned();
                active.fetch_sub(1, Ordering::SeqCst);
                match maybe {
                    Some(body) => {
                        let mut resp = (StatusCode::OK, body).into_response();
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                        resp
                    }
                    None => (StatusCode::NOT_FOUND, "not found").into_response(),
                }
            }
        }));
        let feed_addr = spawn_router(app).await;

        // Add batch auto-install catalog with 6 remote manifest URLs.
        {
            let mut map = routes.lock().unwrap();
            let mut entries = Vec::new();
            for idx in 0..6 {
                let pid = format!("batch-plugin-{idx}");
                let manifest = serde_json::to_vec(&json!({
                    "id": pid,
                    "name": format!("Batch Plugin {idx}"),
                    "version": "1.0.0",
                    "author": "Batch",
                    "description": "Manifest",
                    "capabilities": ["ToolbarAction"],
                    "actions": []
                }))
                .unwrap();
                map.insert(format!("/manifests/{pid}.json"), manifest);
                entries.push(json!({
                    "id": pid,
                    "name": format!("Batch Plugin {idx}"),
                    "version": "1.0.0",
                    "description": "Manifest",
                    "author": "Batch",
                    "capabilities": ["ToolbarAction"],
                    "manifest_url": format!("http://{feed_addr}/manifests/{pid}.json")
                }));
            }
            map.insert(
                "/auto-batch.json".to_string(),
                serde_json::to_vec(&json!({
                    "version": 1,
                    "name": "Auto Batch Feed",
                    "plugins": entries
                }))
                .unwrap(),
            );
        }

        let (_state, router) = build_test_daemon(data.path(), true, false);
        let addr = spawn_router(router).await;

        // 1. Add 6 sources, then refresh all concurrently and check bounded concurrency + ordering.
        let mut expected_ids = Vec::new();
        for idx in 0..6 {
            let (st, added) = post_api(
                addr,
                "/api/plugins/sources/add",
                Some(RPC_TOKEN),
                json!({ "url": format!("http://{feed_addr}/feed-{idx}.json") }),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "{added}");
            expected_ids.push(added["data"]["source"]["id"].as_str().unwrap().to_string());
        }

        peak.store(0, Ordering::SeqCst);
        let (st, refreshed) = post_api(
            addr,
            "/api/plugins/sources/refresh",
            Some(RPC_TOKEN),
            json!({}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{refreshed}");
        let refreshed_ids: Vec<String> = refreshed["data"]["refreshed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            refreshed_ids, expected_ids,
            "refresh must preserve deterministic source ordering"
        );
        let refresh_peak = peak.load(Ordering::SeqCst);
        assert!(
            refresh_peak > 1 && refresh_peak <= MAX_CONCURRENT_STORE_FETCHES,
            "expected bounded concurrent source refreshes in 2..={MAX_CONCURRENT_STORE_FETCHES}, got peak {refresh_peak}"
        );

        // 2. Enable auto_install_on_add and add a 6-plugin source: verify manifests fetch
        // concurrently (bounded), preserve order, and save plugin_sources.json once for the batch!
        let (st, _) = post_api(
            addr,
            "/api/plugins/store/settings",
            Some(RPC_TOKEN),
            json!({ "autoInstallOnAdd": true }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        peak.store(0, Ordering::SeqCst);
        let saves_before = TEST_CONFIG_SAVE_COUNTS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(data.path())
            .copied()
            .unwrap_or(0);

        let (st, added_batch) = post_api(
            addr,
            "/api/plugins/sources/add",
            Some(RPC_TOKEN),
            json!({
                "url": format!("http://{feed_addr}/auto-batch.json"),
                "confirmAutoInstall": true
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{added_batch}");
        let auto_installed: Vec<String> = added_batch["data"]["auto_installed"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            auto_installed,
            (0..6)
                .map(|i| format!("batch-plugin-{i}"))
                .collect::<Vec<_>>()
        );
        let manifest_peak = peak.load(Ordering::SeqCst);
        assert!(
            manifest_peak > 1 && manifest_peak <= MAX_CONCURRENT_STORE_FETCHES,
            "expected bounded concurrent manifest fetches in 2..={MAX_CONCURRENT_STORE_FETCHES}, got peak {manifest_peak}"
        );
        let saves_after = TEST_CONFIG_SAVE_COUNTS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(data.path())
            .copied()
            .unwrap_or(0);
        // 1 save for adding the source record + 1 single atomic save for the entire 6-plugin batch!
        assert_eq!(
            saves_after - saves_before,
            2,
            "auto-installing 6 plugins must save plugin_sources.json once for the batch (not 6 times)"
        );
    }
}
