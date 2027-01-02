//! Funscript files: parsing (tolerant of the variants found in the wild), multi-axis sibling
//! naming, time and position maths (offset, inversion), speed heatmaps and the order in which a
//! script is chosen for a video.
//!
//! Callers list sidecars and read script bytes off the UI thread. Parsing is synchronous.
//! Shared by the desktop funscript plugin and the daemon's `/api/item/funscript` routes.
//!
//! # Time and position conventions
//!
//! * `at` is a script time in milliseconds, `pos` a position from 0 to 100.
//! * `offset_ms` shifts the script: the position used for video time `t` is the script's
//!   position at `t + offset_ms`. A positive offset makes the device act earlier than the video, a
//!   negative one later. (The phone app and the daemon's stored `offsetMs` use the same sign.)
//! * A script is inverted when the file says so **or** the user asks for it, but not both
//!   (inverting twice is the identity); an inverted position is `100 - pos`.

pub mod normalize;
pub mod recut;
pub mod video_sig;
pub mod zip_pack;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Largest funscript file accepted (a four-hour script is well under 20 MB).
pub const MAX_FUNSCRIPT_BYTES: usize = 64 * 1024 * 1024;
/// Most actions kept from one file.
pub const MAX_ACTIONS: usize = 2_000_000;
/// Position speed (units per second) drawn as the hottest heatmap colour.
pub const HEAT_FULL_SPEED: f32 = 400.0;
/// The main (stroke) axis name; siblings use their own axis name.
pub const MAIN_AXIS: &str = "main";

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Action {
    /// Script time in milliseconds (never negative).
    pub at: u64,
    /// Position `0.0..=100.0`.
    pub pos: f32,
}

/// A named chapter span inside a funscript's metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub start_ms: u64,
    pub end_ms: u64,
    #[serde(default)]
    pub name: String,
}

/// One stitched or sliced source segment recorded under `metadata.suzaku.segments`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuzakuSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub clip_in_ms: u64,
    pub clip_out_ms: u64,
    pub source_hash: String,
    pub source_name: String,
}

/// Provenance embedded by Suzaku when stitching compilations, slicing singles, or calibrating.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuzakuProvenance {
    pub kind: String,
    #[serde(default)]
    pub segments: Vec<SuzakuSegment>,
}

/// The descriptive fields of a funscript (all optional in the files).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Intended video length in seconds, when the file states it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<Chapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suzaku: Option<SuzakuProvenance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Funscript {
    /// Sorted by time, one action per timestamp.
    pub actions: Vec<Action>,
    /// The file marks its positions as inverted.
    #[serde(default)]
    pub inverted: bool,
    /// Intended range of motion `0..=100` (informational; positions are not rescaled).
    #[serde(default = "default_range")]
    pub range: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub metadata: Metadata,
}

fn default_range() -> u8 {
    100
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunscriptError {
    TooLarge,
    NotJson(String),
    NotAnObject,
    NoActions,
    TooManyActions,
}

impl std::fmt::Display for FunscriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "This funscript file is too large to load"),
            Self::NotJson(why) => write!(f, "This file is not valid funscript JSON ({why})"),
            Self::NotAnObject => write!(
                f,
                "This file is JSON but not a funscript (expected an object with \"actions\")"
            ),
            Self::NoActions => write!(f, "This funscript has no usable actions"),
            Self::TooManyActions => write!(f, "This funscript has too many actions to load"),
        }
    }
}

impl std::error::Error for FunscriptError {}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
    .filter(|n| n.is_finite())
}

fn flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    }
}

fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_chapter_time_ms(val: &Value) -> Option<u64> {
    match val {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if !f.is_finite() || f < 0.0 {
                return None;
            }
            Some(f.round() as u64)
        }
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(num) = s.parse::<f64>()
                && num.is_finite()
                && num >= 0.0
            {
                return Some(num.round() as u64);
            }
            let parts: Vec<&str> = s.split(':').collect();
            if parts.is_empty() || parts.len() > 3 {
                return None;
            }
            let mut secs = 0.0f64;
            for part in parts {
                let v: f64 = part.trim().parse().ok()?;
                if !v.is_finite() || v < 0.0 {
                    return None;
                }
                secs = secs * 60.0 + v;
            }
            Some((secs * 1000.0).round() as u64)
        }
        _ => None,
    }
}

fn format_clock_ms(ms: u64) -> String {
    let total_s = ms / 1000;
    let rem_ms = ms % 1000;
    let h = total_s / 3600;
    let m = (total_s % 3600) / 60;
    let s = total_s % 60;
    format!("{h:02}:{m:02}:{s:02}.{rem_ms:03}")
}

fn parse_chapters(meta: Option<&serde_json::Map<String, Value>>) -> Vec<Chapter> {
    let Some(arr) = meta
        .and_then(|m| m.get("chapters"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let start_ms = obj
            .get("start_ms")
            .and_then(parse_chapter_time_ms)
            .or_else(|| obj.get("startTime").and_then(parse_chapter_time_ms))
            .or_else(|| obj.get("start").and_then(parse_chapter_time_ms));
        let end_ms = obj
            .get("end_ms")
            .and_then(parse_chapter_time_ms)
            .or_else(|| obj.get("endTime").and_then(parse_chapter_time_ms))
            .or_else(|| obj.get("end").and_then(parse_chapter_time_ms));
        let Some(start_ms) = start_ms else {
            continue;
        };
        let end_ms = end_ms.unwrap_or(start_ms).max(start_ms);
        let name = text(obj.get("name")).unwrap_or_default();
        out.push(Chapter {
            start_ms,
            end_ms,
            name,
        });
    }
    out
}

fn parse_suzaku_provenance(
    meta: Option<&serde_json::Map<String, Value>>,
) -> Option<SuzakuProvenance> {
    let raw = meta.and_then(|m| m.get("suzaku"))?;
    serde_json::from_value(raw.clone()).ok()
}

/// Parses a funscript. Tolerates a UTF-8 BOM, numbers written as strings, floating-point times
/// and positions, positions outside `0..=100` (clamped), actions in any order, duplicate times
/// (the last one wins) and a `range` or `inverted` written as a number. Entries without a usable
/// `at` or `pos` are skipped; a file with none left is an error.
pub fn parse(bytes: &[u8]) -> Result<Funscript, FunscriptError> {
    if bytes.len() > MAX_FUNSCRIPT_BYTES {
        return Err(FunscriptError::TooLarge);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let root: Value =
        serde_json::from_slice(bytes).map_err(|e| FunscriptError::NotJson(e.to_string()))?;
    let Value::Object(map) = &root else {
        return Err(FunscriptError::NotAnObject);
    };
    let raw = map
        .get("actions")
        .and_then(Value::as_array)
        .ok_or(FunscriptError::NoActions)?;
    if raw.len() > MAX_ACTIONS {
        return Err(FunscriptError::TooManyActions);
    }
    let mut actions: Vec<Action> = raw
        .iter()
        .filter_map(|entry| {
            let at = number(entry.get("at")?)?;
            let pos = number(entry.get("pos")?)?;
            // Negative times are noise from editors; a script cannot start before the video.
            Some(Action {
                at: at.max(0.0).round() as u64,
                pos: pos.clamp(0.0, 100.0) as f32,
            })
        })
        .collect();
    if actions.is_empty() {
        return Err(FunscriptError::NoActions);
    }
    // Stable sort keeps file order among equal times, so dedup below keeps the last one.
    actions.sort_by_key(|a| a.at);
    let mut deduped: Vec<Action> = Vec::with_capacity(actions.len());
    for action in actions {
        match deduped.last_mut() {
            Some(last) if last.at == action.at => *last = action,
            _ => deduped.push(action),
        }
    }
    let range = map
        .get("range")
        .and_then(number)
        .map_or(100, |r| r.clamp(0.0, 100.0).round() as u8);
    let meta = map.get("metadata").and_then(Value::as_object);
    let metadata = Metadata {
        title: text(meta.and_then(|m| m.get("title"))),
        creator: text(meta.and_then(|m| m.get("creator"))),
        description: text(meta.and_then(|m| m.get("description"))),
        duration_s: meta
            .and_then(|m| m.get("duration"))
            .and_then(number)
            .filter(|d| *d > 0.0),
        chapters: parse_chapters(meta),
        suzaku: parse_suzaku_provenance(meta),
    };
    Ok(Funscript {
        actions: deduped,
        inverted: flag(map.get("inverted")),
        range,
        version: text(map.get("version")),
        metadata,
    })
}

impl Funscript {
    pub fn duration_ms(&self) -> u64 {
        self.actions.last().map_or(0, |a| a.at)
    }

    /// Whether positions are flipped given the user's own invert toggle.
    pub fn effective_inverted(&self, user_inverted: bool) -> bool {
        self.inverted ^ user_inverted
    }

    /// Position at script time `t_ms` by linear interpolation; before the first action it holds
    /// the first position, after the last it holds the last. `None` for an empty script.
    pub fn position_at(&self, t_ms: i64) -> Option<f32> {
        let first = self.actions.first()?;
        let last = self.actions.last()?;
        if t_ms <= first.at as i64 {
            return Some(first.pos);
        }
        if t_ms >= last.at as i64 {
            return Some(last.pos);
        }
        let t = t_ms as u64;
        let next = self.actions.partition_point(|a| a.at <= t);
        let (a, b) = (self.actions[next - 1], self.actions[next]);
        let span = (b.at - a.at) as f32;
        let f = (t - a.at) as f32 / span;
        Some(a.pos + (b.pos - a.pos) * f)
    }

    /// Index of the first action strictly after script time `t_ms`.
    pub fn next_index(&self, t_ms: i64) -> usize {
        if t_ms < 0 {
            return 0;
        }
        self.actions.partition_point(|a| a.at as i64 <= t_ms)
    }

    /// The script as the device should see it: positions flipped when `invert` is set (pass
    /// [`Self::effective_inverted`]), `inverted` cleared because the flip is baked in.
    pub fn baked(&self, invert: bool) -> Funscript {
        let mut out = self.clone();
        if invert {
            for a in &mut out.actions {
                a.pos = 100.0 - a.pos;
            }
        }
        out.inverted = false;
        out
    }

    /// JSON for uploading to a device host: `{"version","inverted":false,"range","actions":[{"at","pos"}]}`
    /// with integer positions.
    pub fn to_upload_json(&self, invert: bool) -> Vec<u8> {
        let baked = self.baked(invert);
        let actions: Vec<Value> = baked
            .actions
            .iter()
            .map(|a| serde_json::json!({ "at": a.at, "pos": a.pos.round() as u32 }))
            .collect();
        let doc = serde_json::json!({
            "version": "1.0",
            "inverted": false,
            "range": baked.range,
            "actions": actions,
        });
        serde_json::to_vec(&doc).unwrap_or_default()
    }

    /// Clean standard `.funscript` JSON for writing co-located sidecars, preserving `metadata`
    /// (`title`, `creator`, `description`, `duration`, `chapters`, `suzaku`).
    pub fn to_sidecar_json(&self) -> Vec<u8> {
        let mut meta = serde_json::Map::new();
        if let Some(title) = &self.metadata.title {
            meta.insert("title".to_string(), Value::String(title.clone()));
        }
        if let Some(creator) = &self.metadata.creator {
            meta.insert("creator".to_string(), Value::String(creator.clone()));
        }
        if let Some(desc) = &self.metadata.description {
            meta.insert("description".to_string(), Value::String(desc.clone()));
        }
        if let Some(dur) = self
            .metadata
            .duration_s
            .filter(|d| d.is_finite() && *d > 0.0)
        {
            meta.insert("duration".to_string(), serde_json::json!(dur));
        }
        if !self.metadata.chapters.is_empty() {
            let chapters: Vec<Value> = self
                .metadata
                .chapters
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "name": c.name,
                        "startTime": format_clock_ms(c.start_ms),
                        "endTime": format_clock_ms(c.end_ms),
                    })
                })
                .collect();
            meta.insert("chapters".to_string(), Value::Array(chapters));
        }
        if let Some(suzaku) = &self.metadata.suzaku
            && let Ok(val) = serde_json::to_value(suzaku)
        {
            meta.insert("suzaku".to_string(), val);
        }

        let actions: Vec<Value> = self
            .actions
            .iter()
            .map(|a| serde_json::json!({ "at": a.at, "pos": a.pos.round() as u32 }))
            .collect();
        let mut doc = serde_json::Map::new();
        doc.insert(
            "version".to_string(),
            Value::String(self.version.clone().unwrap_or_else(|| "1.0".to_string())),
        );
        doc.insert("inverted".to_string(), Value::Bool(self.inverted));
        doc.insert("range".to_string(), Value::from(self.range));
        if !meta.is_empty() {
            doc.insert("metadata".to_string(), Value::Object(meta));
        }
        doc.insert("actions".to_string(), Value::Array(actions));
        serde_json::to_vec(&Value::Object(doc)).unwrap_or_default()
    }

    /// Precomputed 10 Hz quantized speed envelope (`0..=255`) for Stage 3 matching without
    /// re-parsing JSON from disk.
    pub fn speed_envelope_10hz(&self) -> Vec<u8> {
        let dur_ms = self.duration_ms();
        if dur_ms == 0 {
            return Vec::new();
        }
        let buckets = ((dur_ms / 100) as usize).clamp(1, 144_000);
        let raw = self.speed_buckets(dur_ms, buckets);
        // Light 3-tap smoothing so discrete stroke impulses correlate smoothly with 10 fps motion.
        let mut out = Vec::with_capacity(raw.len());
        for i in 0..raw.len() {
            let lo = i.saturating_sub(1);
            let hi = (i + 1).min(raw.len() - 1);
            let avg = raw[lo..=hi].iter().copied().sum::<f32>() / (hi - lo + 1) as f32;
            let norm = (avg / HEAT_FULL_SPEED).clamp(0.0, 1.0);
            out.push((norm * 255.0).round() as u8);
        }
        out
    }

    /// Action pauses (`Δat >= min_gap_ms`) as `(start_ms, end_ms)` pairs.
    pub fn pauses(&self, min_gap_ms: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        for pair in self.actions.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if b.at.saturating_sub(a.at) >= min_gap_ms {
                out.push((a.at, b.at));
            }
        }
        out
    }

    /// Boundary impulse map for Stage 3 direct alignment: start/end (`2.0`), chapters (`1.0`),
    /// and action pauses `>= 1200 ms` (`0.7`).
    pub fn boundary_impulses(&self) -> Vec<(u64, f32)> {
        let dur = self.duration_ms();
        let mut out = vec![(0, 2.0)];
        if dur > 0 {
            out.push((dur, 2.0));
        }
        for ch in &self.metadata.chapters {
            out.push((ch.start_ms, 1.0));
            if ch.end_ms > ch.start_ms {
                out.push((ch.end_ms, 1.0));
            }
        }
        for (start, end) in self.pauses(1_200) {
            out.push((start, 0.7));
            out.push((end, 0.7));
        }
        out
    }

    /// The script as the daemon's JSON contract carries it: the normalised file content.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Average speed (position units per second) in each of `buckets` equal slices of
    /// `[0, duration_ms)`, weighting each stroke by the time it overlaps the slice. A slice with
    /// no motion is `0.0`. Used for the seek-bar heatmap.
    pub fn speed_buckets(&self, duration_ms: u64, buckets: usize) -> Vec<f32> {
        if buckets == 0 || duration_ms == 0 {
            return Vec::new();
        }
        let mut moved = vec![0.0f64; buckets];
        let width = duration_ms as f64 / buckets as f64;
        for pair in self.actions.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let span = (b.at - a.at) as f64;
            if span <= 0.0 || a.at >= duration_ms {
                continue;
            }
            let distance = f64::from((b.pos - a.pos).abs());
            let end = b.at.min(duration_ms);
            let first = (a.at as f64 / width) as usize;
            let last = ((end as f64 / width).ceil() as usize).min(buckets);
            for (i, slot) in moved.iter_mut().enumerate().take(last).skip(first) {
                let lo = (i as f64 * width).max(a.at as f64);
                let hi = ((i + 1) as f64 * width).min(end as f64);
                if hi > lo {
                    *slot += distance * (hi - lo) / span;
                }
            }
        }
        moved
            .into_iter()
            .map(|d| (d / (width / 1000.0)) as f32)
            .collect()
    }
}

/// Heatmap colour for a speed: `0` is cold blue-grey, [`HEAT_FULL_SPEED`] and above is hot red.
/// Returns `(r, g, b)`.
pub fn heat_color(speed: f32) -> (u8, u8, u8) {
    const STOPS: [(f32, (f32, f32, f32)); 5] = [
        (0.0, (46.0, 56.0, 82.0)),
        (0.25, (46.0, 134.0, 193.0)),
        (0.5, (72.0, 187.0, 120.0)),
        (0.75, (236.0, 196.0, 64.0)),
        (1.0, (226.0, 64.0, 52.0)),
    ];
    let t = if speed.is_finite() {
        (speed / HEAT_FULL_SPEED).clamp(0.0, 1.0)
    } else {
        0.0
    };
    for pair in STOPS.windows(2) {
        let ((t0, c0), (t1, c1)) = (pair[0], pair[1]);
        if t <= t1 {
            let f = (t - t0) / (t1 - t0);
            let mix = |a: f32, b: f32| (a + (b - a) * f).round() as u8;
            return (mix(c0.0, c1.0), mix(c0.1, c1.1), mix(c0.2, c1.2));
        }
    }
    (226, 64, 52)
}

// ---------------------------------------------------------------------------
// Axes and matching
// ---------------------------------------------------------------------------

/// Known standard TCode / multi-axis suffix used when splitting standalone pool filenames
/// (`Title.roll` -> `("Title", "roll")`) without misclassifying version suffixes like `Title.v2`.
pub fn known_axis_suffix(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "main" | "stroke" | "l0" | "up" | "updown" => Some(MAIN_AXIS),
        "surge" | "l1" => Some("surge"),
        "sway" | "l2" => Some("sway"),
        "twist" | "r0" => Some("twist"),
        "roll" | "r1" => Some("roll"),
        "pitch" | "r2" => Some("pitch"),
        "vib" | "vibe" | "vibrate" | "v0" => Some("vib"),
        "lube" | "pump" | "v1" => Some("lube"),
        "suck" | "a0" => Some("suck"),
        "a1" => Some("a1"),
        "a2" => Some("a2"),
        _ => None,
    }
}

/// Splits a standalone `.funscript` filename stem (without `.funscript`) into `(base_stem, axis)`.
/// Unknown dot suffixes (e.g. `Title.v2` or `Movie.1080p`) stay part of `base_stem` on `"main"`.
pub fn split_script_axis_stem(stem: &str) -> (String, String) {
    if let Some((base, suffix)) = stem.rsplit_once('.')
        && !base.is_empty()
        && let Some(axis) = known_axis_suffix(suffix)
    {
        return (base.to_string(), axis.to_string());
    }
    (stem.to_string(), MAIN_AXIS.to_string())
}

/// Axis name for a TCode-style or descriptive suffix (`roll`, `R1`, `stroke`...), or `None` for
/// something that does not look like an axis name.
pub fn normalize_axis(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let name = match lower.as_str() {
        "" => return None,
        "main" | "stroke" | "l0" | "up" | "updown" => MAIN_AXIS,
        "surge" | "l1" => "surge",
        "sway" | "l2" => "sway",
        "twist" | "r0" => "twist",
        "roll" | "r1" => "roll",
        "pitch" | "r2" => "pitch",
        "vib" | "vibe" | "vibrate" | "v0" => "vib",
        "lube" | "pump" | "v1" => "lube",
        other
            if other.len() <= 12
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
        {
            return Some(other.to_string());
        }
        _ => return None,
    };
    Some(name.to_string())
}

/// A name as matching compares it: Unicode NFC, then lowercase. macOS can store a file name
/// decomposed (NFD) while the catalog keeps it composed, and both must match.
pub fn name_key(name: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(name)
        .to_lowercase()
}

/// The base names a video's scripts may use, in the order they are tried: the catalog name,
/// then the original's own file stem when it differs (an item renamed in the catalog keeps
/// its old file name and old sidecars). Empty and duplicate names are dropped.
pub fn video_stems(catalog_name: Option<&str>, file_stem: Option<&str>) -> Vec<String> {
    let mut stems: Vec<String> = Vec::new();
    for stem in [catalog_name, file_stem].into_iter().flatten() {
        if !stem.is_empty() && !stems.iter().any(|s| name_key(s) == name_key(stem)) {
            stems.push(stem.to_owned());
        }
    }
    stems
}

/// The file names (from `names`) that are funscripts of the video called `video_stem`:
/// `<stem>.funscript` is the main axis and `<stem>.<axis>.funscript` an axis sibling.
/// Matching ignores case and Unicode normalization. Returns `(axis, file name)` pairs, the
/// main axis first, then by axis.
#[cfg(test)]
pub(crate) fn match_names<'a>(
    video_stem: &str,
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<(String, String)> {
    match_candidates(&[video_stem], names.into_iter().map(|name| (name, ())))
        .into_iter()
        .map(|c| (c.axis, c.name))
        .collect()
}

/// A matched name stays paired with its caller-owned file location or library id.
#[derive(Debug)]
pub struct Candidate<L> {
    pub axis: String,
    pub name: String,
    pub location: L,
}

impl<L> Candidate<L> {
    pub fn manual(name: String, location: L) -> Self {
        Self {
            axis: MAIN_AXIS.to_owned(),
            name,
            location,
        }
    }
}

/// Tries each stem in order and takes the first one whose matches include a main script; when
/// no stem has a main, the first stem with any match. One stem supplies every axis, so axes of
/// two names never mix. Any short suffix counts as an axis, so `Title` sees
/// `Title.v2.funscript` as a `v2` sibling: trying for a main first lets the file stem
/// `Title.v2` claim it. Per axis the first file wins, except that an exact `<stem>.funscript`
/// beats an earlier `.stroke` / `.L0` alias for the main axis. `name` stays as given.
fn match_candidates<S: AsRef<str>, T: AsRef<str>, L>(
    stems: &[T],
    files: impl IntoIterator<Item = (S, L)>,
) -> Vec<Candidate<L>> {
    let mut files: Vec<(String, String, Option<L>)> = files
        .into_iter()
        .map(|(name, location)| {
            let name = name.as_ref().to_owned();
            let key = name_key(&name);
            (name, key, Some(location))
        })
        .collect();
    let matches = stems
        .iter()
        .map(|stem| stem_axes(&name_key(stem.as_ref()), &files))
        .filter(|axes| !axes.is_empty())
        .collect::<Vec<_>>();
    let index = matches
        .iter()
        .position(|axes| axes.contains_key(MAIN_AXIS))
        .unwrap_or(0);
    let Some(mut axes) = matches.into_iter().nth(index) else {
        return Vec::new();
    };
    let main = axes
        .remove(MAIN_AXIS)
        .map(|slot| (MAIN_AXIS.to_owned(), slot));
    main.into_iter()
        .chain(axes)
        .filter_map(|(axis, (_, index))| {
            let (name, _, location) = &mut files[index];
            Some(Candidate {
                axis,
                name: std::mem::take(name),
                location: location.take()?,
            })
        })
        .collect()
}

/// The matches of one normalized stem among `files` (name, key, location): axis -> (exact
/// main name, index into `files`).
fn stem_axes<L>(
    stem: &str,
    files: &[(String, String, Option<L>)],
) -> BTreeMap<String, (bool, usize)> {
    let mut axes: BTreeMap<String, (bool, usize)> = BTreeMap::new();
    if stem.is_empty() {
        return axes;
    }
    for (index, (_, key, _)) in files.iter().enumerate() {
        let Some(base) = key.strip_suffix(".funscript") else {
            continue;
        };
        let (axis, exact) = if base == stem {
            (MAIN_AXIS.to_owned(), true)
        } else if let Some(axis) = base
            .strip_prefix(stem)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(normalize_axis)
        {
            (axis, false)
        } else {
            continue;
        };
        let slot = axes.entry(axis).or_insert((exact, index));
        if exact && !slot.0 {
            *slot = (exact, index);
        }
    }
    axes
}

/// Whether a listed directory entry is a candidate file. An entry removed between listing and
/// lookup is skipped; any other lookup failure is reported.
fn listed_file(kind: std::io::Result<std::fs::FileType>) -> std::io::Result<bool> {
    match kind {
        Ok(kind) => Ok(kind.is_file() || kind.is_symlink()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Enumerate candidate files before matching, sorted so the first match per axis does not
/// depend on directory order. A missing directory has no sidecars, but an unreadable or
/// partially listed directory must not trigger library fallback. Keep symlinks visible so
/// the caller can enforce its own file access policy.
pub fn sidecar_names(dir: &std::path::Path) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    // Unix permits listing names without looking them up. Check search permission
    // once, before an original-file lookup can mistake a denial for a missing file.
    #[cfg(unix)]
    std::fs::metadata(dir.join("."))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if listed_file(entry.file_type())?
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// Build paths only for matching files of the chosen stem (see [`match_candidates`]). Each caller supplies
/// its own path policy.
pub fn sidecar_candidates<L>(
    stems: &[String],
    names: &[String],
    location: impl Fn(&str) -> L,
) -> Vec<Candidate<L>> {
    match_candidates(stems, names.iter().map(|name| (name.as_str(), ())))
        .into_iter()
        .map(|c| Candidate {
            axis: c.axis,
            location: location(&c.name),
            name: c.name,
        })
        .collect()
}

/// Folder queries return stems newest first. Keep the first item for each normalized axis
/// (an exact main name still beats a newer alias), for the chosen stem (see [`match_candidates`]).
pub fn library_candidates<'a, L>(
    stems: &[String],
    scripts: impl IntoIterator<Item = (&'a str, L)>,
) -> Vec<Candidate<L>> {
    match_candidates(
        stems,
        scripts
            .into_iter()
            .map(|(stem, id)| (format!("{stem}.funscript"), id)),
    )
}

/// Where a video's script came from, in order of precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The user picked it (a file on disk or a library item).
    Manual,
    /// A file next to the video.
    Sidecar,
    /// A funscript item in the same library folder.
    Library,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "chosen by you",
            Self::Sidecar => "next to the video",
            Self::Library => "library item",
        }
    }
}

/// Picks the winning source: manual over sidecar over library item. Each candidate set is
/// only consulted when the earlier ones are empty.
#[cfg(test)]
pub(crate) fn pick_source<T>(
    manual: Option<T>,
    sidecar: Vec<T>,
    library: Vec<T>,
) -> Option<(Source, Vec<T>)> {
    let Ok(source) =
        choose_source::<_, std::convert::Infallible>(manual, || Ok(sidecar), || Ok(library));
    source
}

fn choose_source<T, E>(
    manual: Option<T>,
    sidecars: impl FnOnce() -> Result<Vec<T>, E>,
    library: impl FnOnce() -> Result<Vec<T>, E>,
) -> Result<Option<(Source, Vec<T>)>, E> {
    if let Some(m) = manual {
        return Ok(Some((Source::Manual, vec![m])));
    }
    let sidecars = sidecars()?;
    if !sidecars.is_empty() {
        return Ok(Some((Source::Sidecar, sidecars)));
    }
    let library = library()?;
    Ok((!library.is_empty()).then_some((Source::Library, library)))
}

#[derive(Debug)]
pub struct Resolution<L> {
    pub source: Source,
    pub candidate: Candidate<L>,
    pub main: Funscript,
    /// Successfully loaded siblings, excluding the main axis.
    pub axes: BTreeMap<String, Funscript>,
}

/// Resolve one source without mixing axes or falling back on failure. A main script is
/// required for playback. Even without one, check siblings for access errors.
pub fn resolve<L, E>(
    manual: Option<Candidate<L>>,
    sidecars: impl FnOnce() -> Result<Vec<Candidate<L>>, E>,
    library: impl FnOnce() -> Result<Vec<Candidate<L>>, E>,
    mut read: impl FnMut(&Candidate<L>) -> Result<Funscript, E>,
    is_access_error: impl Fn(&E) -> bool,
) -> Result<Option<Resolution<L>>, E> {
    let Some((source, candidates)) = choose_source(manual, sidecars, library)? else {
        return Ok(None);
    };
    let mut main = None;
    let mut axes = BTreeMap::new();
    for candidate in candidates {
        match read(&candidate) {
            Ok(script) if candidate.axis == MAIN_AXIS => main = Some((candidate, script)),
            Ok(script) => {
                axes.insert(candidate.axis, script);
            }
            Err(error) if candidate.axis == MAIN_AXIS || is_access_error(&error) => {
                return Err(error);
            }
            Err(_) => {}
        }
    }
    Ok(main.map(|(candidate, main)| Resolution {
        source,
        candidate,
        main,
        axes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(json: &str) -> Funscript {
        parse(json.as_bytes()).unwrap()
    }

    #[test]
    fn parses_a_typical_file() {
        let s = script(
            r#"{"version":"1.0","inverted":false,"range":90,
                "metadata":{"title":" Demo ","creator":"me","duration":12.5},
                "actions":[{"at":0,"pos":0},{"at":500,"pos":100},{"at":1000,"pos":0}]}"#,
        );
        assert_eq!(s.actions.len(), 3);
        assert_eq!(s.range, 90);
        assert_eq!(s.metadata.title.as_deref(), Some("Demo"));
        assert_eq!(s.metadata.duration_s, Some(12.5));
        assert_eq!(s.version.as_deref(), Some("1.0"));
        assert_eq!(s.duration_ms(), 1000);
    }

    #[test]
    fn tolerates_the_common_variants() {
        // BOM, string numbers, floats, out-of-range positions, unsorted, duplicates, junk entries.
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(
            br#"{"inverted":1,"range":"80","actions":[
              {"at":"2000","pos":"50"},{"at":-5,"pos":10},{"at":1000.4,"pos":150.0},
              {"at":1000,"pos":20},{"at":3000},{"pos":4},{"at":null,"pos":1},"junk"]}"#,
        );
        let s = parse(&bytes).unwrap();
        assert!(s.inverted);
        assert_eq!(s.range, 80);
        let at: Vec<u64> = s.actions.iter().map(|a| a.at).collect();
        assert_eq!(
            at,
            [0, 1000, 2000],
            "negatives clamp to 0, duplicate times collapse"
        );
        assert_eq!(s.actions[1].pos, 20.0, "the last entry for a time wins");
        assert_eq!(s.actions[0].pos, 10.0);
    }

    #[test]
    fn bad_files_give_clear_errors() {
        assert!(matches!(
            parse(b"not json"),
            Err(FunscriptError::NotJson(_))
        ));
        assert_eq!(parse(b"[1,2]"), Err(FunscriptError::NotAnObject));
        assert_eq!(parse(br#"{"actions":[]}"#), Err(FunscriptError::NoActions));
        assert_eq!(parse(br#"{"name":"x"}"#), Err(FunscriptError::NoActions));
        assert_eq!(
            parse(br#"{"actions":[{"at":1}]}"#),
            Err(FunscriptError::NoActions)
        );
        assert!(
            FunscriptError::NoActions
                .to_string()
                .contains("no usable actions")
        );
        assert!(
            FunscriptError::NotJson("x".into())
                .to_string()
                .contains("not valid")
        );
    }

    #[test]
    fn position_interpolates_and_holds_the_ends() {
        let s = script(r#"{"actions":[{"at":1000,"pos":0},{"at":2000,"pos":100}]}"#);
        assert_eq!(s.position_at(-50), Some(0.0));
        assert_eq!(s.position_at(500), Some(0.0));
        assert_eq!(s.position_at(1500), Some(50.0));
        assert_eq!(s.position_at(2000), Some(100.0));
        assert_eq!(s.position_at(9000), Some(100.0));
        assert_eq!(s.next_index(1500), 1);
        assert_eq!(s.next_index(2000), 2);
        assert_eq!(s.next_index(-1), 0);
    }

    #[test]
    fn inversion_is_an_xor_and_bakes_into_uploads() {
        let s = script(r#"{"inverted":true,"actions":[{"at":0,"pos":10},{"at":10,"pos":90}]}"#);
        assert!(s.effective_inverted(false));
        assert!(
            !s.effective_inverted(true),
            "inverting an inverted file restores it"
        );
        let baked = s.baked(true);
        assert_eq!(baked.actions[0].pos, 90.0);
        assert!(!baked.inverted);
        let upload: Value = serde_json::from_slice(&s.to_upload_json(false)).unwrap();
        assert_eq!(upload["inverted"], false);
        assert_eq!(upload["actions"][0], serde_json::json!({"at":0,"pos":10}));
        let flipped: Value = serde_json::from_slice(&s.to_upload_json(true)).unwrap();
        assert_eq!(flipped["actions"][0]["pos"], 90);
    }

    #[test]
    fn speed_buckets_weight_strokes_by_overlap() {
        // 0 -> 100 over the first second (100 units/s), then still.
        let s =
            script(r#"{"actions":[{"at":0,"pos":0},{"at":1000,"pos":100},{"at":2000,"pos":100}]}"#);
        let b = s.speed_buckets(2000, 2);
        assert!((b[0] - 100.0).abs() < 0.01, "{b:?}");
        assert!(b[1].abs() < 0.01);
        assert!(s.speed_buckets(0, 4).is_empty());
        assert!(s.speed_buckets(1000, 0).is_empty());
        // One bucket spanning both seconds averages them.
        assert!((s.speed_buckets(2000, 1)[0] - 50.0).abs() < 0.01);
    }

    #[test]
    fn heat_colours_run_cold_to_hot_and_survive_nan() {
        assert_eq!(heat_color(0.0), (46, 56, 82));
        assert_eq!(heat_color(HEAT_FULL_SPEED * 3.0), (226, 64, 52));
        assert_eq!(heat_color(f32::NAN), (46, 56, 82));
        let mid = heat_color(HEAT_FULL_SPEED * 0.5);
        assert_eq!(mid, (72, 187, 120));
    }

    #[test]
    fn axis_names_normalise() {
        assert_eq!(normalize_axis("R1").as_deref(), Some("roll"));
        assert_eq!(normalize_axis("Stroke").as_deref(), Some("main"));
        assert_eq!(normalize_axis("twist").as_deref(), Some("twist"));
        assert_eq!(normalize_axis("custom-1").as_deref(), Some("custom-1"));
        assert_eq!(normalize_axis("has space"), None);
        assert_eq!(normalize_axis(""), None);
    }

    #[test]
    fn sibling_names_match_the_video_stem() {
        let names = [
            "Clip.FUNSCRIPT",
            "clip.roll.funscript",
            "clip.twist.funscript",
            "clip2.funscript",
            "other.funscript",
            "clip.srt",
            "clip.R2.funscript",
            "clip.two words.funscript",
        ];
        let got = match_names("clip", names);
        assert_eq!(
            got,
            vec![
                ("main".to_string(), "Clip.FUNSCRIPT".to_string()),
                ("pitch".to_string(), "clip.R2.funscript".to_string()),
                ("roll".to_string(), "clip.roll.funscript".to_string()),
                ("twist".to_string(), "clip.twist.funscript".to_string()),
            ]
        );
        assert!(match_names("missing", names).is_empty());
    }

    #[test]
    fn precedence_is_manual_then_sidecar_then_library() {
        assert_eq!(
            pick_source(Some("m"), vec!["s"], vec!["l"]),
            Some((Source::Manual, vec!["m"]))
        );
        assert_eq!(
            pick_source(None, vec!["s"], vec!["l"]),
            Some((Source::Sidecar, vec!["s"]))
        );
        assert_eq!(
            pick_source(None, vec![], vec!["l"]),
            Some((Source::Library, vec!["l"]))
        );
        assert_eq!(pick_source::<&str>(None, vec![], vec![]), None);
    }

    #[test]
    fn sidecars_and_folder_items_select_the_same_first_match_per_axis() {
        let stems = ["été", "ÉTÉ", "Été.R1", "été.roll", "ÉTÉ.R2", "été.stroke"];
        let names = stems.map(|stem| format!("{stem}.funscript"));
        let video = ["Été".to_owned()];
        let sidecars = sidecar_candidates(&video, &names, |name| {
            names.iter().position(|n| n == name).unwrap()
        });
        let library = library_candidates(&video, stems.into_iter().zip(0..));
        for candidates in [sidecars, library] {
            let got: Vec<_> = candidates
                .iter()
                .map(|c| (c.axis.as_str(), c.name.as_str(), c.location))
                .collect();
            assert_eq!(
                got,
                [
                    ("main", "été.funscript", 0),
                    ("pitch", "ÉTÉ.R2.funscript", 4),
                    ("roll", "Été.R1.funscript", 2),
                ]
            );
        }
    }

    #[test]
    fn manual_read_failure_stops_before_automatic_discovery() {
        let error = resolve(
            Some(Candidate::manual("chosen".into(), 7)),
            || panic!("unexpected sidecar search"),
            || panic!("unexpected folder search"),
            |_| Err("missing"),
            |_| false,
        )
        .unwrap_err();
        assert_eq!(error, "missing");
    }

    #[test]
    fn siblings_alone_still_require_access_and_cannot_borrow_a_library_main() {
        let siblings = || library_candidates(&["clip".to_owned()], [("clip.R1", 1)]);
        let result = resolve(
            None,
            || Ok(siblings()),
            || panic!("unexpected folder search"),
            |_| parse(br#"{"actions":[{"at":0,"pos":10}]}"#),
            |_| false,
        )
        .unwrap();
        assert!(result.is_none());
        let error = resolve(
            None,
            || Ok(siblings()),
            || panic!("unexpected folder search"),
            |_| Err(403),
            |code| *code == 403,
        )
        .unwrap_err();
        assert_eq!(error, 403);
    }

    #[test]
    fn failed_discovery_never_queries_the_next_source() {
        let error = resolve::<(), _>(
            None,
            || Err("permission denied"),
            || panic!("unexpected folder search"),
            |_| panic!("unexpected file read"),
            |_| false,
        )
        .unwrap_err();
        assert_eq!(error, "permission denied");
    }

    #[test]
    fn an_exact_main_name_beats_an_alias_in_either_order() {
        let video = ["clip".to_owned()];
        for names in [
            [
                "clip.L0.funscript",
                "clip.funscript",
                "clip.stroke.funscript",
            ],
            [
                "clip.stroke.funscript",
                "clip.L0.funscript",
                "clip.funscript",
            ],
        ] {
            let names = names.map(str::to_owned);
            let got = sidecar_candidates(&video, &names, |_| ());
            assert_eq!(got.len(), 1, "aliases all name the main axis");
            assert_eq!(got[0].name, "clip.funscript");
        }
        // Newest first in a folder: an older exact item still beats a newer alias.
        let got = library_candidates(&video, [("clip.stroke", 9), ("Clip", 4), ("clip", 3)]);
        assert_eq!((got[0].axis.as_str(), got[0].location), ("main", 4));
        // Without an exact name, the first alias wins.
        let got = library_candidates(&video, [("clip.L0", 9), ("clip.stroke", 4)]);
        assert_eq!(got[0].location, 9);
    }

    #[test]
    fn sidecar_names_are_sorted_and_skip_vanished_entries() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.funscript", "a.funscript", "C.funscript"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        std::fs::create_dir(dir.path().join("sub.funscript")).unwrap();
        assert_eq!(
            sidecar_names(dir.path()).unwrap(),
            ["C.funscript", "a.funscript", "b.funscript"]
        );
        assert!(
            sidecar_names(&dir.path().join("missing"))
                .unwrap()
                .is_empty()
        );
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!listed_file(Err(gone)).unwrap());
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            listed_file(Err(denied)).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn catalog_name_first_then_the_file_stem_and_never_mixed() {
        assert_eq!(video_stems(Some("new"), Some("old")), ["new", "old"]);
        assert_eq!(video_stems(Some("Clip"), Some("clip")), ["Clip"]);
        assert_eq!(video_stems(Some("Été"), Some("E\u{301}te\u{301}")), ["Été"]);
        assert_eq!(video_stems(None, Some("old")), ["old"]);
        assert_eq!(video_stems(Some(""), None), Vec::<String>::new());

        let stems = video_stems(Some("new"), Some("old"));
        let names = ["old.funscript", "old.roll.funscript"].map(str::to_owned);
        let got = sidecar_candidates(&stems, &names, |_| ());
        assert_eq!(
            got[0].name, "old.funscript",
            "the old file stem still matches"
        );
        let names = ["new.roll.funscript", "old.funscript"].map(str::to_owned);
        let got = sidecar_candidates(&stems, &names, |_| ());
        assert_eq!(
            got.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["old.funscript"],
            "a sibling-only catalog-name match yields to a file stem with a main, unmixed"
        );
        let names = ["new.roll.funscript", "old.pitch.funscript"].map(str::to_owned);
        let got = sidecar_candidates(&stems, &names, |_| ());
        assert_eq!(
            got.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["new.roll.funscript"],
            "with no main anywhere, the first name with any match wins, unmixed"
        );
        let got = library_candidates(&stems, [("old", 2)]);
        assert_eq!(got[0].location, 2);
    }

    #[test]
    fn a_dotted_file_stem_is_not_shadowed_by_its_catalog_prefix() {
        // `Title` reads `Title.v2.funscript` as a `v2` sibling; the file stem has the main.
        for (catalog, stem, extra) in [
            ("Title", "Title.v2", "Title.v2.roll.funscript"),
            ("Movie", "Movie.1080p", "Movie.1080p.R1.funscript"),
        ] {
            let stems = video_stems(Some(catalog), Some(stem));
            let names = [format!("{stem}.funscript"), extra.to_owned()];
            let got = sidecar_candidates(&stems, &names, |_| ());
            assert_eq!(
                got.iter()
                    .map(|c| (c.axis.as_str(), c.name.as_str()))
                    .collect::<Vec<_>>(),
                [("main", names[0].as_str()), ("roll", extra)],
                "{catalog}: the file stem's main and its axes"
            );
            let got = library_candidates(&stems, [(stem, 1)]);
            assert_eq!(
                got.iter()
                    .map(|c| (c.axis.as_str(), c.location))
                    .collect::<Vec<_>>(),
                [("main", 1)],
                "{catalog}: a folder item named after the file stem"
            );
        }
    }

    #[test]
    fn decomposed_names_match_composed_ones() {
        let nfd = "E\u{301}te\u{301}";
        assert_eq!(name_key(nfd), name_key("été"));
        let names = [format!("{nfd}.funscript"), format!("{nfd}.R1.funscript")];
        let got = sidecar_candidates(&["Été".to_owned()], &names, str::to_owned);
        assert_eq!(
            got.iter()
                .map(|c| (c.axis.as_str(), c.location.as_str()))
                .collect::<Vec<_>>(),
            [("main", names[0].as_str()), ("roll", names[1].as_str())],
            "the on-disk (decomposed) name is kept for opening the file"
        );
        let got = library_candidates(&[nfd.to_owned()], [("Été", 1)]);
        assert_eq!(got[0].location, 1);
    }

    #[test]
    fn sidecar_json_preserves_chapters_and_suzaku_provenance() {
        let raw = r#"{
            "version": "1.0",
            "inverted": false,
            "range": 95,
            "metadata": {
                "title": "Comp",
                "creator": "Artist",
                "duration": 120.5,
                "chapters": [
                    {"name": "Intro", "startTime": "00:00:02.500", "endTime": "00:00:10.000"}
                ],
                "suzaku": {
                    "kind": "stitched",
                    "segments": [
                        {
                            "start_ms": 2500,
                            "end_ms": 10000,
                            "clip_in_ms": 0,
                            "clip_out_ms": 7500,
                            "source_hash": "abcd",
                            "source_name": "Clip 1"
                        }
                    ]
                }
            },
            "actions": [{"at": 0, "pos": 50}, {"at": 2500, "pos": 10}, {"at": 5000, "pos": 90}]
        }"#;
        let parsed = parse(raw.as_bytes()).unwrap();
        assert_eq!(parsed.metadata.chapters.len(), 1);
        assert_eq!(parsed.metadata.chapters[0].start_ms, 2500);
        assert_eq!(parsed.metadata.chapters[0].end_ms, 10000);
        assert_eq!(parsed.metadata.chapters[0].name, "Intro");
        let prov = parsed.metadata.suzaku.as_ref().unwrap();
        assert_eq!(prov.kind, "stitched");
        assert_eq!(prov.segments.len(), 1);

        let serialized = parsed.to_sidecar_json();
        let reparsed = parse(&serialized).unwrap();
        assert_eq!(reparsed.metadata.chapters, parsed.metadata.chapters);
        assert_eq!(reparsed.metadata.suzaku, parsed.metadata.suzaku);
        assert!(!reparsed.speed_envelope_10hz().is_empty());
        assert_eq!(reparsed.pauses(1_200), vec![(0, 2500), (2500, 5000)]);
    }

    #[test]
    fn split_script_axis_stem_distinguishes_known_axes_from_version_dots() {
        assert_eq!(
            split_script_axis_stem("Clip.roll"),
            ("Clip".into(), "roll".into())
        );
        assert_eq!(
            split_script_axis_stem("Clip.R2"),
            ("Clip".into(), "pitch".into())
        );
        assert_eq!(
            split_script_axis_stem("Clip.v2"),
            ("Clip.v2".into(), "main".into())
        );
    }
}
