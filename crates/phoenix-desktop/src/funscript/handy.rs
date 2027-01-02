//! The Handy over its public cloud API (REST v3, script sync / HSSP).
//!
//! Everything that decides *what* to send is pure and tested here: request building, the
//! client→server clock estimate, the multipart upload body, reply parsing and [`Sync`] (which
//! player changes become which calls). The I/O side is [`Client`].
//!
//! Facts come from the official OpenAPI documents (`/api/handy-rest/v3/docs/spec.yaml`,
//! `/api/hosting/v2/docs/spec.yaml`); the test fixtures below are derived from those documents'
//! examples, not recorded from a device. The only thing that leaves the machine is the script file,
//! which the Handy must download from a public URL (HSSP no longer accepts private hosts).
//!
//! Auth: v3 needs an **Application ID** from user.handyfeeling.com (sent as `X-Api-Key`) and the
//! device's **connection key** (`X-Connection-Key`). Neither is ever logged or put in a request
//! description.

use std::time::Duration;

use serde_json::{Value, json};

use super::scheduler::{Clock, Sample, WATCHDOG_MS};

pub const API_BASE: &str = "https://www.handyfeeling.com/api/handy-rest/v3";
pub const HOSTING_UPLOAD_URL: &str = "https://www.handyfeeling.com/api/hosting/v2/upload";
/// Device mode value for HSSP (script sync).
pub const MODE_HSSP: u8 = 1;
/// Samples taken to estimate the client→server clock offset.
pub const CLOCK_SAMPLES: usize = 12;
/// While playing, the device clock is nudged this often.
pub const RESYNC_EVERY_MS: u64 = 15_000;
/// Smoothing passed with `synctime`.
pub const RESYNC_FILTER: f64 = 0.5;
/// Largest script uploaded (the hosting service's own limits are unpublished; this keeps a
/// runaway file from being sent).
pub const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;

/// A connection key is 5–64 letters and digits.
pub fn valid_connection_key(key: &str) -> bool {
    (5..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Put,
}

/// What a call needs besides its path and body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    /// No credentials (`/servertime`).
    None,
    /// `X-Api-Key` and `X-Connection-Key`.
    Device,
}

/// One API call, without any secret in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub method: Method,
    /// Path under [`API_BASE`].
    pub path: &'static str,
    pub body: Option<Value>,
    pub auth: Auth,
}

pub fn server_time() -> Request {
    Request {
        method: Method::Get,
        path: "/servertime",
        body: None,
        auth: Auth::None,
    }
}

pub fn connected() -> Request {
    Request {
        method: Method::Get,
        path: "/connected",
        body: None,
        auth: Auth::Device,
    }
}

pub fn set_mode_hssp() -> Request {
    Request {
        method: Method::Put,
        path: "/mode",
        body: Some(json!({ "mode": MODE_HSSP })),
        auth: Auth::Device,
    }
}

pub fn hssp_setup(script_url: &str) -> Request {
    Request {
        method: Method::Put,
        path: "/hssp/setup",
        body: Some(json!({ "url": script_url })),
        auth: Auth::Device,
    }
}

/// Start (or restart, which is how a seek is done) playback at `start_ms` of the script.
/// `server_time_ms` must be the client's estimate of the server clock *now*.
pub fn hssp_play(start_ms: u64, server_time_ms: u64, rate: f32) -> Request {
    Request {
        method: Method::Put,
        path: "/hssp/play",
        body: Some(json!({
            "start_time": start_ms,
            "server_time": server_time_ms,
            "playback_rate": f64::from((rate * 1000.0).round() / 1000.0),
            "loop": false,
        })),
        auth: Auth::Device,
    }
}

pub fn hssp_stop() -> Request {
    Request {
        method: Method::Put,
        path: "/hssp/stop",
        body: None,
        auth: Auth::Device,
    }
}

pub fn hssp_sync_time(current_ms: u64, server_time_ms: u64) -> Request {
    Request {
        method: Method::Put,
        path: "/hssp/synctime",
        body: Some(json!({
            "current_time": current_ms,
            "server_time": server_time_ms,
            "filter": RESYNC_FILTER,
        })),
        auth: Auth::Device,
    }
}

/// `multipart/form-data` body with a single `file` part, for the hosting upload (the HTTP client
/// here has no multipart support, and one file part is all the service takes).
pub fn multipart_body(boundary: &str, file_name: &str, content: &[u8]) -> Vec<u8> {
    let safe: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut body = Vec::with_capacity(content.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{safe}\"\r\nContent-Type: application/json\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// `{"url": "..."}` from the hosting upload.
pub fn parse_upload_reply(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body)
        .map_err(|_| "The script host sent an unreadable reply".to_string())?;
    v.get("url")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://"))
        .map(str::to_string)
        .ok_or_else(|| "The script host did not return a download link".to_string())
}

/// `{"server_time": ms}`.
pub fn parse_server_time(body: &str) -> Option<u64> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .get("server_time")?
        .as_u64()
}

/// A Handy error reply (`{"error":{"code","name","message","connected"}}`) as one plain sentence.
pub fn describe_error(status: u16, body: &str) -> String {
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").cloned());
    if let Some(e) = error {
        let code = e.get("code").and_then(Value::as_u64).unwrap_or(0);
        let message = e.get("message").and_then(Value::as_str).unwrap_or("");
        return match code {
            1001 => "The Handy is not connected. Check that it is switched on, online and showing this connection key.".to_string(),
            1002 => "The Handy did not answer in time.".to_string(),
            _ if !message.is_empty() => format!("The Handy service said: {message}"),
            _ => format!("The Handy service returned an error ({status})."),
        };
    }
    match status {
        401 | 403 => {
            if super::settings::has_builtin_application_id() {
                "The Handy service refused the Application ID. Check or override it in Plugins → Funscript devices."
                    .to_string()
            } else {
                "The Handy service refused the Application ID. Check it in Plugins → Funscript devices."
                    .to_string()
            }
        }
        429 => "The Handy service is busy (too many requests). Try again in a moment.".to_string(),
        _ => format!("The Handy service returned an error ({status})."),
    }
}

/// Estimates the client→server clock offset from `/servertime` round trips: each sample's server
/// time is moved forward by half its round trip, and the median of the faster half is taken so a
/// slow outlier cannot skew it.
#[derive(Debug, Default, Clone)]
pub struct ClockEstimator {
    samples: Vec<(u64, i64)>,
}

impl ClockEstimator {
    /// `sent` and `received` are local wall-clock ms; `server_ms` the reply.
    pub fn add(&mut self, sent: u64, received: u64, server_ms: u64) {
        let rtd = received.saturating_sub(sent);
        let estimate = server_ms as i64 + (rtd / 2) as i64;
        self.samples.push((rtd, estimate - received as i64));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Server clock minus local clock, in ms.
    pub fn offset_ms(&self) -> Option<i64> {
        if self.samples.is_empty() {
            return None;
        }
        let mut by_rtd = self.samples.clone();
        by_rtd.sort_by_key(|s| s.0);
        let keep = by_rtd.len().div_ceil(2);
        let mut offsets: Vec<i64> = by_rtd[..keep].iter().map(|s| s.1).collect();
        offsets.sort_unstable();
        Some(offsets[offsets.len() / 2])
    }

    /// Round trip of the fastest sample (shown as latency).
    pub fn best_rtd_ms(&self) -> Option<u64> {
        self.samples.iter().map(|s| s.0).min()
    }
}

/// A device operation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    Play { start_ms: u64, rate: f32 },
    SyncTime { current_ms: u64 },
    Stop,
}

/// Decides when the device needs a new `play`, a time nudge or a stop. A seek, a rate change or an
/// offset change is a fresh `play`; pausing is a `stop`; a frozen UI is a `stop` too.
#[derive(Debug)]
pub struct Sync {
    clock: Clock,
    offset_ms: i64,
    device_playing: bool,
    rate_sent: f32,
    needs_play: bool,
    last_sync_at: u64,
    stalled: bool,
}

impl Sync {
    pub fn new(offset_ms: i64) -> Self {
        Self {
            clock: Clock::default(),
            offset_ms,
            device_playing: false,
            rate_sent: 1.0,
            needs_play: true,
            last_sync_at: 0,
            stalled: false,
        }
    }

    pub fn set_offset(&mut self, offset_ms: i64) {
        if offset_ms != self.offset_ms {
            self.offset_ms = offset_ms;
            self.needs_play = true;
        }
    }

    #[cfg(test)]
    pub fn device_playing(&self) -> bool {
        self.device_playing
    }

    pub fn sample(&mut self, now_ms: u64, s: Sample) {
        self.stalled = false;
        if self.clock.set(now_ms, s) {
            self.needs_play = true;
        }
        if self.device_playing && (s.rate - self.rate_sent).abs() > 0.001 {
            self.needs_play = true;
        }
    }

    /// The device was stopped by someone else (connection lost, script changed).
    pub fn reset(&mut self) {
        self.device_playing = false;
        self.needs_play = true;
    }

    /// Stops now; `Some(Stop)` only if the device was playing.
    pub fn stop(&mut self) -> Option<Op> {
        self.needs_play = true;
        std::mem::take(&mut self.device_playing).then_some(Op::Stop)
    }

    pub fn tick(&mut self, now_ms: u64) -> Option<Op> {
        if self.stalled {
            return None;
        }
        if self.device_playing && self.clock.since_sample(now_ms) > WATCHDOG_MS {
            self.stalled = true;
            return self.stop();
        }
        if !self.clock.playing() {
            return self.stop();
        }
        let video = self.clock.video_ms(now_ms);
        // The device cannot start before the beginning of the script, so a negative offset at
        // the very start of the video is clamped to zero.
        let start = (video + self.offset_ms as f64).max(0.0).round() as u64;
        if self.needs_play {
            self.needs_play = false;
            self.device_playing = true;
            self.rate_sent = self.clock.rate() as f32;
            self.last_sync_at = now_ms;
            return Some(Op::Play {
                start_ms: start,
                rate: self.rate_sent,
            });
        }
        if now_ms.saturating_sub(self.last_sync_at) >= RESYNC_EVERY_MS {
            self.last_sync_at = now_ms;
            return Some(Op::SyncTime { current_ms: start });
        }
        None
    }
}

// ---------------------------------------------------------------------------
// I/O
// ---------------------------------------------------------------------------

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// Credentials for one device. `Debug` never shows them.
#[derive(Clone, Default)]
pub struct Credentials {
    pub application_id: String,
    pub connection_key: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("application_id", &"<hidden>")
            .field("connection_key", &"<hidden>")
            .finish()
    }
}

pub struct Client {
    rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    creds: Credentials,
}

fn now_wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Client {
    pub fn new(creds: Credentials) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("Network setup failed: {e}"))?;
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent("Suzaku")
            .build()
            .map_err(|e| format!("Network setup failed: {e}"))?;
        Ok(Self { rt, http, creds })
    }

    fn call(&self, req: &Request) -> Result<(u16, String), String> {
        let url = format!("{API_BASE}{}", req.path);
        let mut builder = match req.method {
            Method::Get => self.http.get(url),
            Method::Put => self.http.put(url),
        };
        if req.auth == Auth::Device {
            builder = builder
                .header("X-Api-Key", &self.creds.application_id)
                .header("X-Connection-Key", &self.creds.connection_key);
        }
        if let Some(body) = &req.body {
            builder = builder.json(body);
        }
        self.rt.block_on(async {
            let resp = builder.send().await.map_err(network_error)?;
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(network_error)?;
            Ok((status, text))
        })
    }

    /// Calls and turns any failure into one plain sentence.
    pub fn run(&self, req: &Request) -> Result<String, String> {
        let (status, body) = self.call(req)?;
        if (200..300).contains(&status) && !body.contains("\"error\"") {
            Ok(body)
        } else {
            Err(describe_error(status, &body))
        }
    }

    /// Estimates the server clock offset with [`CLOCK_SAMPLES`] round trips.
    pub fn sync_clock(&self) -> Result<ClockEstimator, String> {
        let mut est = ClockEstimator::default();
        for _ in 0..CLOCK_SAMPLES {
            let sent = now_wall_ms();
            let (status, body) = self.call(&server_time())?;
            let received = now_wall_ms();
            let server = (status == 200)
                .then(|| parse_server_time(&body))
                .flatten()
                .ok_or_else(|| "The Handy service did not return its time.".to_string())?;
            est.add(sent, received, server);
        }
        Ok(est)
    }

    /// Verifies the keys and puts the device into script-sync mode.
    pub fn connect(&self) -> Result<(), String> {
        if !valid_connection_key(&self.creds.connection_key) {
            return Err("The connection key should be 5 or more letters and digits.".to_string());
        }
        if self.creds.application_id.trim().is_empty() {
            return Err(
                "Enter your Handy Application ID first (see Plugins → Funscript devices)."
                    .to_string(),
            );
        }
        let reply = self.run(&connected())?;
        if reply.contains("\"connected\":false") || reply.contains("\"connected\": false") {
            return Err(describe_error(200, r#"{"error":{"code":1001}}"#));
        }
        self.run(&set_mode_hssp())?;
        Ok(())
    }

    /// Uploads the script to the hosting service and points the device at it.
    pub fn load_script(&self, content: &[u8]) -> Result<(), String> {
        if content.len() > MAX_UPLOAD_BYTES {
            return Err("This script is too large to send to the Handy.".to_string());
        }
        let boundary = format!("----suzaku{:x}", now_wall_ms());
        let body = multipart_body(&boundary, "script.funscript", content);
        let url = self.rt.block_on(async {
            let resp = self
                .http
                .post(HOSTING_UPLOAD_URL)
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
                .map_err(network_error)?;
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(network_error)?;
            if status == 200 {
                parse_upload_reply(&text)
            } else {
                Err(format!("The script host returned an error ({status})."))
            }
        })?;
        self.run(&hssp_setup(&url))?;
        Ok(())
    }

    pub fn apply(&self, op: Op, server_offset_ms: i64) -> Result<(), String> {
        let server_now = (now_wall_ms() as i64 + server_offset_ms).max(0) as u64;
        let request = match op {
            Op::Play { start_ms, rate } => hssp_play(start_ms, server_now, rate),
            Op::SyncTime { current_ms } => hssp_sync_time(current_ms, server_now),
            Op::Stop => hssp_stop(),
        };
        self.run(&request).map(|_| ())
    }
}

fn network_error(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "The Handy service did not answer in time.".to_string()
    } else if e.is_connect() {
        "Could not reach the Handy service. Check your internet connection.".to_string()
    } else {
        "The Handy service could not be reached.".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing(video_ms: i64) -> Sample {
        Sample {
            video_ms,
            rate: 1.0,
            playing: true,
        }
    }

    #[test]
    fn requests_match_the_documented_shapes() {
        // From the OpenAPI examples: setup takes {"url"}, play requires start_time and server_time.
        let setup = hssp_setup(
            "https://sweettecheu.s3.eu-central-1.amazonaws.com/scripts/admin/dataset.csv",
        );
        assert_eq!(setup.path, "/hssp/setup");
        assert_eq!(setup.method, Method::Put);
        assert_eq!(
            setup.body.unwrap()["url"],
            "https://sweettecheu.s3.eu-central-1.amazonaws.com/scripts/admin/dataset.csv"
        );

        let play = hssp_play(5000, 168_711_212_121, 0.5);
        assert_eq!(play.path, "/hssp/play");
        assert_eq!(
            play.body.unwrap(),
            json!({"start_time": 5000, "server_time": 168_711_212_121u64, "playback_rate": 0.5, "loop": false})
        );
        assert_eq!(set_mode_hssp().body.unwrap(), json!({"mode": 1}));
        assert_eq!(hssp_stop().path, "/hssp/stop");
        assert_eq!(hssp_stop().body, None);
        let sync = hssp_sync_time(100, 200).body.unwrap();
        assert_eq!(
            (
                sync["current_time"].clone(),
                sync["server_time"].clone(),
                sync["filter"].clone()
            ),
            (json!(100), json!(200), json!(0.5))
        );
        assert_eq!(
            server_time().auth,
            Auth::None,
            "/servertime needs no credentials"
        );
        assert_eq!(connected().auth, Auth::Device);
    }

    #[test]
    fn replies_parse_and_errors_read_as_sentences() {
        assert_eq!(
            parse_server_time(r#"{"server_time": 1619080355381}"#),
            Some(1_619_080_355_381)
        );
        assert_eq!(parse_server_time("nope"), None);
        assert_eq!(
            parse_upload_reply(r#"{"url":"https://www.handyfeeling.com/api/hosting/v0/download/01FHZAE97FBDGXHC1Q8D6RQ7MJ"}"#).unwrap(),
            "https://www.handyfeeling.com/api/hosting/v0/download/01FHZAE97FBDGXHC1Q8D6RQ7MJ"
        );
        assert!(parse_upload_reply(r#"{"url":"http://insecure"}"#).is_err());
        assert!(parse_upload_reply("<html>").is_err());
        let not_connected = describe_error(
            200,
            r#"{"error":{"code":1001,"name":"DeviceNotConnected","message":"Device not connected","connected":false}}"#,
        );
        assert!(not_connected.contains("not connected"), "{not_connected}");
        assert!(describe_error(200, r#"{"error":{"code":1002}}"#).contains("did not answer"));
        assert!(describe_error(401, "").contains("Application ID"));
        assert!(describe_error(429, "").contains("busy"));
        assert!(describe_error(500, "x").contains("500"));
    }

    #[test]
    fn connection_keys_are_validated_before_any_call() {
        assert!(valid_connection_key("vUeRWzcy"));
        assert!(!valid_connection_key("abc"));
        assert!(!valid_connection_key("has space"));
        assert!(!valid_connection_key(&"a".repeat(65)));
    }

    #[test]
    fn multipart_body_has_one_file_part_with_a_safe_name() {
        let body = multipart_body("XYZ", "my script\"x.funscript", b"{\"actions\":[]}");
        let text = String::from_utf8(body).unwrap();
        assert!(text.starts_with("--XYZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"my_script_x.funscript\"\r\n"));
        assert!(text.contains("\r\n\r\n{\"actions\":[]}\r\n--XYZ--\r\n"));
    }

    #[test]
    fn clock_offset_uses_the_faster_round_trips() {
        let mut est = ClockEstimator::default();
        assert_eq!(est.offset_ms(), None);
        // Server is 1000 ms ahead. Fast samples (rtd 40) read exactly; a slow outlier (rtd 800,
        // asymmetric) would read 400 ms off.
        for i in 0..6 {
            let sent = 10_000 + i * 100;
            let received = sent + 40;
            est.add(sent, received, sent + 20 + 1000);
        }
        est.add(20_000, 20_800, 20_000 + 790 + 1000);
        est.add(21_000, 21_900, 21_000 + 880 + 1000);
        assert_eq!(est.offset_ms(), Some(1000));
        assert_eq!(est.best_rtd_ms(), Some(40));
        assert_eq!(est.len(), 8);
    }

    #[test]
    fn play_pause_seek_and_rate_become_the_right_calls() {
        let mut s = Sync::new(0);
        s.sample(0, playing(1_000));
        assert_eq!(
            s.tick(0),
            Some(Op::Play {
                start_ms: 1_000,
                rate: 1.0
            })
        );
        assert_eq!(s.tick(100), None);
        // Natural progress is not a seek.
        s.sample(500, playing(1_500));
        assert_eq!(s.tick(500), None);
        // A seek restarts playback at the new place.
        s.sample(600, playing(30_000));
        assert_eq!(
            s.tick(600),
            Some(Op::Play {
                start_ms: 30_000,
                rate: 1.0
            })
        );
        // A rate change restarts it at the new rate.
        s.sample(
            700,
            Sample {
                video_ms: 30_100,
                rate: 1.5,
                playing: true,
            },
        );
        assert_eq!(
            s.tick(700),
            Some(Op::Play {
                start_ms: 30_100,
                rate: 1.5
            })
        );
        // Pausing stops, once.
        s.sample(
            800,
            Sample {
                video_ms: 30_300,
                rate: 1.5,
                playing: false,
            },
        );
        assert_eq!(s.tick(800), Some(Op::Stop));
        assert_eq!(s.tick(900), None);
        // Resuming plays from where the video is.
        s.sample(1_000, playing(30_300));
        assert_eq!(
            s.tick(1_000),
            Some(Op::Play {
                start_ms: 30_300,
                rate: 1.0
            })
        );
    }

    #[test]
    fn offset_shifts_the_start_and_clamps_at_zero() {
        let mut s = Sync::new(500);
        s.sample(0, playing(2_000));
        assert_eq!(
            s.tick(0),
            Some(Op::Play {
                start_ms: 2_500,
                rate: 1.0
            }),
            "a positive offset acts earlier"
        );
        let mut early = Sync::new(-500);
        early.sample(0, playing(100));
        assert_eq!(
            early.tick(0),
            Some(Op::Play {
                start_ms: 0,
                rate: 1.0
            }),
            "cannot start before the script"
        );
        let mut s = Sync::new(0);
        s.sample(0, playing(1_000));
        s.tick(0);
        s.set_offset(-200);
        assert_eq!(
            s.tick(10),
            Some(Op::Play {
                start_ms: 810,
                rate: 1.0
            }),
            "a new offset re-plays"
        );
    }

    #[test]
    fn the_device_clock_is_nudged_periodically_and_stopped_when_the_ui_freezes() {
        let mut s = Sync::new(0);
        s.sample(0, playing(0));
        s.tick(0);
        let mut t = 0;
        while t < RESYNC_EVERY_MS {
            t += 33;
            s.sample(t, playing(t as i64));
            if t < RESYNC_EVERY_MS {
                assert_eq!(s.tick(t), None);
            }
        }
        assert!(
            matches!(s.tick(t), Some(Op::SyncTime { .. })),
            "after {t} ms"
        );
        // No more samples: the watchdog stops the device.
        assert_eq!(s.tick(t + WATCHDOG_MS + 1), Some(Op::Stop));
        assert_eq!(s.tick(t + WATCHDOG_MS + 50), None);
    }

    #[test]
    fn stop_and_reset_track_the_device_state() {
        let mut s = Sync::new(0);
        assert_eq!(s.stop(), None);
        s.sample(0, playing(0));
        s.tick(0);
        assert!(s.device_playing());
        assert_eq!(s.stop(), Some(Op::Stop));
        s.sample(10, playing(10));
        s.tick(10);
        s.reset();
        assert!(!s.device_playing());
        assert_eq!(s.stop(), None);
    }

    #[test]
    fn credentials_never_print() {
        let c = Credentials {
            application_id: "APPSECRET".into(),
            connection_key: "KEYSECRET".into(),
        };
        let text = format!("{c:?}");
        assert!(
            !text.contains("APPSECRET") && !text.contains("KEYSECRET"),
            "{text}"
        );
    }
}
