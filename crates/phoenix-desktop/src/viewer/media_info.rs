//! Stream and chapter facts about the clip in the player (codec, resolution, frame rate,
//! bitrate, audio/subtitle tracks, chapters), read with `ffprobe` off the UI thread.
//!
//! `rune::Player` exposes none of this, so the stats overlay and the seek bar's chapter ticks
//! use this module. Without `ffprobe` on `PATH` the overlay still shows what the player reports
//! (size, duration) and the seek bar simply has no chapter ticks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Longest `ffprobe` may run before it is killed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub start_ms: u64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStream {
    pub codec: String,
    pub channels: u32,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaInfo {
    pub container: String,
    pub video_codec: String,
    pub width: u32,
    pub height: u32,
    /// Average frame rate; `0.0` when unknown.
    pub fps: f32,
    /// Overall bitrate in bits per second; `0` when unknown.
    pub bitrate: u64,
    pub video_bitrate: u64,
    pub pixel_format: String,
    pub audio: Vec<AudioStream>,
    /// Embedded subtitle streams (language or codec name); the player cannot select them.
    pub embedded_subtitles: Vec<String>,
    pub chapters: Vec<Chapter>,
    pub file_size: u64,
}

/// `"30000/1001"` or `"25"` into frames per second.
fn parse_rate(raw: &str) -> f32 {
    let (num, den) = raw.split_once('/').unwrap_or((raw, "1"));
    match (num.trim().parse::<f64>(), den.trim().parse::<f64>()) {
        (Ok(n), Ok(d)) if d > 0.0 && n > 0.0 => (n / d) as f32,
        _ => 0.0,
    }
}

fn num_u64(value: &Value) -> u64 {
    match value {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Parses `ffprobe -print_format json -show_format -show_streams -show_chapters` output.
pub fn parse_probe(json: &str) -> Result<MediaInfo, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|e| format!("invalid ffprobe JSON: {e}"))?;
    let mut info = MediaInfo::default();
    if let Some(format) = root.get("format") {
        info.container = format
            .get("format_name")
            .and_then(Value::as_str)
            .map(|n| n.split(',').next().unwrap_or(n).to_string())
            .unwrap_or_default();
        info.bitrate = format.get("bit_rate").map_or(0, num_u64);
        info.file_size = format.get("size").map_or(0, num_u64);
    }
    let mut saw_video = false;
    for stream in root
        .get("streams")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        let codec = stream
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let tag = |name: &str| {
            stream
                .get("tags")
                .and_then(|t| t.get(name))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        match stream.get("codec_type").and_then(Value::as_str) {
            Some("video") if !saw_video => {
                // Cover art is flagged as an attached picture, not a video track.
                if stream
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(Value::as_u64)
                    == Some(1)
                {
                    continue;
                }
                saw_video = true;
                info.video_codec = codec;
                info.width = stream.get("width").map_or(0, num_u64) as u32;
                info.height = stream.get("height").map_or(0, num_u64) as u32;
                info.fps = stream
                    .get("avg_frame_rate")
                    .and_then(Value::as_str)
                    .map_or(0.0, parse_rate);
                if info.fps == 0.0 {
                    info.fps = stream
                        .get("r_frame_rate")
                        .and_then(Value::as_str)
                        .map_or(0.0, parse_rate);
                }
                info.video_bitrate = stream.get("bit_rate").map_or(0, num_u64);
                info.pixel_format = stream
                    .get("pix_fmt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            Some("audio") => info.audio.push(AudioStream {
                codec,
                channels: stream.get("channels").map_or(0, num_u64) as u32,
                language: tag("language"),
            }),
            Some("subtitle") => info
                .embedded_subtitles
                .push(tag("language").unwrap_or(codec)),
            _ => {}
        }
    }
    if !saw_video && info.audio.is_empty() {
        return Err("ffprobe found no audio or video streams".to_string());
    }
    for chapter in root
        .get("chapters")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        let start = chapter
            .get("start_time")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0);
        if let Some(start) = start {
            info.chapters.push(Chapter {
                start_ms: (start * 1000.0).round() as u64,
                title: chapter
                    .get("tags")
                    .and_then(|t| t.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    info.chapters.sort_by_key(|c| c.start_ms);
    Ok(info)
}

/// Runs `ffprobe` on `path` (blocking, killed after [`PROBE_TIMEOUT`]).
pub fn probe_file(path: &Path) -> Result<MediaInfo, String> {
    let mut cmd = Command::new(phoenix_media::video::resolve_ffprobe_program());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-show_chapters",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "ffprobe is not installed".to_string())?;
    let mut stdout = child.stdout.take().ok_or("ffprobe has no output")?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
        out
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > PROBE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("ffprobe took too long".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("ffprobe failed: {e}")),
        }
    }
    let out = reader.join().unwrap_or_default();
    parse_probe(&String::from_utf8_lossy(&out))
}

/// Per-path probe results: `None` while a probe runs or after it failed.
#[derive(Default)]
struct Cache {
    done: HashMap<PathBuf, Option<Arc<MediaInfo>>>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The probe result for `path`. The first call starts a background probe and returns `None`;
/// later calls return the result once it lands (and `None` for good if the probe failed).
/// `wake` repaints the UI when a probe finishes.
pub fn info_for(path: &Path, wake: Option<rune::Waker>) -> Option<Arc<MediaInfo>> {
    {
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.done.get(path) {
            return entry.clone();
        }
        // Keep the cache small: a viewing session rarely touches more than a handful of clips.
        if guard.done.len() > 64 {
            guard.done.clear();
        }
        guard.done.insert(path.to_path_buf(), None);
    }
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let result = probe_file(&path).ok().map(Arc::new);
        let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.done.get_mut(&path) {
            *slot = result;
        }
        drop(guard);
        if let Some(wake) = wake {
            wake();
        }
    });
    None
}

/// Human bitrate such as `4.2 Mb/s` or `640 kb/s`.
pub fn format_bitrate(bits: u64) -> String {
    if bits >= 1_000_000 {
        format!("{:.1} Mb/s", bits as f64 / 1_000_000.0)
    } else if bits > 0 {
        format!("{} kb/s", bits / 1000)
    } else {
        "unknown".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBE: &str = r#"{
      "streams": [
        {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"30000/1001","bit_rate":"4200000","pix_fmt":"yuv420p","disposition":{"attached_pic":0}},
        {"codec_type":"audio","codec_name":"aac","channels":2,"tags":{"language":"jpn"}},
        {"codec_type":"audio","codec_name":"ac3","channels":6},
        {"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"eng"}}
      ],
      "format": {"format_name":"mov,mp4,m4a","bit_rate":"4500000","size":"123456"},
      "chapters": [
        {"start_time":"60.500000","tags":{"title":"Second"}},
        {"start_time":"0.000000","tags":{"title":"Intro"}}
      ]
    }"#;

    #[test]
    fn probe_json_becomes_media_info() {
        let info = parse_probe(PROBE).unwrap();
        assert_eq!(info.container, "mov");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!((info.fps - 29.97).abs() < 0.01);
        assert_eq!(info.bitrate, 4_500_000);
        assert_eq!(info.audio.len(), 2);
        assert_eq!(info.audio[0].language.as_deref(), Some("jpn"));
        assert_eq!(info.embedded_subtitles, ["eng"]);
        assert_eq!(info.chapters[0].title, "Intro");
        assert_eq!(info.chapters[1].start_ms, 60_500);
    }

    #[test]
    fn cover_art_is_not_a_video_track_and_empty_is_an_error() {
        let art = r#"{"streams":[{"codec_type":"video","codec_name":"mjpeg","width":500,"height":500,"disposition":{"attached_pic":1}}],"format":{}}"#;
        assert!(parse_probe(art).is_err());
        assert!(parse_probe("{ nope").is_err());
    }

    #[test]
    fn bitrate_reads_naturally() {
        assert_eq!(format_bitrate(4_200_000), "4.2 Mb/s");
        assert_eq!(format_bitrate(640_000), "640 kb/s");
        assert_eq!(format_bitrate(0), "unknown");
    }
}
