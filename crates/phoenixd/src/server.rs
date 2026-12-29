//! Suzaku server settings: LAN access toggle, listen port, the persistent mobile pairing token,
//! paired mobile device tracking, and the `suzaku://pair` link handed to the phone.
//!
//! Files live in the daemon data directory:
//! - `server.json`: `{ "lan_enabled": bool, "port": 47120 }`
//! - `mobile.token`: 32 random bytes as 64 hex characters, created once (mode `0600` on Unix)
//! - `paired_devices.json`: paired mobile device metadata (no raw tokens; mode `0600` on Unix)
//! - `device_tokens.json`: promoted per-device bearer tokens (mode `0600` on Unix)

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

/// Default HTTP port of the daemon.
pub const DEFAULT_PORT: u16 = 47120;
/// Settings file name inside the data directory.
pub const SERVER_CONFIG_FILE: &str = "server.json";
/// Persistent mobile bearer token file name inside the data directory.
pub const MOBILE_TOKEN_FILE: &str = "mobile.token";
/// Paired mobile devices metadata file name inside the data directory (never stores raw tokens).
pub const PAIRED_DEVICES_FILE: &str = "paired_devices.json";
/// Promoted per-device bearer token store inside the data directory (mode `0600` on Unix).
pub const DEVICE_TOKENS_FILE: &str = "device_tokens.json";

/// Minimum interval between disk writes for `last_seen_ms`-only updates.
const LAST_SEEN_PERSIST_INTERVAL_MS: i64 = 30_000;
/// Minimum interval between disk writes triggered by untrusted header/metadata churn.
const MIN_METADATA_PERSIST_INTERVAL_MS: i64 = 5_000;
/// Maximum number of paired device records retained for a promoted per-device token.
const MAX_DEVICES_PER_PROMOTED_TOKEN: usize = 1;
/// Maximum number of paired device records retained for an unpromoted shared pairing token.
const MAX_DEVICES_PER_SHARED_TOKEN: usize = 4;
/// Maximum total paired device records retained in memory and on disk.
const MAX_PAIRED_DEVICES: usize = 128;

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// Persistent server settings (`<data_dir>/server.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default)]
    pub lan_enabled: bool,
    #[serde(default)]
    pub disable_discovery: bool,
    #[serde(default)]
    pub disable_browser_extensions: bool,
    #[serde(default)]
    pub discovery_name: Option<String>,
    #[serde(default = "default_port")]
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            lan_enabled: false,
            disable_discovery: false,
            disable_browser_extensions: false,
            discovery_name: None,
            port: DEFAULT_PORT,
        }
    }
}

impl ServerConfig {
    /// Reads `server.json`; a missing or unreadable file yields the defaults.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(SERVER_CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "ignoring invalid server.json");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Writes `server.json` atomically and durably (unique temp file, fsync, rename, directory
    /// fsync), so a crash cannot leave a torn file that would reset LAN access to the defaults.
    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let path = data_dir.join(SERVER_CONFIG_FILE);
        let body = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        phoenix_core::atomic_fs::write(
            &path,
            body.as_bytes(),
            phoenix_core::atomic_fs::WriteOptions::DURABLE.create_parent(),
        )
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn generate_random_token() -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(hex(&bytes))
}

fn generate_device_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        let fallback = now_unix_ms() as u64;
        bytes = fallback.to_le_bytes();
    }
    format!("dev-{}", hex(&bytes))
}

fn token_hash(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

pub(crate) fn constant_time_eq_bytes(expected: &[u8], presented: &[u8]) -> bool {
    if expected.len() != presented.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(presented) {
        diff |= a ^ b;
    }
    diff == 0
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn persist_mobile_token_file(data_dir: &Path, token: &str) -> std::io::Result<()> {
    let path = data_dir.join(MOBILE_TOKEN_FILE);
    let body = format!("{token}\n");
    phoenix_core::atomic_fs::write(
        &path,
        body.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::DURABLE
            .create_parent()
            .private(),
    )
}

/// High-level client platform inferred from request headers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DevicePlatform {
    Ios,
    Android,
    Desktop,
    #[default]
    Other,
}

/// Public view of a paired mobile device returned by local daemon endpoints.
/// Never carries bearer tokens or secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub platform: DevicePlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_addr: Option<String>,
    pub paired_at_ms: i64,
    pub last_seen_ms: i64,
}

/// Result of revoking a paired mobile device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeDeviceOutcome {
    pub revoked_ids: Vec<String>,
    pub revoked_tokens: Vec<String>,
    pub token_rotated: bool,
    pub devices: Vec<PairedDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairedDeviceRecord {
    #[serde(flatten)]
    device: PairedDevice,
    token_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairedDevicesFile {
    #[serde(default = "paired_devices_version")]
    version: u32,
    #[serde(default)]
    devices: Vec<PairedDeviceRecord>,
}

fn paired_devices_version() -> u32 {
    1
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceTokensFile {
    #[serde(default = "paired_devices_version")]
    version: u32,
    #[serde(default)]
    tokens: BTreeMap<String, String>,
}

fn load_paired_devices(data_dir: &Path) -> Vec<PairedDeviceRecord> {
    let path = data_dir.join(PAIRED_DEVICES_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<PairedDevicesFile>(&text)
            .map(|f| f.devices)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "ignoring invalid paired_devices.json");
                Vec::new()
            }),
        Err(_) => Vec::new(),
    }
}

fn load_device_tokens(data_dir: &Path) -> BTreeMap<String, String> {
    let path = data_dir.join(DEVICE_TOKENS_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<DeviceTokensFile>(&text)
            .map(|f| {
                f.tokens
                    .into_iter()
                    .filter(|(hash, tok)| is_valid_token(tok) && token_hash(tok) == *hash)
                    .collect()
            })
            .unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "ignoring invalid device_tokens.json");
                BTreeMap::new()
            }),
        Err(_) => BTreeMap::new(),
    }
}

fn sanitize_header_text(raw: &str, max_len: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.chars().count() <= max_len {
        Some(cleaned)
    } else {
        Some(cleaned.chars().take(max_len).collect())
    }
}

fn infer_platform_and_label(user_agent: Option<&str>) -> (DevicePlatform, &'static str) {
    let Some(ua) = user_agent else {
        return (DevicePlatform::Other, "Mobile Device");
    };
    let lower = ua.to_ascii_lowercase();
    if lower.contains("ipad") {
        (DevicePlatform::Ios, "iPad")
    } else if lower.contains("iphone") {
        (DevicePlatform::Ios, "iPhone")
    } else if lower.contains("ios")
        || (lower.contains("cfnetwork") && !lower.contains("macintosh"))
        || (lower.contains("darwin") && !lower.contains("macintosh") && !lower.contains("macos"))
    {
        (DevicePlatform::Ios, "iPhone / iPad")
    } else if lower.contains("android") || lower.contains("dalvik") || lower.contains("okhttp") {
        (DevicePlatform::Android, "Android Device")
    } else if lower.contains("macintosh") || lower.contains("macos") {
        (DevicePlatform::Desktop, "Mac")
    } else if lower.contains("windows") {
        (DevicePlatform::Desktop, "Windows PC")
    } else if lower.contains("linux") {
        (DevicePlatform::Desktop, "Linux Device")
    } else {
        (DevicePlatform::Other, "Mobile Device")
    }
}

struct MobileAuthState {
    mobile_token: String,
    mobile_token_hash: String,
    devices: Vec<PairedDeviceRecord>,
    /// Promoted per-device tokens (`token_hash -> raw_token`) that remain valid after `mobile_token`
    /// is rotated for a newly paired device.
    device_tokens: BTreeMap<String, String>,
    last_persisted_ms: i64,
    persist_in_flight: bool,
    persist_dirty: bool,
}

impl MobileAuthState {
    fn sorted_public_devices(&self) -> Vec<PairedDevice> {
        let mut out: Vec<PairedDevice> = self.devices.iter().map(|r| r.device.clone()).collect();
        out.sort_by(|a, b| {
            b.last_seen_ms
                .cmp(&a.last_seen_ms)
                .then_with(|| b.paired_at_ms.cmp(&a.paired_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    fn devices_snapshot(&self) -> PairedDevicesFile {
        PairedDevicesFile {
            version: paired_devices_version(),
            devices: self.devices.clone(),
        }
    }

    fn tokens_snapshot(&self) -> DeviceTokensFile {
        DeviceTokensFile {
            version: paired_devices_version(),
            tokens: self.device_tokens.clone(),
        }
    }
}

/// Returns the persistent mobile token, creating it on first use.
///
/// The file is created exclusively (`create_new`) with mode `0600` on Unix, so concurrent
/// callers agree on one token. An existing file with a malformed token is left untouched and
/// reported as an error rather than silently replaced.
pub fn load_or_create_mobile_token(data_dir: &Path) -> std::io::Result<String> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(MOBILE_TOKEN_FILE);
    if let Some(token) = read_token(&path)? {
        return Ok(token);
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    let token = hex(&bytes);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    match open.open(&path) {
        Ok(mut file) => {
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            // The new name must survive a crash too, or a phone paired with this token would
            // be locked out by a fresh one after the restart.
            phoenix_core::atomic_fs::sync_directory(data_dir)?;
            Ok(token)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_token(&path)?
            .ok_or_else(|| std::io::Error::other("mobile.token exists but is malformed")),
        Err(error) => Err(error),
    }
}

fn read_token(path: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let token = text.trim().to_string();
            if is_valid_token(&token) {
                Ok(Some(token))
            } else if token.is_empty() {
                Ok(None)
            } else {
                Err(std::io::Error::other(format!(
                    "{} does not contain a 64-character hex token",
                    path.display()
                )))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 100.64.0.0/10 (carrier-grade NAT range, used by Tailscale).
fn is_tailscale(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_unspecified() || v4.is_link_local()),
        IpAddr::V6(_) => false,
    }
}

/// Address of the interface the OS would use for outbound traffic. Connecting a UDP socket
/// sends no packet; it only selects the route.
fn primary_route_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
}

const WINDOWS_TAILSCALE_CLI_CANDIDATES: &[&str] =
    &["tailscale", "C:\\Program Files\\Tailscale\\tailscale.exe"];
const MACOS_TAILSCALE_CLI_CANDIDATES: &[&str] = &[
    "tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
];
const OTHER_TAILSCALE_CLI_CANDIDATES: &[&str] = &["tailscale"];

fn tailscale_cli_candidates_for_os(os: &str) -> &'static [&'static str] {
    match os {
        "windows" => WINDOWS_TAILSCALE_CLI_CANDIDATES,
        "macos" => MACOS_TAILSCALE_CLI_CANDIDATES,
        _ => OTHER_TAILSCALE_CLI_CANDIDATES,
    }
}

fn tailscale_cli_candidates() -> &'static [&'static str] {
    tailscale_cli_candidates_for_os(std::env::consts::OS)
}

fn first_tailscale_interface_ip(ips: impl IntoIterator<Item = IpAddr>) -> Option<IpAddr> {
    ips.into_iter().find(|&ip| match ip {
        IpAddr::V4(v4) => usable(ip) && is_tailscale(v4),
        IpAddr::V6(_) => false,
    })
}

fn tailscale_interface_ip() -> Option<IpAddr> {
    let interfaces = if_addrs::get_if_addrs().ok()?;
    first_tailscale_interface_ip(
        interfaces
            .into_iter()
            .filter(|nic| {
                !matches!(
                    nic.oper_status,
                    if_addrs::IfOperStatus::Down
                        | if_addrs::IfOperStatus::NotPresent
                        | if_addrs::IfOperStatus::LowerLayerDown
                )
            })
            .map(|nic| nic.ip()),
    )
}

fn tailscale_cli_ip_from_candidates(candidates: &[&str]) -> Option<IpAddr> {
    for program in candidates {
        let mut command = Command::new(program);
        command
            .args(["ip", "-4"])
            .env("TAILSCALE_BE_CLI", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let Ok(mut child) = command.spawn() else {
            continue;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited_cleanly = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exited_cleanly = status.success();
                    break;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        if exited_cleanly
            && let Ok(output) = child.wait_with_output()
            && let Some(ip) = String::from_utf8_lossy(&output.stdout)
                .lines()
                .find_map(|line| line.trim().parse::<IpAddr>().ok())
                .filter(|ip| usable(*ip))
        {
            return Some(ip);
        }
    }
    None
}

fn tailscale_cli_ip() -> Option<IpAddr> {
    tailscale_cli_ip_from_candidates(tailscale_cli_candidates()).or_else(tailscale_interface_ip)
}

fn tailscale_dns_name_from_candidates(candidates: &[&str]) -> Option<String> {
    use std::io::Read;
    for program in candidates {
        let mut command = Command::new(program);
        command
            .args(["status", "--json", "--peers=false"])
            .env("TAILSCALE_BE_CLI", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let Ok(mut child) = command.spawn() else {
            continue;
        };
        // Drain stdout concurrently so a large JSON reply can never block on the OS pipe buffer.
        let reader = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited_cleanly = false;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    exited_cleanly = status.success();
                    break;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        let stdout = reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        if exited_cleanly
            && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&stdout)
            && let Some(dns) = json
                .get("Self")
                .and_then(|s| s.get("DNSName"))
                .and_then(|v| v.as_str())
        {
            let trimmed = dns.trim().trim_end_matches('.');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Queries Tailscale MagicDNS hostname (e.g. `desktop.tailnet.ts.net`) when available.
fn tailscale_dns_name() -> Option<String> {
    tailscale_dns_name_from_candidates(tailscale_cli_candidates())
}

/// Combines the primary outbound route IP and an optional Tailscale IP: private LAN first,
/// Tailscale last.
fn merge_candidate_addresses(primary: Option<IpAddr>, tailscale: Option<IpAddr>) -> Vec<IpAddr> {
    let mut lan = Vec::new();
    let mut tailnet = Vec::new();
    for ip in [primary, tailscale].into_iter().flatten() {
        if !usable(ip) {
            continue;
        }
        let bucket = match ip {
            IpAddr::V4(v4) if is_tailscale(v4) => &mut tailnet,
            _ => &mut lan,
        };
        if !bucket.contains(&ip) {
            bucket.push(ip);
        }
    }
    lan.extend(tailnet);
    lan
}

/// Candidate addresses a phone could reach this machine on: private LAN first, Tailscale last.
pub fn candidate_addresses() -> Vec<IpAddr> {
    merge_candidate_addresses(primary_route_ip(), tailscale_cli_ip())
}

fn normalize_host_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = if trimmed
        .len()
        .checked_sub(b".local".len())
        .is_some_and(|start| trimmed.as_bytes()[start..].eq_ignore_ascii_case(b".local"))
    {
        &trimmed[..trimmed.len() - b".local".len()]
    } else {
        trimmed
    };
    let normalized = stripped.trim();
    (!normalized.is_empty()).then(|| normalized.to_string())
}

#[cfg(unix)]
fn unix_host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return None;
    }
    // Guarantee NUL termination even if the OS truncated the name to `buf.len()`.
    buf[buf.len() - 1] = 0;
    let cstr = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?;
    let raw = cstr.to_str().ok()?;
    normalize_host_name(raw)
}

fn resolve_host_name(
    env_candidates: impl IntoIterator<Item = Option<String>>,
    etc_hostname: impl FnOnce() -> Option<String>,
    os_hostname: impl FnOnce() -> Option<String>,
) -> String {
    for candidate in env_candidates.into_iter().flatten() {
        if let Some(name) = normalize_host_name(&candidate) {
            return name;
        }
    }
    if let Some(name) = etc_hostname().as_deref().and_then(normalize_host_name) {
        return name;
    }
    if let Some(name) = os_hostname().as_deref().and_then(normalize_host_name) {
        return name;
    }
    "suzaku".to_string()
}

/// Machine name shown on the phone.
pub fn host_name() -> String {
    resolve_host_name(
        ["COMPUTERNAME", "HOSTNAME"].map(|var| std::env::var(var).ok()),
        || std::fs::read_to_string("/etc/hostname").ok(),
        || {
            #[cfg(unix)]
            {
                unix_host_name()
            }
            #[cfg(not(unix))]
            {
                None
            }
        },
    )
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Builds `suzaku://pair?url=http://<host>:<port>&token=<token>&name=<name>`.
pub fn build_pairing_uri(address: IpAddr, port: u16, token: &str, name: &str) -> String {
    let host = match address {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    format!(
        "suzaku://pair?url=http://{host}:{port}&token={token}&name={}",
        percent_encode(name)
    )
}

/// Answer of `GET /api/server/pairing`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingInfo {
    pub lan_enabled: bool,
    pub listen_addr: String,
    pub pairing_uri: Option<String>,
    pub urls: Vec<String>,
    pub token_present: bool,
    #[serde(default)]
    pub paired_devices: Vec<PairedDevice>,
}

/// Last Tailscale address and MagicDNS name observed by a fresh [`ServerControl::pairing`] call,
/// reused by fast background polls ([`ServerControl::pairing_cached`]) without spawning subprocesses.
#[derive(Debug, Clone, Default)]
struct TailscaleCache {
    ip: Option<IpAddr>,
    dns: Option<String>,
}

/// Shared handle for the LAN toggle, mobile pairing tokens, and paired device registry. Cloned
/// into the HTTP router and the tray; flipping LAN access persists `server.json` and wakes the
/// daemon's listener loop.
pub struct ServerControl {
    data_dir: PathBuf,
    port: u16,
    lan_enabled: AtomicBool,
    auth: Mutex<MobileAuthState>,
    /// Serializes disk writes of `mobile.token`, `paired_devices.json`, and `device_tokens.json`
    /// so concurrent async persistence tasks never overwrite newer state with an older snapshot.
    /// Lock order is strictly `persist_lock` -> `auth`.
    persist_lock: Mutex<()>,
    changed: Notify,
    tailscale_cache: Mutex<Option<TailscaleCache>>,
}

impl ServerControl {
    /// Loads (or creates) the mobile token and paired device state, starting with `lan_enabled` as given.
    pub fn new(data_dir: &Path, port: u16, lan_enabled: bool) -> std::io::Result<Self> {
        let mobile_token = load_or_create_mobile_token(data_dir)?;
        let mobile_token_hash = token_hash(&mobile_token);
        let devices = load_paired_devices(data_dir);
        let mut device_tokens = load_device_tokens(data_dir);
        // Drop any stale per-device token that no longer belongs to a listed device.
        device_tokens.retain(|hash, _| devices.iter().any(|d| d.token_hash == *hash));
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            port,
            lan_enabled: AtomicBool::new(lan_enabled),
            auth: Mutex::new(MobileAuthState {
                mobile_token,
                mobile_token_hash,
                devices,
                device_tokens,
                last_persisted_ms: 0,
                persist_in_flight: false,
                persist_dirty: false,
            }),
            persist_lock: Mutex::new(()),
            changed: Notify::new(),
            tailscale_cache: Mutex::new(None),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn lan_enabled(&self) -> bool {
        self.lan_enabled.load(Ordering::Acquire)
    }

    /// Returns the active pairing token currently embedded in `suzaku://pair` links.
    pub fn mobile_token(&self) -> String {
        self.auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mobile_token
            .clone()
    }

    /// Returns every active mobile bearer token (the current pairing token plus promoted per-device
    /// tokens), used to revoke unlocked folder sessions when LAN access is turned off.
    pub fn all_mobile_tokens(&self) -> Vec<String> {
        let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(1 + auth.device_tokens.len());
        out.push(auth.mobile_token.clone());
        for token in auth.device_tokens.values() {
            if token != &auth.mobile_token {
                out.push(token.clone());
            }
        }
        out
    }

    /// Constant-time check against the active pairing token and all promoted per-device tokens.
    pub fn matches_mobile_token(&self, presented: &str) -> bool {
        let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        let presented_bytes = presented.as_bytes();
        let mut matched = constant_time_eq_bytes(auth.mobile_token.as_bytes(), presented_bytes);
        for token in auth.device_tokens.values() {
            matched |= constant_time_eq_bytes(token.as_bytes(), presented_bytes);
        }
        matched
    }

    /// Lists all paired mobile devices, most recently active first (no secrets included).
    pub fn paired_devices(&self) -> Vec<PairedDevice> {
        self.auth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sorted_public_devices()
    }

    /// Records an authenticated mobile request in memory. Returns `true` when `paired_devices.json`
    /// should be flushed to disk (immediately for new devices or changed metadata, throttled to
    /// [`LAST_SEEN_PERSIST_INTERVAL_MS`] for repeated `last_seen_ms` updates).
    pub fn record_mobile_activity(
        &self,
        token: &str,
        user_agent: Option<&str>,
        device_name: Option<&str>,
        device_id: Option<&str>,
        peer_ip: Option<IpAddr>,
    ) -> bool {
        self.record_mobile_activity_at(
            token,
            user_agent,
            device_name,
            device_id,
            peer_ip,
            now_unix_ms(),
        )
    }

    /// Records mobile activity with an explicit timestamp (used by unit tests).
    ///
    /// Bounds records per `token_hash` (1 for promoted per-device tokens, updating in place; at
    /// most [`MAX_DEVICES_PER_SHARED_TOKEN`] for an unpromoted shared token, replacing oldest
    /// within the same token) so no client can flood the table or evict another token's record.
    /// Rate-limits and coalesces background persistence to prevent per-request `fsync` storms.
    pub(crate) fn record_mobile_activity_at(
        &self,
        token: &str,
        user_agent: Option<&str>,
        device_name: Option<&str>,
        device_id: Option<&str>,
        peer_ip: Option<IpAddr>,
        now_ms: i64,
    ) -> bool {
        let t_hash = token_hash(token);
        let ua = user_agent.and_then(|v| sanitize_header_text(v, 200));
        let explicit_name = device_name.and_then(|v| sanitize_header_text(v, 64));
        let client_id = device_id.and_then(|v| sanitize_header_text(v, 128));
        let (inferred_platform, inferred_label) = infer_platform_and_label(ua.as_deref());
        let remote_addr = peer_ip.map(|ip| ip.to_canonical().to_string());

        let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        let is_promoted_token = auth.device_tokens.contains_key(&t_hash);
        let token_cap = if is_promoted_token {
            MAX_DEVICES_PER_PROMOTED_TOKEN
        } else {
            MAX_DEVICES_PER_SHARED_TOKEN
        };
        let had_any_for_token = auth.devices.iter().any(|rec| rec.token_hash == t_hash);

        let existing_idx = if is_promoted_token {
            // A promoted per-device token owns a single device record; always update in place.
            auth.devices.iter().position(|rec| rec.token_hash == t_hash)
        } else {
            auth.devices.iter().position(|rec| {
                if rec.token_hash != t_hash {
                    return false;
                }
                if let Some(cid) = client_id.as_deref() {
                    return rec.client_id.as_deref() == Some(cid);
                }
                if rec.client_id.is_some() {
                    return false;
                }
                if let Some(name) = explicit_name.as_deref() {
                    rec.device.name == name
                } else {
                    rec.device.platform == inferred_platform && rec.device.name == inferred_label
                }
            })
        };

        let mut changed_meta = false;
        let mut first_for_token = false;
        if let Some(idx) = existing_idx {
            let rec = &mut auth.devices[idx];
            if now_ms > rec.device.last_seen_ms {
                rec.device.last_seen_ms = now_ms;
            }
            if let Some(name) = explicit_name {
                if rec.device.name != name {
                    rec.device.name = name;
                    changed_meta = true;
                }
            } else if is_promoted_token
                && rec.device.platform == DevicePlatform::Other
                && inferred_platform != DevicePlatform::Other
            {
                rec.device.name = inferred_label.to_string();
                changed_meta = true;
            }
            if inferred_platform != DevicePlatform::Other
                && (rec.device.platform == DevicePlatform::Other || is_promoted_token)
                && rec.device.platform != inferred_platform
            {
                rec.device.platform = inferred_platform;
                changed_meta = true;
            }
            if ua.is_some() && rec.device.user_agent != ua {
                rec.device.user_agent = ua;
                changed_meta = true;
            }
            if remote_addr.is_some() && rec.device.remote_addr != remote_addr {
                rec.device.remote_addr = remote_addr;
                changed_meta = true;
            }
            if client_id.is_some() && rec.client_id != client_id {
                rec.client_id = client_id;
                changed_meta = true;
            }
        } else {
            let count_for_token = auth
                .devices
                .iter()
                .filter(|rec| rec.token_hash == t_hash)
                .count();
            let name = explicit_name.unwrap_or_else(|| inferred_label.to_string());
            if count_for_token >= token_cap {
                // Replace the oldest record belonging to THIS token only (never evict another token).
                if let Some(oldest_idx) = auth
                    .devices
                    .iter()
                    .enumerate()
                    .filter(|(_, rec)| rec.token_hash == t_hash)
                    .min_by_key(|(_, rec)| rec.device.last_seen_ms)
                    .map(|(idx, _)| idx)
                {
                    let rec = &mut auth.devices[oldest_idx];
                    rec.device.name = name;
                    rec.device.platform = inferred_platform;
                    rec.device.user_agent = ua;
                    rec.device.remote_addr = remote_addr;
                    rec.device.paired_at_ms = now_ms;
                    rec.device.last_seen_ms = now_ms;
                    rec.client_id = client_id;
                    changed_meta = true;
                }
            } else if auth.devices.len() < MAX_PAIRED_DEVICES {
                let id = generate_device_id();
                auth.devices.push(PairedDeviceRecord {
                    device: PairedDevice {
                        id,
                        name,
                        platform: inferred_platform,
                        user_agent: ua,
                        remote_addr,
                        paired_at_ms: now_ms,
                        last_seen_ms: now_ms,
                    },
                    token_hash: t_hash,
                    client_id,
                });
                changed_meta = true;
                first_for_token = !had_any_for_token;
            } else if let Some(oldest_idx) = auth
                .devices
                .iter()
                .enumerate()
                .filter(|(_, rec)| rec.token_hash == t_hash)
                .min_by_key(|(_, rec)| rec.device.last_seen_ms)
                .map(|(idx, _)| idx)
            {
                // Table is at global capacity: replace oldest within this same token only, never
                // evicting another token's record into an un-revocable ghost token.
                let rec = &mut auth.devices[oldest_idx];
                rec.device.name = name;
                rec.device.platform = inferred_platform;
                rec.device.user_agent = ua;
                rec.device.remote_addr = remote_addr;
                rec.device.paired_at_ms = now_ms;
                rec.device.last_seen_ms = now_ms;
                rec.client_id = client_id;
                changed_meta = true;
            }
        }

        let elapsed = now_ms.saturating_sub(auth.last_persisted_ms);
        let due = first_for_token
            || auth.last_persisted_ms == 0
            || (changed_meta && elapsed >= MIN_METADATA_PERSIST_INTERVAL_MS)
            || elapsed >= LAST_SEEN_PERSIST_INTERVAL_MS;
        if !due {
            return false;
        }
        if auth.persist_in_flight {
            auth.persist_dirty = true;
            return false;
        }
        auth.persist_in_flight = true;
        auth.persist_dirty = false;
        auth.last_persisted_ms = now_ms;
        true
    }

    /// Persists the current `paired_devices.json` snapshot to disk atomically (mode `0600`),
    /// coalescing any concurrent dirty updates into a single follow-up write.
    pub fn persist_paired_devices(&self) -> std::io::Result<()> {
        struct ClearInFlight<'a>(&'a Mutex<MobileAuthState>);
        impl Drop for ClearInFlight<'_> {
            fn drop(&mut self) {
                let mut auth = self.0.lock().unwrap_or_else(|e| e.into_inner());
                auth.persist_in_flight = false;
            }
        }
        let _clear = ClearInFlight(&self.auth);
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let snapshot = {
                let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
                auth.persist_dirty = false;
                auth.devices_snapshot()
            };
            self.write_paired_devices_file(&snapshot)?;
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            if !auth.persist_dirty {
                auth.persist_in_flight = false;
                return Ok(());
            }
            auth.last_persisted_ms = now_unix_ms();
        }
    }

    fn write_paired_devices_file(&self, snapshot: &PairedDevicesFile) -> std::io::Result<()> {
        let path = self.data_dir.join(PAIRED_DEVICES_FILE);
        let body = serde_json::to_string_pretty(snapshot).map_err(std::io::Error::other)?;
        phoenix_core::atomic_fs::write(
            &path,
            body.as_bytes(),
            phoenix_core::atomic_fs::WriteOptions::DURABLE
                .create_parent()
                .private(),
        )
    }

    fn write_device_tokens_file(&self, snapshot: &DeviceTokensFile) -> std::io::Result<()> {
        let path = self.data_dir.join(DEVICE_TOKENS_FILE);
        let body = serde_json::to_string_pretty(snapshot).map_err(std::io::Error::other)?;
        phoenix_core::atomic_fs::write(
            &path,
            body.as_bytes(),
            phoenix_core::atomic_fs::WriteOptions::DURABLE
                .create_parent()
                .private(),
        )
    }

    /// If the current `mobile.token` has already been claimed by a paired device, persists
    /// `paired_devices.json` and `device_tokens.json` FIRST, then rotates `mobile.token` to a
    /// fresh unclaimed token so the next paired device receives an independent token without
    /// ever risking lockouts on existing devices if persistence fails.
    fn promote_claimed_pairing_token(&self) {
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (old_hash, old_token, devices_snapshot, mut tokens_snapshot) = {
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            let claimed = auth
                .devices
                .iter()
                .any(|d| d.token_hash == auth.mobile_token_hash);
            if !claimed {
                return;
            }
            (
                auth.mobile_token_hash.clone(),
                auth.mobile_token.clone(),
                auth.devices_snapshot(),
                auth.tokens_snapshot(),
            )
        };

        let next = match generate_random_token() {
            Ok(tok) => tok,
            Err(error) => {
                tracing::warn!(%error, "could not generate fresh pairing token");
                return;
            }
        };

        tokens_snapshot
            .tokens
            .insert(old_hash.clone(), old_token.clone());

        if let Err(error) = self.write_paired_devices_file(&devices_snapshot) {
            tracing::warn!(%error, "could not persist paired_devices.json before token promotion");
            return;
        }
        if let Err(error) = self.write_device_tokens_file(&tokens_snapshot) {
            tracing::warn!(%error, "could not persist device_tokens.json; aborting token rotation");
            return;
        }
        if let Err(error) = persist_mobile_token_file(&self.data_dir, &next) {
            tracing::warn!(%error, "could not persist rotated mobile.token; aborting rotation");
            return;
        }

        let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
        if auth.mobile_token_hash != old_hash {
            return;
        }
        auth.device_tokens.insert(old_hash, old_token);
        auth.mobile_token_hash = token_hash(&next);
        auth.mobile_token = next;
    }

    /// Revokes the paired device `id`, immediately invalidating its bearer token (rotating
    /// `mobile.token` if the device was using the current pairing token) and persisting the updated
    /// state. Returns `Ok(None)` when `id` is unknown.
    pub fn revoke_device(&self, id: &str) -> std::io::Result<Option<RevokeDeviceOutcome>> {
        let _guard = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let needs_rotation = {
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            let Some(target) = auth.devices.iter().find(|r| r.device.id == id) else {
                return Ok(None);
            };
            target.token_hash == auth.mobile_token_hash
        };
        let replacement_token = if needs_rotation {
            Some(generate_random_token()?)
        } else {
            None
        };

        let (outcome, devices_snapshot, tokens_snapshot, new_mobile_token) = {
            let mut auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            let Some(target_hash) = auth
                .devices
                .iter()
                .find(|r| r.device.id == id)
                .map(|r| r.token_hash.clone())
            else {
                return Ok(None);
            };

            let mut revoked_ids = Vec::new();
            auth.devices.retain(|rec| {
                if rec.token_hash == target_hash {
                    revoked_ids.push(rec.device.id.clone());
                    false
                } else {
                    true
                }
            });

            let mut revoked_tokens = Vec::new();
            if let Some(tok) = auth.device_tokens.remove(&target_hash) {
                revoked_tokens.push(tok);
            }

            let mut token_rotated = false;
            let mut rotated_to = None;
            if target_hash == auth.mobile_token_hash {
                let fresh = match replacement_token {
                    Some(tok) => tok,
                    None => generate_random_token()?,
                };
                let old = std::mem::replace(&mut auth.mobile_token, fresh.clone());
                auth.mobile_token_hash = token_hash(&fresh);
                if !revoked_tokens.contains(&old) {
                    revoked_tokens.push(old);
                }
                token_rotated = true;
                rotated_to = Some(fresh);
            }

            let devices = auth.sorted_public_devices();
            let outcome = RevokeDeviceOutcome {
                revoked_ids,
                revoked_tokens,
                token_rotated,
                devices,
            };
            (
                outcome,
                auth.devices_snapshot(),
                auth.tokens_snapshot(),
                rotated_to,
            )
        };

        self.write_paired_devices_file(&devices_snapshot)?;
        self.write_device_tokens_file(&tokens_snapshot)?;
        if let Some(new_token) = new_mobile_token {
            persist_mobile_token_file(&self.data_dir, &new_token)?;
        }
        Ok(Some(outcome))
    }

    /// Persists the new setting and wakes the listener loop so it rebinds.
    pub fn set_lan_enabled(&self, enabled: bool) {
        if self.lan_enabled.swap(enabled, Ordering::AcqRel) == enabled {
            return;
        }
        self.persist_lan(enabled);
        self.changed.notify_one();
    }

    /// Switches LAN access off after the listener loop could not rebind, persisting the setting
    /// but storing no wake-up: the loop is already past its wait, and a stored permit would make
    /// the next serving round stop immediately and rebind for nothing.
    pub fn disable_lan_after_failed_rebind(&self) {
        if self.lan_enabled.swap(false, Ordering::AcqRel) {
            self.persist_lan(false);
        }
    }

    fn persist_lan(&self, enabled: bool) {
        let config = ServerConfig {
            lan_enabled: enabled,
            port: self.port,
            ..ServerConfig::load(&self.data_dir)
        };
        if let Err(error) = config.save(&self.data_dir) {
            tracing::warn!(%error, "could not persist server.json");
        }
    }

    /// Resolves once the LAN setting changed after the last wait.
    pub async fn wait_changed(&self) {
        self.changed.notified().await;
    }

    /// Fresh pairing data for the current state (`GET /api/server/pairing`, `POST /api/server/pairing`).
    /// Skips external `tailscale` subprocesses while LAN access is off; when LAN is on, refreshes
    /// the cached Tailscale IP/MagicDNS for subsequent [`Self::pairing_cached`] polls and ensures
    /// an unclaimed pairing token is ready if the previous token was already claimed by a device.
    pub fn pairing(&self, listen: SocketAddr) -> PairingInfo {
        let lan_enabled = self.lan_enabled();
        if !lan_enabled {
            return PairingInfo {
                lan_enabled: false,
                listen_addr: listen.to_string(),
                pairing_uri: None,
                urls: Vec::new(),
                token_present: true,
                paired_devices: self.paired_devices(),
            };
        }
        self.promote_claimed_pairing_token();
        let ts = TailscaleCache {
            ip: tailscale_cli_ip(),
            dns: tailscale_dns_name(),
        };
        *self
            .tailscale_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ts.clone());
        self.build_pairing_info(listen, ts.ip, ts.dns)
    }

    /// Fast pairing status for periodic background tray polls (`GET /api/server/pairing?cached=1`).
    /// Never spawns external `tailscale` subprocesses or rotates tokens: while LAN is off it
    /// returns immediately; while LAN is on it combines the fast in-process route lookup with any
    /// Tailscale addresses cached by an earlier fresh [`Self::pairing`] call.
    pub fn pairing_cached(&self, listen: SocketAddr) -> PairingInfo {
        let lan_enabled = self.lan_enabled();
        if !lan_enabled {
            return PairingInfo {
                lan_enabled: false,
                listen_addr: listen.to_string(),
                pairing_uri: None,
                urls: Vec::new(),
                token_present: true,
                paired_devices: self.paired_devices(),
            };
        }
        let cached = self
            .tailscale_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default();
        self.build_pairing_info(listen, cached.ip, cached.dns)
    }

    fn build_pairing_info(
        &self,
        listen: SocketAddr,
        tailscale_ip: Option<IpAddr>,
        tailscale_dns: Option<String>,
    ) -> PairingInfo {
        let addresses = merge_candidate_addresses(primary_route_ip(), tailscale_ip);
        let name = host_name();
        let mut urls: Vec<String> = addresses
            .iter()
            .map(|ip| format!("http://{}", SocketAddr::new(*ip, self.port)))
            .collect();
        if let Some(dns) = tailscale_dns {
            let dns_url = format!("http://{dns}:{}", self.port);
            if !urls.contains(&dns_url) {
                urls.push(dns_url);
            }
        }
        let (mobile_token, paired_devices) = {
            let auth = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            (auth.mobile_token.clone(), auth.sorted_public_devices())
        };
        let pairing_uri = addresses
            .first()
            .map(|ip| build_pairing_uri(*ip, self.port, &mobile_token, &name));
        PairingInfo {
            lan_enabled: true,
            listen_addr: listen.to_string(),
            pairing_uri,
            urls,
            token_present: true,
            paired_devices,
        }
    }

    /// Pairing link for the tray's clipboard item (`None` without a usable address).
    pub fn pairing_uri(&self) -> Option<String> {
        let ip = *candidate_addresses().first()?;
        Some(build_pairing_uri(
            ip,
            self.port,
            &self.mobile_token(),
            &host_name(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ServerConfig::load(dir.path()), ServerConfig::default());
        let config = ServerConfig {
            lan_enabled: true,
            port: 5000,
            ..ServerConfig::default()
        };
        config.save(dir.path()).unwrap();
        assert_eq!(ServerConfig::load(dir.path()), config);
        std::fs::write(
            dir.path().join(SERVER_CONFIG_FILE),
            "{\"lan_enabled\":true}",
        )
        .unwrap();
        assert_eq!(ServerConfig::load(dir.path()).port, DEFAULT_PORT);
    }

    #[test]
    fn mobile_token_is_created_once_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create_mobile_token(dir.path()).unwrap();
        assert!(is_valid_token(&first));
        assert_eq!(load_or_create_mobile_token(dir.path()).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(MOBILE_TOKEN_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn malformed_token_file_is_an_error_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MOBILE_TOKEN_FILE), "nope").unwrap();
        assert!(load_or_create_mobile_token(dir.path()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(MOBILE_TOKEN_FILE)).unwrap(),
            "nope"
        );
    }

    #[test]
    fn pairing_uri_has_scheme_url_token_and_encoded_name() {
        let uri = build_pairing_uri("192.168.1.5".parse().unwrap(), 47120, "abc", "My PC");
        assert_eq!(
            uri,
            "suzaku://pair?url=http://192.168.1.5:47120&token=abc&name=My%20PC"
        );
    }

    #[test]
    fn pairing_link_is_withheld_while_lan_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 4711, false).unwrap();
        let listen = SocketAddr::from(([127, 0, 0, 1], 4711));
        let info = control.pairing(listen);
        assert!(!info.lan_enabled);
        assert_eq!(info.pairing_uri, None);
        control.set_lan_enabled(true);
        let info = control.pairing(listen);
        assert!(info.lan_enabled);
        // With an address the link is present; sandboxes without a route still report none.
        assert_eq!(info.pairing_uri.is_some(), !info.urls.is_empty());
    }

    #[test]
    fn pairing_cached_skips_subprocesses_and_reuses_cached_tailscale_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 4711, false).unwrap();
        let listen = SocketAddr::from(([127, 0, 0, 1], 4711));
        let off = control.pairing_cached(listen);
        assert!(!off.lan_enabled);
        assert_eq!(off.pairing_uri, None);
        assert!(off.urls.is_empty());

        control.set_lan_enabled(true);
        *control.tailscale_cache.lock().unwrap() = Some(TailscaleCache {
            ip: Some("100.64.0.42".parse().unwrap()),
            dns: Some("desk.tailnet.ts.net".to_string()),
        });
        let cached = control.pairing_cached(listen);
        assert!(cached.lan_enabled);
        assert!(cached.pairing_uri.is_some());
        assert!(cached.urls.iter().any(|u| u == "http://100.64.0.42:4711"));
        assert!(
            cached
                .urls
                .iter()
                .any(|u| u == "http://desk.tailnet.ts.net:4711")
        );
    }

    #[tokio::test]
    async fn failed_rebind_fallback_stores_no_wakeup() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 4711, true).unwrap();
        control.disable_lan_after_failed_rebind();
        assert!(!control.lan_enabled());
        assert!(!ServerConfig::load(dir.path()).lan_enabled);
        let waited = tokio::time::timeout(Duration::from_millis(100), control.wait_changed()).await;
        assert!(waited.is_err(), "no permit may be stored by the fallback");
        // A real toggle still wakes the waiter.
        control.set_lan_enabled(true);
        tokio::time::timeout(Duration::from_millis(500), control.wait_changed())
            .await
            .expect("toggle wakes the listener loop");
    }

    #[test]
    fn toggling_lan_persists_config() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 4711, false).unwrap();
        control.set_lan_enabled(true);
        assert!(control.lan_enabled());
        let saved = ServerConfig::load(dir.path());
        assert!(saved.lan_enabled);
        assert_eq!(saved.port, 4711);
    }

    #[test]
    fn paired_devices_record_persist_without_secrets_and_revoke_per_device() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 47120, true).unwrap();
        let token_a = control.mobile_token();
        assert!(control.matches_mobile_token(&token_a));
        assert!(control.paired_devices().is_empty());

        // First device (iPhone) authenticates with token A.
        let dirty = control.record_mobile_activity_at(
            &token_a,
            Some("SuzakuMobile/1.0 (iPhone; iOS 18.2)"),
            Some("Studio iPhone"),
            Some("ios-dev-1"),
            Some("100.64.0.12".parse().unwrap()),
            1_700_000_000_000,
        );
        assert!(dirty);
        control.persist_paired_devices().unwrap();

        // Repeated requests from the same device update last_seen without creating duplicates.
        control.record_mobile_activity_at(
            &token_a,
            Some("SuzakuMobile/1.0 (iPhone; iOS 18.2)"),
            Some("Studio iPhone"),
            Some("ios-dev-1"),
            Some("192.168.1.42".parse().unwrap()),
            1_700_000_050_000,
        );
        control.persist_paired_devices().unwrap();
        let devices = control.paired_devices();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "Studio iPhone");
        assert_eq!(devices[0].platform, DevicePlatform::Ios);
        assert_eq!(devices[0].remote_addr.as_deref(), Some("192.168.1.42"));
        assert_eq!(devices[0].paired_at_ms, 1_700_000_000_000);
        assert_eq!(devices[0].last_seen_ms, 1_700_000_050_000);

        // `paired_devices.json` never contains the raw bearer token.
        let raw_json = std::fs::read_to_string(dir.path().join(PAIRED_DEVICES_FILE)).unwrap();
        assert!(!raw_json.contains(&token_a));

        // Opening pairing again promotes token A to device 1 and mints a fresh token B for device 2.
        let listen = SocketAddr::from(([0, 0, 0, 0], 47120));
        let _ = control.pairing(listen);
        let token_b = control.mobile_token();
        assert_ne!(token_b, token_a);
        assert!(control.matches_mobile_token(&token_a));
        assert!(control.matches_mobile_token(&token_b));

        // Second device (Android) pairs using token B.
        control.record_mobile_activity_at(
            &token_b,
            Some("okhttp/4.12.0 Android"),
            None,
            None,
            Some("192.168.1.55".parse().unwrap()),
            1_700_000_090_000,
        );
        control.persist_paired_devices().unwrap();
        let devices = control.paired_devices();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Android Device");
        assert_eq!(devices[0].platform, DevicePlatform::Android);
        assert_eq!(devices[1].name, "Studio iPhone");

        // Reloading ServerControl from disk preserves both devices and both active tokens.
        let reloaded = ServerControl::new(dir.path(), 47120, true).unwrap();
        assert_eq!(reloaded.paired_devices().len(), 2);
        assert!(reloaded.matches_mobile_token(&token_a));
        assert!(reloaded.matches_mobile_token(&token_b));

        // Revoking device 1 (token A) blocks token A while keeping device 2 (token B) active!
        let iphone_id = reloaded
            .paired_devices()
            .into_iter()
            .find(|d| d.name == "Studio iPhone")
            .unwrap()
            .id;
        let outcome = reloaded.revoke_device(&iphone_id).unwrap().unwrap();
        assert_eq!(outcome.revoked_ids, vec![iphone_id]);
        assert!(!outcome.token_rotated);
        assert_eq!(outcome.devices.len(), 1);
        assert_eq!(outcome.devices[0].name, "Android Device");
        assert!(!reloaded.matches_mobile_token(&token_a));
        assert!(reloaded.matches_mobile_token(&token_b));

        // Revoking device 2 (currently mobile.token = token B) rotates mobile.token and blocks token B!
        let android_id = outcome.devices[0].id.clone();
        let outcome2 = reloaded.revoke_device(&android_id).unwrap().unwrap();
        assert!(outcome2.token_rotated);
        assert!(outcome2.devices.is_empty());
        assert!(!reloaded.matches_mobile_token(&token_b));
        assert_ne!(reloaded.mobile_token(), token_b);
        assert!(reloaded.matches_mobile_token(&reloaded.mobile_token()));
        assert!(reloaded.revoke_device("dev-missing").unwrap().is_none());
    }

    #[test]
    fn header_sanitization_strips_controls_and_bounds_lengths() {
        assert_eq!(sanitize_header_text("\r\n\t\x00\x1b", 64), None);
        assert_eq!(
            sanitize_header_text("  Studio\r\n\x00 iPhone \x1b[31m  ", 64).as_deref(),
            Some("Studio iPhone [31m")
        );
        let long_name = "A".repeat(120);
        let capped = sanitize_header_text(&long_name, 64).unwrap();
        assert_eq!(capped.chars().count(), 64);

        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 47120, true).unwrap();
        let tok = control.mobile_token();
        control.record_mobile_activity_at(
            &tok,
            Some(&format!("Suzaku/\r\n{}", "x".repeat(300))),
            Some(&format!("\x07{}\n", "B".repeat(100))),
            Some(&format!("\x00{}", "c".repeat(200))),
            None,
            1_700_000_000_000,
        );
        let devices = control.paired_devices();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name.chars().count(), 64);
        assert!(!devices[0].name.chars().any(char::is_control));
        let ua = devices[0].user_agent.as_deref().unwrap();
        assert_eq!(ua.chars().count(), 200);
        assert!(!ua.chars().any(char::is_control));
    }

    #[test]
    fn per_token_record_caps_prevent_eviction_and_rate_limit_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let control = ServerControl::new(dir.path(), 47120, true).unwrap();
        let token_a = control.mobile_token();

        // Pair Device A and promote its token so it becomes a dedicated per-device token.
        assert!(control.record_mobile_activity_at(
            &token_a,
            Some("SuzakuMobile/1.0 (iPhone)"),
            Some("Studio iPhone"),
            Some("id-a"),
            None,
            1_700_000_000_000,
        ));
        control.persist_paired_devices().unwrap();
        let _ = control.pairing(SocketAddr::from(([0, 0, 0, 0], 47120)));
        let token_b = control.mobile_token();
        assert_ne!(token_b, token_a);

        // Promoted token A stays capped at 1 record (updating in place) even if headers churn,
        // and rapid churn within MIN_METADATA_PERSIST_INTERVAL_MS does not trigger disk writes.
        for i in 1..=20 {
            let should_persist = control.record_mobile_activity_at(
                &token_a,
                Some(&format!("ChurnUA/{i} (iPhone)")),
                Some(&format!("SpoofName-{i}")),
                Some(&format!("spoof-id-{i}")),
                None,
                1_700_000_000_000 + i * 100,
            );
            assert!(
                !should_persist,
                "rapid churn at step {i} must be rate-limited"
            );
        }
        assert_eq!(control.paired_devices().len(), 1);
        assert_eq!(control.paired_devices()[0].name, "SpoofName-20");

        // After the metadata persist interval passes, persistence is allowed again.
        assert!(control.record_mobile_activity_at(
            &token_a,
            Some("SuzakuMobile/1.0 (iPhone)"),
            Some("Studio iPhone"),
            Some("id-a"),
            None,
            1_700_000_000_000 + MIN_METADATA_PERSIST_INTERVAL_MS + 500,
        ));
        control.persist_paired_devices().unwrap();

        // Shared unpromoted token B is capped at MAX_DEVICES_PER_SHARED_TOKEN (4) and never
        // evicts Device A (token A) even after 50 distinct spoofed client IDs.
        for i in 0..50 {
            control.record_mobile_activity_at(
                &token_b,
                Some("okhttp/4.12.0 Android"),
                Some(&format!("SpamAndroid-{i}")),
                Some(&format!("spam-id-{i}")),
                None,
                1_700_000_100_000 + i * 100,
            );
        }
        let devices = control.paired_devices();
        assert_eq!(
            devices.len(),
            1 + MAX_DEVICES_PER_SHARED_TOKEN,
            "promoted token A (1) + capped shared token B ({MAX_DEVICES_PER_SHARED_TOKEN})"
        );
        assert!(
            devices.iter().any(|d| d.name == "Studio iPhone"),
            "token B flooding must never evict token A's device record"
        );
    }

    #[test]
    fn load_device_tokens_rejects_mismatched_hashes_and_malformed_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let valid_token = generate_random_token().unwrap();
        let valid_hash = token_hash(&valid_token);
        let file = DeviceTokensFile {
            version: 1,
            tokens: BTreeMap::from([
                (valid_hash.clone(), valid_token.clone()),
                ("deadbeef".to_string(), valid_token.clone()),
                (token_hash("short"), "short".to_string()),
            ]),
        };
        std::fs::write(
            dir.path().join(DEVICE_TOKENS_FILE),
            serde_json::to_string(&file).unwrap(),
        )
        .unwrap();
        let loaded = load_device_tokens(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(&valid_hash), Some(&valid_token));
    }

    #[test]
    fn tailscale_cli_candidates_include_macos_and_windows_paths() {
        assert_eq!(
            tailscale_cli_candidates_for_os("macos"),
            &[
                "tailscale",
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                "/opt/homebrew/bin/tailscale",
                "/usr/local/bin/tailscale",
            ]
        );
        assert_eq!(
            tailscale_cli_candidates_for_os("windows"),
            &["tailscale", "C:\\Program Files\\Tailscale\\tailscale.exe"]
        );
        assert_eq!(tailscale_cli_candidates_for_os("linux"), &["tailscale"]);
        assert_eq!(
            tailscale_cli_candidates(),
            tailscale_cli_candidates_for_os(std::env::consts::OS)
        );
        assert_eq!(tailscale_cli_candidates().first(), Some(&"tailscale"));
    }

    #[cfg(unix)]
    #[test]
    fn tailscale_candidate_path_probing_falls_through_to_working_binary() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-tailscale");
        let failing = dir.path().join("failing-tailscale");
        let working = dir.path().join("working-tailscale");

        std::fs::write(&failing, "#!/bin/sh\necho 100.64.99.99\nexit 1\n").unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::write(
            &working,
            "#!/bin/sh\nif [ \"$TAILSCALE_BE_CLI\" != \"1\" ]; then\n  exit 2\nfi\nif [ \"$1\" = \"ip\" ]; then\n  echo \"100.88.12.34\"\nelse\n  echo '{\"Self\":{\"DNSName\":\"mac-studio.tailnet.ts.net.\"}}'\nfi\n",
        )
        .unwrap();
        std::fs::set_permissions(&working, std::fs::Permissions::from_mode(0o755)).unwrap();

        let missing_s = missing.to_str().unwrap();
        let failing_s = failing.to_str().unwrap();
        let working_s = working.to_str().unwrap();

        assert_eq!(
            tailscale_cli_ip_from_candidates(&[missing_s, failing_s, working_s]),
            Some("100.88.12.34".parse().unwrap())
        );
        assert_eq!(
            tailscale_dns_name_from_candidates(&[missing_s, failing_s, working_s]).as_deref(),
            Some("mac-studio.tailnet.ts.net")
        );
        assert_eq!(
            tailscale_cli_ip_from_candidates(&[missing_s, failing_s]),
            None
        );
        assert_eq!(
            tailscale_dns_name_from_candidates(&[missing_s, failing_s]),
            None
        );
    }

    #[test]
    fn is_tailscale_matches_only_cgnat_ipv4_range() {
        assert!(!is_tailscale(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(is_tailscale(Ipv4Addr::new(100, 64, 0, 0)));
        assert!(is_tailscale(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_tailscale(Ipv4Addr::new(100, 100, 100, 100)));
        assert!(is_tailscale(Ipv4Addr::new(100, 127, 255, 255)));
        assert!(!is_tailscale(Ipv4Addr::new(100, 128, 0, 0)));
        assert!(!is_tailscale(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(!is_tailscale(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(!is_tailscale(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn first_tailscale_interface_ip_selects_first_usable_cgnat_ipv4() {
        let ips: Vec<IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "169.254.1.2".parse().unwrap(),
            "192.168.1.10".parse().unwrap(),
            "fd7a:115c:a1e0::1".parse().unwrap(),
            "100.63.255.255".parse().unwrap(),
            "100.128.0.1".parse().unwrap(),
            "100.77.88.99".parse().unwrap(),
            "100.64.0.2".parse().unwrap(),
        ];
        assert_eq!(
            first_tailscale_interface_ip(ips),
            Some("100.77.88.99".parse().unwrap())
        );

        let non_tailscale: Vec<IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "192.168.1.10".parse().unwrap(),
            "fe80::1".parse().unwrap(),
        ];
        assert_eq!(first_tailscale_interface_ip(non_tailscale), None);
    }

    #[test]
    fn merge_candidate_addresses_keeps_lan_first_and_tailscale_last() {
        let lan: IpAddr = "192.168.1.50".parse().unwrap();
        let ts: IpAddr = "100.77.88.99".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();

        assert_eq!(
            merge_candidate_addresses(Some(lan), Some(ts)),
            vec![lan, ts]
        );
        assert_eq!(
            merge_candidate_addresses(Some(ts), Some(lan)),
            vec![lan, ts]
        );
        assert_eq!(merge_candidate_addresses(Some(ts), Some(ts)), vec![ts]);
        assert_eq!(
            merge_candidate_addresses(Some(loopback), Some(ts)),
            vec![ts]
        );
        assert_eq!(merge_candidate_addresses(None, Some(ts)), vec![ts]);
    }

    #[test]
    fn normalize_host_name_trims_and_strips_local_suffix() {
        assert_eq!(
            normalize_host_name("Freds-MacBook-Pro.local").as_deref(),
            Some("Freds-MacBook-Pro")
        );
        assert_eq!(
            normalize_host_name("  Studio-Mac.LOCAL \n").as_deref(),
            Some("Studio-Mac")
        );
        assert_eq!(
            normalize_host_name("My-Mac.Local").as_deref(),
            Some("My-Mac")
        );
        assert_eq!(
            normalize_host_name("東京-Mac.local").as_deref(),
            Some("東京-Mac")
        );
        assert_eq!(
            normalize_host_name("東京マック").as_deref(),
            Some("東京マック")
        );
        assert_eq!(
            normalize_host_name("studio-pc").as_deref(),
            Some("studio-pc")
        );
        assert_eq!(normalize_host_name(".local"), None);
        assert_eq!(normalize_host_name("  .LOCAL \t\n"), None);
        assert_eq!(normalize_host_name(""), None);
        assert_eq!(normalize_host_name("   \n\t "), None);
    }

    #[test]
    fn resolve_host_name_uses_unix_fallback_and_defaults_to_suzaku() {
        assert_eq!(
            resolve_host_name(
                [Some("Studio-Mac.local".to_string()), None],
                || Some("etc-host".to_string()),
                || Some("unix-host.local".to_string()),
            ),
            "Studio-Mac"
        );
        assert_eq!(
            resolve_host_name(
                [Some("   ".to_string()), Some(".local".to_string())],
                || Some("  \n".to_string()),
                || Some("MacBook-Pro.local".to_string()),
            ),
            "MacBook-Pro"
        );
        assert_eq!(
            resolve_host_name([None, None], || None, || Some("  .LOCAL  ".to_string()),),
            "suzaku"
        );
        assert_eq!(resolve_host_name([None, None], || None, || None), "suzaku");

        #[cfg(unix)]
        {
            let resolved = unix_host_name().expect("unix gethostname should succeed");
            assert!(!resolved.is_empty());
            assert!(!resolved.to_ascii_lowercase().ends_with(".local"));
        }
    }
}
