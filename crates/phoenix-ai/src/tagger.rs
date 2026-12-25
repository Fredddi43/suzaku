//! Pluggable local tagger packs (D11): JSON manifest, CSV vocabulary, backend trait, and the
//! generic score -> threshold -> `ChangeOp` pipeline.
//!
//! A tag pack is pure data: a manifest naming the model files and calibration thresholds, plus a
//! `tag_id,name,category,count` vocabulary CSV. Nothing in this module is tied to a particular
//! model or to any private user vocabulary, so new packs plug in as files plus a
//! [`TaggerBackend`] implementation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use phoenix_core::{ChangeOp, ContentRating, ItemId, PhoenixError, Provenance, Result, TagId};
use serde::{Deserialize, Serialize};

/// Canonical rating labels in pack order, used when a vocabulary CSV does not carry rating rows.
pub const RATING_LABELS: [&str; 4] = ["general", "sensitive", "questionable", "explicit"];

/// Vocabulary category for ordinary content tags.
pub const CATEGORY_GENERAL: &str = "general";
/// Vocabulary category for character tags, scored against the character threshold.
pub const CATEGORY_CHARACTER: &str = "character";
/// Vocabulary category marking the four content-rating rows.
pub const CATEGORY_RATING: &str = "rating";

/// Declarative description of a local tagger pack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TagPackManifest {
    /// Stable pack identifier, used as the provenance source (`ai:<model_id>`).
    pub model_id: String,
    /// Path to the model file, resolved by the [`TaggerBackend`] that loads it.
    pub model_path: PathBuf,
    /// Path to the vocabulary CSV (`tag_id,name,category,count`).
    pub tags_csv_path: PathBuf,
    /// Square model input size in pixels.
    pub input_size: u32,
    /// Minimum sigmoid probability for general tags.
    pub general_threshold: f32,
    /// Minimum sigmoid probability for character tags.
    pub character_threshold: f32,
    /// Score-vector indices of the four rating outputs, in [`RATING_LABELS`] order.
    pub rating_indices: Vec<usize>,
}

impl TagPackManifest {
    /// Reads and validates a manifest JSON file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|e| {
            PhoenixError::Io(std::io::Error::new(
                e.kind(),
                format!("failed to read tag-pack manifest {}: {e}", path.display()),
            ))
        })?;
        let manifest: Self = serde_json::from_str(&raw).map_err(|e| {
            PhoenixError::InvalidInput(format!("invalid tag-pack manifest {}: {e}", path.display()))
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Rejects manifests whose thresholds, input size or rating indices are unusable.
    pub fn validate(&self) -> Result<()> {
        if self.model_id.trim().is_empty() {
            return Err(PhoenixError::InvalidInput(
                "tag-pack manifest has an empty model_id".into(),
            ));
        }
        if self.input_size == 0 {
            return Err(PhoenixError::InvalidInput(
                "tag-pack manifest has input_size 0".into(),
            ));
        }
        for (field, threshold) in [
            ("general_threshold", self.general_threshold),
            ("character_threshold", self.character_threshold),
        ] {
            if !(0.0..=1.0).contains(&threshold) {
                return Err(PhoenixError::InvalidInput(format!(
                    "tag-pack manifest {field} must be within 0.0..=1.0, got {threshold}"
                )));
            }
        }
        if self.rating_indices.len() != RATING_LABELS.len() {
            return Err(PhoenixError::InvalidInput(format!(
                "tag-pack manifest rating_indices must hold {} entries, got {}",
                RATING_LABELS.len(),
                self.rating_indices.len()
            )));
        }
        let mut seen = HashSet::new();
        for &index in &self.rating_indices {
            if !seen.insert(index) {
                return Err(PhoenixError::InvalidInput(format!(
                    "tag-pack manifest rating_indices repeats index {index}"
                )));
            }
        }
        Ok(())
    }

    /// Highest score-vector index consumed by the rating outputs.
    pub fn max_rating_index(&self) -> usize {
        self.rating_indices.iter().copied().max().unwrap_or(0)
    }
}

/// One vocabulary row: its score-vector index, display name and pack category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagVocabEntry {
    /// Position of this label in the model output vector, i.e. its data-row order in the CSV.
    pub index: usize,
    pub name: String,
    pub category: String,
}

/// Parser tuning for vendor vocabulary CSVs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagCsvOptions {
    /// Replace underscores with spaces in tag names (`long_hair` -> `long hair`).
    pub underscores_to_spaces: bool,
}

impl Default for TagCsvOptions {
    fn default() -> Self {
        Self {
            underscores_to_spaces: true,
        }
    }
}

/// Parses a `tag_id,name,category,count` vocabulary CSV with default options.
///
/// The `tag_id` column is an external tag identity, not an output position: entries are indexed
/// by data-row order, which is the order the model scores them in.
pub fn parse_wd_tags_csv(raw: &str) -> Result<Vec<TagVocabEntry>> {
    parse_wd_tags_csv_opts(raw, TagCsvOptions::default())
}

/// Parses a `tag_id,name,category,count` vocabulary CSV (quoted fields, escaped quotes, CRLF,
/// optional header and a missing `count` column are all accepted).
///
/// Numeric category codes (`0` general, `1` artist, `3` copyright, `4` character, `5` meta,
/// `9` rating) are normalised to their textual names; textual categories pass through lowercased.
pub fn parse_wd_tags_csv_opts(raw: &str, options: TagCsvOptions) -> Result<Vec<TagVocabEntry>> {
    let raw = raw.trim_start_matches('\u{feff}');
    let mut entries: Vec<TagVocabEntry> = Vec::new();
    let mut first_record = true;

    for (line, fields) in parse_csv_records(raw)? {
        if fields.iter().all(|field| field.trim().is_empty()) {
            continue;
        }
        if first_record {
            first_record = false;
            if looks_like_header(&fields) {
                continue;
            }
        }
        if fields.len() < 2 {
            return Err(PhoenixError::InvalidInput(format!(
                "tag vocabulary CSV line {line}: expected at least tag_id and name columns"
            )));
        }
        fields[0].trim().parse::<u32>().map_err(|_| {
            PhoenixError::InvalidInput(format!(
                "tag vocabulary CSV line {line}: tag_id {:?} is not a non-negative integer",
                fields[0]
            ))
        })?;
        let name = normalize_tag_name(fields[1].trim(), options);
        if name.is_empty() {
            return Err(PhoenixError::InvalidInput(format!(
                "tag vocabulary CSV line {line}: empty tag name"
            )));
        }
        let category = fields
            .get(2)
            .map(|category| normalize_category(category))
            .filter(|category| !category.is_empty())
            .unwrap_or_else(|| CATEGORY_GENERAL.to_string());
        entries.push(TagVocabEntry {
            index: entries.len(),
            name,
            category,
        });
    }

    Ok(entries)
}

fn normalize_category(category: &str) -> String {
    match category.trim() {
        "0" => CATEGORY_GENERAL.to_string(),
        "1" => "artist".to_string(),
        "3" => "copyright".to_string(),
        "4" => CATEGORY_CHARACTER.to_string(),
        "5" => "meta".to_string(),
        "9" => CATEGORY_RATING.to_string(),
        other => other.to_ascii_lowercase(),
    }
}

fn normalize_tag_name(name: &str, options: TagCsvOptions) -> String {
    let name = if options.underscores_to_spaces {
        name.replace('_', " ")
    } else {
        name.to_string()
    };
    name.trim().to_string()
}

fn looks_like_header(fields: &[String]) -> bool {
    let head = |index: usize| {
        fields
            .get(index)
            .map(|field| field.trim().to_ascii_lowercase())
    };
    match head(0).as_deref() {
        Some("tag_id" | "tagid" | "tag" | "id" | "index" | "name") => true,
        _ => {
            head(1).as_deref() == Some("name")
                && head(0).is_some_and(|first| first.parse::<usize>().is_err())
        }
    }
}

/// Parses CSV records (RFC 4180 quoting plus lenient unquoted quotes) with their start line.
fn parse_csv_records(raw: &str) -> Result<Vec<(usize, Vec<String>)>> {
    let mut records: Vec<(usize, Vec<String>)> = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut line = 1usize;
    let mut record_line = 1usize;
    let mut field_started = false;
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                '\n' => {
                    line += 1;
                    field.push('\n');
                }
                _ => field.push(c),
            }
            continue;
        }
        match c {
            '"' if !field_started => {
                in_quotes = true;
                field_started = true;
            }
            ',' => {
                fields.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                line += 1;
                fields.push(std::mem::take(&mut field));
                records.push((record_line, std::mem::take(&mut fields)));
                record_line = line;
                field_started = false;
            }
            _ => {
                field.push(c);
                field_started = true;
            }
        }
    }

    if in_quotes {
        return Err(PhoenixError::InvalidInput(format!(
            "tag vocabulary CSV line {record_line}: unterminated quoted field"
        )));
    }
    if field_started || !field.is_empty() || !fields.is_empty() {
        fields.push(field);
        records.push((record_line, fields));
    }
    Ok(records)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredictedTag {
    pub name: String,
    pub category: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaggerOutput {
    pub model_id: String,
    pub tags: Vec<PredictedTag>,
    pub content_rating: ContentRating,
}

pub trait LocalTagger: Send + Sync {
    fn model_id(&self) -> &str;
    fn tag_image(&self, image_path: &Path) -> Result<TaggerOutput>;
}

/// Scores one image into per-label probabilities aligned with the pack vocabulary.
///
/// Implementations return one value per model output in `0.0..=1.0` (sigmoid probabilities),
/// positioned by the score-vector index recorded in the vocabulary CSV and manifest.
pub trait TaggerBackend: Send + Sync {
    fn score_image(&self, image_path: &Path, input_size: u32) -> Result<Vec<f32>>;
}

pub struct StubTagger {
    pub model_id: String,
}

impl LocalTagger for StubTagger {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn tag_image(&self, _image_path: &Path) -> Result<TaggerOutput> {
        Err(PhoenixError::Unsupported(
            "Local ONNX tagger pending Wave 2 implementation".into(),
        ))
    }
}

/// Maps a rating label onto a [`ContentRating`].
pub fn content_rating_from_label(label: &str) -> Option<ContentRating> {
    match label.trim().to_ascii_lowercase().as_str() {
        "general" | "safe" => Some(ContentRating::Safe),
        "sensitive" | "questionable" => Some(ContentRating::Suggestive),
        "explicit" => Some(ContentRating::Explicit),
        _ => None,
    }
}

/// Threshold and category mapping over any [`TaggerBackend`] (D11).
pub struct PackTagger<B: TaggerBackend> {
    manifest: TagPackManifest,
    vocab: Vec<TagVocabEntry>,
    backend: B,
}

impl<B: TaggerBackend> PackTagger<B> {
    /// Builds a tagger from an already parsed manifest and vocabulary.
    pub fn new(backend: B, manifest: TagPackManifest, vocab: Vec<TagVocabEntry>) -> Result<Self> {
        manifest.validate()?;
        if vocab.is_empty() {
            return Err(PhoenixError::InvalidInput("tag vocabulary is empty".into()));
        }
        let mut seen = HashSet::new();
        for entry in &vocab {
            if entry.name.is_empty() {
                return Err(PhoenixError::InvalidInput(
                    "tag vocabulary contains an empty tag name".into(),
                ));
            }
            if !seen.insert(entry.index) {
                return Err(PhoenixError::InvalidInput(format!(
                    "tag vocabulary repeats index {}",
                    entry.index
                )));
            }
        }
        Ok(Self {
            manifest,
            vocab,
            backend,
        })
    }

    /// Builds a tagger by reading the vocabulary CSV named by the manifest.
    pub fn from_manifest(backend: B, manifest: TagPackManifest) -> Result<Self> {
        manifest.validate()?;
        let raw = std::fs::read_to_string(&manifest.tags_csv_path).map_err(|e| {
            PhoenixError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "failed to read tag vocabulary {}: {e}",
                    manifest.tags_csv_path.display()
                ),
            ))
        })?;
        let vocab = parse_wd_tags_csv(&raw)?;
        Self::new(backend, manifest, vocab)
    }

    /// Builds a tagger from a manifest JSON file, resolving a relative vocabulary path next to it.
    pub fn load(backend: B, manifest_path: impl AsRef<Path>) -> Result<Self> {
        let manifest_path = manifest_path.as_ref();
        let mut manifest = TagPackManifest::load(manifest_path)?;
        if manifest.tags_csv_path.is_relative()
            && let Some(parent) = manifest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            manifest.tags_csv_path = parent.join(&manifest.tags_csv_path);
        }
        Self::from_manifest(backend, manifest)
    }

    pub fn manifest(&self) -> &TagPackManifest {
        &self.manifest
    }

    pub fn vocab(&self) -> &[TagVocabEntry] {
        &self.vocab
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Applies thresholds and the rating argmax to one score vector.
    pub fn predict(&self, probabilities: &[f32]) -> Result<TaggerOutput> {
        let max_index = self
            .vocab
            .iter()
            .map(|entry| entry.index)
            .chain(self.manifest.rating_indices.iter().copied())
            .max();
        if let Some(max_index) = max_index
            && probabilities.len() <= max_index
        {
            return Err(PhoenixError::InvalidInput(format!(
                "tagger produced {} scores but the vocabulary and rating indices reach index {max_index}",
                probabilities.len()
            )));
        }

        let mut tags = Vec::new();
        for entry in &self.vocab {
            if entry.category == CATEGORY_RATING {
                continue;
            }
            let confidence = sanitize_probability(probabilities[entry.index]);
            let threshold = if entry.category == CATEGORY_CHARACTER {
                self.manifest.character_threshold
            } else {
                self.manifest.general_threshold
            };
            if confidence > 0.0 && confidence >= threshold {
                tags.push(PredictedTag {
                    name: entry.name.clone(),
                    category: entry.category.clone(),
                    confidence,
                });
            }
        }
        tags.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(TaggerOutput {
            model_id: self.manifest.model_id.clone(),
            tags,
            content_rating: self.classify_rating(probabilities),
        })
    }

    fn classify_rating(&self, probabilities: &[f32]) -> ContentRating {
        let mut best: Option<(f32, ContentRating)> = None;
        for (position, &index) in self.manifest.rating_indices.iter().enumerate() {
            let label = self
                .vocab
                .iter()
                .find(|entry| entry.index == index)
                .map(|entry| entry.name.as_str())
                .unwrap_or(RATING_LABELS[position]);
            let Some(rating) = content_rating_from_label(label) else {
                continue;
            };
            let confidence = sanitize_probability(probabilities[index]);
            if best.is_none_or(|(best_confidence, _)| confidence > best_confidence) {
                best = Some((confidence, rating));
            }
        }
        match best {
            Some((confidence, rating)) if confidence > 0.0 => rating,
            _ => ContentRating::Unrated,
        }
    }
}

impl<B: TaggerBackend> LocalTagger for PackTagger<B> {
    fn model_id(&self) -> &str {
        &self.manifest.model_id
    }

    fn tag_image(&self, image_path: &Path) -> Result<TaggerOutput> {
        let probabilities = self
            .backend
            .score_image(image_path, self.manifest.input_size)?;
        self.predict(&probabilities)
    }
}

/// Turns a [`TaggerOutput`] into provenance-stamped, suggested tag additions plus the rating.
///
/// Tags missing from `tag_lookup`, repeated tag ids and `Unrated` outputs (which must never
/// overwrite a stored rating) produce no operation.
pub fn tagger_output_to_change_ops(
    item_id: ItemId,
    out: &TaggerOutput,
    tag_lookup: &HashMap<String, TagId>,
    now_ms: i64,
) -> Vec<ChangeOp> {
    let source = provenance_source(&out.model_id);
    let mut ops = Vec::new();
    let mut seen = HashSet::new();

    for tag in &out.tags {
        let Some(&tag_id) = tag_lookup.get(&tag.name) else {
            continue;
        };
        if !seen.insert(tag_id) {
            continue;
        }
        ops.push(ChangeOp::AddTag {
            item_id,
            tag_id,
            suggested: true,
            provenance: Provenance {
                source: source.clone(),
                updated_at_ms: now_ms,
                confidence_bps: Some(confidence_bps(tag.confidence)),
            },
        });
    }

    if out.content_rating != ContentRating::Unrated {
        ops.push(ChangeOp::SetContentRating {
            item_id,
            rating: out.content_rating,
        });
    }

    ops
}

fn provenance_source(model_id: &str) -> String {
    if model_id.starts_with("ai:") {
        return model_id.to_string();
    }
    format!("ai:{model_id}")
}

fn confidence_bps(confidence: f32) -> u16 {
    (sanitize_probability(confidence) * 10_000.0).round() as u16
}

fn sanitize_probability(probability: f32) -> f32 {
    if probability.is_finite() {
        probability.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &str = "tag_id,name,category,count\n\
0,1girl,general,1234\n\
1,long_hair,general,900\n\
2,hatsune_miku,character,500\n\
3,\"bow, ribbon\",general,42\n\
4,\"tag \"\"quoted\"\"\",general,7\n";

    fn manifest() -> TagPackManifest {
        TagPackManifest {
            model_id: "test-pack".into(),
            model_path: PathBuf::from("models/tagger.onnx"),
            tags_csv_path: PathBuf::from("models/tags.csv"),
            input_size: 448,
            general_threshold: 0.35,
            character_threshold: 0.85,
            rating_indices: vec![4, 5, 6, 7],
        }
    }

    fn vocab() -> Vec<TagVocabEntry> {
        vec![
            TagVocabEntry {
                index: 0,
                name: "1girl".into(),
                category: CATEGORY_GENERAL.into(),
            },
            TagVocabEntry {
                index: 1,
                name: "solo".into(),
                category: CATEGORY_GENERAL.into(),
            },
            TagVocabEntry {
                index: 2,
                name: "hatsune miku".into(),
                category: CATEGORY_CHARACTER.into(),
            },
            TagVocabEntry {
                index: 3,
                name: "flower".into(),
                category: CATEGORY_GENERAL.into(),
            },
        ]
    }

    struct MockBackend {
        scores: Vec<f32>,
        calls: std::sync::Mutex<Vec<(PathBuf, u32)>>,
    }

    impl MockBackend {
        fn new(scores: Vec<f32>) -> Self {
            Self {
                scores,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(PathBuf, u32)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl TaggerBackend for MockBackend {
        fn score_image(&self, image_path: &Path, input_size: u32) -> Result<Vec<f32>> {
            self.calls
                .lock()
                .unwrap()
                .push((image_path.to_path_buf(), input_size));
            Ok(self.scores.clone())
        }
    }

    #[test]
    fn parses_header_quoted_fields_and_underscores() {
        let entries = parse_wd_tags_csv(CSV).unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(
            entries[0],
            TagVocabEntry {
                index: 0,
                name: "1girl".into(),
                category: CATEGORY_GENERAL.into(),
            }
        );
        assert_eq!(entries[1].name, "long hair");
        assert_eq!(entries[2].category, CATEGORY_CHARACTER);
        assert_eq!(entries[3].name, "bow, ribbon");
        assert_eq!(entries[4].name, "tag \"quoted\"");
    }

    #[test]
    fn underscore_normalisation_is_optional() {
        let raw = "0,long_hair,general,1\n";
        let keep = parse_wd_tags_csv_opts(
            raw,
            TagCsvOptions {
                underscores_to_spaces: false,
            },
        )
        .unwrap();
        assert_eq!(keep[0].name, "long_hair");
        assert_eq!(parse_wd_tags_csv(raw).unwrap()[0].name, "long hair");
    }

    #[test]
    fn parses_headerless_crlf_without_count_column() {
        let raw = "0,cat,general\r\n1,dog,character\r\n\r\n";
        let entries = parse_wd_tags_csv(raw).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "cat");
        assert_eq!(entries[1].category, CATEGORY_CHARACTER);
    }

    #[test]
    fn missing_category_defaults_to_general() {
        let entries = parse_wd_tags_csv("0,cat\n").unwrap();
        assert_eq!(entries[0].category, CATEGORY_GENERAL);
    }

    #[test]
    fn external_tag_ids_do_not_become_output_positions() {
        let raw = "tag_id,name,category,count\n\
6179,1girl,0,100\n\
3134,hatsune_miku,4,50\n\
9999999,explicit,9,10\n";
        let entries = parse_wd_tags_csv(raw).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries.iter().map(|entry| entry.index).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(entries[0].category, CATEGORY_GENERAL);
        assert_eq!(entries[1].category, CATEGORY_CHARACTER);
        assert_eq!(entries[2].category, CATEGORY_RATING);
    }

    #[test]
    fn numeric_categories_drive_thresholds_and_rating_classification() {
        let raw = "tag_id,name,category,count\n\
100,1girl,0,1\n\
200,hatsune_miku,4,1\n\
300,solo,0,1\n\
9999999,explicit,9,1\n";
        let vocab = parse_wd_tags_csv(raw).unwrap();
        let mut pack = manifest();
        pack.rating_indices = vec![3, 4, 5, 6];
        let scores = vec![0.5, 0.5, 0.2, 0.9, 0.0, 0.0, 0.0];
        let tagger = PackTagger::new(MockBackend::new(scores.clone()), pack, vocab).unwrap();

        let output = tagger.predict(&scores).unwrap();
        assert_eq!(
            output
                .tags
                .iter()
                .map(|tag| tag.name.as_str())
                .collect::<Vec<_>>(),
            ["1girl"]
        );
        assert_eq!(output.content_rating, ContentRating::Explicit);
    }

    #[test]
    fn rejects_malformed_vocabularies() {
        assert!(parse_wd_tags_csv("0,cat,general\nnot-an-id,dog,general\n").is_err());
        assert!(parse_wd_tags_csv("0,\"unterminated,general\n").is_err());
        assert!(parse_wd_tags_csv("0\n").is_err());
        assert!(parse_wd_tags_csv("0,   ,general\n").is_err());
    }

    #[test]
    fn manifest_round_trips_through_json() {
        let json = r#"{
            "model_id": "test-pack",
            "model_path": "models/tagger.onnx",
            "tags_csv_path": "models/tags.csv",
            "input_size": 448,
            "general_threshold": 0.35,
            "character_threshold": 0.85,
            "rating_indices": [4, 5, 6, 7]
        }"#;
        let parsed: TagPackManifest = serde_json::from_str(json).unwrap();
        assert_eq!(parsed, manifest());
        assert_eq!(parsed.max_rating_index(), 7);
        let reencoded = serde_json::to_string(&parsed).unwrap();
        assert_eq!(
            serde_json::from_str::<TagPackManifest>(&reencoded).unwrap(),
            manifest()
        );
    }

    #[test]
    fn manifest_validation_rejects_unusable_values() {
        let mut bad = manifest();
        bad.general_threshold = 1.5;
        assert!(bad.validate().is_err());

        let mut bad = manifest();
        bad.character_threshold = f32::NAN;
        assert!(bad.validate().is_err());

        let mut bad = manifest();
        bad.rating_indices = vec![4, 5, 6];
        assert!(bad.validate().is_err());

        let mut bad = manifest();
        bad.rating_indices = vec![4, 4, 6, 7];
        assert!(bad.validate().is_err());

        let mut bad = manifest();
        bad.input_size = 0;
        assert!(bad.validate().is_err());

        let mut bad = manifest();
        bad.model_id = "  ".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn pack_tagger_applies_thresholds_and_sorts_by_confidence() {
        let scores = vec![0.90, 0.35, 0.86, 0.3499, 0.02, 0.90, 0.05, 0.03];
        let tagger = PackTagger::new(MockBackend::new(scores), manifest(), vocab()).unwrap();

        let output = tagger.tag_image(Path::new("/library/item.png")).unwrap();

        assert_eq!(output.model_id, "test-pack");
        let names: Vec<&str> = output.tags.iter().map(|tag| tag.name.as_str()).collect();
        assert_eq!(names, ["1girl", "hatsune miku", "solo"]);
        assert_eq!(output.tags[0].confidence, 0.90);
        assert_eq!(output.tags[1].category, CATEGORY_CHARACTER);
        assert_eq!(output.content_rating, ContentRating::Suggestive);
        assert_eq!(
            tagger.backend().calls(),
            [(PathBuf::from("/library/item.png"), 448)]
        );
    }

    #[test]
    fn character_threshold_is_independent_of_general_threshold() {
        let scores = vec![0.5, 0.5, 0.84, 0.5, 0.9, 0.01, 0.01, 0.01];
        let tagger = PackTagger::new(MockBackend::new(scores), manifest(), vocab()).unwrap();
        let output = tagger.predict(&tagger.backend().scores).unwrap();
        assert!(output.tags.iter().all(|tag| tag.name != "hatsune miku"));
        assert_eq!(output.content_rating, ContentRating::Safe);
    }

    #[test]
    fn maps_rating_argmax_to_content_rating() {
        let scores_for = |rating: usize| {
            let mut scores = vec![0.0; 8];
            scores[4 + rating] = 0.8;
            scores
        };
        let expected = [
            ContentRating::Safe,
            ContentRating::Suggestive,
            ContentRating::Suggestive,
            ContentRating::Explicit,
        ];
        for (position, rating) in expected.into_iter().enumerate() {
            let tagger =
                PackTagger::new(MockBackend::new(scores_for(position)), manifest(), vocab())
                    .unwrap();
            assert_eq!(
                tagger
                    .predict(&scores_for(position))
                    .unwrap()
                    .content_rating,
                rating
            );
        }

        let tagger = PackTagger::new(MockBackend::new(vec![0.0; 8]), manifest(), vocab()).unwrap();
        assert_eq!(
            tagger.predict(&[0.0; 8]).unwrap().content_rating,
            ContentRating::Unrated
        );
    }

    #[test]
    fn rating_labels_win_over_pack_order() {
        let mut entries = vocab();
        entries.extend([
            TagVocabEntry {
                index: 4,
                name: "explicit".into(),
                category: CATEGORY_RATING.into(),
            },
            TagVocabEntry {
                index: 5,
                name: "general".into(),
                category: CATEGORY_RATING.into(),
            },
            TagVocabEntry {
                index: 6,
                name: "questionable".into(),
                category: CATEGORY_RATING.into(),
            },
            TagVocabEntry {
                index: 7,
                name: "sensitive".into(),
                category: CATEGORY_RATING.into(),
            },
        ]);
        let scores = vec![0.1, 0.1, 0.1, 0.1, 0.02, 0.8, 0.1, 0.05];
        let tagger =
            PackTagger::new(MockBackend::new(scores.clone()), manifest(), entries).unwrap();
        let output = tagger.predict(&scores).unwrap();
        assert_eq!(output.content_rating, ContentRating::Safe);
        assert!(
            output
                .tags
                .iter()
                .all(|tag| tag.category != CATEGORY_RATING)
        );
    }

    #[test]
    fn predict_rejects_short_score_vectors() {
        let tagger = PackTagger::new(MockBackend::new(vec![0.5; 6]), manifest(), vocab()).unwrap();
        assert!(tagger.predict(&[0.5; 5]).is_err());
        assert!(tagger.predict(&[0.5; 7]).is_err());

        let mut sparse = vocab();
        sparse.push(TagVocabEntry {
            index: 8,
            name: "sparse".into(),
            category: CATEGORY_GENERAL.into(),
        });
        let tagger = PackTagger::new(MockBackend::new(vec![0.5; 9]), manifest(), sparse).unwrap();
        assert!(tagger.predict(&[0.5; 8]).is_err());
        assert!(tagger.predict(&[0.5; 9]).is_ok());
    }

    #[test]
    fn new_rejects_duplicate_or_empty_vocabularies() {
        let mut duplicates = vocab();
        duplicates[1].index = 0;
        assert!(PackTagger::new(MockBackend::new(vec![0.5; 8]), manifest(), duplicates).is_err());
        assert!(PackTagger::new(MockBackend::new(vec![0.5; 8]), manifest(), vec![]).is_err());
        assert!(
            PackTagger::new(
                MockBackend::new(vec![0.5; 8]),
                manifest(),
                vec![TagVocabEntry {
                    index: 0,
                    name: String::new(),
                    category: CATEGORY_GENERAL.into(),
                }]
            )
            .is_err()
        );
    }

    #[test]
    fn loads_manifest_and_relative_vocabulary_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let csv_path = dir.path().join("tags.csv");
        std::fs::write(&csv_path, CSV).unwrap();
        let manifest_path = dir.path().join("manifest.json");
        std::fs::write(
            &manifest_path,
            r#"{
                "model_id": "disk-pack",
                "model_path": "tagger.onnx",
                "tags_csv_path": "tags.csv",
                "input_size": 384,
                "general_threshold": 0.3,
                "character_threshold": 0.8,
                "rating_indices": [5, 6, 7, 8]
            }"#,
        )
        .unwrap();

        let scores = vec![0.9, 0.2, 0.1, 0.1, 0.1, 0.95, 0.01, 0.01, 0.01];
        let tagger = PackTagger::load(MockBackend::new(scores), &manifest_path).unwrap();
        assert_eq!(tagger.model_id(), "disk-pack");
        assert_eq!(tagger.vocab().len(), 5);

        let output = tagger.tag_image(Path::new("/library/a.png")).unwrap();
        assert_eq!(output.tags.len(), 1);
        assert_eq!(output.tags[0].name, "1girl");
        assert_eq!(output.content_rating, ContentRating::Safe);
        assert_eq!(
            tagger.backend().calls(),
            [(PathBuf::from("/library/a.png"), 384)]
        );
    }

    fn output(rating: ContentRating) -> TaggerOutput {
        TaggerOutput {
            model_id: "test-pack".into(),
            tags: vec![
                PredictedTag {
                    name: "perfect".into(),
                    category: CATEGORY_GENERAL.into(),
                    confidence: 1.0,
                },
                PredictedTag {
                    name: "not in library".into(),
                    category: CATEGORY_GENERAL.into(),
                    confidence: 0.99,
                },
                PredictedTag {
                    name: "1girl".into(),
                    category: CATEGORY_GENERAL.into(),
                    confidence: 0.8712,
                },
                PredictedTag {
                    name: "1 girl".into(),
                    category: CATEGORY_GENERAL.into(),
                    confidence: 0.5,
                },
                PredictedTag {
                    name: "solo".into(),
                    category: CATEGORY_GENERAL.into(),
                    confidence: 0.35,
                },
            ],
            content_rating: rating,
        }
    }

    fn lookup() -> HashMap<String, TagId> {
        HashMap::from([
            ("1girl".to_string(), TagId(10)),
            ("1 girl".to_string(), TagId(10)),
            ("solo".to_string(), TagId(11)),
            ("perfect".to_string(), TagId(12)),
        ])
    }

    #[test]
    fn change_ops_carry_suggestion_provenance_and_bps() {
        let ops = tagger_output_to_change_ops(
            ItemId(7),
            &output(ContentRating::Suggestive),
            &lookup(),
            1_700_000_000_000,
        );

        assert_eq!(ops.len(), 4);
        match &ops[0] {
            ChangeOp::AddTag {
                item_id,
                tag_id,
                suggested,
                provenance,
            } => {
                assert_eq!(*item_id, ItemId(7));
                assert_eq!(*tag_id, TagId(12));
                assert!(*suggested);
                assert_eq!(provenance.source, "ai:test-pack");
                assert_eq!(provenance.updated_at_ms, 1_700_000_000_000);
                assert_eq!(provenance.confidence_bps, Some(10_000));
            }
            other => panic!("expected AddTag, got {other:?}"),
        }
        match &ops[1] {
            ChangeOp::AddTag {
                tag_id, provenance, ..
            } => {
                assert_eq!(*tag_id, TagId(10));
                assert_eq!(provenance.confidence_bps, Some(8712));
            }
            other => panic!("expected AddTag, got {other:?}"),
        }
        match &ops[2] {
            ChangeOp::AddTag {
                tag_id, provenance, ..
            } => {
                assert_eq!(*tag_id, TagId(11));
                assert_eq!(provenance.confidence_bps, Some(3500));
            }
            other => panic!("expected AddTag, got {other:?}"),
        }
        assert_eq!(
            ops[3],
            ChangeOp::SetContentRating {
                item_id: ItemId(7),
                rating: ContentRating::Suggestive,
            }
        );
    }

    #[test]
    fn change_ops_skip_unrated_and_already_prefixed_sources() {
        let mut unrated = output(ContentRating::Unrated);
        unrated.model_id = "ai:test-pack".into();
        let ops = tagger_output_to_change_ops(ItemId(1), &unrated, &lookup(), 0);
        assert_eq!(ops.len(), 3);
        assert!(matches!(
            &ops[0],
            ChangeOp::AddTag { provenance, .. } if provenance.source == "ai:test-pack"
        ));
        assert!(
            ops.iter()
                .all(|op| !matches!(op, ChangeOp::SetContentRating { .. }))
        );
    }

    #[test]
    fn change_ops_ignore_non_finite_confidence() {
        let out = TaggerOutput {
            model_id: "test-pack".into(),
            tags: vec![PredictedTag {
                name: "solo".into(),
                category: CATEGORY_GENERAL.into(),
                confidence: f32::NAN,
            }],
            content_rating: ContentRating::Safe,
        };
        let ops = tagger_output_to_change_ops(ItemId(2), &out, &lookup(), 5);
        assert!(matches!(
            &ops[0],
            ChangeOp::AddTag { provenance, .. } if provenance.confidence_bps == Some(0)
        ));
    }

    #[test]
    fn content_rating_labels_cover_vendor_variants() {
        assert_eq!(
            content_rating_from_label("General"),
            Some(ContentRating::Safe)
        );
        assert_eq!(
            content_rating_from_label("questionable"),
            Some(ContentRating::Suggestive)
        );
        assert_eq!(
            content_rating_from_label(" explicit "),
            Some(ContentRating::Explicit)
        );
        assert_eq!(content_rating_from_label("unknown"), None);
    }
}
