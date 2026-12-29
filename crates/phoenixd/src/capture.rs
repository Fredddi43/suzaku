//! Eagle-compatible capture routes: `POST /api/item/addFromURL`, `addFromURLs`, `addFromPath`,
//! `addFromPaths` and `addBookmark`, with the request bodies of Eagle's web API
//! (<https://api.eagle.cool/item/add-from-url> and its siblings). Every capture goes through the
//! same storage path as `POST /api/item/upload` (`persist_upload`): files land in the library's
//! own `uploads/` folder, content duplicates return the existing item, and the source page
//! (Eagle `website`) is kept as the item's `url`.
//!
//! Fetching a URL on the server's behalf is a request-forgery surface, so [`fetch`] only speaks
//! `http`/`https` (or decodes a `data:` URL), never uses a proxy, refuses loopback, private,
//! link-local and other non-public addresses (checked after DNS resolution and again on every
//! redirect), follows at most [`MAX_REDIRECTS`] redirects, gives up after [`FETCH_TIMEOUT`] and
//! stops reading past [`MAX_CAPTURE_BYTES`] (the desktop's pasted-URL download limit).
//!
//! `addFromPath(s)` read a file of this computer, so they are refused unless the caller is
//! trusted (the local process holding the per-run token: the desktop, the CLI, the tagger), never
//! a paired phone. All five routes are mutating routes in the router's guard.

use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{Extension, Json, extract::State, http::StatusCode, response::Response};
use base64::Engine as _;
use serde_json::{Value, json};

use super::{
    ApiError, Caller, CaptureMeta, Reservation, Staged, ext_for_mime, persist_upload,
    storage_error, upload_root,
};
use crate::state::DaemonState;

/// Largest file a URL capture downloads (the desktop's pasted-URL limit, 100 MiB).
pub(crate) const MAX_CAPTURE_BYTES: u64 = 100 * 1024 * 1024;
/// Largest local file `addFromPath(s)` reads (the JSON upload limit's order of magnitude is
/// too small for videos, so this matches the streamed upload's 8 GiB cap).
const MAX_PATH_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Whole-request timeout of one URL download.
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_REDIRECTS: usize = 5;
/// Longest wait for a free download slot ([`CAPTURES`]) before a capture gives up.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest one `addFromURLs` / `addFromPaths` call works; items not started by then fail.
const BATCH_BUDGET: Duration = Duration::from_secs(600);
/// Most items one `addFromURLs` call downloads (each may take up to [`FETCH_TIMEOUT`]).
pub(crate) const MAX_URL_BATCH: usize = 100;
/// Most items one `addFromPaths` call imports.
pub(crate) const MAX_PATH_BATCH: usize = 1000;
/// Request headers a caller may set on a URL download (Eagle's `headers`). Anything else (Host,
/// hop-by-hop and proxy headers) is ignored.
const FORWARDED_HEADERS: [&str; 6] = [
    "referer",
    "user-agent",
    "cookie",
    "accept",
    "accept-language",
    "origin",
];
const MAX_HEADER_VALUE: usize = 8 * 1024;
/// URL downloads in flight at once (streamed to staging on disk, so RAM usage stays bounded).
static CAPTURES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static PUBLIC_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

/// Where a URL capture may connect, and how much it may download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapturePolicy {
    /// Allows loopback and private targets. Only tests set it (they serve from `127.0.0.1`).
    pub allow_private_targets: bool,
    /// Largest download, [`MAX_CAPTURE_BYTES`] outside tests.
    pub max_bytes: u64,
    /// Skips the check of the first URL only (redirects and DNS are still checked), so a
    /// test served from `127.0.0.1` can redirect to a refused address.
    #[cfg(test)]
    pub trust_first_hop: bool,
}

impl Default for CapturePolicy {
    fn default() -> Self {
        Self {
            allow_private_targets: false,
            max_bytes: MAX_CAPTURE_BYTES,
            #[cfg(test)]
            trust_first_hop: false,
        }
    }
}

/// Whether `ip` is a globally routable unicast address a capture may connect to.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        // Shared address space (carrier-grade NAT), 100.64.0.0/10.
        || (a == 100 && (64..128).contains(&b))
        // IETF protocol assignments, 192.0.0.0/24.
        || (a == 192 && b == 0 && c == 0)
        // Benchmarking, 198.18.0.0/15.
        || (a == 198 && (b == 18 || b == 19))
        // Reserved, 240.0.0.0/4.
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    // NAT64 (64:ff9b::/96) carries an IPv4 address: judge that one.
    let v4 = |hi: u16, lo: u16| {
        let [a, b] = hi.to_be_bytes();
        let [c, d] = lo.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return is_public_v4(v4(segments[6], segments[7]));
    }
    // 6to4 (2002::/16) carries its IPv4 address in the next 32 bits.
    if segments[0] == 0x2002 {
        return is_public_v4(v4(segments[1], segments[2]));
    }
    !(ip.is_unspecified()
        // Local-use NAT64 (64:ff9b:1::/48, RFC 8215) only ever leads into a private network.
        || segments[..3] == [0x64, 0xff9b, 0x1]
        // Teredo (2001::/32) tunnels to an obfuscated IPv4 address: never a capture target.
        || (segments[0] == 0x2001 && segments[1] == 0)
        || ip.is_loopback()
        || ip.is_multicast()
        // Unique local, fc00::/7.
        || (segments[0] & 0xfe00) == 0xfc00
        // Link-local, fe80::/10.
        || (segments[0] & 0xffc0) == 0xfe80
        // Site-local (deprecated), fec0::/10.
        || (segments[0] & 0xffc0) == 0xfec0
        // Documentation, 2001:db8::/32.
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        // IPv4-compatible (deprecated) ::/96.
        || segments[..6] == [0, 0, 0, 0, 0, 0])
}

/// Checks a capture target before connecting (and on every redirect): `http(s)` only, and an IP
/// literal host must be public. Host names are checked by [`PublicOnlyResolver`].
pub(crate) fn check_target(url: &reqwest::Url, policy: CapturePolicy) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http and https URLs can be captured, not {}:",
            url.scheme()
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| "the URL has no host".to_string())?;
    // `Url` has already normalized numeric spellings (`0x7f.1`, `2130706433`) to dotted IPv4,
    // and keeps IPv6 literals in brackets.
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

/// Resolves host names with the system resolver and keeps only public addresses, so a name
/// pointing into the local network (or rebinding to it) is never connected to.
struct PublicOnlyResolver {
    policy: CapturePolicy,
}

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|addr| policy.allow_private_targets || is_public_ip(addr.ip()))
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

fn build_client(policy: CapturePolicy) -> Result<reqwest::Client, String> {
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        match check_target(attempt.url(), policy) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    });
    reqwest::Client::builder()
        .no_proxy()
        .timeout(FETCH_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(redirect)
        .dns_resolver(Arc::new(PublicOnlyResolver { policy }))
        .user_agent(concat!("Suzaku/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("cannot start a download: {error}"))
}

fn client(policy: CapturePolicy) -> Result<reqwest::Client, ApiError> {
    if !policy.allow_private_targets {
        let cached = PUBLIC_CLIENT.get_or_init(|| build_client(CapturePolicy::default()));
        return cached.clone().map_err(ApiError::internal);
    }
    build_client(policy).map_err(ApiError::internal)
}

/// A downloaded file held in memory (used for decoded `data:` URLs).
#[derive(Debug)]
pub(crate) struct Fetched {
    pub bytes: Vec<u8>,
    /// The server's `Content-Type` (or a `data:` URL's media type).
    pub mime: Option<String>,
    /// The final URL after redirects (`None` for a `data:` URL).
    pub final_url: Option<reqwest::Url>,
}

/// Either an in-memory `data:` payload or an HTTP(S) download streamed to disk staging.
enum StagedFetch {
    Memory(Fetched),
    Disk {
        staged: Staged,
        prefix: Vec<u8>,
        _reservation: Reservation,
        mime: Option<String>,
        final_url: reqwest::Url,
    },
}

/// Downloads `raw` directly into staging on disk within the limits above, or decodes a `data:` URL.
async fn fetch_staged(
    state: &DaemonState,
    raw: &str,
    headers: &[(String, String)],
    policy: CapturePolicy,
) -> Result<StagedFetch, ApiError> {
    let raw = raw.trim();
    if raw
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
    {
        return decode_data_url(raw, policy.max_bytes).map(StagedFetch::Memory);
    }
    let url = reqwest::Url::parse(raw)
        .map_err(|error| ApiError::bad_request(format!("url is not a valid URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(target_error(
            check_target(&url, policy).expect_err("non-http schemes are refused"),
        ));
    }
    #[cfg(test)]
    let skip_initial = policy.trust_first_hop;
    #[cfg(not(test))]
    let skip_initial = false;
    if !skip_initial {
        check_target(&url, policy).map_err(target_error)?;
    }
    let _permit = tokio::time::timeout(QUEUE_TIMEOUT, CAPTURES.acquire())
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "other downloads are still running: try again later",
            )
        })?
        .map_err(|_| ApiError::internal("capture queue closed"))?;
    let mut request = client(policy)?.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = request.send().await.map_err(fetch_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("the server answered {status}"),
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > policy.max_bytes)
    {
        return Err(too_large(policy.max_bytes));
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let final_url = response.url().clone();
    let dir = upload_root(state)?.join("staging");
    std::fs::create_dir_all(&dir).map_err(storage_error)?;
    let reservation = Reservation::acquire(&dir, response.content_length().unwrap_or(0))?;
    let (file, temp) = tempfile::Builder::new()
        .prefix("suzaku-")
        .suffix(".partial")
        .tempfile_in(&dir)
        .map_err(storage_error)?
        .into_parts();
    let mut writer = std::io::BufWriter::new(file);
    let mut prefix = Vec::new();
    let mut total_bytes = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(fetch_error)? {
        let next_total = total_bytes.saturating_add(chunk.len() as u64);
        if next_total > policy.max_bytes {
            return Err(too_large(policy.max_bytes));
        }
        if prefix.len() < 4096 {
            let need = (4096 - prefix.len()).min(chunk.len());
            prefix.extend_from_slice(&chunk[..need]);
        }
        writer.write_all(&chunk).map_err(storage_error)?;
        total_bytes = next_total;
    }
    writer.flush().map_err(storage_error)?;
    drop(writer);
    if total_bytes == 0 {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "the server sent an empty file",
        ));
    }
    let staged = Staged {
        path: Some(temp),
        size: total_bytes,
        resumable: false,
    };
    Ok(StagedFetch::Disk {
        staged,
        prefix,
        _reservation: reservation,
        mime,
        final_url,
    })
}

/// A refused address is a policy refusal; a wrong scheme or missing host is a bad request.
fn target_error(reason: String) -> ApiError {
    if reason.contains("not a public address") {
        ApiError::forbidden(reason)
    } else {
        ApiError::bad_request(reason)
    }
}

fn too_large(max_bytes: u64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("the file is larger than {max_bytes} bytes"),
    )
}

fn fetch_error(error: reqwest::Error) -> ApiError {
    // The redirect policy's and the resolver's refusals arrive wrapped in the reqwest error.
    let mut source: Option<&dyn std::error::Error> = Some(&error);
    while let Some(inner) = source {
        let text = inner.to_string();
        if text.contains("not a public address")
            || text.contains("only http and https")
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
        format!("cannot download the file: {error}"),
    )
}

/// Decodes `data:[<mime>][;base64],<payload>`.
fn decode_data_url(raw: &str, max_bytes: u64) -> Result<Fetched, ApiError> {
    let (header, payload) = raw[5..]
        .split_once(',')
        .ok_or_else(|| ApiError::bad_request("the data: URL has no payload"))?;
    let mut parts = header.split(';');
    let mime = parts
        .next()
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
        .map(str::to_string);
    if !parts.any(|part| part.trim().eq_ignore_ascii_case("base64")) {
        return Err(ApiError::bad_request(
            "only base64 data: URLs can be captured",
        ));
    }
    // Four base64 characters carry three bytes.
    if (payload.len() as u64) / 4 * 3 > max_bytes {
        return Err(too_large(max_bytes));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|error| ApiError::bad_request(format!("the data: URL is not base64: {error}")))?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request("the data: URL is empty"));
    }
    Ok(Fetched {
        bytes,
        mime,
        final_url: None,
    })
}

/// The extension a captured file is stored with: what its bytes say, else its `Content-Type`,
/// else its URL path's extension. `None` when it is not a recognisable image or video (an HTML
/// error page, say).
pub(crate) fn capture_ext(
    bytes: &[u8],
    mime: Option<&str>,
    url: Option<&reqwest::Url>,
) -> Option<String> {
    if let Some(ext) = crate::original::sniff_image_mime(bytes).and_then(ext_for_mime) {
        return Some(ext.to_string());
    }
    if let Some(ext) = mime.and_then(ext_for_mime) {
        return Some(ext.to_string());
    }
    let path = url?.path();
    let ext = path.rsplit('/').next()?.rsplit_once('.')?.1;
    let ext = phoenix_core::normalize_ext(ext);
    (phoenix_core::ingest::kind_for(&ext, false) != phoenix_core::MediaKind::Other).then_some(ext)
}

/// `source` without a `user:password@` part, so credentials never end up in the catalog.
/// Anything that is not an absolute URL is kept as it is.
fn without_credentials(source: &str) -> String {
    match reqwest::Url::parse(source) {
        Ok(mut url) if !url.username().is_empty() || url.password().is_some() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.to_string()
        }
        _ => source.to_string(),
    }
}

/// A file name `persist_upload` splits back into `name` and `ext`.
fn stored_filename(name: &str, ext: &str) -> Result<String, ApiError> {
    let name = phoenix_core::sanitize_filename(name)
        .ok_or_else(|| ApiError::bad_request("name is not a usable file name"))?;
    Ok(format!("{name}.{ext}"))
}

/// The last path segment of `url` without its extension, for a capture sent without `name`.
fn name_from_url(url: Option<&reqwest::Url>) -> String {
    url.and_then(|url| url.path_segments()?.rev().find(|s| !s.is_empty()))
        .map(|segment| {
            let segment = segment.rsplit_once('.').map_or(segment, |(stem, _)| stem);
            segment.to_string()
        })
        .filter(|stem| !stem.trim().is_empty())
        .unwrap_or_else(|| "capture".to_string())
}

/// The fields Eagle's add routes share, validated.
#[derive(Debug, Default)]
struct CaptureFields {
    name: Option<String>,
    website: Option<String>,
    tags: Option<Value>,
    annotation: Option<String>,
    folder_id: Option<Value>,
    rating: Option<u8>,
    created_at_ms: Option<i64>,
}

fn optional_string(item: &Value, key: &str) -> Result<Option<String>, ApiError> {
    match item.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            Ok(Some(text.trim().to_string()).filter(|text| !text.is_empty()))
        }
        Some(_) => Err(ApiError::bad_request(format!("{key} must be a string"))),
    }
}

impl CaptureFields {
    /// Reads one item's fields; `folder` is the batch's `folderId`, used when the item has none.
    fn parse(item: &Value, folder: Option<&Value>) -> Result<Self, ApiError> {
        if !item.is_object() {
            return Err(ApiError::bad_request("each item must be an object"));
        }
        let rating =
            match item.get("star") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    Some(value.as_u64().filter(|star| *star <= 5).ok_or_else(|| {
                        ApiError::bad_request("star must be an integer from 0 to 5")
                    })? as u8)
                }
            };
        let created_at_ms = match item.get("modificationTime") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().filter(|ms| *ms > 0).ok_or_else(|| {
                ApiError::bad_request("modificationTime must be a positive integer")
            })?),
        };
        let tags = match item.get("tags") {
            None | Some(Value::Null) => None,
            Some(value @ Value::Array(_)) => Some(value.clone()),
            Some(_) => return Err(ApiError::bad_request("tags must be an array of strings")),
        };
        Ok(Self {
            name: optional_string(item, "name")?,
            website: optional_string(item, "website")?,
            tags,
            annotation: optional_string(item, "annotation")?,
            folder_id: item
                .get("folderId")
                .filter(|value| !value.is_null())
                .or(folder.filter(|value| !value.is_null()))
                .cloned(),
            rating,
            created_at_ms,
        })
    }

    /// The `persist_upload` body for a file stored as `filename`, with `source` as its `url`.
    fn upload_body(&self, filename: String, mime: Option<&str>, source: Option<&str>) -> Value {
        let mut body = json!({ "filename": filename });
        if let Some(mime) = mime {
            body["mimeType"] = json!(mime);
        }
        if let Some(tags) = &self.tags {
            body["tags"] = tags.clone();
        }
        if let Some(annotation) = &self.annotation {
            body["annotation"] = json!(annotation);
        }
        if let Some(folder) = &self.folder_id {
            body["folderId"] = folder.clone();
        }
        if let Some(source) = source {
            body["url"] = json!(source);
        }
        body
    }

    fn meta(&self, preview: Option<Vec<u8>>) -> CaptureMeta {
        CaptureMeta {
            rating: self.rating,
            created_at_ms: self.created_at_ms,
            preview,
            inherit_folders_from: None,
        }
    }
}

/// Request headers from Eagle's `headers` object, keeping only [`FORWARDED_HEADERS`].
fn forwarded_headers(item: &Value) -> Result<Vec<(String, String)>, ApiError> {
    let Some(headers) = item.get("headers").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let headers = headers
        .as_object()
        .ok_or_else(|| ApiError::bad_request("headers must be an object"))?;
    let mut out = Vec::new();
    for (name, value) in headers {
        let name = name.trim().to_ascii_lowercase();
        if !FORWARDED_HEADERS.contains(&name.as_str()) {
            continue;
        }
        let value = value
            .as_str()
            .filter(|value| value.len() <= MAX_HEADER_VALUE)
            .filter(|value| reqwest::header::HeaderValue::from_str(value).is_ok())
            .ok_or_else(|| ApiError::bad_request(format!("header {name} is not a valid value")))?;
        out.push((name, value.to_string()));
    }
    Ok(out)
}

/// Downloads and stores one `addFromURL(s)` item.
async fn capture_url(
    state: &DaemonState,
    item: &Value,
    folder: Option<&Value>,
) -> Result<Value, ApiError> {
    super::require_writable(state)?;
    let fields = CaptureFields::parse(item, folder)?;
    let raw =
        optional_string(item, "url")?.ok_or_else(|| ApiError::bad_request("url is required"))?;
    let headers = forwarded_headers(item)?;
    let fetched = fetch_staged(state, &raw, &headers, state.capture_policy).await?;
    match fetched {
        StagedFetch::Memory(fetched) => {
            let ext = capture_ext(
                &fetched.bytes,
                fetched.mime.as_deref(),
                fetched.final_url.as_ref(),
            )
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "the URL is not an image or video",
                )
            })?;
            let name = fields
                .name
                .clone()
                .unwrap_or_else(|| name_from_url(fetched.final_url.as_ref()));
            let filename = stored_filename(&name, &ext)?;
            // The source is the page the file was found on (Eagle `website`), else the file's own
            // http(s) address; a `data:` URL is never stored.
            let source = fields
                .website
                .clone()
                .or_else(|| fetched.final_url.is_some().then(|| raw.clone()))
                .map(|source| without_credentials(&source));
            let body = fields.upload_body(filename, fetched.mime.as_deref(), source.as_deref());
            let meta = fields.meta(None);
            let state = state.clone();
            blocking(move || persist_upload(&state, &body, &fetched.bytes, None, meta)).await
        }
        StagedFetch::Disk {
            mut staged,
            prefix,
            _reservation,
            mime,
            final_url,
        } => {
            let ext = capture_ext(&prefix, mime.as_deref(), Some(&final_url)).ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "the URL is not an image or video",
                )
            })?;
            let name = fields
                .name
                .clone()
                .unwrap_or_else(|| name_from_url(Some(&final_url)));
            let filename = stored_filename(&name, &ext)?;
            let source = fields
                .website
                .clone()
                .or(Some(raw))
                .map(|source| without_credentials(&source));
            let body = fields.upload_body(filename, mime.as_deref(), source.as_deref());
            let meta = fields.meta(None);
            let state = state.clone();
            blocking(move || {
                let _hold = _reservation;
                persist_upload(&state, &body, &prefix, Some(&mut staged), meta)
            })
            .await
        }
    }
}

/// Parses a local filesystem path or RFC 8089 `file://` URI (handling Windows drive letters
/// like `file:///C:/...` and percent-encoded paths on all platforms).
fn parse_local_path(raw: &str) -> Result<PathBuf, ApiError> {
    if raw
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file://"))
    {
        let url = reqwest::Url::parse(raw).map_err(|error| {
            ApiError::bad_request(format!("path is not a valid file:// URL: {error}"))
        })?;
        url.to_file_path()
            .map_err(|()| ApiError::bad_request("path is not a valid local file:// URL"))
    } else {
        Ok(PathBuf::from(raw))
    }
}

/// Reads and stores one `addFromPath(s)` item.
async fn capture_path(
    state: &DaemonState,
    item: &Value,
    folder: Option<&Value>,
) -> Result<Value, ApiError> {
    super::require_writable(state)?;
    let fields = CaptureFields::parse(item, folder)?;
    let raw =
        optional_string(item, "path")?.ok_or_else(|| ApiError::bad_request("path is required"))?;
    let path = parse_local_path(&raw)?;
    if !path.is_absolute() {
        return Err(ApiError::bad_request("path must be absolute"));
    }
    let state = state.clone();
    blocking(move || {
        let (mut staged, prefix, _reservation) = stage_local_file(&state, &path)?;
        let bytes = prefix;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ApiError::bad_request("path has no file name"))?;
        let ext = file_name
            .rsplit_once('.')
            .map(|(_, ext)| phoenix_core::normalize_ext(ext))
            .filter(|ext| !ext.is_empty() && ext.len() <= 8)
            .or_else(|| capture_ext(&bytes, None, None))
            .unwrap_or_else(|| "bin".to_string());
        let name = fields.name.clone().unwrap_or_else(|| {
            file_name
                .rsplit_once('.')
                .map_or(file_name, |(stem, _)| stem)
                .to_string()
        });
        let filename = stored_filename(&name, &ext)?;
        let body = fields.upload_body(filename, None, fields.website.as_deref());
        persist_upload(&state, &body, &bytes, Some(&mut staged), fields.meta(None))
    })
    .await
}

/// Copies a regular local file for `addFromPath(s)` into the library's `staging/` folder (the
/// streamed upload's path: the copy is moved into place, or removed when it is dropped) and
/// returns it with its first 4 KiB, which `persist_upload` sniffs.
fn stage_local_file(
    state: &DaemonState,
    path: &FsPath,
) -> Result<(Staged, Vec<u8>, Reservation), ApiError> {
    use std::io::{Read, Seek, Write};
    let meta = std::fs::metadata(path)
        .map_err(|error| ApiError::not_found(format!("cannot read {}: {error}", path.display())))?;
    if !meta.is_file() {
        return Err(ApiError::bad_request(format!(
            "{} is not a file",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(ApiError::bad_request(format!(
            "{} is empty",
            path.display()
        )));
    }
    if meta.len() > MAX_PATH_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds 8 GiB",
        ));
    }
    let dir = upload_root(state)?.join("staging");
    std::fs::create_dir_all(&dir).map_err(storage_error)?;
    let reservation = Reservation::acquire(&dir, meta.len())?;
    let (mut file, temp) = tempfile::Builder::new()
        .prefix("suzaku-")
        .suffix(".partial")
        .tempfile_in(&dir)
        .map_err(storage_error)?
        .into_parts();
    let read_error = |error: std::io::Error| {
        ApiError::internal(format!("cannot read {}: {error}", path.display()))
    };
    let source = std::fs::File::open(path).map_err(read_error)?;
    // A file that grows while it is copied stops at the size that was reserved.
    let size = std::io::copy(&mut source.take(meta.len()), &mut file).map_err(storage_error)?;
    file.flush().map_err(storage_error)?;
    if size == 0 {
        return Err(ApiError::bad_request(format!(
            "{} is empty",
            path.display()
        )));
    }
    let mut prefix = Vec::new();
    file.rewind().map_err(storage_error)?;
    file.take(4096)
        .read_to_end(&mut prefix)
        .map_err(storage_error)?;
    let staged = Staged {
        path: Some(temp),
        size,
        resumable: false,
    };
    Ok((staged, prefix, reservation))
}

async fn blocking<F>(work: F) -> Result<Value, ApiError>
where
    F: FnOnce() -> Result<Value, ApiError> + Send + 'static,
{
    super::spawn_blocking_with_caller(work)
        .await
        .map_err(|error| ApiError::internal(format!("api worker failed: {error}")))?
}

fn respond(result: Result<Value, ApiError>) -> Response {
    use axum::response::IntoResponse;
    match result {
        Ok(data) => super::success(data).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Per-item results of a batch: `{ index, status: "success", data }` or `{ index, status:
/// "error", error }`. The batch itself succeeds even when some (or all) items fail.
fn batch_results(results: Vec<Result<Value, ApiError>>) -> Value {
    Value::Array(
        results
            .into_iter()
            .enumerate()
            .map(|(index, result)| match result {
                Ok(data) => json!({ "index": index, "status": "success", "data": data }),
                Err(error) => json!({ "index": index, "status": "error", "error": error.message }),
            })
            .collect(),
    )
}

fn batch_items(body: &Value, limit: usize) -> Result<&Vec<Value>, ApiError> {
    let items = body
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("items must be an array"))?;
    if items.is_empty() {
        return Err(ApiError::bad_request("items is empty"));
    }
    if items.len() > limit {
        return Err(ApiError::bad_request(format!(
            "at most {limit} items per request"
        )));
    }
    Ok(items)
}

/// Runs one batch item unless the batch's time budget is spent. An item already running when
/// the budget runs out finishes (its own download limits still apply).
async fn within_budget(
    deadline: tokio::time::Instant,
    item: impl std::future::Future<Output = Result<Value, ApiError>>,
) -> Result<Value, ApiError> {
    if tokio::time::Instant::now() >= deadline {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the batch ran out of time before this item: send it again",
        ));
    }
    item.await
}

const FORBID_LOCAL_CAPTURE: &str = "adding local files is only available to apps on this computer";

/// `POST /api/item/addFromURL` — `{ url, name, website?, tags?, star?, annotation?,
/// modificationTime?, folderId?, headers? }`. `url` is `http(s)` or a base64 `data:` URL.
pub async fn add_from_url(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    respond(capture_url(&state, &body, None).await)
}

/// `POST /api/item/addFromURLs` — `{ items: [{ url, name, website?, annotation?, tags?,
/// modificationTime?, headers? }], folderId? }`, at most [`MAX_URL_BATCH`] items.
pub async fn add_from_urls(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    if let Err(error) = super::require_writable(&state) {
        return respond(Err(error));
    }
    let items = match batch_items(&body, MAX_URL_BATCH) {
        Ok(items) => items,
        Err(error) => return respond(Err(error)),
    };
    let folder = body.get("folderId").cloned();
    let deadline = tokio::time::Instant::now() + BATCH_BUDGET;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, item) in items.iter().cloned().enumerate() {
        let state = state.clone();
        let folder = folder.clone();
        tasks.spawn(async move {
            let result = within_budget(deadline, capture_url(&state, &item, folder.as_ref())).await;
            (index, result)
        });
    }
    let mut ordered: Vec<Option<Result<Value, ApiError>>> =
        (0..items.len()).map(|_| None).collect();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((index, result)) => ordered[index] = Some(result),
            Err(error) => {
                if let Some(slot) = ordered.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some(Err(ApiError::internal(format!(
                        "capture task failed: {error}"
                    ))));
                }
            }
        }
    }
    let results = ordered
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(ApiError::internal("missing capture result"))))
        .collect();
    respond(Ok(batch_results(results)))
}

/// `POST /api/item/addFromPath` — `{ path, name, website?, annotation?, tags?, folderId? }`.
/// Trusted local callers only.
pub async fn add_from_path(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(error) = caller.require_trusted(FORBID_LOCAL_CAPTURE) {
        return respond(Err(error));
    }
    respond(capture_path(&state, &body, None).await)
}

/// `POST /api/item/addFromPaths` — `{ items: [{ path, name, website?, annotation?, tags? }],
/// folderId? }`, at most [`MAX_PATH_BATCH`] items. Trusted local callers only.
pub async fn add_from_paths(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(error) = caller.require_trusted(FORBID_LOCAL_CAPTURE) {
        return respond(Err(error));
    }
    if let Err(error) = super::require_writable(&state) {
        return respond(Err(error));
    }
    let items = match batch_items(&body, MAX_PATH_BATCH) {
        Ok(items) => items,
        Err(error) => return respond(Err(error)),
    };
    let folder = body.get("folderId").cloned();
    let deadline = tokio::time::Instant::now() + BATCH_BUDGET;
    let mut tasks = tokio::task::JoinSet::new();
    for (index, item) in items.iter().cloned().enumerate() {
        let state = state.clone();
        let folder = folder.clone();
        tasks.spawn(async move {
            let result = match tokio::time::timeout_at(deadline, CAPTURES.acquire()).await {
                Ok(Ok(_permit)) => {
                    within_budget(deadline, capture_path(&state, &item, folder.as_ref())).await
                }
                Ok(Err(_)) => Err(ApiError::internal("capture limiter closed")),
                Err(_) => Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the batch ran out of time before this item: send it again",
                )),
            };
            (index, result)
        });
    }
    let mut ordered: Vec<Option<Result<Value, ApiError>>> =
        (0..items.len()).map(|_| None).collect();
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok((index, result)) => ordered[index] = Some(result),
            Err(error) => {
                if let Some(slot) = ordered.iter_mut().find(|slot| slot.is_none()) {
                    *slot = Some(Err(ApiError::internal(format!(
                        "capture task failed: {error}"
                    ))));
                }
            }
        }
    }
    let results = ordered
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(ApiError::internal("missing capture result"))))
        .collect();
    respond(Ok(batch_results(results)))
}

/// `POST /api/item/addBookmark` — `{ url, name, base64?, tags?, modificationTime?, folderId? }`.
/// Nothing is downloaded: the link is stored as an Eagle-style `.url` internet shortcut whose
/// `url` is the link, with `base64` (an image, optionally a `data:` URL) as its thumbnail.
pub async fn add_bookmark(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    respond(bookmark(&state, &body).await)
}

async fn bookmark(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    super::require_writable(state)?;
    let fields = CaptureFields::parse(body, None)?;
    let raw =
        optional_string(body, "url")?.ok_or_else(|| ApiError::bad_request("url is required"))?;
    let url = reqwest::Url::parse(&raw)
        .map_err(|error| ApiError::bad_request(format!("url is not a valid URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiError::bad_request(
            "only http and https links can be bookmarked",
        ));
    }
    let preview = match optional_string(body, "base64")? {
        None => None,
        Some(encoded) => {
            let payload = match encoded.split_once(',') {
                Some((header, payload)) if header.to_ascii_lowercase().starts_with("data:") => {
                    payload
                }
                _ => encoded.as_str(),
            };
            Some(
                base64::engine::general_purpose::STANDARD
                    .decode(payload.trim())
                    .map_err(|error| {
                        ApiError::bad_request(format!("base64 is not valid base64: {error}"))
                    })?,
            )
        }
    };
    let name = fields
        .name
        .clone()
        .or_else(|| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "bookmark".to_string());
    let filename = stored_filename(&name, "url")?;
    let shortcut = format!("[InternetShortcut]\r\nURL={url}\r\n").into_bytes();
    let upload = fields.upload_body(filename, None, Some(url.as_str()));
    let meta = fields.meta(preview);
    let state = state.clone();
    blocking(move || persist_upload(&state, &upload, &shortcut, None, meta)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_capture_targets() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.10",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "64:ff9b:1::5db8:d822",
            "2001:db8::1",
            // Teredo, and 6to4 around loopback and private IPv4.
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "2002:7f00:1::1",
            "2002:a00:1::1",
            "2002:c0a8:101::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "{blocked} must be refused");
        }
        for allowed in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700:4700::1111",
            "64:ff9b::5db8:d822",
            "2002:5db8:d822::1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "{allowed} must be allowed");
        }
    }

    #[test]
    fn targets_are_http_with_public_literal_hosts() {
        let strict = CapturePolicy::default();
        let check = |raw: &str| check_target(&reqwest::Url::parse(raw).unwrap(), strict);
        assert!(check("https://example.com/a.png").is_ok());
        assert!(check("http://93.184.216.34/a.png").is_ok());
        assert!(check("file:///etc/passwd").is_err());
        assert!(check("ftp://example.com/a.png").is_err());
        assert!(check("http://127.0.0.1:8080/").is_err());
        assert!(check("http://[::1]/").is_err());
        // Numeric host spellings are normalized to their address before the check.
        assert!(check("http://2130706433/").is_err());
        assert!(check("http://0x7f.0.0.1/").is_err());
        let open = CapturePolicy {
            allow_private_targets: true,
            ..CapturePolicy::default()
        };
        assert!(check_target(&reqwest::Url::parse("http://127.0.0.1/").unwrap(), open).is_ok());
    }

    #[test]
    fn data_urls_decode_and_only_base64_is_accepted() {
        let fetched =
            decode_data_url("data:image/png;base64,iVBORw0KGgo=", MAX_CAPTURE_BYTES).unwrap();
        assert_eq!(fetched.mime.as_deref(), Some("image/png"));
        assert_eq!(fetched.bytes, b"\x89PNG\r\n\x1a\n");
        assert!(fetched.final_url.is_none());
        assert!(decode_data_url("data:text/plain,hello", MAX_CAPTURE_BYTES).is_err());
        assert!(decode_data_url("data:image/png;base64", MAX_CAPTURE_BYTES).is_err());
    }

    #[test]
    fn extensions_come_from_bytes_then_type_then_path() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let url = reqwest::Url::parse("https://cdn.example/x/clip.MP4?sig=1").unwrap();
        assert_eq!(
            capture_ext(png, Some("video/mp4"), Some(&url)).as_deref(),
            Some("png")
        );
        assert_eq!(
            capture_ext(b"....", Some("video/webm"), Some(&url)).as_deref(),
            Some("webm")
        );
        assert_eq!(
            capture_ext(b"....", None, Some(&url)).as_deref(),
            Some("mp4")
        );
        let page = reqwest::Url::parse("https://example.com/post/123").unwrap();
        assert_eq!(capture_ext(b"<html>", Some("text/html"), Some(&page)), None);
    }

    #[test]
    fn only_allowlisted_headers_are_forwarded() {
        let headers = forwarded_headers(&json!({
            "headers": {"Referer": "https://dribbble.com", "Host": "evil", "Proxy-Authorization": "x"}
        }))
        .unwrap();
        assert_eq!(
            headers,
            [("referer".to_string(), "https://dribbble.com".to_string())]
        );
        assert!(forwarded_headers(&json!({"headers": {"cookie": 3}})).is_err());
        assert!(forwarded_headers(&json!({"headers": "x"})).is_err());
    }

    #[test]
    fn stored_sources_lose_their_credentials() {
        assert_eq!(
            without_credentials("https://user:secret@example.com/a.png?x=1"),
            "https://example.com/a.png?x=1"
        );
        assert_eq!(
            without_credentials("https://token@example.com/"),
            "https://example.com/"
        );
        assert_eq!(
            without_credentials("https://example.com/p"),
            "https://example.com/p"
        );
        assert_eq!(without_credentials("not a url"), "not a url");
    }

    #[test]
    fn names_fall_back_to_the_url() {
        let url = reqwest::Url::parse("https://cdn.example/a/b/photo.final.jpg?x=1").unwrap();
        assert_eq!(name_from_url(Some(&url)), "photo.final");
        let root = reqwest::Url::parse("https://cdn.example/").unwrap();
        assert_eq!(name_from_url(Some(&root)), "capture");
        assert_eq!(name_from_url(None), "capture");
    }

    #[test]
    fn local_file_uris_decode_percent_escapes_and_platform_roots() {
        #[cfg(windows)]
        {
            assert_eq!(
                parse_local_path("file:///C:/Users/example/my%20photo.png").unwrap(),
                PathBuf::from(r"C:\Users\example\my photo.png")
            );
            assert_eq!(
                parse_local_path(r"C:\Users\example\plain.png").unwrap(),
                PathBuf::from(r"C:\Users\example\plain.png")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                parse_local_path("file:///tmp/my%20photo%20%E3%81%82.png").unwrap(),
                PathBuf::from("/tmp/my photo \u{3042}.png")
            );
            assert_eq!(
                parse_local_path("file://localhost/tmp/pic.jpg").unwrap(),
                PathBuf::from("/tmp/pic.jpg")
            );
            assert_eq!(
                parse_local_path("/tmp/plain.png").unwrap(),
                PathBuf::from("/tmp/plain.png")
            );
        }
        assert!(parse_local_path("file://:invalid").is_err());
    }
}
