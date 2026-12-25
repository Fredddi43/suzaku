//! What the View & Layout popover edits besides the layout mode and the sort: how each tile is
//! captioned and how thumbnails are arranged. Persisted in `DesktopPreferences::view`.

use phoenix_core::MediaKind;

/// How tiles are laid out while thumbnails load (Eagle's Speed / Quality choice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThumbnailMode {
    /// Quality: rows and columns are sized from each item's real aspect ratio, so the arrangement
    /// follows the picture exactly (the default).
    #[default]
    Quality,
    /// Speed: tiles use their stored aspect ratio rounded to a coarse step, so rows keep their
    /// shape while thumbnails stream in and re-layout is cheaper on very large folders.
    Speed,
}

impl ThumbnailMode {
    pub fn label(self) -> &'static str {
        match self {
            ThumbnailMode::Quality => "Quality",
            ThumbnailMode::Speed => "Speed",
        }
    }
}

/// Which facts the second caption line shows. At least one stays on while "Show item info" is on
/// (an empty line would be a blank row).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InfoFields {
    pub dimensions: bool,
    pub size: bool,
    pub date: bool,
    pub duration: bool,
    pub rating: bool,
}

impl Default for InfoFields {
    fn default() -> Self {
        Self {
            dimensions: true,
            size: false,
            date: false,
            duration: false,
            rating: false,
        }
    }
}

impl InfoFields {
    pub const ALL: [InfoField; 5] = [
        InfoField::Dimensions,
        InfoField::Size,
        InfoField::Date,
        InfoField::Duration,
        InfoField::Rating,
    ];

    pub fn get(&self, field: InfoField) -> bool {
        match field {
            InfoField::Dimensions => self.dimensions,
            InfoField::Size => self.size,
            InfoField::Date => self.date,
            InfoField::Duration => self.duration,
            InfoField::Rating => self.rating,
        }
    }

    /// Flips one field; the last one on cannot be turned off.
    pub fn toggle(&mut self, field: InfoField) {
        let on = !self.get(field);
        if !on && Self::ALL.iter().filter(|f| self.get(**f)).count() <= 1 {
            return;
        }
        match field {
            InfoField::Dimensions => self.dimensions = on,
            InfoField::Size => self.size = on,
            InfoField::Date => self.date = on,
            InfoField::Duration => self.duration = on,
            InfoField::Rating => self.rating = on,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoField {
    Dimensions,
    Size,
    Date,
    Duration,
    Rating,
}

impl InfoField {
    pub fn label(self) -> &'static str {
        match self {
            InfoField::Dimensions => "Dimensions",
            InfoField::Size => "File size",
            InfoField::Date => "Date added",
            InfoField::Duration => "Duration",
            InfoField::Rating => "Rating",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            InfoField::Dimensions => "dimensions",
            InfoField::Size => "size",
            InfoField::Date => "date",
            InfoField::Duration => "duration",
            InfoField::Rating => "rating",
        }
    }
}

/// Everything the View & Layout popover edits that is not the layout mode, the sort or a panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ViewOptions {
    /// Second caption line under each tile.
    pub show_item_info: bool,
    pub info: InfoFields,
    /// Append `.ext` to the file name in the caption.
    pub show_extension: bool,
    /// The small format badge (`GIF`, `VIDEO`, `PDF`…) on the tile.
    pub show_extension_label: bool,
    /// The item's note under the caption.
    pub show_annotation: bool,
    pub thumbnails: ThumbnailMode,
}

impl Default for ViewOptions {
    fn default() -> Self {
        Self {
            show_item_info: true,
            info: InfoFields::default(),
            show_extension: false,
            show_extension_label: true,
            show_annotation: false,
            thumbnails: ThumbnailMode::Quality,
        }
    }
}

/// The scalar facts a caption needs about one item (so the pure formatter needs no `ItemSummary`).
#[derive(Debug, Clone, Copy)]
pub struct CaptionFacts<'a> {
    pub name: &'a str,
    pub ext: &'a str,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    pub created_at_ms: i64,
    pub duration_ms: Option<u64>,
    pub rating: u8,
    pub kind: MediaKind,
}

impl ViewOptions {
    /// The caption's file-name line.
    pub fn name_line(&self, facts: &CaptionFacts<'_>) -> String {
        if self.show_extension && !facts.ext.is_empty() {
            format!("{}.{}", facts.name, facts.ext)
        } else {
            facts.name.to_string()
        }
    }

    /// The caption's info line: the checked facts joined with ` · `; empty when nothing applies.
    pub fn info_line(&self, facts: &CaptionFacts<'_>) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.info.dimensions && facts.width > 0 && facts.height > 0 {
            parts.push(format!("{} × {}", facts.width, facts.height));
        }
        if self.info.size {
            parts.push(crate::filters::format_size_short(facts.size_bytes));
        }
        if self.info.date && facts.created_at_ms > 0 {
            parts.push(crate::filters::format_date_ms(facts.created_at_ms));
        }
        if self.info.duration
            && let Some(ms) = facts.duration_ms.filter(|ms| *ms > 0)
        {
            parts.push(crate::filters::format_duration_short(ms));
        }
        if self.info.rating && facts.rating > 0 {
            parts.push("★".repeat(usize::from(facts.rating.min(5))));
        }
        if parts.is_empty() && self.info.dimensions {
            // Files without pixel dimensions keep the old `PDF · 1.2 MB` fallback.
            parts.push(format!(
                "{} · {}",
                facts.ext.to_ascii_uppercase(),
                crate::filters::format_size_short(facts.size_bytes)
            ));
        }
        parts.join(" · ")
    }

    /// How many caption lines a tile carries (drives the row height).
    pub fn caption_lines(&self, show_name: bool) -> u8 {
        u8::from(show_name) + u8::from(self.show_item_info) + u8::from(self.show_annotation)
    }
}
