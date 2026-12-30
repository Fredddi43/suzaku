//! Extended query predicates for the filter bar: everything the plain [`phoenix_core::Filter`]
//! cannot say (date, size, resolution, duration, ratio, notes / URL, custom colour with
//! tolerance, folder picks, exact ratings), the search-box scope, and the ranked result set of
//! an image search.
//!
//! All of it lives in one value, [`ExtraQuery`], carried by `LiveQuery::extra`. `LiveQuery` is
//! the cache key of every snapshot, so a predicate that is not in here would return stale cached
//! results. Both back ends evaluate it: the in-RAM catalog (`fast_catalog`, bitmaps and column
//! scans on the query worker) and the SQL fallback (`library::build_query`).

use std::sync::Arc;

pub use phoenix_core::now_ms;
use phoenix_core::{FolderId, TagId};

/// A closed range with optional ends (`None` = unbounded on that side).
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Span<T> {
    pub min: Option<T>,
    pub max: Option<T>,
}

impl<T: PartialOrd + Copy> Span<T> {
    /// A span with neither end set filters nothing.
    pub fn is_unbounded(&self) -> bool {
        self.min.is_none() && self.max.is_none()
    }

    /// Whether `value` lies inside the span (both ends inclusive).
    pub fn contains(&self, value: T) -> bool {
        self.min.is_none_or(|lo| value >= lo) && self.max.is_none_or(|hi| value <= hi)
    }
}

// ── Search scope ──────────────────────────────────────────────────────────────────────────

/// One field the search box can look in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeField {
    Name,
    FolderName,
    FolderDescription,
    Extension,
    Tags,
    Url,
    Notes,
    OcrText,
}

impl ScopeField {
    /// Every field, in menu order.
    pub const ALL: [ScopeField; 8] = [
        ScopeField::Name,
        ScopeField::FolderName,
        ScopeField::FolderDescription,
        ScopeField::Extension,
        ScopeField::Tags,
        ScopeField::Url,
        ScopeField::Notes,
        ScopeField::OcrText,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ScopeField::Name => "Name",
            ScopeField::FolderName => "Folder name",
            ScopeField::FolderDescription => "Folder description",
            ScopeField::Extension => "Extension",
            ScopeField::Tags => "Tags",
            ScopeField::Url => "URL",
            ScopeField::Notes => "Notes & annotation",
            ScopeField::OcrText => "Image text (OCR)",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ScopeField::Name => "name",
            ScopeField::FolderName => "folder-name",
            ScopeField::FolderDescription => "folder-description",
            ScopeField::Extension => "extension",
            ScopeField::Tags => "tags",
            ScopeField::Url => "url",
            ScopeField::Notes => "notes",
            ScopeField::OcrText => "ocr",
        }
    }
}

/// Which fields the free text of the search box is matched against. The default includes
/// metadata fields plus extracted image text (OCR).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SearchScope {
    pub name: bool,
    pub folder_name: bool,
    pub folder_description: bool,
    pub extension: bool,
    pub tags: bool,
    pub url: bool,
    pub notes: bool,
    pub ocr_text: bool,
    /// When enabled, natural-language queries in the search bar are encoded with on-device
    /// SigLIP2 and ranked by semantic cosine similarity instead of literal keyword matching.
    #[serde(default)]
    pub visual_meaning: bool,
}

impl Default for SearchScope {
    fn default() -> Self {
        Self {
            name: true,
            folder_name: false,
            folder_description: false,
            extension: false,
            tags: true,
            url: true,
            notes: true,
            ocr_text: true,
            visual_meaning: false,
        }
    }
}

impl SearchScope {
    pub fn get(&self, field: ScopeField) -> bool {
        match field {
            ScopeField::Name => self.name,
            ScopeField::FolderName => self.folder_name,
            ScopeField::FolderDescription => self.folder_description,
            ScopeField::Extension => self.extension,
            ScopeField::Tags => self.tags,
            ScopeField::Url => self.url,
            ScopeField::Notes => self.notes,
            ScopeField::OcrText => self.ocr_text,
        }
    }

    pub fn set(&mut self, field: ScopeField, on: bool) {
        match field {
            ScopeField::Name => self.name = on,
            ScopeField::FolderName => self.folder_name = on,
            ScopeField::FolderDescription => self.folder_description = on,
            ScopeField::Extension => self.extension = on,
            ScopeField::Tags => self.tags = on,
            ScopeField::Url => self.url = on,
            ScopeField::Notes => self.notes = on,
            ScopeField::OcrText => self.ocr_text = on,
        }
    }

    /// Flips one field. The last checked field cannot be turned off: a search that looks nowhere
    /// would silently match nothing.
    pub fn toggle(&mut self, field: ScopeField) {
        let on = !self.get(field);
        if !on && ScopeField::ALL.iter().filter(|f| self.get(**f)).count() <= 1 {
            return;
        }
        self.set(field, on);
    }

    /// How many fields are checked.
    pub fn count(&self) -> usize {
        ScopeField::ALL.iter().filter(|f| self.get(**f)).count()
    }

    /// Whether the scope is the pre-scope behaviour (the default).
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The FTS5 columns this scope can use (`name`, `annotation`, `url`, `tags_text`).
    pub fn fts_columns(&self) -> Vec<&'static str> {
        let mut cols = Vec::with_capacity(4);
        if self.name {
            cols.push("name");
        }
        if self.notes {
            cols.push("annotation");
        }
        if self.url {
            cols.push("url");
        }
        if self.tags {
            cols.push("tags_text");
        }
        cols
    }

    /// Whether any `items_fts` metadata column (`name`, `annotation`, `url`, `tags_text`) is checked.
    pub fn uses_items_fts(&self) -> bool {
        self.name || self.notes || self.url || self.tags
    }

    /// Whether any FTS-indexed field (including sidecar `item_ocr_fts`) is checked (otherwise only
    /// folders / extensions can match).
    pub fn uses_fts(&self) -> bool {
        self.uses_items_fts() || self.ocr_text
    }

    /// The FTS5 `MATCH` expression for `text` restricted to this scope's columns. With all four
    /// columns checked it is the plain phrase (every column), exactly as before scopes.
    pub fn fts_expr(&self, text: &str) -> String {
        let phrase = phoenix_db::search::fts_phrase(text);
        let cols = self.fts_columns();
        if cols.len() == 4 || cols.is_empty() {
            phrase
        } else {
            format!("{{{}}} : {phrase}", cols.join(" "))
        }
    }

    /// Short label for the dropdown trigger tooltip (`Visual meaning`, `All fields`, `Name, Tags`, …).
    pub fn summary(&self) -> String {
        if self.visual_meaning {
            return "Visual meaning".to_string();
        }
        if self.count() == ScopeField::ALL.len() {
            return "All fields".to_string();
        }
        ScopeField::ALL
            .iter()
            .filter(|f| self.get(**f))
            .map(|f| f.label())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

// ── Time, size and number helpers ──────────────────────────────────────────────────────────

const DAY_MS: i64 = 86_400_000;

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The `(year, month, day)` of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Milliseconds the local time zone is ahead of UTC at the instant `utc_ms` (negative west of
/// Greenwich, `0` when the zone is unknown). Every date filter works in local days: "Today" in
/// Tokyo is 00:00–24:00 JST, not 09:00–09:00.
pub fn local_offset_ms(utc_ms: i64) -> i64 {
    use chrono::{Local, Offset, TimeZone};
    Local
        .timestamp_millis_opt(utc_ms)
        .single()
        .map_or(0, |t| i64::from(t.offset().fix().local_minus_utc()) * 1_000)
}

/// The local civil day (days since 1970-01-01) containing the instant `ms`.
fn civil_day_of(ms: i64, offset: &dyn Fn(i64) -> i64) -> i64 {
    (ms + offset(ms)).div_euclid(DAY_MS)
}

/// The instant a local civil day starts. Days are not always 24 hours long (daylight saving),
/// so the offset is looked up at the day's own start, not at some other day.
fn civil_day_start(day: i64, offset: &dyn Fn(i64) -> i64) -> i64 {
    let naive = day * DAY_MS;
    let guess = naive - offset(naive);
    naive - offset(guess)
}

/// `YYYY-MM-DD` (also `YYYY/MM/DD` and `YYYY.MM.DD`) to the start of that day in the zone
/// (`offset(utc_ms)` = milliseconds east of UTC; pass [`local_offset_ms`] for the local zone).
pub fn parse_date_ms_in(input: &str, offset: &dyn Fn(i64) -> i64) -> Option<i64> {
    let cleaned = input.trim().replace(['/', '.'], "-");
    let mut parts = cleaned.split('-');
    let y: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let d: i64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        return None;
    }
    let (ry, rm, rd) = civil_from_days(days_from_civil(y, m, d));
    // Reject 2024-02-31 style dates (they roll over to the next month).
    (ry == y && rm == m && rd == d).then(|| civil_day_start(days_from_civil(y, m, d), offset))
}

/// `YYYY-MM-DD` of the local day a millisecond timestamp falls on.
pub fn format_date_ms(ms: i64) -> String {
    format_date_ms_in(ms, &local_offset_ms)
}

/// [`format_date_ms`] with an explicit zone.
pub fn format_date_ms_in(ms: i64, offset: &dyn Fn(i64) -> i64) -> String {
    let (y, m, d) = civil_from_days(civil_day_of(ms, offset));
    format!("{y:04}-{m:02}-{d:02}")
}

/// The local civil day number of "now" (changes at local midnight).
pub fn today_key(now_ms: i64) -> i64 {
    civil_day_of(now_ms, &local_offset_ms)
}

/// The preset time windows of the date filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TimePreset {
    Today,
    Yesterday,
    Last7Days,
    Last30Days,
    Last90Days,
    LastYear,
    Custom,
}

impl TimePreset {
    /// The presets shown as one-click rows, in order.
    pub const LISTED: [TimePreset; 6] = [
        TimePreset::Today,
        TimePreset::Yesterday,
        TimePreset::Last7Days,
        TimePreset::Last30Days,
        TimePreset::Last90Days,
        TimePreset::LastYear,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TimePreset::Today => "Today",
            TimePreset::Yesterday => "Yesterday",
            TimePreset::Last7Days => "Last 7 days",
            TimePreset::Last30Days => "Last 30 days",
            TimePreset::Last90Days => "Last 90 days",
            TimePreset::LastYear => "Last 12 months",
            TimePreset::Custom => "Custom range",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            TimePreset::Today => "today",
            TimePreset::Yesterday => "yesterday",
            TimePreset::Last7Days => "7d",
            TimePreset::Last30Days => "30d",
            TimePreset::Last90Days => "90d",
            TimePreset::LastYear => "12m",
            TimePreset::Custom => "custom",
        }
    }

    /// Whether the window moves with the clock (every preset but `Custom`).
    pub fn is_relative(self) -> bool {
        self != TimePreset::Custom
    }

    /// The `[from, to)` window of this preset at `now_ms`, in whole local days. `Custom` has none.
    pub fn window(self, now_ms: i64) -> Option<(i64, i64)> {
        self.window_in(now_ms, &local_offset_ms)
    }

    /// [`Self::window`] with an explicit zone (`offset(utc_ms)` = milliseconds east of UTC).
    pub fn window_in(self, now_ms: i64, offset: &dyn Fn(i64) -> i64) -> Option<(i64, i64)> {
        let today = civil_day_of(now_ms, offset);
        let start = |day: i64| civil_day_start(day, offset);
        let end = start(today + 1);
        match self {
            TimePreset::Today => Some((start(today), end)),
            TimePreset::Yesterday => Some((start(today - 1), start(today))),
            TimePreset::Last7Days => Some((start(today - 6), end)),
            TimePreset::Last30Days => Some((start(today - 29), end)),
            TimePreset::Last90Days => Some((start(today - 89), end)),
            TimePreset::LastYear => Some((start(today - 364), end)),
            TimePreset::Custom => None,
        }
    }
}

/// A date filter: a `[from_ms, to_ms)` window plus how it was chosen (for its label).
///
/// A preset (`Today`, `Last 7 days`, …) is *relative*: the stored window is only the moment it
/// was picked. [`Self::resolved`] re-derives it from the clock, and the live query does that on
/// every run, so a chip left up past midnight or a saved Smart Folder always means the current
/// window. A `Custom` range is absolute and never moves.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TimeFilter {
    pub preset: TimePreset,
    pub from_ms: Option<i64>,
    /// Exclusive upper bound.
    pub to_ms: Option<i64>,
}

impl TimeFilter {
    pub fn preset(preset: TimePreset, now_ms: i64) -> Option<Self> {
        let (from, to) = preset.window(now_ms)?;
        Some(Self {
            preset,
            from_ms: Some(from),
            to_ms: Some(to),
        })
    }

    /// This filter with a relative preset's window recomputed for `now_ms`; custom ranges are
    /// returned unchanged.
    pub fn resolved(&self, now_ms: i64) -> Self {
        self.resolved_in(now_ms, &local_offset_ms)
    }

    /// [`Self::resolved`] with an explicit zone.
    pub fn resolved_in(&self, now_ms: i64, offset: &dyn Fn(i64) -> i64) -> Self {
        match self.preset.window_in(now_ms, offset) {
            Some((from, to)) => Self {
                preset: self.preset,
                from_ms: Some(from),
                to_ms: Some(to),
            },
            None => *self,
        }
    }

    /// A custom range from two optional `YYYY-MM-DD` entries; the end date is inclusive.
    pub fn custom(from: &str, to: &str) -> Option<Self> {
        Self::custom_in(from, to, &local_offset_ms)
    }

    /// [`Self::custom`] with an explicit zone.
    pub fn custom_in(from: &str, to: &str, offset: &dyn Fn(i64) -> i64) -> Option<Self> {
        let day_after = |ms: i64| civil_day_start(civil_day_of(ms, offset) + 1, offset);
        let from_ms = (!from.trim().is_empty())
            .then(|| parse_date_ms_in(from, offset))
            .map(|v| v.ok_or(()));
        let to_ms = (!to.trim().is_empty())
            .then(|| parse_date_ms_in(to, offset).map(day_after))
            .map(|v| v.ok_or(()));
        let from_ms = match from_ms {
            Some(Ok(v)) => Some(v),
            Some(Err(())) => return None,
            None => None,
        };
        let to_ms = match to_ms {
            Some(Ok(v)) => Some(v),
            Some(Err(())) => return None,
            None => None,
        };
        if from_ms.is_none() && to_ms.is_none() {
            return None;
        }
        if let (Some(a), Some(b)) = (from_ms, to_ms)
            && b <= a
        {
            return None;
        }
        Some(Self {
            preset: TimePreset::Custom,
            from_ms,
            to_ms,
        })
    }

    pub fn matches(&self, ms: i64) -> bool {
        self.from_ms.is_none_or(|lo| ms >= lo) && self.to_ms.is_none_or(|hi| ms < hi)
    }

    /// Chip caption: the preset name, or the custom dates.
    pub fn label(&self) -> String {
        self.label_in(&local_offset_ms)
    }

    /// [`Self::label`] with an explicit zone.
    pub fn label_in(&self, offset: &dyn Fn(i64) -> i64) -> String {
        if self.preset != TimePreset::Custom {
            return self.preset.label().to_string();
        }
        let date = |ms: i64| format_date_ms_in(ms, offset);
        match (self.from_ms, self.to_ms) {
            (Some(a), Some(b)) => format!("{} – {}", date(a), date(b - 1)),
            (Some(a), None) => format!("From {}", date(a)),
            (None, Some(b)) => format!("Until {}", date(b - 1)),
            (None, None) => "Any time".to_string(),
        }
    }
}

/// Parses `5`, `5.5mb`, `300 KB`, `1gb` (decimal units, as the file system reports them) into
/// bytes. A bare number is megabytes. `None` for empty or unparsable input.
pub fn parse_size_bytes(input: &str) -> Option<u64> {
    let s = input.trim().to_ascii_lowercase().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let value: f64 = num.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let mult = match unit {
        "" | "m" | "mb" => 1_000_000.0,
        "b" => 1.0,
        "k" | "kb" => 1_000.0,
        "g" | "gb" => 1_000_000_000.0,
        _ => return None,
    };
    Some((value * mult).round() as u64)
}

/// `1.2 MB` style size for chips.
pub fn format_size_short(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} KB", b / 1e3)
    } else {
        format!("{bytes} B")
    }
}

/// Parses a positive whole number (pixels).
pub fn parse_pixels(input: &str) -> Option<u32> {
    input.trim().parse::<u32>().ok()
}

/// Parses seconds (`90`, `1.5`) or `m:ss` / `h:mm:ss` into milliseconds.
pub fn parse_duration_ms(input: &str) -> Option<u64> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains(':') {
        let mut total = 0f64;
        for part in s.split(':') {
            let v: f64 = part.trim().parse().ok()?;
            if v < 0.0 {
                return None;
            }
            total = total * 60.0 + v;
        }
        return Some((total * 1000.0).round() as u64);
    }
    let v: f64 = s.parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| (v * 1000.0).round() as u64)
}

/// `1:30` / `1:02:03` for a millisecond duration.
pub fn format_duration_short(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ── Shape ──────────────────────────────────────────────────────────────────────────────────

/// Aspect ratios (`width / height`) beyond the portrait / landscape / square presets.
pub const PANORAMA_MIN_RATIO: f32 = 2.0;

/// A width-to-height ratio window: the panorama preset or a custom ratio. Square-ish and the
/// orientation presets keep using `OrientationFilter`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RatioFilter {
    pub min: Option<f32>,
    pub max: Option<f32>,
}

impl RatioFilter {
    pub fn panorama() -> Self {
        Self {
            min: Some(PANORAMA_MIN_RATIO),
            max: None,
        }
    }

    /// Whether an item of `w × h` pixels is inside the window (zero-sized items never are).
    pub fn matches(&self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        let r = w as f32 / h as f32;
        self.min.is_none_or(|lo| r >= lo) && self.max.is_none_or(|hi| r <= hi)
    }

    pub fn is_panorama(&self) -> bool {
        *self == Self::panorama()
    }

    pub fn label(&self) -> String {
        if self.is_panorama() {
            return "Panorama".to_string();
        }
        match (self.min, self.max) {
            (Some(a), Some(b)) => format!("Ratio {a:.2}–{b:.2}"),
            (Some(a), None) => format!("Ratio ≥ {a:.2}"),
            (None, Some(b)) => format!("Ratio ≤ {b:.2}"),
            (None, None) => "Any ratio".to_string(),
        }
    }
}

/// Parses a ratio like `16:9`, `16/9` or `1.78` into `width / height`.
pub fn parse_ratio(input: &str) -> Option<f32> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    let sep = s.find([':', '/', 'x', 'X']);
    let v = match sep {
        Some(i) => {
            let a: f32 = s[..i].trim().parse().ok()?;
            let b: f32 = s[i + 1..].trim().parse().ok()?;
            if b <= 0.0 {
                return None;
            }
            a / b
        }
        None => s.parse().ok()?,
    };
    (v.is_finite() && v > 0.0).then_some(v)
}

// ── Colour ─────────────────────────────────────────────────────────────────────────────────

/// A custom colour (picked or typed as hex) matched against item palettes with a tolerance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CustomColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// How far from the colour a palette swatch may sit: `0` is the colour's own bin only,
    /// `100` is a very loose match.
    pub tolerance: u8,
}

impl CustomColor {
    pub fn hex(&self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    /// The OKLab palette bins (`0..128`) whose centre lies within the tolerance radius of this
    /// colour. Always contains the colour's own bin.
    pub fn bins(&self) -> Vec<u8> {
        phoenix_core::oklab_bins_within_tolerance(self.r, self.g, self.b, self.tolerance)
    }
}

/// Parses `#RRGGBB`, `RRGGBB`, `#RGB`, or `RGB`.
pub fn parse_hex_color(input: &str) -> Option<(u8, u8, u8)> {
    crate::theme::parse_hex_rgb_shorthand(input)
}

// ── Image search ───────────────────────────────────────────────────────────────────────────

/// The ranked ids an image search found: the grid shows exactly these, best match first.
#[derive(Debug, Clone)]
pub struct SimilarSet {
    /// Best match first.
    pub ids: Arc<Vec<u32>>,
    /// Identifies the search (two sets with the same token are the same results).
    pub token: u64,
    /// What was searched (file name, `Pasted image`, `Item name`) for the chip.
    pub label: String,
}

impl PartialEq for SimilarSet {
    fn eq(&self, other: &Self) -> bool {
        self.token == other.token
    }
}

// ── EXIF camera filter ────────────────────────────────────────────────────────────────────

/// Standard EXIF camera and GPS metadata filter predicates (camera make/model, lens, ISO,
/// aperture, focal length in mm, shutter speed in seconds, GPS presence, and WGS-84 bounding box).
/// Evaluated lazily off the UI thread only when any field is set, so normal catalog queries incur
/// zero disk I/O.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ExifFilter {
    pub camera_text: String,
    pub lens_text: String,
    pub iso: Span<u32>,
    pub aperture: Span<f64>,
    pub focal_length_mm: Span<f64>,
    pub exposure_secs: Span<f64>,
    /// `Some(true)` = only geotagged items (`has:gps`), `Some(false)` = only items without GPS
    /// (`-has:gps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_gps: Option<bool>,
    /// Optional WGS-84 geographic bounding box (`bbox:minLat,minLon,maxLat,maxLon`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gps_bbox: Option<phoenix_core::GeoBbox>,
}

/// Merged EXIF/GPS filter resolved from `ExtraQuery::exif` plus any `has:gps` / `-has:gps` /
/// `bbox:` operators in the search box.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectiveExif {
    None,
    Contradictory,
    Active(Box<ExifFilter>),
}

impl EffectiveExif {
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Combines `base` (`ExtraQuery::exif`) with any GPS operators parsed from `dsl`.
pub fn effective_exif_from_parts(
    base: &ExifFilter,
    dsl: Option<&phoenix_core::ParsedQuery>,
) -> EffectiveExif {
    let dsl_gps = dsl.and_then(|d| d.has_gps);
    let dsl_bbox = dsl.and_then(|d| d.gps_bbox);
    if base.is_empty() && dsl_gps.is_none() && dsl_bbox.is_none() {
        return EffectiveExif::None;
    }
    let mut merged = base.clone();
    if let Some(gps) = dsl_gps {
        match merged.has_gps {
            Some(prev) if prev != gps => return EffectiveExif::Contradictory,
            _ => merged.has_gps = Some(gps),
        }
    }
    if let Some(bbox) = dsl_bbox {
        match merged.gps_bbox {
            Some(prev) => match prev.intersect(bbox) {
                Some(inter) => merged.gps_bbox = Some(inter),
                None => return EffectiveExif::Contradictory,
            },
            None => merged.gps_bbox = Some(bbox),
        }
    }
    if merged.has_gps == Some(false) && merged.gps_bbox.is_some() {
        return EffectiveExif::Contradictory;
    }
    EffectiveExif::Active(Box::new(merged))
}

/// Combines `extra.exif` with any GPS operators parsed from `search`.
pub fn effective_exif_filter(extra: &ExtraQuery, search: &str) -> EffectiveExif {
    let dsl = crate::fast_catalog::parse_search(search);
    effective_exif_from_parts(&extra.exif, dsl.as_ref())
}

impl ExifFilter {
    pub fn is_empty(&self) -> bool {
        self.camera_text.trim().is_empty()
            && self.lens_text.trim().is_empty()
            && self.iso.is_unbounded()
            && self.aperture.is_unbounded()
            && self.focal_length_mm.is_unbounded()
            && self.exposure_secs.is_unbounded()
            && self.has_gps.is_none()
            && self.gps_bbox.is_none()
    }

    /// True when the ONLY active predicate is `-has:gps` (`has_gps == Some(false)`), which matches
    /// every item lacking GPS coordinates (including non-EXIF items without an `item_exif` row).
    pub fn is_negated_gps_only(&self) -> bool {
        self.has_gps == Some(false)
            && self.gps_bbox.is_none()
            && self.camera_text.trim().is_empty()
            && self.lens_text.trim().is_empty()
            && self.iso.is_unbounded()
            && self.aperture.is_unbounded()
            && self.focal_length_mm.is_unbounded()
            && self.exposure_secs.is_unbounded()
    }

    /// Returns `true` when `exif` satisfies every active predicate of this filter.
    pub fn matches(&self, exif: &phoenix_media::exif_meta::CameraExif) -> bool {
        let cam_q = self.camera_text.trim();
        if !cam_q.is_empty() {
            let needle = cam_q.to_ascii_lowercase();
            let hay = exif.camera_label().unwrap_or_default().to_ascii_lowercase();
            let make_ok = exif
                .make
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains(&needle));
            let model_ok = exif
                .model
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains(&needle));
            if !hay.contains(&needle) && !make_ok && !model_ok {
                return false;
            }
        }
        let lens_q = self.lens_text.trim();
        if !lens_q.is_empty() {
            let needle = lens_q.to_ascii_lowercase();
            let ok = exif
                .lens_model
                .as_deref()
                .is_some_and(|l| l.to_ascii_lowercase().contains(&needle));
            if !ok {
                return false;
            }
        }
        if !self.iso.is_unbounded() && !exif.iso.is_some_and(|v| self.iso.contains(v)) {
            return false;
        }
        if !self.aperture.is_unbounded()
            && !exif
                .aperture
                .is_some_and(|v| float_span_contains(self.aperture, v, 0.05))
        {
            return false;
        }
        if !self.focal_length_mm.is_unbounded()
            && !exif
                .focal_length_mm
                .is_some_and(|v| float_span_contains(self.focal_length_mm, v, 0.25))
        {
            return false;
        }
        if !self.exposure_secs.is_unbounded()
            && !exif
                .exposure_secs
                .is_some_and(|v| float_span_contains(self.exposure_secs, v, 1e-6))
        {
            return false;
        }
        if let Some(want_gps) = self.has_gps {
            let has = exif.gps_coords().is_some();
            if has != want_gps {
                return false;
            }
        }
        if let Some(bbox) = self.gps_bbox
            && !exif
                .gps_coords()
                .is_some_and(|(lat, lon)| bbox.contains(lat, lon))
        {
            return false;
        }
        true
    }
}

fn float_span_contains(span: Span<f64>, value: f64, eps: f64) -> bool {
    if !value.is_finite() {
        return false;
    }
    span.min.is_none_or(|lo| value + eps >= lo) && span.max.is_none_or(|hi| value - eps <= hi)
}

/// Parses an optional positive integer ISO bound (e.g. `"800"`).
pub fn parse_exif_iso(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = trimmed.parse::<u32>().ok()?;
    (val > 0).then_some(val)
}

/// Parses an optional aperture f-number bound (e.g. `"2.8"` or `"f/2.8"`).
pub fn parse_exif_aperture(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("f/")
        .or_else(|| trimmed.strip_prefix("F/"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let val = stripped.parse::<f64>().ok()?;
    (val.is_finite() && val > 0.0 && val <= 1_000.0).then_some(val)
}

/// Parses an optional focal-length bound in mm (e.g. `"50"` or `"50 mm"`).
pub fn parse_exif_focal_mm(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_suffix("mm")
        .or_else(|| trimmed.strip_suffix("MM"))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    let val = stripped.parse::<f64>().ok()?;
    (val.is_finite() && val > 0.0 && val <= 100_000.0).then_some(val)
}

/// Parses a shutter-speed bound in seconds, accepting fractions (`"1/250"`, `"1/250 s"`) and
/// decimals (`"0.5"`, `"2s"`).
pub fn parse_exif_shutter_secs(raw: &str) -> Option<f64> {
    let mut s = raw.trim();
    for suffix in ["secs", "sec", "s", "S"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest.trim();
            break;
        }
    }
    if s.is_empty() {
        return None;
    }
    let val = if let Some((num_s, den_s)) = s.split_once('/') {
        let num = num_s.trim().parse::<f64>().ok()?;
        let den = den_s.trim().parse::<f64>().ok()?;
        if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
            return None;
        }
        num / den
    } else {
        s.parse::<f64>().ok()?
    };
    (val.is_finite() && val > 0.0 && val <= 86_400.0).then_some(val)
}

// These texts are parsed back when a filter or Smart Folder is saved, so none of them may round.
pub fn format_exif_aperture_input(v: f64) -> String {
    format!("{v}")
}

pub fn format_exif_focal_input(v: f64) -> String {
    format!("{v}")
}

/// A shutter bound as `1/250` when that is exactly the value, else in decimal seconds.
pub fn format_exif_shutter_input(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return String::new();
    }
    let denominator = (1.0 / secs).round();
    if denominator >= 2.0 && (secs * denominator - 1.0).abs() < 1e-9 {
        return format!("1/{denominator}");
    }
    format!("{secs}")
}

/// Shared text-input state for editing an [`ExifFilter`] in both the main filter bar popover
/// and the Smart Folder Editor.
#[derive(Clone, Default)]
pub struct ExifFilterEdits {
    pub camera: rune::TextEdit,
    pub lens: rune::TextEdit,
    pub iso_min: rune::TextEdit,
    pub iso_max: rune::TextEdit,
    pub aperture_min: rune::TextEdit,
    pub aperture_max: rune::TextEdit,
    pub focal_min: rune::TextEdit,
    pub focal_max: rune::TextEdit,
    pub shutter_min: rune::TextEdit,
    pub shutter_max: rune::TextEdit,
    pub has_gps: Option<bool>,
    pub gps_bbox: Option<phoenix_core::GeoBbox>,
}

impl ExifFilterEdits {
    pub fn from_filter(filter: &ExifFilter) -> Self {
        let opt_str = |s: Option<String>| s.map(rune::TextEdit::new).unwrap_or_default();
        Self {
            camera: rune::TextEdit::new(&filter.camera_text),
            lens: rune::TextEdit::new(&filter.lens_text),
            iso_min: opt_str(filter.iso.min.map(|v| v.to_string())),
            iso_max: opt_str(filter.iso.max.map(|v| v.to_string())),
            aperture_min: opt_str(filter.aperture.min.map(format_exif_aperture_input)),
            aperture_max: opt_str(filter.aperture.max.map(format_exif_aperture_input)),
            focal_min: opt_str(filter.focal_length_mm.min.map(format_exif_focal_input)),
            focal_max: opt_str(filter.focal_length_mm.max.map(format_exif_focal_input)),
            shutter_min: opt_str(filter.exposure_secs.min.map(format_exif_shutter_input)),
            shutter_max: opt_str(filter.exposure_secs.max.map(format_exif_shutter_input)),
            has_gps: filter.has_gps,
            gps_bbox: filter.gps_bbox,
        }
    }

    pub fn to_filter(&self) -> ExifFilter {
        let mut iso_min = parse_exif_iso(&self.iso_min.text);
        let mut iso_max = parse_exif_iso(&self.iso_max.text);
        if let (Some(a), Some(b)) = (iso_min, iso_max)
            && a > b
        {
            std::mem::swap(&mut iso_min, &mut iso_max);
        }
        let mut ap_min = parse_exif_aperture(&self.aperture_min.text);
        let mut ap_max = parse_exif_aperture(&self.aperture_max.text);
        if let (Some(a), Some(b)) = (ap_min, ap_max)
            && a > b
        {
            std::mem::swap(&mut ap_min, &mut ap_max);
        }
        let mut fl_min = parse_exif_focal_mm(&self.focal_min.text);
        let mut fl_max = parse_exif_focal_mm(&self.focal_max.text);
        if let (Some(a), Some(b)) = (fl_min, fl_max)
            && a > b
        {
            std::mem::swap(&mut fl_min, &mut fl_max);
        }
        let mut sh_min = parse_exif_shutter_secs(&self.shutter_min.text);
        let mut sh_max = parse_exif_shutter_secs(&self.shutter_max.text);
        if let (Some(a), Some(b)) = (sh_min, sh_max)
            && a > b
        {
            std::mem::swap(&mut sh_min, &mut sh_max);
        }
        ExifFilter {
            camera_text: self.camera.text.trim().to_string(),
            lens_text: self.lens.text.trim().to_string(),
            iso: Span {
                min: iso_min,
                max: iso_max,
            },
            aperture: Span {
                min: ap_min,
                max: ap_max,
            },
            focal_length_mm: Span {
                min: fl_min,
                max: fl_max,
            },
            exposure_secs: Span {
                min: sh_min,
                max: sh_max,
            },
            has_gps: self.has_gps,
            gps_bbox: self.gps_bbox,
        }
    }
}

// ── The query extension ────────────────────────────────────────────────────────────────────

/// Resolved EXIF/GPS hit set produced by `LiveLibrary` against SQLite / disk.
#[derive(Debug, Clone)]
pub enum ExifHits {
    /// Positive EXIF/GPS filter: keep only items in this set.
    Include(Arc<Vec<u32>>),
    /// Pure `-has:gps` filter: exclude these geotagged items (preserving non-EXIF items such as
    /// videos and items with no GPS coordinates).
    Exclude(Arc<Vec<u32>>),
}

/// Item ids matched by the URL / note keyword and EXIF filters, resolved against SQLite / disk
/// by the library before the in-RAM catalog runs (the catalog does not hold URL, note, or EXIF
/// fields). Never set by the UI; always equal in comparisons, because the hits are a pure
/// function of the predicate and the library state, and every write drops the snapshot caches.
#[derive(Debug, Clone, Default)]
pub struct FtsHits {
    pub url: Option<Arc<Vec<u32>>>,
    pub note: Option<Arc<Vec<u32>>>,
    pub exif: Option<ExifHits>,
}

impl PartialEq for FtsHits {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Every predicate beyond [`phoenix_core::Filter`]. `Default` filters nothing. Serialises for
/// Smart Folders (the image-search results and resolved hits are session state and are skipped).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ExtraQuery {
    pub scope: SearchScope,
    /// Date added (`created_at_ms`).
    pub added: Option<TimeFilter>,
    /// Date modified (`modified_at_ms`).
    pub modified: Option<TimeFilter>,
    pub size_bytes: Span<u64>,
    pub width: Span<u32>,
    pub height: Span<u32>,
    pub duration_ms: Span<u64>,
    pub ratio: Option<RatioFilter>,
    /// Bit `n` set = items rated exactly `n` stars (bit 0 = unrated). `0` = no restriction.
    pub rating_set: u8,
    pub custom_color: Option<CustomColor>,
    /// Items filed in any of these folders (and their subfolders).
    pub folders: Vec<FolderId>,
    /// Session-locked Eagle folders (and their descendants) whose items are hidden until unlocked.
    #[serde(skip)]
    pub excluded_folders: Vec<FolderId>,
    /// Items carrying at least one confirmed tag in the selected Tag Group.
    /// `Some(vec![])` intentionally matches zero items (an empty group).
    #[serde(skip)]
    pub tag_group_tags: Option<Vec<TagId>>,
    /// `Some(true)` = has a URL, `Some(false)` = has none.
    pub has_url: Option<bool>,
    pub url_text: String,
    pub has_note: Option<bool>,
    pub note_text: String,
    #[serde(default, skip_serializing_if = "ExifFilter::is_empty")]
    pub exif: ExifFilter,
    #[serde(skip)]
    pub similar: Option<SimilarSet>,
    /// Ranked natural-language visual search hits from on-device SigLIP2 (`Visual meaning`).
    #[serde(skip)]
    pub semantic: Option<SimilarSet>,
    /// Resolved URL / note keyword hits (library internal, see [`FtsHits`]).
    #[serde(skip)]
    pub hits: FtsHits,
}

impl ExtraQuery {
    /// Whether any predicate beyond the search scope is set.
    pub fn has_predicates(&self) -> bool {
        self.added.is_some()
            || self.modified.is_some()
            || !self.size_bytes.is_unbounded()
            || !self.width.is_unbounded()
            || !self.height.is_unbounded()
            || !self.duration_ms.is_unbounded()
            || self.ratio.is_some()
            || self.rating_set != 0
            || self.custom_color.is_some()
            || !self.folders.is_empty()
            || !self.excluded_folders.is_empty()
            || self.tag_group_tags.is_some()
            || self.has_url.is_some()
            || !self.url_text.is_empty()
            || self.has_note.is_some()
            || !self.note_text.is_empty()
            || !self.exif.is_empty()
            || self.similar.is_some()
            || self.semantic.is_some()
    }

    /// Whether this query needs a column scan or an FTS lookup, which must never run on the UI
    /// thread (the instant sync path only serves pure bitmap algebra).
    pub fn needs_worker(&self) -> bool {
        self.added.is_some()
            || self.modified.is_some()
            || !self.size_bytes.is_unbounded()
            || !self.width.is_unbounded()
            || !self.height.is_unbounded()
            || !self.duration_ms.is_unbounded()
            || self.ratio.is_some()
            || !self.url_text.is_empty()
            || !self.note_text.is_empty()
            || !self.exif.is_empty()
            || !self.scope.is_default()
    }

    /// This query with every relative date preset re-resolved for `now_ms` (see [`TimeFilter`]).
    pub fn resolved(&self, now_ms: i64) -> Self {
        let mut out = self.clone();
        out.added = out.added.map(|t| t.resolved(now_ms));
        out.modified = out.modified.map(|t| t.resolved(now_ms));
        out
    }

    /// Whether a date filter follows the clock, so the results change at local midnight.
    pub fn has_relative_dates(&self) -> bool {
        [self.added, self.modified]
            .into_iter()
            .flatten()
            .any(|t| t.preset.is_relative())
    }

    /// Resets every predicate but keeps the search scope (a user preference, not a filter).
    pub fn clear_predicates(&mut self) {
        *self = Self {
            scope: self.scope,
            ..Self::default()
        };
    }

    /// The columns every `ExtraQuery` range check reads, for one item.
    pub fn columns_match(&self, c: &ItemColumns) -> bool {
        if let Some(t) = &self.added
            && !t.matches(c.created_ms)
        {
            return false;
        }
        if let Some(t) = &self.modified
            && !t.matches(c.modified_ms)
        {
            return false;
        }
        if !self.size_bytes.contains(c.size_bytes) {
            return false;
        }
        if !self.width.contains(c.width) || !self.height.contains(c.height) {
            return false;
        }
        if !self.duration_ms.is_unbounded()
            && !c.duration_ms.is_some_and(|d| self.duration_ms.contains(d))
        {
            return false;
        }
        if let Some(r) = &self.ratio
            && !r.matches(c.width, c.height)
        {
            return false;
        }
        true
    }
}

/// One item's scalar columns, as the range predicates see them.
#[derive(Debug, Clone, Copy, Default)]
pub struct ItemColumns {
    pub created_ms: i64,
    pub modified_ms: i64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    fn utc(_: i64) -> i64 {
        0
    }
    fn jst(_: i64) -> i64 {
        9 * HOUR
    }
    fn new_york(_: i64) -> i64 {
        -5 * HOUR
    }
    fn at(y: i64, m: i64, d: i64, h: i64, min: i64) -> i64 {
        days_from_civil(y, m, d) * DAY_MS + h * HOUR + min * 60_000
    }

    #[test]
    fn civil_dates_round_trip() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2024, 12, 31), (2026, 12, 12)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(parse_date_ms_in("1970-01-02", &utc), Some(DAY_MS));
        assert_eq!(
            parse_date_ms_in("2024/2/29", &utc),
            Some(days_from_civil(2024, 2, 29) * DAY_MS)
        );
        assert_eq!(parse_date_ms_in("2023-02-29", &utc), None, "no such day");
        assert_eq!(parse_date_ms_in("2024-13-01", &utc), None);
        assert_eq!(parse_date_ms_in("nope", &utc), None);
        assert_eq!(
            format_date_ms_in(at(2026, 12, 12, 0, 0) + 5, &utc),
            "2026-12-12"
        );
    }

    #[test]
    fn dates_are_local_days_not_utc_days() {
        // Midnight 2026-12-12 in Tokyo is 15:00 UTC on the 11th.
        assert_eq!(
            parse_date_ms_in("2026-12-12", &jst),
            Some(at(2026, 12, 11, 15, 0))
        );
        // 2026-12-12 00:30 JST is still the 11th in UTC; the local label says the 12th.
        let early = at(2026, 12, 11, 15, 30);
        assert_eq!(format_date_ms_in(early, &jst), "2026-12-12");
        assert_eq!(format_date_ms_in(early, &utc), "2026-12-11");
        // And west of Greenwich: 22:00 on the 12th in New York is already the 13th in UTC.
        assert_eq!(
            format_date_ms_in(at(2026, 12, 13, 3, 0), &new_york),
            "2026-12-12"
        );
    }

    #[test]
    fn today_is_the_local_calendar_day_in_utc_plus_9() {
        // 2026-12-12 12:00 JST. "Today" must be 00:00-24:00 JST, not 09:00-09:00.
        let now = at(2026, 12, 12, 3, 0);
        let (from, to) = TimePreset::Today.window_in(now, &jst).unwrap();
        assert_eq!(from, at(2026, 12, 11, 15, 0));
        assert_eq!(to, at(2026, 12, 12, 15, 0));
        let today = TimeFilter {
            preset: TimePreset::Today,
            from_ms: Some(from),
            to_ms: Some(to),
        };
        // 00:30 JST today: UTC says yesterday, but it is today for the user.
        assert!(
            today.matches(at(2026, 12, 11, 15, 30)),
            "00:30 JST is today"
        );
        // 23:30 JST today (14:30 UTC) is today, 00:00 JST tomorrow is not.
        assert!(today.matches(at(2026, 12, 12, 14, 30)));
        assert!(!today.matches(at(2026, 12, 12, 15, 0)));
        // 23:30 JST yesterday (14:30 UTC on the 11th) is not today.
        assert!(!today.matches(at(2026, 12, 11, 14, 30)));
        let yesterday = TimePreset::Yesterday.window_in(now, &jst).unwrap();
        assert_eq!(yesterday, (at(2026, 12, 10, 15, 0), from));
    }

    #[test]
    fn day_windows_follow_a_daylight_saving_change() {
        // Offsets change at 2026-03-08 07:00 UTC (US spring forward): that local day is 23h.
        let switch = at(2026, 3, 8, 7, 0);
        let ny = move |t: i64| if t < switch { -5 * HOUR } else { -4 * HOUR };
        let now = at(2026, 3, 8, 18, 0);
        let (from, to) = TimePreset::Today.window_in(now, &ny).unwrap();
        assert_eq!(from, at(2026, 3, 8, 5, 0), "midnight EST");
        assert_eq!(to, at(2026, 3, 9, 4, 0), "midnight EDT");
        assert_eq!(to - from, 23 * HOUR);
        // Custom "to" is inclusive of the whole local day.
        let custom = TimeFilter::custom_in("2026-03-08", "2026-03-08", &ny).unwrap();
        assert_eq!((custom.from_ms, custom.to_ms), (Some(from), Some(to)));
        assert_eq!(custom.label_in(&ny), "2026-03-08 – 2026-03-08");
    }

    #[test]
    fn time_presets_are_whole_local_day_windows() {
        let noon = at(2026, 12, 12, 12, 0);
        let today = TimeFilter::preset(TimePreset::Today, noon).unwrap();
        assert!(today.matches(noon));
        assert!(!today.matches(noon + DAY_MS));
        let week = TimePreset::Last7Days.window_in(noon, &utc).unwrap();
        assert_eq!(week, (at(2026, 12, 6, 0, 0), at(2026, 12, 13, 0, 0)));
        assert_eq!(TimePreset::Custom.window(noon), None);
        let custom = TimeFilter::custom_in("2026-12-01", "2026-12-03", &utc).unwrap();
        assert_eq!(custom.label_in(&utc), "2026-12-01 – 2026-12-03");
        assert!(
            custom.matches(at(2026, 12, 3, 23, 59)),
            "end date is inclusive"
        );
        assert!(!custom.matches(at(2026, 12, 4, 0, 0)));
        assert!(
            TimeFilter::custom_in("2026-12-05", "2026-12-01", &utc).is_none(),
            "reversed range"
        );
        assert!(TimeFilter::custom_in("", "", &utc).is_none());
        assert!(TimeFilter::custom_in("garbage", "", &utc).is_none());
    }

    #[test]
    fn a_picked_preset_follows_the_clock_but_a_custom_range_does_not() {
        let monday = at(2026, 12, 7, 10, 0);
        let picked = TimeFilter::preset(TimePreset::Today, monday).unwrap();
        // The next day the stored window is stale; resolving re-derives it.
        let tuesday = at(2026, 12, 8, 10, 0);
        assert!(!picked.resolved_in(tuesday, &utc).matches(monday));
        assert!(picked.resolved_in(tuesday, &utc).matches(tuesday));
        assert_eq!(picked.resolved_in(tuesday, &utc).preset, TimePreset::Today);
        // A saved "Last 7 days" resolves at query time, whatever dates were stored with it.
        let saved: TimeFilter = serde_json::from_str(
            &serde_json::to_string(&TimeFilter::preset(TimePreset::Last7Days, monday).unwrap())
                .unwrap(),
        )
        .unwrap();
        let later = at(2026, 12, 20, 9, 0);
        let (from, to) = TimePreset::Last7Days.window_in(later, &utc).unwrap();
        let again = saved.resolved_in(later, &utc);
        assert_eq!((again.from_ms, again.to_ms), (Some(from), Some(to)));
        // Custom ranges never move.
        let custom = TimeFilter::custom_in("2026-12-01", "2026-12-03", &utc).unwrap();
        assert_eq!(custom.resolved_in(later, &utc), custom);
        let mut extra = ExtraQuery {
            added: Some(custom),
            ..ExtraQuery::default()
        };
        assert!(!extra.has_relative_dates());
        extra.modified = Some(TimeFilter {
            preset: TimePreset::Today,
            from_ms: Some(0),
            to_ms: Some(DAY_MS),
        });
        assert!(extra.has_relative_dates());
        let resolved = extra.resolved(now_ms());
        assert_eq!(resolved.added, extra.added);
        assert_ne!(resolved.modified, extra.modified, "the preset moved on");
    }

    #[test]
    fn sizes_durations_and_ratios_parse() {
        assert_eq!(parse_size_bytes("5"), Some(5_000_000));
        assert_eq!(parse_size_bytes("1.5 MB"), Some(1_500_000));
        assert_eq!(parse_size_bytes("300kb"), Some(300_000));
        assert_eq!(parse_size_bytes("2GB"), Some(2_000_000_000));
        assert_eq!(parse_size_bytes("12 b"), Some(12));
        assert_eq!(parse_size_bytes("1 tb"), None);
        assert_eq!(parse_size_bytes(""), None);
        assert_eq!(parse_size_bytes("-3"), None);
        assert_eq!(parse_duration_ms("90"), Some(90_000));
        assert_eq!(parse_duration_ms("1:30"), Some(90_000));
        assert_eq!(parse_duration_ms("1:02:03"), Some(3_723_000));
        assert_eq!(parse_duration_ms("x"), None);
        assert_eq!(format_duration_short(3_723_000), "1:02:03");
        assert_eq!(format_duration_short(90_000), "1:30");
        assert!((parse_ratio("16:9").unwrap() - 1.777).abs() < 0.01);
        assert_eq!(parse_ratio("2"), Some(2.0));
        assert_eq!(parse_ratio("1/0"), None);
        assert_eq!(parse_hex_color("#ff8000"), Some((255, 128, 0)));
        assert_eq!(parse_hex_color("f80"), Some((255, 136, 0)));
        assert_eq!(parse_hex_color("#12"), None);
        assert_eq!(format_size_short(1_500_000), "1.5 MB");
    }

    #[test]
    fn scope_default_is_legacy_and_last_field_sticks() {
        let mut scope = SearchScope::default();
        assert!(scope.is_default());
        assert_eq!(
            scope.fts_expr("kyoto"),
            "\"kyoto\"",
            "all FTS columns: plain phrase"
        );
        scope.toggle(ScopeField::Url);
        assert_eq!(
            scope.fts_expr("kyoto"),
            "{name annotation tags_text} : \"kyoto\""
        );
        scope.toggle(ScopeField::FolderName);
        assert!(scope.folder_name && !scope.is_default());
        // Down to a single field: it cannot be unchecked.
        for f in [
            ScopeField::Name,
            ScopeField::Notes,
            ScopeField::Tags,
            ScopeField::OcrText,
            ScopeField::FolderName,
        ] {
            scope.toggle(f);
        }
        assert_eq!(scope.count(), 1, "{scope:?}");
        let last = ScopeField::ALL
            .iter()
            .copied()
            .find(|f| scope.get(*f))
            .unwrap();
        scope.toggle(last);
        assert_eq!(scope.count(), 1);
        // A folder-only scope has no FTS column at all.
        let mut folders = SearchScope {
            name: false,
            tags: false,
            url: false,
            notes: false,
            ocr_text: false,
            folder_name: true,
            ..SearchScope::default()
        };
        assert!(!folders.uses_fts());
        assert!(!folders.uses_items_fts());
        folders.set(ScopeField::OcrText, true);
        assert!(folders.uses_fts());
        assert!(!folders.uses_items_fts());
        folders.set(ScopeField::Name, true);
        assert!(folders.uses_items_fts());
        assert_eq!(scope.summary().matches(',').count(), 0);
        assert_eq!(
            SearchScope::default().summary(),
            "Name, Tags, URL, Notes & annotation, Image text (OCR)"
        );
        let all = SearchScope {
            folder_name: true,
            folder_description: true,
            extension: true,
            ..SearchScope::default()
        };
        assert_eq!(all.summary(), "All fields");
    }

    #[test]
    fn scope_serializes_and_old_files_fall_back_to_the_default() {
        let scope = SearchScope {
            extension: true,
            ..SearchScope::default()
        };
        let json = serde_json::to_string(&scope).unwrap();
        assert_eq!(serde_json::from_str::<SearchScope>(&json).unwrap(), scope);
        assert_eq!(
            serde_json::from_str::<SearchScope>("{}").unwrap(),
            SearchScope::default()
        );
    }

    #[test]
    fn custom_colour_bins_grow_with_tolerance() {
        let red = |tolerance| CustomColor {
            r: 220,
            g: 40,
            b: 40,
            tolerance,
        };
        let tight = red(0).bins();
        let loose = red(60).bins();
        let wide = red(100).bins();
        assert_eq!(tight.len(), 1, "0 tolerance is the own bin only");
        assert!(loose.len() > tight.len() && wide.len() >= loose.len());
        assert!(loose.contains(&tight[0]) && wide.contains(&tight[0]));
        assert_eq!(red(10).hex(), "#DC2828");
    }

    #[test]
    fn extra_query_flags_and_range_checks() {
        let mut q = ExtraQuery::default();
        assert!(!q.has_predicates() && !q.needs_worker());
        q.size_bytes.min = Some(1_000);
        q.width.max = Some(2_000);
        assert!(q.has_predicates() && q.needs_worker());
        let item = ItemColumns {
            size_bytes: 5_000,
            width: 1_920,
            height: 1_080,
            ..ItemColumns::default()
        };
        assert!(q.columns_match(&item));
        assert!(!q.columns_match(&ItemColumns {
            size_bytes: 10,
            ..item
        }));
        assert!(!q.columns_match(&ItemColumns {
            width: 4_000,
            ..item
        }));
        q.duration_ms.min = Some(1_000);
        assert!(
            !q.columns_match(&item),
            "an item without a duration fails a duration range"
        );
        assert!(q.columns_match(&ItemColumns {
            duration_ms: Some(2_000),
            ..item
        }));
        q.ratio = Some(RatioFilter::panorama());
        assert!(!q.columns_match(&ItemColumns {
            duration_ms: Some(2_000),
            ..item
        }));
        assert!(RatioFilter::panorama().matches(4_000, 1_000));
        assert!(!RatioFilter::panorama().matches(0, 0));
        // Rating sets and the search scope alone do not need a scan beyond bitmaps.
        let rated = ExtraQuery {
            rating_set: 0b11_0000,
            ..ExtraQuery::default()
        };
        assert!(rated.has_predicates() && !rated.needs_worker());
        // The scope survives a predicate reset.
        let mut scoped = ExtraQuery {
            scope: SearchScope {
                extension: true,
                ..SearchScope::default()
            },
            width: Span {
                min: Some(1),
                max: None,
            },
            ..ExtraQuery::default()
        };
        scoped.clear_predicates();
        assert!(!scoped.has_predicates() && scoped.scope.extension);
    }

    #[test]
    fn similar_sets_compare_by_token() {
        let a = SimilarSet {
            ids: Arc::new(vec![1, 2]),
            token: 7,
            label: "a".into(),
        };
        let b = SimilarSet {
            ids: Arc::new(vec![9]),
            token: 7,
            label: "b".into(),
        };
        let c = SimilarSet {
            ids: Arc::new(vec![1, 2]),
            token: 8,
            label: "a".into(),
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn exif_filter_matches_camera_lens_iso_aperture_focal_and_shutter() {
        let exif = phoenix_media::exif_meta::CameraExif {
            make: Some("SONY".into()),
            model: Some("ILCE-7M4".into()),
            lens_model: Some("FE 50mm F1.4 GM".into()),
            iso: Some(800),
            aperture: Some(2.8),
            exposure_secs: Some(0.004),
            exposure_label: Some("1/250 s".into()),
            focal_length_mm: Some(50.0),
            focal_length_35mm: Some(50),
            taken_at: Some("2026-06-15 14:23:10".into()),
            gps_latitude: Some(35.6762),
            gps_longitude: Some(139.6503),
            gps_altitude_m: Some(42.0),
        };
        let filter = ExifFilter {
            camera_text: "sony".into(),
            lens_text: "50mm".into(),
            iso: Span {
                min: Some(400),
                max: Some(1600),
            },
            aperture: Span {
                min: Some(1.4),
                max: Some(2.8),
            },
            focal_length_mm: Span {
                min: Some(50.0),
                max: Some(50.0),
            },
            exposure_secs: Span {
                min: None,
                max: Some(0.01),
            },
            has_gps: Some(true),
            gps_bbox: phoenix_core::GeoBbox::new(35.0, 139.0, 36.0, 140.0),
        };
        assert!(!filter.is_empty());
        assert!(filter.matches(&exif));

        let mut wrong_iso = filter.clone();
        wrong_iso.iso.min = Some(1600);
        assert!(!wrong_iso.matches(&exif));

        let extra = ExtraQuery {
            exif: filter.clone(),
            ..ExtraQuery::default()
        };
        assert!(extra.has_predicates() && extra.needs_worker());
        let json = serde_json::to_string(&extra).unwrap();
        assert!(json.contains("\"has_gps\":true"));
        assert!(json.contains("\"gps_bbox\""));

        // Plain camera EXIF without GPS must omit null has_gps / gps_bbox keys for daemon compat.
        let plain_cam = ExifFilter {
            camera_text: "Canon".into(),
            ..ExifFilter::default()
        };
        let plain_json = serde_json::to_string(&plain_cam).unwrap();
        assert!(!plain_json.contains("has_gps"), "{plain_json}");
        assert!(!plain_json.contains("gps_bbox"), "{plain_json}");
        let back: ExtraQuery = serde_json::from_str(&json).unwrap();
        assert_eq!(back.exif, filter);
    }

    #[test]
    fn exif_bounds_survive_being_shown_and_saved_again() {
        for secs in [0.3, 0.625, 0.004, 1.0 / 3.0, 1.0 / 8000.0, 0.5, 2.0, 30.0] {
            let text = format_exif_shutter_input(secs);
            let back = parse_exif_shutter_secs(&text).expect("parses");
            assert!((back - secs).abs() < 1e-9, "{secs} became {text}");
        }
        assert_eq!(format_exif_shutter_input(0.004), "1/250");
        assert_eq!(format_exif_shutter_input(0.3), "0.3");
        assert_eq!(format_exif_aperture_input(2.8), "2.8");
        assert_eq!(format_exif_aperture_input(1.25), "1.25");
        assert_eq!(format_exif_focal_input(50.0), "50");
    }
}
