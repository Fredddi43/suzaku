//! A fixed GitHub endpoint and a pinned Ed25519 key. A release never supplies executable URLs.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, Response, Url, redirect::Policy};
use ring::signature::{ED25519, UnparsedPublicKey};
use rune::Waker;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const RELEASES: &str = "https://github.com/Fredddi43/suzaku/releases";
const KEY: &str = include_str!("../../../../scripts/desktop-update-public.key");
const MAX_FEED: usize = 32 * 1024;
const MAX_PACKAGE: u64 = 512 * 1024 * 1024;
const PROGRESS_WAKE_INTERVAL: Duration = Duration::from_millis(250);
const PROGRESS_WAKE_PERCENT_STEP: u8 = 2;
const NETWORK: &str = "Could not reach GitHub. Check your connection and try again.";
const INVALID: &str = "Could not verify this update. Your installed version is unchanged.";
const DISK: &str = "Could not save the update. Check disk space and permissions.";

/// Shared atomic byte counters for an in-flight update package download.
#[derive(Default)]
pub(super) struct DownloadProgress {
    downloaded: AtomicU64,
    total: AtomicU64,
}

impl DownloadProgress {
    pub(super) fn snapshot(&self) -> Option<(u64, u64)> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let downloaded = self.downloaded.load(Ordering::Relaxed).min(total);
        Some((downloaded, total))
    }

    fn set(&self, downloaded: u64, total: u64) {
        self.downloaded.store(downloaded, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

/// Reports download progress to the UI at bounded intervals (at least 250 ms or 2% change).
pub(super) struct ProgressReporter {
    progress: Arc<DownloadProgress>,
    waker: Option<Waker>,
    last_wake: Option<Instant>,
    last_pct: u8,
}

impl ProgressReporter {
    pub(super) fn new(progress: Arc<DownloadProgress>, waker: Option<Waker>) -> Self {
        Self {
            progress,
            waker,
            last_wake: None,
            last_pct: 0,
        }
    }

    pub(super) fn start(&mut self, total: u64) {
        self.start_at(total, Instant::now());
    }

    pub(super) fn start_at(&mut self, total: u64, now: Instant) {
        self.progress.set(0, total);
        self.last_wake = Some(now);
        self.last_pct = 0;
        self.wake();
    }

    pub(super) fn advance(&mut self, downloaded: u64, total: u64) {
        self.advance_at(downloaded, total, Instant::now());
    }

    pub(super) fn advance_at(&mut self, downloaded: u64, total: u64, now: Instant) {
        let clamped = downloaded.min(total);
        self.progress.set(clamped, total);
        let pct = clamped.saturating_mul(100).checked_div(total).unwrap_or(0) as u8;
        let done = total > 0 && clamped >= total;
        let time_due = self
            .last_wake
            .is_none_or(|last| now.saturating_duration_since(last) >= PROGRESS_WAKE_INTERVAL);
        let pct_due = pct >= self.last_pct.saturating_add(PROGRESS_WAKE_PERCENT_STEP);
        if done || time_due || pct_due {
            self.last_wake = Some(now);
            self.last_pct = pct;
            self.wake();
        }
    }

    fn wake(&self) {
        if let Some(wake) = &self.waker {
            wake();
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
pub(super) struct Manifest {
    app: String,
    pub version: String,
    pub packages: BTreeMap<String, Package>,
}

#[derive(Clone, Deserialize)]
pub(super) struct Package {
    pub size: u64,
    pub sha256: String,
}

pub(super) fn version(value: &str) -> Result<[u32; 3], &'static str> {
    let mut parts = value.split('.');
    let mut numbers = [0; 3];
    for n in &mut numbers {
        let part = parts.next().ok_or(INVALID)?;
        *n = part.parse().map_err(|_| INVALID)?;
        if n.to_string() != part {
            return Err(INVALID);
        }
    }
    if parts.next().is_some() {
        return Err(INVALID);
    }
    Ok(numbers)
}

fn parse(bytes: &[u8], public: &[u8], current: &str) -> Result<Option<Manifest>, &'static str> {
    if bytes.len() > MAX_FEED {
        return Err(INVALID);
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    let payload = STANDARD.decode(envelope.payload).map_err(|_| INVALID)?;
    let signature = STANDARD.decode(envelope.signature).map_err(|_| INVALID)?;
    UnparsedPublicKey::new(&ED25519, public)
        .verify(&payload, &signature)
        .map_err(|_| INVALID)?;
    let manifest: Manifest = serde_json::from_slice(&payload).map_err(|_| INVALID)?;
    if manifest.app != "jp.lipphardt.suzaku"
        || manifest.packages.is_empty()
        || manifest.packages.values().any(|p| {
            !(1..=MAX_PACKAGE).contains(&p.size)
                || p.sha256.len() != 64
                || !p
                    .sha256
                    .bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
    {
        return Err(INVALID);
    }
    Ok((version(&manifest.version)? > version(current)?).then_some(manifest))
}

pub(super) fn verify(bytes: &[u8]) -> Result<Option<Manifest>, &'static str> {
    let public = STANDARD.decode(KEY.trim()).map_err(|_| INVALID)?;
    parse(bytes, &public, env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
pub(super) fn release_fixture(dir: &Path) -> Manifest {
    // A dry-run fixture can use a disposable signing key. Production only accepts KEY.
    let pin = std::fs::read_to_string(dir.join("test-public.key")).unwrap_or_else(|_| KEY.into());
    let envelope = std::fs::read(dir.join("suzaku-update.json")).unwrap();
    parse(&envelope, &STANDARD.decode(pin.trim()).unwrap(), "0.0.0")
        .unwrap()
        .unwrap()
}

fn github(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(
            url.host_str(),
            Some(
                "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            )
        )
}

pub(super) fn client() -> Result<Client, &'static str> {
    Client::builder()
        .https_only(true)
        .user_agent("Suzaku Desktop Updater")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(10 * 60))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() < 6 && github(attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|_| NETWORK)
}

fn check_response(response: Response) -> Result<Response, &'static str> {
    if !github(response.url()) || response.status() != reqwest::StatusCode::OK {
        return Err(NETWORK);
    }
    Ok(response)
}

pub(super) async fn latest(client: &Client) -> Result<Vec<u8>, &'static str> {
    let response = client
        .get(format!("{RELEASES}/latest/download/suzaku-update.json"))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|_| NETWORK)?;
    let mut response = check_response(response)?;
    let mut result = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| NETWORK)? {
        if chunk.len() > MAX_FEED - result.len() {
            return Err(INVALID);
        }
        result.extend_from_slice(&chunk);
    }
    Ok(result)
}

/// Only called for a verified manifest and a filename selected by the local platform code.
pub(super) async fn download(
    client: &Client,
    manifest: &Manifest,
    name: &str,
    path: &Path,
    progress: &mut ProgressReporter,
) -> Result<(), &'static str> {
    let package = manifest.packages.get(name).ok_or(INVALID)?;
    let url = format!("{RELEASES}/download/v{}/{name}", manifest.version);
    let mut response = check_response(client.get(url).send().await.map_err(|_| NETWORK)?)?;
    if response
        .content_length()
        .is_some_and(|len| len != package.size)
    {
        return Err(INVALID);
    }
    let mut file = File::create_new(path).map_err(|_| DISK)?;
    let mut hasher = Sha256::new();
    let mut written = 0_u64;
    progress.start(package.size);
    while let Some(chunk) = response.chunk().await.map_err(|_| NETWORK)? {
        written += chunk.len() as u64;
        if written > package.size {
            return Err(INVALID);
        }
        file.write_all(&chunk).map_err(|_| DISK)?;
        hasher.update(&chunk);
        progress.advance(written, package.size);
    }
    package.check(written, hasher)?;
    file.sync_all().map_err(|_| DISK)
}

impl Package {
    fn check(&self, size: u64, digest: Sha256) -> Result<(), &'static str> {
        use std::fmt::Write as _;
        let mut actual = String::with_capacity(64);
        for byte in digest.finalize() {
            write!(actual, "{byte:02x}").expect("writing to a String cannot fail");
        }
        if self.size != size || self.sha256 != actual {
            return Err(INVALID);
        }
        Ok(())
    }

    /// Recheck the bytes at installation time, even if staging completed hours ago.
    pub fn verify_file(&self, path: &Path) -> Result<(), &'static str> {
        let meta = path.symlink_metadata().map_err(|_| INVALID)?;
        if !meta.is_file() || meta.len() != self.size {
            return Err(INVALID);
        }
        let mut file = File::open(path).map_err(|_| INVALID)?.take(self.size + 1);
        let mut digest = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        let mut size = 0;
        loop {
            let n = file.read(&mut buffer).map_err(|_| INVALID)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
            size += n as u64;
        }
        self.check(size, digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    fn signed(key: &Ed25519KeyPair, version: &str, app: &str, size: u64) -> Vec<u8> {
        let payload = serde_json::to_vec(&json!({
            "app": app, "version": version,
            "packages": {"suzaku-windows-x86_64.msi": {"size":size, "sha256":"a".repeat(64)}}
        }))
        .unwrap();
        serde_json::to_vec(&json!({
            "payload": STANDARD.encode(&payload),
            "signature": STANDARD.encode(key.sign(&payload).as_ref()),
        }))
        .unwrap()
    }

    #[test]
    fn only_authentic_newer_stable_suzaku_releases_are_offered() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let public = key.public_key().as_ref();
        let app = "jp.lipphardt.suzaku";
        let release = signed(&key, "0.10.0", app, 42);
        assert_eq!(
            parse(&release, public, "0.9.1").unwrap().unwrap().version,
            "0.10.0"
        );
        assert!(parse(&release, public, "0.10.0").unwrap().is_none());
        assert!(parse(&release, public, "1.0.0").unwrap().is_none());
        assert!(
            verify(&release).is_err(),
            "a different signing key must fail"
        );
        assert_eq!(STANDARD.decode(KEY.trim()).unwrap().len(), 32);
        for bad in [
            "1.0.0-beta",
            "1.2",
            "v1.2.3",
            "0.03.1",
            "1.2.3/../../x",
            "+2.0.0",
        ] {
            assert!(parse(&signed(&key, bad, app, 42), public, "0.1.0").is_err());
        }
        for bad in [
            signed(&key, "1.2.3", "other", 42),
            signed(&key, "1.2.3", app, MAX_PACKAGE + 1),
            vec![0; MAX_FEED + 1],
        ] {
            assert!(parse(&bad, public, "0.1.0").is_err());
        }
        let mut envelope: serde_json::Value = serde_json::from_slice(&release).unwrap();
        envelope["payload"] = json!(STANDARD.encode(b"{}"));
        assert!(parse(&serde_json::to_vec(&envelope).unwrap(), public, "0.1.0").is_err());
    }

    #[test]
    fn verify_download_and_recheck_after_staging() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        let pkg = Package {
            size: 4,
            sha256: phoenix_core::plugin_store::sha256_hex(b"good"),
        };
        std::fs::write(&path, b"good").unwrap();
        pkg.verify_file(&path).unwrap();
        for bytes in [b"evil".as_slice(), b"bad", b"extra"] {
            std::fs::write(&path, bytes).unwrap();
            assert!(pkg.verify_file(&path).is_err());
        }
    }

    #[test]
    fn rejects_untrusted_redirect_destinations() {
        for url in [
            "http://github.com",
            "https://github.com.example.org",
            "https://user@github.com",
            "https://github.com:8080",
            "https://127.0.0.1/",
        ] {
            assert!(!github(&Url::parse(url).unwrap()));
        }
        assert!(github(
            &Url::parse("https://release-assets.githubusercontent.com/a").unwrap()
        ));
    }

    #[test]
    fn progress_reporter_throttles_wakeups_by_interval_percent_and_completion() {
        use std::sync::atomic::AtomicUsize;

        let progress = Arc::new(DownloadProgress::default());
        assert_eq!(progress.snapshot(), None);

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = wakes.clone();
        let waker: Waker = Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::Relaxed);
        });
        let mut reporter = ProgressReporter::new(progress.clone(), Some(waker));
        let t0 = Instant::now();

        reporter.start_at(100_000_000, t0);
        assert_eq!(progress.snapshot(), Some((0, 100_000_000)));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // 1% after 10 ms: counters update, but wakeup is throttled.
        reporter.advance_at(1_000_000, 100_000_000, t0 + Duration::from_millis(10));
        assert_eq!(progress.snapshot(), Some((1_000_000, 100_000_000)));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // >= 2% jump wakes immediately even within 250 ms.
        reporter.advance_at(2_000_000, 100_000_000, t0 + Duration::from_millis(20));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);

        // Sub-2% jump after >= 250 ms wakes on the time threshold.
        reporter.advance_at(2_500_000, 100_000_000, t0 + Duration::from_millis(270));
        assert_eq!(wakes.load(Ordering::Relaxed), 3);

        // Completion always wakes even within 250 ms.
        reporter.advance_at(100_000_000, 100_000_000, t0 + Duration::from_millis(280));
        assert_eq!(progress.snapshot(), Some((100_000_000, 100_000_000)));
        assert_eq!(wakes.load(Ordering::Relaxed), 4);
    }
}
