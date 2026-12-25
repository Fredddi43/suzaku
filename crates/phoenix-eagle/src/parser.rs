//! Tolerance-first parser for Eagle per-item `images/<ID>.info/metadata.json`.
//!
//! Real-world Eagle libraries (1.5M+ items) contain BOM-prefixed files, minor invalid
//! UTF-8 in annotations, missing optional fields, and `star`/`size`/`width`/`height`
//! values serialized as either numbers or strings. This parser absorbs those quirks
//! instead of rejecting the whole item, while still failing fast on genuinely
//! malformed JSON via [`PhoenixError::InvalidInput`].

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use phoenix_core::{
    ColorSwatch, ContentRating, EagleId, FolderId, Item, ItemId, MediaKind, PhoenixError,
    Provenance, Result, TagAssignment, TagId, clamp_rating, normalize_ext,
};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EaglePaletteEntry {
    pub color: [u8; 3],
    /// Raw file value. Eagle 4 uses percentages, older exports used fractions.
    pub ratio: f32,
}

/// The two writers use the same percentage precision for a Suzaku swatch.
pub(crate) fn palette_percent(ratio: f64) -> f64 {
    if ratio.is_finite() {
        (ratio.clamp(0.0, 1.0) * 10_000.0).round() / 100.0
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EagleItemMetadata {
    pub id: String,
    #[serde(default, deserialize_with = "de_string_tolerant")]
    pub name: String,
    #[serde(default, deserialize_with = "de_u64_tolerant")]
    pub size: u64,
    #[serde(default, deserialize_with = "de_i64_tolerant")]
    pub btime: i64,
    #[serde(default, deserialize_with = "de_i64_tolerant")]
    pub mtime: i64,
    #[serde(default, deserialize_with = "de_string_tolerant")]
    pub ext: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default)]
    pub is_deleted: bool,
    #[serde(default, deserialize_with = "de_string_tolerant")]
    pub url: String,
    #[serde(default, deserialize_with = "de_string_tolerant")]
    pub annotation: String,
    #[serde(default, deserialize_with = "de_u32_tolerant")]
    pub width: u32,
    #[serde(default, deserialize_with = "de_u32_tolerant")]
    pub height: u32,
    #[serde(default, deserialize_with = "de_star_tolerant")]
    pub star: Option<u8>,
    /// Eagle stores media duration in seconds (`f64`); use `duration_ms()` to convert.
    #[serde(default, deserialize_with = "de_duration_tolerant")]
    pub duration: Option<f64>,
    #[serde(default)]
    pub palettes: Vec<EaglePaletteEntry>,
    /// Preserves unknown Eagle JSON keys for lossless adopt -> export round-trips (D1/D19).
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl EagleItemMetadata {
    /// Converts Eagle's duration in seconds (`f64`) to integer milliseconds (`u64`).
    pub fn duration_ms(&self) -> Option<u64> {
        self.duration
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|secs| (secs * 1000.0).round() as u64)
    }

    /// Eagle's integer `lastModified` stamp preserved in `extra`, when present.
    pub fn last_modified(&self) -> Option<i64> {
        self.extra.get("lastModified").and_then(Value::as_i64)
    }
}

/// Parses Eagle item metadata from raw bytes: strips a UTF-8 BOM and falls back to a
/// lossy UTF-8 decode so minor invalid bytes in annotation/name don't drop the item.
pub fn parse_item_metadata_bytes(bytes: &[u8]) -> Result<EagleItemMetadata> {
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match serde_json::from_slice::<EagleItemMetadata>(body) {
        Ok(meta) => Ok(meta),
        Err(strict_err) => {
            // Only invalid UTF-8 bytes make this succeed where the strict parse failed;
            // for truly malformed JSON the lossy retry fails identically.
            let lossy = String::from_utf8_lossy(body);
            serde_json::from_str(&lossy).map_err(|_| {
                PhoenixError::InvalidInput(format!("parse eagle item metadata.json: {strict_err}"))
            })
        }
    }
}

/// Parses Eagle item metadata from a JSON string (BOM-tolerant, unchanged callers).
pub fn parse_item_metadata_json(raw: &str) -> Result<EagleItemMetadata> {
    parse_item_metadata_bytes(raw.as_bytes())
}

/// Maps an extension to its media kind via the shared core ingest classifier.
pub fn classify_media_kind(ext: &str) -> MediaKind {
    phoenix_core::ingest::kind_for(&normalize_ext(ext), false)
}

/// Maps parsed Eagle metadata into the canonical `phoenix_core::Item`.
pub fn to_phoenix_item(
    meta: &EagleItemMetadata,
    id: ItemId,
    folder_lookup: &HashMap<String, FolderId>,
    tag_lookup: &HashMap<String, TagId>,
    import_ts_ms: i64,
) -> Item {
    let ext = normalize_ext(&meta.ext);
    let kind = classify_media_kind(&ext);
    let folders: Vec<FolderId> = meta
        .folders
        .iter()
        .filter_map(|eagle_id| folder_lookup.get(eagle_id).copied())
        .collect();
    let provenance = Provenance {
        source: "eagle-import".into(),
        updated_at_ms: import_ts_ms,
        confidence_bps: None,
    };
    let tags: Vec<TagAssignment> = meta
        .tags
        .iter()
        .filter_map(|name| {
            tag_lookup.get(name).map(|&tag_id| TagAssignment {
                tag_id,
                suggested: false,
                provenance: provenance.clone(),
            })
        })
        .collect();
    // Infer the unit once per image. A swatch covering 0.5% can sit next
    // to one covering 46%. Legacy exports with only fractions stay readable.
    let percentage = meta
        .palettes
        .iter()
        .any(|p| p.ratio.is_finite() && p.ratio > 1.0);
    let divisor = if percentage { 100.0 } else { 1.0 };
    let palettes: Vec<ColorSwatch> = meta
        .palettes
        .iter()
        .map(|p| ColorSwatch {
            r: p.color[0],
            g: p.color[1],
            b: p.color[2],
            ratio: if p.ratio.is_finite() {
                (p.ratio / divisor).clamp(0.0, 1.0)
            } else {
                0.0
            },
            oklab_bin: srgb_to_oklab_bin(p.color[0], p.color[1], p.color[2]),
        })
        .collect();
    let extra_json = if meta.extra.is_empty() {
        None
    } else {
        serde_json::to_string(&meta.extra).ok()
    };

    Item {
        id,
        eagle_id: EagleId(meta.id.clone()),
        name: meta.name.clone(),
        ext,
        kind,
        size_bytes: meta.size,
        width: meta.width,
        height: meta.height,
        duration_ms: meta.duration_ms(),
        created_at_ms: meta.btime,
        modified_at_ms: meta.mtime,
        rating: clamp_rating(meta.star.unwrap_or(0)),
        content_rating: ContentRating::Unrated,
        favourite: false,
        seen: false,
        trashed_at_ms: meta.is_deleted.then_some(import_ts_ms),
        url: (!meta.url.is_empty()).then(|| meta.url.clone()),
        annotation: (!meta.annotation.is_empty()).then(|| meta.annotation.clone()),
        blake3_hash: None,
        phash: None,
        thumbhash: None,
        folders,
        tags,
        palettes,
        eagle_extra_json: extra_json,
    }
}

use phoenix_core::srgb_to_oklab_bin;

/// Generates tolerant integer field deserializers: numbers and strings are accepted,
/// while null / booleans / unparseable values fall back to the type's default (0).
macro_rules! tolerant_num_deser {
    ($fn_name:ident, $visitor_name:ident, $ty:ty, $from_u64:expr, $from_i64:expr, $from_f64:expr) => {
        struct $visitor_name;

        impl<'de> Visitor<'de> for $visitor_name {
            type Value = $ty;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number or numeric string")
            }

            fn visit_unit<E>(self) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                Ok(<$ty>::default())
            }

            fn visit_bool<E>(self, _v: bool) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                Ok(<$ty>::default())
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                Ok($from_u64(v))
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                Ok($from_i64(v))
            }

            fn visit_f64<E>(self, v: f64) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                if v.is_finite() {
                    Ok($from_f64(v))
                } else {
                    Ok(<$ty>::default())
                }
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<$ty, E>
            where
                E: serde::de::Error,
            {
                let t = v.trim();
                if let Ok(n) = t.parse::<u64>() {
                    return Ok($from_u64(n));
                }
                if let Ok(n) = t.parse::<i64>() {
                    return Ok($from_i64(n));
                }
                match t.parse::<f64>() {
                    Ok(n) if n.is_finite() => Ok($from_f64(n)),
                    _ => Ok(<$ty>::default()),
                }
            }
        }

        fn $fn_name<'de, D>(d: D) -> std::result::Result<$ty, D::Error>
        where
            D: Deserializer<'de>,
        {
            d.deserialize_any($visitor_name)
        }
    };
}

tolerant_num_deser!(
    de_u64_tolerant,
    U64Visitor,
    u64,
    |n: u64| n,
    |n: i64| n.max(0) as u64,
    |n: f64| n.max(0.0) as u64
);
tolerant_num_deser!(
    de_u32_tolerant,
    U32Visitor,
    u32,
    |n: u64| n.min(u64::from(u32::MAX)) as u32,
    |n: i64| n.clamp(0, i64::from(u32::MAX)) as u32,
    |n: f64| n.clamp(0.0, f64::from(u32::MAX)) as u32
);
tolerant_num_deser!(
    de_i64_tolerant,
    I64Visitor,
    i64,
    |n: u64| n.min(i64::MAX as u64) as i64,
    |n: i64| n,
    |n: f64| n.clamp(i64::MIN as f64, i64::MAX as f64) as i64
);

/// Tolerant `Option<u8>` (Eagle `star`): numbers and numeric strings are accepted,
/// missing/null/empty or unparseable values become `None`.
fn de_star_tolerant<'de, D>(d: D) -> std::result::Result<Option<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    struct StarVisitor;

    impl<'de> Visitor<'de> for StarVisitor {
        type Value = Option<u8>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a star rating number or numeric string")
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_bool<E>(self, _v: bool) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(v.min(u64::from(u8::MAX)) as u8))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(v.clamp(0, i64::from(u8::MAX)) as u8))
        }

        fn visit_f64<E>(self, v: f64) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            if v.is_finite() {
                Ok(Some(v.round().clamp(0.0, f64::from(u8::MAX)) as u8))
            } else {
                Ok(None)
            }
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Option<u8>, E>
        where
            E: serde::de::Error,
        {
            let t = v.trim();
            if t.is_empty() {
                return Ok(None);
            }
            if let Ok(n) = t.parse::<u64>() {
                return Ok(Some(n.min(u64::from(u8::MAX)) as u8));
            }
            match t.parse::<f64>() {
                Ok(n) if n.is_finite() => Ok(Some(n.round().clamp(0.0, f64::from(u8::MAX)) as u8)),
                _ => Ok(None),
            }
        }
    }

    d.deserialize_any(StarVisitor)
}

/// Tolerant `Option<f64>` (Eagle `duration` seconds): negatives, null and unparseable
/// values become `None`.
fn de_duration_tolerant<'de, D>(d: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    struct DurationVisitor;

    impl<'de> Visitor<'de> for DurationVisitor {
        type Value = Option<f64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a duration in seconds as a number or numeric string")
        }

        fn visit_unit<E>(self) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_bool<E>(self, _v: bool) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            Ok(Some(v as f64))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            Ok((v >= 0).then_some(v as f64))
        }

        fn visit_f64<E>(self, v: f64) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            Ok((v.is_finite() && v >= 0.0).then_some(v))
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Option<f64>, E>
        where
            E: serde::de::Error,
        {
            match v.trim().parse::<f64>() {
                Ok(n) if n.is_finite() && n >= 0.0 => Ok(Some(n)),
                _ => Ok(None),
            }
        }
    }

    d.deserialize_any(DurationVisitor)
}

/// Tolerant `String`: null/booleans/numbers map to an empty string instead of failing.
fn de_string_tolerant<'de, D>(d: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    struct StringVisitor;

    impl<'de> Visitor<'de> for StringVisitor {
        type Value = String;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a string")
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(v.to_string())
        }

        fn visit_string<E>(self, v: String) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(v)
        }

        fn visit_unit<E>(self) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(String::new())
        }

        fn visit_bool<E>(self, _v: bool) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(String::new())
        }

        fn visit_u64<E>(self, _v: u64) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(String::new())
        }

        fn visit_i64<E>(self, _v: i64) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(String::new())
        }

        fn visit_f64<E>(self, _v: f64) -> std::result::Result<String, E>
        where
            E: serde::de::Error,
        {
            Ok(String::new())
        }
    }

    d.deserialize_any(StringVisitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_eagle_item_json_and_converts_duration() {
        let sample = r#"{
            "id": "L9ABC12345678",
            "name": "Maid cat",
            "size": 102400,
            "btime": 1700000000000,
            "mtime": 1700000005000,
            "ext": "mp4",
            "tags": ["cosplay", "cat"],
            "folders": ["F123456789012"],
            "isDeleted": false,
            "width": 1200,
            "height": 1800,
            "star": 5,
            "duration": 12.345,
            "palettes": [{"color": [20, 184, 166], "ratio": 0.42}],
            "customEagleField": "keep-me"
        }"#;
        let parsed = parse_item_metadata_json(sample).expect("parse sample");
        assert_eq!(parsed.id, "L9ABC12345678");
        assert_eq!(parsed.tags, vec!["cosplay", "cat"]);
        assert_eq!(parsed.palettes.len(), 1);
        assert_eq!(parsed.duration_ms(), Some(12_345));
        assert_eq!(
            parsed.extra.get("customEagleField").and_then(Value::as_str),
            Some("keep-me")
        );
    }

    #[test]
    fn strips_utf8_bom_before_parsing() {
        let raw = b"\xEF\xBB\xBF{\"id\":\"BOM123456789\",\"name\":\"bom-item\"}";
        let meta = parse_item_metadata_bytes(raw).expect("bom-prefixed json");
        assert_eq!(meta.id, "BOM123456789");
        assert_eq!(meta.name, "bom-item");
        assert_eq!(meta.star, None);
    }

    #[test]
    fn tolerates_missing_optional_fields() {
        let meta = parse_item_metadata_json(r#"{"id":"MIN123456789","name":"minimal"}"#)
            .expect("minimal json");
        assert_eq!(meta.size, 0);
        assert_eq!(meta.btime, 0);
        assert_eq!(meta.mtime, 0);
        assert_eq!(meta.ext, "");
        assert_eq!(meta.tags, Vec::<String>::new());
        assert_eq!(meta.star, None);
        assert_eq!(meta.duration, None);
        assert_eq!(meta.width, 0);
        assert_eq!(meta.height, 0);
        assert!(meta.extra.is_empty());
    }

    #[test]
    fn tolerates_string_or_number_quirks() {
        let raw = r#"{
            "id": "Q1",
            "name": "quirks",
            "size": "102400",
            "btime": "1700000000000",
            "star": "5",
            "width": "1920",
            "height": 1080,
            "annotation": null,
            "url": null,
            "duration": "12.5"
        }"#;
        let meta = parse_item_metadata_json(raw).expect("quirky json");
        assert_eq!(meta.size, 102_400);
        assert_eq!(meta.btime, 1_700_000_000_000);
        assert_eq!(meta.star, Some(5));
        assert_eq!(meta.width, 1920);
        assert_eq!(meta.height, 1080);
        assert_eq!(meta.annotation, "");
        assert_eq!(meta.url, "");
        assert_eq!(meta.duration_ms(), Some(12_500));
    }

    #[test]
    fn lossy_decodes_invalid_utf8_in_annotation() {
        let raw = b"{\"id\":\"L1\",\"name\":\"cat\",\"annotation\":\"bad \xFF\xFE bytes\"}";
        let meta = parse_item_metadata_bytes(raw).expect("lossy decode");
        assert!(meta.annotation.contains('\u{FFFD}'));
    }

    #[test]
    fn malformed_json_is_invalid_input() {
        let err = parse_item_metadata_bytes(br#"{"id": "x", "name": "trunc"#).unwrap_err();
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
        let err = parse_item_metadata_bytes(b"{not json at all").unwrap_err();
        assert!(matches!(err, PhoenixError::InvalidInput(_)));
    }

    #[test]
    fn classifies_media_extensions() {
        assert_eq!(classify_media_kind("jpg"), MediaKind::Image);
        assert_eq!(classify_media_kind("JPEG"), MediaKind::Image);
        assert_eq!(classify_media_kind(".PNG"), MediaKind::Image);
        assert_eq!(classify_media_kind("webp"), MediaKind::Image);
        assert_eq!(classify_media_kind("avif"), MediaKind::Image);
        assert_eq!(classify_media_kind("heic"), MediaKind::Image);
        assert_eq!(classify_media_kind("heif"), MediaKind::Image);
        assert_eq!(classify_media_kind("bmp"), MediaKind::Image);
        assert_eq!(classify_media_kind("tif"), MediaKind::Image);
        assert_eq!(classify_media_kind("tiff"), MediaKind::Image);
        assert_eq!(classify_media_kind("svg"), MediaKind::Image);
        assert_eq!(classify_media_kind("svgz"), MediaKind::Image);
        assert_eq!(classify_media_kind(".SVGZ"), MediaKind::Image);
        assert_eq!(classify_media_kind("ico"), MediaKind::Image);
        assert_eq!(classify_media_kind("psd"), MediaKind::Image);
        for raw_ext in phoenix_core::ingest::RAW_EXTENSIONS {
            assert_eq!(classify_media_kind(raw_ext), MediaKind::Image, "{raw_ext}");
            assert_eq!(
                classify_media_kind(&format!(".{}", raw_ext.to_ascii_uppercase())),
                MediaKind::Image,
                "{raw_ext}"
            );
        }
        assert_eq!(classify_media_kind("gif"), MediaKind::AnimatedImage);
        assert_eq!(classify_media_kind("GIF"), MediaKind::AnimatedImage);
        assert_eq!(classify_media_kind("apng"), MediaKind::AnimatedImage);
        assert_eq!(classify_media_kind("mp4"), MediaKind::Video);
        assert_eq!(classify_media_kind("mov"), MediaKind::Video);
        assert_eq!(classify_media_kind("mkv"), MediaKind::Video);
        assert_eq!(classify_media_kind("webm"), MediaKind::Video);
        assert_eq!(classify_media_kind("avi"), MediaKind::Video);
        assert_eq!(classify_media_kind("m4v"), MediaKind::Video);
        assert_eq!(classify_media_kind("wmv"), MediaKind::Video);
        assert_eq!(classify_media_kind("flv"), MediaKind::Video);
        assert_eq!(classify_media_kind("zip"), MediaKind::Other);
        assert_eq!(classify_media_kind(""), MediaKind::Other);
    }

    #[test]
    fn eagle_palette_percentages_use_one_unit_for_the_entire_image() {
        let raw = include_str!("../tests/fixtures/eagle4/item_image.json");
        let mut meta = parse_item_metadata_json(raw).unwrap();
        let ratios = |m: &EagleItemMetadata| {
            to_phoenix_item(m, ItemId(1), &HashMap::new(), &HashMap::new(), 0)
                .palettes
                .into_iter()
                .map(|swatch| swatch.ratio)
                .collect::<Vec<_>>()
        };
        assert_eq!(ratios(&meta), [0.46, 0.12, 0.08]);
        meta.palettes[0].ratio = 0.5;
        meta.palettes[1].ratio = 1.0;
        meta.palettes[2].ratio = 98.5;
        assert_eq!(ratios(&meta), [0.005, 0.01, 0.985]);
        meta.palettes[0].ratio = 101.0;
        meta.palettes[1].ratio = -3.0;
        meta.palettes[2].ratio = f32::NAN;
        assert_eq!(ratios(&meta), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn maps_metadata_to_phoenix_item() {
        let meta = parse_item_metadata_json(
            r#"{
                "id": "ITEM1234567",
                "name": "sample",
                "ext": "mp4",
                "size": 2048,
                "btime": 1000,
                "mtime": 2000,
                "width": 1280,
                "height": 720,
                "star": "5",
                "duration": 12.345,
                "tags": ["cat", "dog"],
                "folders": ["FOLDER1234567"],
                "isDeleted": false,
                "url": "",
                "annotation": "note",
                "palettes": [
                    {"color": [20, 184, 166], "ratio": 0.42},
                    {"color": [255, 0, 0], "ratio": -0.5}
                ],
                "customField": {"nested": true}
            }"#,
        )
        .expect("parse");

        let mut folders = HashMap::new();
        folders.insert("FOLDER1234567".to_string(), FolderId(7));
        let mut tags = HashMap::new();
        tags.insert("cat".to_string(), TagId(1));
        tags.insert("dog".to_string(), TagId(2));

        let item = to_phoenix_item(&meta, ItemId(42), &folders, &tags, 1_700_000_000_000);

        assert_eq!(item.id, ItemId(42));
        assert_eq!(item.eagle_id, EagleId("ITEM1234567".into()));
        assert_eq!(item.name, "sample");
        assert_eq!(item.ext, "mp4");
        assert_eq!(item.kind, MediaKind::Video);
        assert_eq!(item.size_bytes, 2048);
        assert_eq!(item.width, 1280);
        assert_eq!(item.height, 720);
        assert_eq!(item.duration_ms, Some(12_345));
        assert_eq!(item.created_at_ms, 1000);
        assert_eq!(item.modified_at_ms, 2000);
        assert_eq!(item.rating, 5);
        assert_eq!(item.trashed_at_ms, None);
        assert_eq!(item.folders, vec![FolderId(7)]);
        assert_eq!(item.tags.len(), 2);
        for assignment in &item.tags {
            assert!(!assignment.suggested);
            assert_eq!(assignment.provenance.source, "eagle-import");
            assert_eq!(assignment.provenance.updated_at_ms, 1_700_000_000_000);
            assert_eq!(assignment.provenance.confidence_bps, None);
        }
        assert_eq!(item.annotation.as_deref(), Some("note"));
        assert_eq!(item.url, None);
        assert_eq!(item.palettes.len(), 2);
        assert_eq!(
            item.palettes[0],
            ColorSwatch {
                r: 20,
                g: 184,
                b: 166,
                ratio: 0.42,
                oklab_bin: srgb_to_oklab_bin(20, 184, 166),
            }
        );
        assert_eq!(item.palettes[1].ratio, 0.0, "ratio clamped into 0..=1");
        let extra = item.eagle_extra_json.as_deref().expect("extra serialized");
        assert!(extra.contains("customField"));
    }

    #[test]
    fn deleted_item_maps_to_trashed_at() {
        let meta = parse_item_metadata_json(r#"{"id":"D1","name":"gone","isDeleted":true}"#)
            .expect("parse");
        let item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &HashMap::new(), 1234);
        assert_eq!(item.trashed_at_ms, Some(1234));
    }

    #[test]
    fn clamps_rating_and_skips_unknown_lookups() {
        let meta = parse_item_metadata_json(
            r#"{"id":"S1","name":"hot","star":9,"tags":["known","missing"],"folders":["nope"]}"#,
        )
        .expect("parse");
        let mut tags = HashMap::new();
        tags.insert("known".to_string(), TagId(3));
        let item = to_phoenix_item(&meta, ItemId(1), &HashMap::new(), &tags, 0);
        assert_eq!(item.rating, 5, "star clamped to MAX_RATING");
        assert_eq!(item.tags.len(), 1);
        assert_eq!(item.tags[0].tag_id, TagId(3));
        assert!(item.folders.is_empty());
        assert_eq!(item.eagle_extra_json, None);
    }
}
