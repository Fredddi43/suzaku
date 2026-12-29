use serde::{Deserialize, Serialize};

pub const MAX_RATING: u8 = 5;

/// Clamps any incoming star rating into the valid `0..=5` range.
#[inline]
pub fn clamp_rating(rating: u8) -> u8 {
    rating.min(MAX_RATING)
}

/// Normalizes a file extension to lowercase without a leading dot (e.g. `".PNG"` -> `"png"`).
pub fn normalize_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// Dense internal item identifier (`0..N`, fits 2M+ items in `u32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ItemId(pub u32);

/// Dense internal folder identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FolderId(pub u32);

/// Dense internal tag identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TagId(pub u32);

/// Dense internal tag-group identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TagGroupId(pub u32);

/// Eagle's external 13-character alphanumeric item/folder identifier (preserved for Eagle
/// folder layout `images/<ID>.info/` and import/export compatibility per D1/D2).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EagleId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    AnimatedImage,
    Video,
    Other,
}

impl MediaKind {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::AnimatedImage => "animated_image",
            Self::Video => "video",
            Self::Other => "other",
        }
    }

    #[inline]
    pub fn from_canonical_str(raw: &str) -> Option<Self> {
        match raw {
            "image" => Some(Self::Image),
            "animated_image" => Some(Self::AnimatedImage),
            "video" => Some(Self::Video),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    #[inline]
    pub fn from_str_or_other(raw: &str) -> Self {
        Self::from_canonical_str(raw).unwrap_or(Self::Other)
    }
}

impl std::str::FromStr for MediaKind {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_canonical_str(s).ok_or(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContentRating {
    Unrated,
    Safe,
    Suggestive,
    Explicit,
}

impl ContentRating {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unrated => "unrated",
            Self::Safe => "safe",
            Self::Suggestive => "suggestive",
            Self::Explicit => "explicit",
        }
    }

    #[inline]
    pub fn from_canonical_str(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("unrated") {
            Some(Self::Unrated)
        } else if raw.eq_ignore_ascii_case("safe") {
            Some(Self::Safe)
        } else if raw.eq_ignore_ascii_case("suggestive") {
            Some(Self::Suggestive)
        } else if raw.eq_ignore_ascii_case("explicit") {
            Some(Self::Explicit)
        } else {
            None
        }
    }

    #[inline]
    pub fn from_str_or_unrated(raw: &str) -> Self {
        Self::from_canonical_str(raw).unwrap_or(Self::Unrated)
    }
}

impl std::str::FromStr for ContentRating {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_canonical_str(s).ok_or(())
    }
}

/// Proportional dominant colour extracted from Eagle `palettes` or T1 thumbnail (D34).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ColorSwatch {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// Normalized share of image area (`0.0..=1.0`).
    pub ratio: f32,
    /// Quantized OKLab colour bin (`0..128`) for roaring-bitmap filtering.
    pub oklab_bin: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// E.g. `"user"`, `"eagle-import"`, `"ai:wd3-v1"`, `"ai:qwen3-vl-8b"`.
    pub source: String,
    /// Unix timestamp in milliseconds.
    pub updated_at_ms: i64,
    /// Optional model confidence (`0.0..=1.0`) stored as basis points (`0..=10000`).
    pub confidence_bps: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagGroup {
    pub id: TagGroupId,
    pub name: String,
    /// CSS hex colour token (e.g. `"#14b8a6"`).
    pub color_hex: String,
    pub collapsed_by_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub id: TagId,
    pub name: String,
    pub group_id: Option<TagGroupId>,
    /// Optional parent tag in the tag hierarchy (`None` = root-level tag).
    #[serde(default)]
    pub parent_id: Option<TagId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagAssignment {
    pub tag_id: TagId,
    pub suggested: bool,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub eagle_id: Option<EagleId>,
    pub parent_id: Option<FolderId>,
    pub name: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub modified_at_ms: i64,
    pub sort_order: i32,
    pub cover_item_id: Option<ItemId>,
    pub pinned: bool,
    pub unseen_count: u32,
    pub item_count: u32,
    /// Raw JSON object preserving unknown Eagle folder fields across import/export (D1/D19).
    pub eagle_extra_json: Option<String>,
}

impl Folder {
    /// Non-empty Eagle `password` value stored in a raw `eagle_extra_json` blob (`None` when
    /// unlocked, empty, or malformed).
    pub fn password_verifier_from_extra_json(raw: &str) -> Option<String> {
        json_top_level_string(raw, "password").filter(|s| !s.trim().is_empty())
    }

    /// Non-empty Eagle `password` value stored on this folder (`None` when unlocked/empty).
    pub fn password_verifier(&self) -> Option<String> {
        let raw = self.eagle_extra_json.as_deref()?;
        Self::password_verifier_from_extra_json(raw)
    }

    /// Non-empty Eagle `passwordTips` hint stored on this folder, if any.
    pub fn password_tips(&self) -> Option<String> {
        let raw = self.eagle_extra_json.as_deref()?;
        json_top_level_string(raw, "passwordTips").filter(|s| !s.trim().is_empty())
    }

    /// Whether this folder itself carries a non-empty Eagle password lock.
    pub fn is_password_protected(&self) -> bool {
        self.password_verifier().is_some()
    }

    /// Normalizes a folder icon identifier (`None` for empty / `"default"` / `"none"`),
    /// rejecting overly long values, control characters, path traversal (`..`), and characters
    /// outside ASCII `[A-Za-z0-9._-]`.
    pub fn normalize_icon_id(raw: &str) -> crate::Result<Option<String>> {
        if raw.chars().any(|c| c.is_control()) {
            return Err(crate::PhoenixError::InvalidInput(
                "folder icon identifier is invalid".into(),
            ));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("default")
            || trimmed.eq_ignore_ascii_case("none")
        {
            return Ok(None);
        }
        if trimmed.len() > 64
            || trimmed.starts_with('.')
            || trimmed.ends_with('.')
            || trimmed.contains("..")
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(crate::PhoenixError::InvalidInput(
                "folder icon identifier is invalid".into(),
            ));
        }
        Ok(Some(trimmed.to_string()))
    }

    /// Non-empty folder `"icon"` identifier stored in a raw `eagle_extra_json` blob (`None` when
    /// unset, empty, or malformed).
    pub fn icon_from_extra_json(raw: &str) -> Option<String> {
        json_top_level_string(raw, "icon")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Non-empty custom folder icon identifier stored in `eagle_extra_json`, if any.
    pub fn icon(&self) -> Option<String> {
        let raw = self.eagle_extra_json.as_deref()?;
        Self::icon_from_extra_json(raw)
    }

    /// Updates or clears the `"icon"` key inside `extra_json` without clobbering any other keys
    /// (such as `password`, `passwordTips`, `coverId`, or unknown third-party metadata).
    pub fn set_extra_json_icon(
        extra_json: Option<&str>,
        icon: Option<&str>,
    ) -> crate::Result<Option<String>> {
        let normalized = match icon {
            Some(raw) => Self::normalize_icon_id(raw)?,
            None => None,
        };
        let mut map = extra_json
            .and_then(|raw| {
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw).ok()
            })
            .unwrap_or_default();
        match normalized {
            Some(id) => {
                map.insert("icon".to_string(), serde_json::Value::String(id));
            }
            None => {
                map.remove("icon");
            }
        }
        if map.is_empty() {
            Ok(None)
        } else {
            serde_json::to_string(&map)
                .map(Some)
                .map_err(|e| crate::PhoenixError::Storage(format!("serialize folder extra: {e}")))
        }
    }

    /// Updates this folder's `"icon"` in `eagle_extra_json`, preserving sibling keys.
    pub fn set_icon(&mut self, icon: Option<&str>) -> crate::Result<()> {
        self.eagle_extra_json = Self::set_extra_json_icon(self.eagle_extra_json.as_deref(), icon)?;
        Ok(())
    }
}

/// Minimal RFC-8259 top-level string field reader for `Folder::eagle_extra_json` so `phoenix-core`
/// stays free of a `serde_json` dependency while inspecting folder lock metadata in linear `O(L)`
/// time with zero heap allocations for skipped fields.
fn json_top_level_string(raw: &str, target_key: &str) -> Option<String> {
    if !raw.contains(target_key) && !raw.contains("\\u") {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut i = skip_json_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i = skip_json_ws(bytes, i + 1);
    if bytes.get(i) == Some(&b'}') {
        return None;
    }
    loop {
        let (next, had_escape) = skip_json_string(bytes, i)?;
        let key_matches = if !had_escape {
            &raw[i + 1..next - 1] == target_key
        } else {
            parse_json_string(raw, i).is_some_and(|(decoded, _)| decoded == target_key)
        };
        i = skip_json_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_json_ws(bytes, i + 1);
        if key_matches {
            return if bytes.get(i) == Some(&b'"') {
                parse_json_string(raw, i).map(|(val, _)| val)
            } else {
                None
            };
        }
        i = skip_json_value(bytes, i)?;
        i = skip_json_ws(bytes, i);
        match bytes.get(i) {
            Some(b',') => i = skip_json_ws(bytes, i + 1),
            Some(b'}') => return None,
            _ => return None,
        }
    }
}

fn skip_json_ws(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Scans past a JSON string starting at `bytes[start] == b'"'` without allocating, returning
/// `(end_offset, had_escape)`.
fn skip_json_string(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut had_escape = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((i + 1, had_escape)),
            b'\\' => {
                had_escape = true;
                i += 1;
                let esc = *bytes.get(i)?;
                i += 1;
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        let hex = bytes.get(i..i + 4)?;
                        if !hex.iter().all(u8::is_ascii_hexdigit) {
                            return None;
                        }
                        i += 4;
                    }
                    _ => return None,
                }
            }
            0x00..=0x1F => return None,
            _ => i += 1,
        }
    }
    None
}

fn parse_json_string(raw: &str, start: usize) -> Option<(String, usize)> {
    let bytes = raw.as_bytes();
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start + 1;
    let mut run_start = i;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if run_start == start + 1 && out.is_empty() {
                    return Some((raw[run_start..i].to_owned(), i + 1));
                }
                if i > run_start {
                    out.push_str(&raw[run_start..i]);
                }
                return Some((out, i + 1));
            }
            b'\\' => {
                if i > run_start {
                    out.push_str(&raw[run_start..i]);
                }
                i += 1;
                let esc = *bytes.get(i)?;
                i += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(bytes.get(i..i + 4)?).ok()?;
                        let code = u16::from_str_radix(hex, 16).ok()?;
                        i += 4;
                        if (0xD800..=0xDBFF).contains(&code) && bytes.get(i..i + 2) == Some(b"\\u")
                        {
                            let lo_hex = std::str::from_utf8(bytes.get(i + 2..i + 6)?).ok()?;
                            if let Ok(lo) = u16::from_str_radix(lo_hex, 16)
                                && (0xDC00..=0xDFFF).contains(&lo)
                            {
                                i += 6;
                                let scalar = 0x1_0000
                                    + ((u32::from(code - 0xD800) << 10) | u32::from(lo - 0xDC00));
                                out.push(char::from_u32(scalar)?);
                                run_start = i;
                                continue;
                            }
                        }
                        out.push(char::from_u32(u32::from(code)).unwrap_or('\u{FFFD}'));
                    }
                    _ => return None,
                }
                run_start = i;
            }
            0x00..=0x1F => return None,
            _ => i += 1,
        }
    }
    None
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'"' => skip_json_string(bytes, start).map(|(next, _)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = start;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => i = skip_json_string(bytes, i)?.0,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        _ => {
            let mut i = start;
            while let Some(&b) = bytes.get(i) {
                if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                i += 1;
            }
            (i > start).then_some(i)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: ItemId,
    pub eagle_id: EagleId,
    pub name: String,
    pub ext: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: Option<u64>,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    pub rating: u8,
    pub content_rating: ContentRating,
    pub favourite: bool,
    pub seen: bool,
    pub trashed_at_ms: Option<i64>,
    pub url: Option<String>,
    pub annotation: Option<String>,
    pub blake3_hash: Option<[u8; 32]>,
    pub phash: Option<u64>,
    pub thumbhash: Option<Vec<u8>>,
    pub folders: Vec<FolderId>,
    pub tags: Vec<TagAssignment>,
    pub palettes: Vec<ColorSwatch>,
    /// Raw JSON object preserving unknown Eagle item fields across import/export (D1/D19).
    pub eagle_extra_json: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_password_and_tips_parse_from_eagle_extra_json() {
        let mut f = Folder {
            id: FolderId(1),
            eagle_id: None,
            parent_id: None,
            name: "NDA".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: Some(r#"{"password":"","passwordTips":""}"#.into()),
        };
        assert!(!f.is_password_protected());
        assert_eq!(f.password_tips(), None);

        f.eagle_extra_json = Some(
            r#"{"nested":{"password":"ignored"},"password":"s3cr\"et","passwordTips":"Client code"}"#
                .into(),
        );
        assert!(f.is_password_protected());
        assert_eq!(f.password_verifier().as_deref(), Some("s3cr\"et"));
        assert_eq!(f.password_tips().as_deref(), Some("Client code"));

        let big_blob = "日本語カバー_".repeat(600);
        f.eagle_extra_json = Some(format!(
            r#"{{"coverId":"{big_blob}","styles":["{big_blob}"],"\u0070assword":"\uD83D\uDD12ok"}}"#
        ));
        assert!(f.is_password_protected());
        assert_eq!(f.password_verifier().as_deref(), Some("🔒ok"));
        assert_eq!(f.password_tips(), None);
    }

    #[test]
    fn folder_icon_reads_and_updates_without_clobbering_sibling_keys() {
        let mut f = Folder {
            id: FolderId(2),
            eagle_id: None,
            parent_id: None,
            name: "Palette".into(),
            description: None,
            tags: Vec::new(),
            modified_at_ms: 0,
            sort_order: 0,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json: Some(
                r#"{"password":"hash","passwordTips":"hint","customFlag":true}"#.into(),
            ),
        };
        assert_eq!(f.icon(), None);

        f.set_icon(Some("palette")).unwrap();
        assert_eq!(f.icon().as_deref(), Some("palette"));
        assert_eq!(f.password_verifier().as_deref(), Some("hash"));
        assert_eq!(f.password_tips().as_deref(), Some("hint"));
        let parsed: serde_json::Value =
            serde_json::from_str(f.eagle_extra_json.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["customFlag"], true);
        assert_eq!(parsed["icon"], "palette");

        f.set_icon(None).unwrap();
        assert_eq!(f.icon(), None);
        assert_eq!(f.password_verifier().as_deref(), Some("hash"));
        let parsed: serde_json::Value =
            serde_json::from_str(f.eagle_extra_json.as_deref().unwrap()).unwrap();
        assert!(parsed.get("icon").is_none());
        assert_eq!(parsed["customFlag"], true);

        // Clearing the last key collapses eagle_extra_json back to None.
        f.eagle_extra_json = Some(r#"{"icon":"star"}"#.into());
        f.set_icon(Some("default")).unwrap();
        assert_eq!(f.eagle_extra_json, None);

        // Control characters, overly long values, path traversal, and unsafe chars are rejected.
        for bad in [
            "star\n",
            &"a".repeat(65),
            "../etc",
            "a/b",
            r"a\b",
            "<svg>",
            "star icon",
            "\"quote\"",
            ".leading",
            "trailing.",
        ] {
            assert!(f.set_icon(Some(bad)).is_err(), "must reject {bad:?}");
        }
        // Standard Eagle / Suzaku identifiers with `-`, `_`, `.` round-trip cleanly.
        for ok in ["star", "icon-favorite", "folder_audio", "custom.v2"] {
            f.set_icon(Some(ok)).expect("valid icon id");
            assert_eq!(f.icon().as_deref(), Some(ok));
        }
    }

    #[test]
    fn media_kind_canonical_string_roundtrips() {
        for (kind, s) in [
            (MediaKind::Image, "image"),
            (MediaKind::AnimatedImage, "animated_image"),
            (MediaKind::Video, "video"),
            (MediaKind::Other, "other"),
        ] {
            assert_eq!(kind.as_str(), s);
            assert_eq!(MediaKind::from_canonical_str(s), Some(kind));
            assert_eq!(s.parse::<MediaKind>(), Ok(kind));
            assert_eq!(MediaKind::from_str_or_other(s), kind);
        }
        assert_eq!(MediaKind::from_canonical_str("gif"), None);
        assert_eq!(MediaKind::from_str_or_other("unknown"), MediaKind::Other);
    }

    #[test]
    fn content_rating_canonical_string_roundtrips() {
        for (rating, s) in [
            (ContentRating::Unrated, "unrated"),
            (ContentRating::Safe, "safe"),
            (ContentRating::Suggestive, "suggestive"),
            (ContentRating::Explicit, "explicit"),
        ] {
            assert_eq!(rating.as_str(), s);
            assert_eq!(ContentRating::from_canonical_str(s), Some(rating));
            assert_eq!(
                ContentRating::from_canonical_str(&s.to_ascii_uppercase()),
                Some(rating)
            );
            assert_eq!(s.parse::<ContentRating>(), Ok(rating));
            assert_eq!(ContentRating::from_str_or_unrated(s), rating);
        }
        assert_eq!(ContentRating::from_canonical_str("unknown"), None);
        assert_eq!(
            ContentRating::from_str_or_unrated("unknown"),
            ContentRating::Unrated
        );
    }

    #[test]
    fn tag_deserializes_without_parent_id_for_backward_compat() {
        let legacy = r#"{"id":7,"name":"lighting","group_id":null}"#;
        let tag: Tag = serde_json::from_str(legacy).expect("legacy tag json");
        assert_eq!(tag.id, TagId(7));
        assert_eq!(tag.name, "lighting");
        assert_eq!(tag.group_id, None);
        assert_eq!(tag.parent_id, None);

        let child = Tag {
            id: TagId(8),
            name: "rim_light".into(),
            group_id: None,
            parent_id: Some(TagId(7)),
        };
        let encoded = serde_json::to_string(&child).expect("encode");
        let decoded: Tag = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, child);
    }
}
