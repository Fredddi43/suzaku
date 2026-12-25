//! The autotagger's editable tuning: what the Autotagger panel reads and writes.
//!
//! One JSON file, `<install>/data/config/tagger.json` (the tagger's `runner_config.py` applies it over its shipped
//! tables when a pass starts and refuses an invalid file). The git-tracked `vocab_data/` is never rewritten. Everything
//! here is plain data and blocking file IO: the panel runs it on a worker thread, never on the UI thread.
//!
//! - [`TaggerConfig`]: thresholds per WD tag group, the photo bonus, character thresholds, disabled groups, the
//!   EMIT / ADMIT / DROP policy per WD label, folder rules, malformation thresholds per head.
//! - [`TaggerInfo`]: what `run.cmd runner_info.py` prints (shipped defaults, groups, malformation heads).
//! - [`validate`] mirrors the tagger's own checks, so a bad value is caught in the panel, not by a failed pass.
//! - [`save`] keeps a timestamped backup of what it replaces and writes atomically.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;
const BACKUPS_KEPT: usize = 20;
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

/// What the tagger does with a WD label. Only `Drop` changes what is written: `Emit` and `Admit` are both written (the
/// vocabulary file marks which labels came from the original tag set and which were admitted later).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Policy {
    Emit,
    Admit,
    Drop,
}

impl Policy {
    pub const ALL: [Policy; 3] = [Policy::Emit, Policy::Admit, Policy::Drop];

    pub fn label(self) -> &'static str {
        match self {
            Self::Emit => "Emit",
            Self::Admit => "Admit",
            Self::Drop => "Drop",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "EMIT" => Some(Self::Emit),
            "ADMIT" => Some(Self::Admit),
            "DROP" => Some(Self::Drop),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CharacterThresholds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixai: Option<f64>,
}

impl CharacterThresholds {
    fn is_empty(&self) -> bool {
        self.wd.is_none() && self.pixai.is_none()
    }
}

/// A folder name (normalised: lower case, no punctuation noise) that stands for a Character tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRule {
    pub key: String,
    pub character: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderRules {
    /// Shipped rules (by key) that no longer apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_keys: Vec<String>,
    /// Rules added on top of the shipped ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<FolderRule>,
}

impl FolderRules {
    fn is_empty(&self) -> bool {
        self.disabled_keys.is_empty() && self.added.is_empty()
    }
}

/// The overrides file. Missing sections / values mean "the shipped default".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaggerConfig {
    #[serde(default = "version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thresholds: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo_bonus: Option<f64>,
    #[serde(default, skip_serializing_if = "CharacterThresholds::is_empty")]
    pub character_threshold: CharacterThresholds,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub label_policy: BTreeMap<String, Policy>,
    #[serde(default, skip_serializing_if = "FolderRules::is_empty")]
    pub folder_rules: FolderRules,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub malform: BTreeMap<String, f64>,
}

fn version() -> u32 {
    CONFIG_VERSION
}

impl Default for TaggerConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            thresholds: BTreeMap::new(),
            photo_bonus: None,
            character_threshold: CharacterThresholds::default(),
            disabled_groups: Vec::new(),
            label_policy: BTreeMap::new(),
            folder_rules: FolderRules::default(),
            malform: BTreeMap::new(),
        }
    }
}

impl TaggerConfig {
    /// Nothing overridden at all.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn group_enabled(&self, group: &str) -> bool {
        !self.disabled_groups.iter().any(|g| g == group)
    }

    pub fn set_group_enabled(&mut self, group: &str, enabled: bool) {
        self.disabled_groups.retain(|g| g != group);
        if !enabled {
            self.disabled_groups.push(group.to_string());
            self.disabled_groups.sort();
        }
    }

    /// Sets an override; a value equal to the shipped default removes it, so the file holds only real changes.
    pub fn set_threshold(&mut self, group: &str, value: f64, default: Option<f64>) {
        let value = round3(value);
        if default.is_some_and(|d| (d - value).abs() < 1e-9) {
            self.thresholds.remove(group);
        } else {
            self.thresholds.insert(group.to_string(), value);
        }
    }

    pub fn set_malform(&mut self, head: &str, value: f64, default: Option<f64>) {
        let value = round3(value);
        if default.is_some_and(|d| (d - value).abs() < 1e-9) {
            self.malform.remove(head);
        } else {
            self.malform.insert(head.to_string(), value);
        }
    }

    pub fn set_policy(&mut self, label: &str, policy: Policy, shipped: Policy) {
        if policy == shipped {
            self.label_policy.remove(label);
        } else {
            self.label_policy.insert(label.to_string(), policy);
        }
    }
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

// ── What the tagger reports ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct InfoDefaults {
    pub thresholds: BTreeMap<String, f64>,
    pub photo_bonus: f64,
    pub character_threshold: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MalformHead {
    pub tag: String,
    pub default: f64,
}

/// `run.cmd runner_info.py`'s output.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TaggerInfo {
    pub version: u32,
    pub config_path: String,
    pub groups: Vec<String>,
    pub content_groups: Vec<String>,
    pub defaults: InfoDefaults,
    pub malform: BTreeMap<String, MalformHead>,
    pub malform_off: f64,
}

impl TaggerInfo {
    pub fn parse(json: &str) -> Result<Self, String> {
        let info: TaggerInfo = serde_json::from_str(json)
            .map_err(|e| format!("The tagger's info is not valid JSON: {e}"))?;
        if info.version == 0 || info.groups.is_empty() {
            return Err("The tagger's info is incomplete".to_string());
        }
        Ok(info)
    }

    /// The `runner_info.py` JSON is the last line starting with `{` (imports may print warnings first).
    pub fn parse_output(output: &str) -> Result<Self, String> {
        let line = output
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .ok_or("The tagger printed no info")?;
        Self::parse(line.trim())
    }
}

/// One WD label of `vocab_data/wd_label_policy.tsv`.
#[derive(Debug, Clone, PartialEq)]
pub struct Label {
    pub raw: String,
    pub category: String,
    pub status: String,
    pub library_count: u64,
}

impl Label {
    /// The shipped policy (`RATING` rows have none of the three: they are never edited).
    pub fn shipped(&self) -> Option<Policy> {
        Policy::parse(&self.status)
    }

    /// The label as the library spells it.
    pub fn pretty(&self) -> String {
        self.raw.replace('_', " ")
    }
}

/// Parses the policy table. Rows that are not `raw_name\tcategory\tstatus\t…` are skipped.
pub fn parse_labels(tsv: &str) -> Vec<Label> {
    tsv.lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let raw = cols.next()?.trim().to_string();
            let category = cols.next()?.trim().to_string();
            let status = cols.next()?.trim().to_string();
            let library_count = cols.next().and_then(|c| c.trim().parse().ok()).unwrap_or(0);
            (!raw.is_empty()).then_some(Label {
                raw,
                category,
                status,
                library_count,
            })
        })
        .collect()
}

/// WD labels that can be edited here: general tags (characters and ratings are governed by thresholds, not by this table).
pub fn editable_labels(all: &[Label]) -> Vec<&Label> {
    all.iter()
        .filter(|l| l.category == "general" && l.shipped().is_some())
        .collect()
}

// ── Validation ───────────────────────────────────────────────────────────────────────────────

/// Every problem of `cfg`, in words; empty = valid. `info` and `labels` (when known) are the lists the tagger checks against.
pub fn validate(
    cfg: &TaggerConfig,
    info: Option<&TaggerInfo>,
    labels: Option<&[Label]>,
) -> Vec<String> {
    let mut errs = Vec::new();
    let in_range = |v: f64, lo: f64, hi: f64| v.is_finite() && (lo..=hi).contains(&v);
    if cfg.version != CONFIG_VERSION {
        errs.push(format!(
            "Config version {} is not supported (this app writes {CONFIG_VERSION})",
            cfg.version
        ));
    }
    for (g, v) in &cfg.thresholds {
        if !in_range(*v, 0.0, 1.0) {
            errs.push(format!("Threshold for \"{g}\" must be between 0 and 1"));
        }
        if let Some(info) = info
            && !info.content_groups.contains(g)
        {
            errs.push(format!("\"{g}\" is not a tag group with a threshold"));
        }
    }
    if let Some(v) = cfg.photo_bonus
        && !in_range(v, 0.0, 0.5)
    {
        errs.push("Photo bonus must be between 0 and 0.5".to_string());
    }
    for (name, v) in [
        ("WD", cfg.character_threshold.wd),
        ("PixAI", cfg.character_threshold.pixai),
    ] {
        if let Some(v) = v
            && !in_range(v, 0.0, 1.0)
        {
            errs.push(format!(
                "{name} character threshold must be between 0 and 1"
            ));
        }
    }
    if let Some(info) = info {
        for g in &cfg.disabled_groups {
            if !info.groups.contains(g) {
                errs.push(format!("\"{g}\" is not a tag group"));
            }
        }
        for h in cfg.malform.keys() {
            if !info.malform.contains_key(h) {
                errs.push(format!("\"{h}\" is not a malformation check"));
            }
        }
    }
    for (h, v) in &cfg.malform {
        if !in_range(*v, 0.0, 2.0) {
            errs.push(format!(
                "Malformation threshold for \"{h}\" must be between 0 and 2 (above 1 = off)"
            ));
        }
    }
    if let Some(labels) = labels {
        let known: BTreeSet<&str> = labels.iter().map(|l| l.raw.as_str()).collect();
        for l in cfg.label_policy.keys() {
            if !known.contains(l.as_str()) {
                errs.push(format!("\"{l}\" is not a WD label"));
            }
        }
    }
    for r in &cfg.folder_rules.added {
        if r.key.trim().is_empty() || r.character.trim().is_empty() {
            errs.push("A folder rule needs a folder name and a character".to_string());
        } else if normalize_folder_key(&r.key) != r.key {
            errs.push(format!(
                "Folder rule \"{}\" is not in its normal form (\"{}\")",
                r.key,
                normalize_folder_key(&r.key)
            ));
        }
    }
    errs.dedup();
    errs.truncate(20);
    errs
}

/// The tagger's `folder_match.norm`: `_` and dashes to plain forms, whitespace collapsed, lower case, a trailing `(…)` dropped.
pub fn normalize_folder_key(s: &str) -> String {
    let s: String = s.replace('_', " ").replace(['–', '—'], "-");
    let s = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let s = s.trim();
    if s.ends_with(')')
        && let Some(open) = s.rfind('(')
        && !s[open + 1..s.len() - 1].contains(['(', ')'])
    {
        return s[..open].trim().to_string();
    }
    s.to_string()
}

// ── Files ────────────────────────────────────────────────────────────────────────────────────

pub fn config_path(install_root: &Path) -> PathBuf {
    install_root.join("data").join("config").join("tagger.json")
}

fn backups_dir(install_root: &Path) -> PathBuf {
    install_root.join("data").join("config").join("backups")
}

/// The saved config, or the default when there is none. A file that is not valid for this app is an error and is left as it is.
pub fn load(install_root: &Path) -> Result<TaggerConfig, String> {
    let path = config_path(install_root);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(TaggerConfig::default()),
        Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(format!("{} is not a regular config file", path.display()));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "{} could not be read ({e}). It was left untouched; fix or remove it.",
            path.display()
        )
    })
}

/// Validates and saves `cfg`. The file it replaces is copied to `data/config/backups/` first. Returns the backup's path, if any.
pub fn save(
    install_root: &Path,
    cfg: &TaggerConfig,
    info: Option<&TaggerInfo>,
    labels: Option<&[Label]>,
) -> Result<Option<PathBuf>, String> {
    let errs = validate(cfg, info, labels);
    if !errs.is_empty() {
        return Err(errs.join("; "));
    }
    let path = config_path(install_root);
    let dir = path.parent().ok_or("No config folder")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    let mut backup = None;
    if path.is_file() {
        let bdir = backups_dir(install_root);
        std::fs::create_dir_all(&bdir)
            .map_err(|e| format!("Cannot create {}: {e}", bdir.display()))?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
        let target = bdir.join(format!("tagger-{stamp}.json"));
        std::fs::copy(&path, &target)
            .map_err(|e| format!("Cannot back up the current config: {e}"))?;
        prune_backups(&bdir);
        backup = Some(target);
    }
    let mut json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    json.push('\n');
    phoenix_core::atomic_fs::write(
        &path,
        json.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::DURABLE,
    )
    .map_err(|e| format!("Cannot replace {}: {e}", path.display()))?;
    Ok(backup)
}

fn prune_backups(dir: &Path) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tagger-") && n.ends_with(".json"))
        })
        .collect();
    files.sort();
    while files.len() > BACKUPS_KEPT {
        let _ = std::fs::remove_file(files.remove(0));
    }
}

/// The backups, newest first.
#[cfg(test)]
pub fn list_backups(install_root: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(backups_dir(install_root)) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = read
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files.reverse();
    files
}

/// Reads the label policy table of an install (`src/eagle-autotag/vocab_data/wd_label_policy.tsv`).
pub fn read_labels(install_root: &Path) -> Result<Vec<Label>, String> {
    let path = install_root
        .join("src")
        .join("eagle-autotag")
        .join("vocab_data")
        .join("wd_label_policy.tsv");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let labels = parse_labels(&text);
    if labels.is_empty() {
        return Err(format!("{} has no labels", path.display()));
    }
    Ok(labels)
}

/// Shipped folder rules (`folder_char.tsv`): `(key, character, precision, support)`.
pub fn read_folder_rules(install_root: &Path) -> Vec<(String, String, f64, u64)> {
    let path = install_root
        .join("src")
        .join("eagle-autotag")
        .join("vocab_data")
        .join("folder_char.tsv");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let mut c = l.split('\t');
            let key = c.next()?.to_string();
            let character = c.next()?.to_string();
            let precision = c.next().and_then(|p| p.parse().ok()).unwrap_or(0.0);
            let support = c.next().and_then(|p| p.parse().ok()).unwrap_or(0);
            (!key.is_empty()).then_some((key, character, precision, support))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> TaggerInfo {
        TaggerInfo::parse(
            r#"{"version":1,"config_path":"x","groups":["Medium","Rating","Clothing","Style","Count"],
                "content_groups":["Clothing","Count","Style"],
                "defaults":{"thresholds":{"Clothing":0.405,"Count":0.52,"Style":0.48},"photo_bonus":0.075,"character_threshold":{"wd":0.85,"pixai":0.85}},
                "malform":{"clone":{"tag":"ai: duplicated","default":0.95},"hands":{"tag":"ai: bad hands","default":1.01}},"malform_off":1.01,"overrides":{}}"#,
        )
        .unwrap()
    }

    fn labels() -> Vec<Label> {
        parse_labels(
            "raw_name\tcategory\tstatus\tlibrary_count\tfires_in_sample\nlong_hair\tgeneral\tEMIT\t500\t3\nsolo\tgeneral\tADMIT\t10\t1\nnsfw_thing\tgeneral\tDROP\t0\t0\ngeneral\trating\tRATING\t0\t0\n2b\tcharacter\tEMIT\t5\t0\n",
        )
    }

    #[test]
    fn labels_parse_and_only_general_ones_are_editable() {
        let l = labels();
        assert_eq!(l.len(), 5);
        assert_eq!(editable_labels(&l).len(), 3);
        assert_eq!(l[0].pretty(), "long hair");
        assert_eq!(l[0].shipped(), Some(Policy::Emit));
        assert_eq!(l[3].shipped(), None, "RATING rows have no editable policy");
    }

    #[test]
    fn serialises_only_real_changes_in_the_shape_the_tagger_reads() {
        let mut c = TaggerConfig::default();
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"version":1}"#);
        let i = info();
        c.set_threshold(
            "Clothing",
            0.43,
            i.defaults.thresholds.get("Clothing").copied(),
        );
        c.set_threshold("Count", 0.52, i.defaults.thresholds.get("Count").copied()); // equals the default: not stored
        c.set_group_enabled("Style", false);
        c.set_policy("long_hair", Policy::Drop, Policy::Emit);
        c.folder_rules.added.push(FolderRule {
            key: "foo".into(),
            character: "Foo".into(),
        });
        c.malform.insert("hands".into(), 0.7);
        c.photo_bonus = Some(0.1);
        c.character_threshold.wd = Some(0.9);
        let v: serde_json::Value = serde_json::to_value(&c).unwrap();
        assert_eq!(v["thresholds"], serde_json::json!({"Clothing": 0.43}));
        assert_eq!(v["disabled_groups"], serde_json::json!(["Style"]));
        assert_eq!(v["label_policy"], serde_json::json!({"long_hair": "DROP"}));
        assert_eq!(
            v["folder_rules"],
            serde_json::json!({"added": [{"key": "foo", "character": "Foo"}]})
        );
        assert_eq!(v["character_threshold"], serde_json::json!({"wd": 0.9}));
        assert_eq!(v["malform"], serde_json::json!({"hands": 0.7}));
        assert!(validate(&c, Some(&i), Some(&labels())).is_empty());
    }

    #[test]
    fn setting_a_value_back_to_the_default_or_the_shipped_policy_removes_the_override() {
        let mut c = TaggerConfig::default();
        c.set_threshold("Clothing", 0.5, Some(0.405));
        c.set_threshold("Clothing", 0.405, Some(0.405));
        assert!(c.thresholds.is_empty());
        c.set_policy("solo", Policy::Drop, Policy::Admit);
        c.set_policy("solo", Policy::Admit, Policy::Admit);
        assert!(c.label_policy.is_empty());
        c.set_group_enabled("Style", false);
        c.set_group_enabled("Style", true);
        assert!(c.is_default());
    }

    #[test]
    fn validation_catches_what_the_tagger_would_refuse() {
        let i = info();
        let l = labels();
        let mut c = TaggerConfig::default();
        c.thresholds.insert("Nope".into(), 0.5);
        c.thresholds.insert("Clothing".into(), 1.5);
        c.photo_bonus = Some(0.9);
        c.character_threshold.pixai = Some(f64::NAN);
        c.disabled_groups.push("Ghost".into());
        c.malform.insert("bogus".into(), 0.5);
        c.malform.insert("hands".into(), 3.0);
        c.label_policy.insert("not_a_label".into(), Policy::Drop);
        c.folder_rules.added.push(FolderRule {
            key: "Foo (x)".into(),
            character: "Foo".into(),
        });
        c.folder_rules.added.push(FolderRule {
            key: "".into(),
            character: "Foo".into(),
        });
        let errs = validate(&c, Some(&i), Some(&l));
        for needle in [
            "\"Nope\"",
            "\"Clothing\" must",
            "Photo bonus",
            "PixAI",
            "\"Ghost\"",
            "\"bogus\"",
            "\"hands\"",
            "\"not_a_label\"",
            "normal form",
            "needs a folder name",
        ] {
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "missing {needle}: {errs:?}"
            );
        }
        c.version = 2;
        assert!(
            validate(&c, None, None)
                .iter()
                .any(|e| e.contains("version"))
        );
    }

    #[test]
    fn folder_keys_normalise_like_the_tagger() {
        assert_eq!(normalize_folder_key("  Hu_Tao  (Genshin) "), "hu tao");
        assert_eq!(normalize_folder_key("2B"), "2b");
        assert_eq!(normalize_folder_key("A  –  B"), "a - b");
        assert_eq!(normalize_folder_key("Re:Zero (x (y))"), "re:zero (x (y))");
    }

    #[test]
    fn round_trip_with_backup_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let i = info();
        let l = labels();
        // No file yet: the default, and the first save makes no backup.
        assert!(load(root).unwrap().is_default());
        let mut c = TaggerConfig::default();
        c.set_threshold("Clothing", 0.45, Some(0.405));
        assert_eq!(save(root, &c, Some(&i), Some(&l)).unwrap(), None);
        assert_eq!(load(root).unwrap(), c);
        // The next save backs up what it replaces.
        c.set_group_enabled("Style", false);
        let backup = save(root, &c, Some(&i), Some(&l)).unwrap().expect("backup");
        let old: TaggerConfig = serde_json::from_slice(&std::fs::read(&backup).unwrap()).unwrap();
        assert_eq!(old.thresholds.get("Clothing"), Some(&0.45));
        assert!(old.disabled_groups.is_empty());
        assert_eq!(load(root).unwrap(), c);
        // No temp file is left behind.
        assert!(
            std::fs::read_dir(config_path(root).parent().unwrap())
                .unwrap()
                .flatten()
                .all(|e| !phoenix_core::atomic_fs::is_temp_name(&e.file_name().to_string_lossy()))
        );
        // Backups are bounded.
        for k in 0..30 {
            std::fs::write(
                backups_dir(root).join(format!("tagger-2000010{k:02}-000000.000.json")),
                "{}",
            )
            .unwrap();
        }
        save(root, &c, Some(&i), Some(&l)).unwrap();
        assert!(list_backups(root).len() <= BACKUPS_KEPT);
    }

    #[test]
    fn an_invalid_config_is_never_written_and_a_foreign_file_is_never_overwritten_by_load() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut c = TaggerConfig::default();
        c.thresholds.insert("Clothing".into(), 2.0);
        let err = save(root, &c, Some(&info()), None).unwrap_err();
        assert!(err.contains("between 0 and 1"));
        assert!(!config_path(root).exists());
        // A file with keys this app does not know (a newer tagger) is an error, left as it is.
        std::fs::create_dir_all(config_path(root).parent().unwrap()).unwrap();
        std::fs::write(config_path(root), r#"{"version":1,"future_key":true}"#).unwrap();
        assert!(load(root).unwrap_err().contains("left untouched"));
        assert_eq!(
            std::fs::read_to_string(config_path(root)).unwrap(),
            r#"{"version":1,"future_key":true}"#
        );
    }

    #[test]
    fn info_output_may_have_warnings_before_the_json() {
        let json =
            r#"{"version":1,"groups":["A"],"content_groups":["A"],"defaults":{},"malform":{}}"#;
        let out = format!("some warning\nanother\n{json}\n");
        assert_eq!(TaggerInfo::parse_output(&out).unwrap().groups, vec!["A"]);
        assert!(TaggerInfo::parse_output("nothing here").is_err());
        assert!(TaggerInfo::parse("{}").is_err());
    }

    #[test]
    fn shipped_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let vd = dir.path().join("src/eagle-autotag/vocab_data");
        std::fs::create_dir_all(&vd).unwrap();
        std::fs::write(vd.join("wd_label_policy.tsv"), "raw_name\tcategory\tstatus\tlibrary_count\tfires_in_sample\nsolo\tgeneral\tEMIT\t1\t1\n").unwrap();
        std::fs::write(
            vd.join("folder_char.tsv"),
            "key\tcharacter\tprecision\tsupport\thits\n2b\t2b\t1.0000\t1882\t1882\n",
        )
        .unwrap();
        assert_eq!(read_labels(dir.path()).unwrap().len(), 1);
        assert_eq!(
            read_folder_rules(dir.path()),
            vec![("2b".into(), "2b".into(), 1.0, 1882)]
        );
        assert!(read_labels(&dir.path().join("missing")).is_err());
    }
}
