//! Scale and parity integration suite for the Eagle adopt -> export round trip (W4-02).
//!
//! Synthesizes a 2,500-item Eagle library into a `tempfile::tempdir()` with a three-level
//! nested folder tree, tag groups, Unicode/Japanese item and folder names, video items with
//! fractional durations, proportional palettes, unknown extra keys, trashed items and five
//! intentionally corrupt `.info` directories. It then adopts the library through the public
//! scanner/parser surface (`EagleScanner::scan_parallel`, `parse_root_metadata_file`,
//! `flatten_root_metadata`, `parse_item_metadata_bytes`, `to_phoenix_item`), exports it in
//! every `ExportMode`, and re-adopts each result to prove lossless metadata parity (D1, D19).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use phoenix_core::{Folder, FolderId, Item, ItemId, MediaKind, TagGroup, TagId};
use phoenix_eagle::parser::{
    EagleItemMetadata, EaglePaletteEntry, parse_item_metadata_bytes, to_phoenix_item,
};
use phoenix_eagle::root_meta::{flatten_root_metadata, parse_root_metadata_file};
use phoenix_eagle::{
    AdoptProgress, DefaultEagleExporter, EagleExporter, EagleLibraryMetadata, EagleScanner,
    ExportMode,
};
use serde_json::{Map, Value, json};
use tempfile::tempdir;

/// Items in the synthesized library (the task's 2,500-item scale target).
const ITEM_COUNT: usize = 2_500;
/// Corrupt `.info` directories: three missing `metadata.json`, two invalid JSON.
const CORRUPT_DIRS: usize = 5;
/// Fixed import timestamp so scalar `Provenance` fields stay comparable.
const IMPORT_TS_MS: i64 = 1_700_000_000_000;

/// `(group name, tags, color token)` — one unknown color token is included to prove
/// tolerant normalization on flatten while the raw token still round-trips on export.
const TAG_GROUPS: [(&str, &[&str], &str); 3] = [
    ("メディア種別", &["ネコ", "招き猫", "映像"], "blue"),
    ("状態", &["高品質", "ループ", "未整理"], "#00BCD4"),
    ("言語", &["日本語", "Ünïcödé"], "teal"),
];

const PALETTE_RGB: [[u8; 3]; 6] = [
    [20, 184, 166],
    [255, 205, 210],
    [33, 33, 33],
    [250, 250, 250],
    [244, 67, 54],
    [63, 81, 181],
];

const PALETTE_PERCENTAGES: [f32; 6] = [42.0, 11.0, 47.0, 25.0, 12.5, 6.25];

const NAMES: [&str; 5] = ["ネコ", "招き猫", "映像", "イラスト", "写真"];

/// A synthesized Eagle folder node: `parent` indexes into the same slice.
struct FolderSpec {
    eagle_id: String,
    name: String,
    parent: Option<usize>,
    depth: usize,
}

/// Ground truth for one synthesized Eagle item, used both to build the on-disk JSON and
/// as the independent expectation the adopted/exported metadata is compared against.
struct ItemSpec {
    eagle_id: String,
    name: String,
    ext: String,
    size: u64,
    btime: i64,
    mtime: i64,
    tags: Vec<String>,
    folders: Vec<String>,
    is_deleted: bool,
    url: String,
    annotation: String,
    width: u32,
    height: u32,
    star: Option<u8>,
    duration_ms: Option<u64>,
    palettes: Vec<([u8; 3], f32)>,
    /// Every tenth item carries original media (and a thumbnail for a subset); the rest
    /// stay metadata-only to keep the multi-export suite's I/O volume bounded.
    has_asset: bool,
    has_thumbnail: bool,
    extra: BTreeMap<String, Value>,
}

impl ItemSpec {
    /// The exact `metadata.json` object this item is serialized from.
    fn to_json(&self) -> Value {
        let mut object = json!({
            "id": &self.eagle_id,
            "name": &self.name,
            "size": self.size,
            "btime": self.btime,
            "mtime": self.mtime,
            "ext": &self.ext,
            "tags": &self.tags,
            "folders": &self.folders,
            "isDeleted": self.is_deleted,
            "url": &self.url,
            "annotation": &self.annotation,
            "width": self.width,
            "height": self.height,
            "palettes": self
                .palettes
                .iter()
                .map(|(rgb, ratio)| json!({"color": rgb, "ratio": f64::from(*ratio)}))
                .collect::<Vec<Value>>(),
        });
        let map: &mut Map<String, Value> = object
            .as_object_mut()
            .expect("item spec serializes to a JSON object");
        if let Some(star) = self.star {
            map.insert("star".to_string(), json!(star));
        }
        if let Some(ms) = self.duration_ms {
            map.insert("duration".to_string(), json!(ms as f64 / 1000.0));
        }
        for (key, value) in &self.extra {
            map.insert(key.clone(), value.clone());
        }
        object
    }
}

/// Everything adopting a library produces, kept for equality checks against re-adopts.
struct Adopted {
    root_meta: EagleLibraryMetadata,
    folders: Vec<Folder>,
    tag_groups: Vec<TagGroup>,
    items: Vec<Item>,
    tag_names: HashMap<TagId, String>,
    tag_ids: HashMap<String, TagId>,
    folder_eagle_ids: HashMap<FolderId, String>,
    eagle_folder_id_to: HashMap<String, FolderId>,
    parsed: HashMap<String, EagleItemMetadata>,
    progress: AdoptProgress,
}

#[test]
fn adopt_export_round_trip_at_2500_item_scale() {
    let dir = tempdir().expect("tempdir");
    let source = dir.path().join("Eagle.library");
    let (specs, folder_specs) = synthesize_library(&source);

    // --- 1. Adopt: scanner tolerates the five corrupt dirs, every valid item parses. ---
    let adopted = adopt(&source);
    assert_eq!(
        adopted.progress.scanned_dirs,
        (ITEM_COUNT + CORRUPT_DIRS) as u64,
        "scanner inspects every .info directory"
    );
    assert_eq!(
        adopted.progress.parsed_items, ITEM_COUNT as u64,
        "all valid items parsed"
    );
    assert_eq!(
        adopted.progress.skipped_items, CORRUPT_DIRS as u64,
        "corrupt dirs are counted, never fatal"
    );
    assert_eq!(adopted.folders.len(), folder_specs.len());
    assert_eq!(adopted.root_meta.folders.len(), 4, "four root folders");
    assert_eq!(adopted.root_meta.tags_groups.len(), TAG_GROUPS.len());
    assert_eq!(
        adopted
            .folders
            .iter()
            .filter(|folder| folder.parent_id.is_none())
            .count(),
        4,
        "flat rows expose the four roots"
    );
    assert_eq!(max_folder_depth(&adopted.folders), 3, "three-level tree");
    assert_eq!(
        adopted
            .tag_groups
            .iter()
            .map(|group| group.color_hex.as_str())
            .collect::<Vec<_>>(),
        vec!["#2196f3", "#00bcd4", "#009688"],
        "tag-group colors normalize to CSS hex"
    );
    assert_ground_truth(&adopted, &specs);

    // --- 2. Export in every mode and re-adopt each result. ---
    let exporter = DefaultEagleExporter {
        source_root: Some(source.clone()),
        tag_names: adopted.tag_names.clone(),
        folder_eagle_ids: adopted.folder_eagle_ids.clone(),
        comments: Default::default(),
        root_metadata: Some(adopted.root_meta.clone()),
    };

    let copy_root = dir.path().join("export-copy");
    let copied = exporter
        .export_library(
            &copy_root,
            ExportMode::NewFolderCopy,
            &adopted.folders,
            &adopted.items,
        )
        .expect("NewFolderCopy export");
    assert_eq!(copied, ITEM_COUNT as u64);
    assert_export_parity("NewFolderCopy", &copy_root, &adopted, &specs, 0);

    let hardlink_root = dir.path().join("export-hardlink");
    let linked = exporter
        .export_library(
            &hardlink_root,
            ExportMode::NewFolderHardlink,
            &adopted.folders,
            &adopted.items,
        )
        .expect("NewFolderHardlink export");
    assert_eq!(linked, ITEM_COUNT as u64);
    assert_export_parity("NewFolderHardlink", &hardlink_root, &adopted, &specs, 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for spec in specs.iter().filter(|spec| spec.has_asset).take(8) {
            let relative = Path::new("images")
                .join(format!("{}.info", spec.eagle_id))
                .join(format!("{}.{}", spec.name, spec.ext));
            let source_ino = fs::metadata(source.join(&relative)).unwrap().ino();
            assert_eq!(
                fs::metadata(hardlink_root.join(&relative)).unwrap().ino(),
                source_ino,
                "NewFolderHardlink shares the source inode for {}",
                spec.eagle_id
            );
            assert_ne!(
                fs::metadata(copy_root.join(&relative)).unwrap().ino(),
                source_ino,
                "NewFolderCopy writes independent files for {}",
                spec.eagle_id
            );
        }
    }

    let original_root_json = fs::read(source.join("metadata.json")).expect("root metadata");
    let in_place = exporter
        .export_library(
            &source,
            ExportMode::InPlaceWithBackup,
            &adopted.folders,
            &adopted.items,
        )
        .expect("InPlaceWithBackup export");
    assert_eq!(in_place, ITEM_COUNT as u64);
    let backups = root_metadata_backups(&source);
    assert_eq!(backups.len(), 1, "exactly one root metadata backup");
    assert_eq!(
        fs::read(&backups[0]).expect("backup readable"),
        original_root_json,
        "the backup preserves the pre-export root metadata.json"
    );
    // The corrupt dirs survive in place and stay counted as skipped.
    assert_export_parity(
        "InPlaceWithBackup",
        &source,
        &adopted,
        &specs,
        CORRUPT_DIRS as u64,
    );
}

/// Adopts a library the way the daemon does: root `metadata.json` via
/// `parse_root_metadata_file` + `flatten_root_metadata`, items via
/// `EagleScanner::scan_parallel` + `parse_item_metadata_bytes` + `to_phoenix_item`.
fn adopt(root: &Path) -> Adopted {
    let root_meta = parse_root_metadata_file(&root.join("metadata.json")).expect("root metadata");
    let flat = flatten_root_metadata(&root_meta);

    let mut tag_ids: HashMap<String, TagId> = HashMap::new();
    let mut tag_names: HashMap<TagId, String> = HashMap::new();
    for group in &root_meta.tags_groups {
        for tag in &group.tags {
            if !tag_ids.contains_key(tag) {
                let id = TagId(tag_names.len() as u32 + 1);
                tag_ids.insert(tag.clone(), id);
                tag_names.insert(id, tag.clone());
            }
        }
    }

    let folder_eagle_ids: HashMap<FolderId, String> = flat
        .eagle_folder_id_to
        .iter()
        .map(|(eagle, dense)| (*dense, eagle.clone()))
        .collect();

    let (scanned, progress) = EagleScanner::new(root)
        .scan_parallel(|_| {})
        .expect("scale scan succeeds despite corrupt dirs");

    let mut parsed = HashMap::with_capacity(scanned.len());
    let mut items = Vec::with_capacity(scanned.len());
    for (index, scanned_item) in scanned.iter().enumerate() {
        let bytes = fs::read(&scanned_item.metadata_path).expect("item metadata readable");
        let meta = parse_item_metadata_bytes(&bytes).expect("item metadata parses");
        let item = to_phoenix_item(
            &meta,
            ItemId(index as u32 + 1),
            &flat.eagle_folder_id_to,
            &tag_ids,
            IMPORT_TS_MS,
        );
        parsed.insert(meta.id.clone(), meta);
        items.push(item);
    }

    Adopted {
        root_meta,
        folders: flat.folders,
        tag_groups: flat.tag_groups,
        items,
        tag_names,
        tag_ids,
        folder_eagle_ids,
        eagle_folder_id_to: flat.eagle_folder_id_to,
        parsed,
        progress,
    }
}

/// Compares every adopted item against the synthesized ground truth, at both the raw
/// `EagleItemMetadata` level and the mapped `phoenix_core::Item` level.
fn assert_ground_truth(adopted: &Adopted, specs: &[ItemSpec]) {
    assert_eq!(
        adopted.parsed.len(),
        specs.len(),
        "every valid item produced metadata"
    );
    assert_eq!(
        adopted.items.len(),
        specs.len(),
        "every valid item mapped to a Phoenix item"
    );
    let items_by_id: HashMap<&str, &Item> = adopted
        .items
        .iter()
        .map(|item| (item.eagle_id.0.as_str(), item))
        .collect();

    for spec in specs {
        let meta = adopted
            .parsed
            .get(&spec.eagle_id)
            .unwrap_or_else(|| panic!("adopted item {} missing", spec.eagle_id));
        assert_eq!(
            meta,
            &expected_metadata(spec),
            "adopted metadata for {}",
            spec.eagle_id
        );

        let item = items_by_id
            .get(spec.eagle_id.as_str())
            .unwrap_or_else(|| panic!("adopted Phoenix item {} missing", spec.eagle_id));
        assert_eq!(item.name, spec.name);
        assert_eq!(item.ext, spec.ext);
        assert_eq!(item.kind, expected_kind(&spec.ext));
        assert_eq!(item.size_bytes, spec.size);
        assert_eq!(item.width, spec.width);
        assert_eq!(item.height, spec.height);
        assert_eq!(item.duration_ms, spec.duration_ms);
        assert_eq!(item.created_at_ms, spec.btime);
        assert_eq!(item.modified_at_ms, spec.mtime);
        assert_eq!(item.rating, spec.star.unwrap_or(0));
        assert_eq!(
            item.trashed_at_ms,
            spec.is_deleted.then_some(IMPORT_TS_MS),
            "trashed state for {}",
            spec.eagle_id
        );
        assert_eq!(
            item.url.as_deref(),
            (!spec.url.is_empty()).then_some(spec.url.as_str())
        );
        assert_eq!(
            item.annotation.as_deref(),
            (!spec.annotation.is_empty()).then_some(spec.annotation.as_str())
        );

        let expected_folders: Vec<FolderId> = spec
            .folders
            .iter()
            .map(|eagle| adopted.eagle_folder_id_to[eagle])
            .collect();
        assert_eq!(
            item.folders, expected_folders,
            "folder ids for {}",
            spec.eagle_id
        );

        let expected_tags: Vec<TagId> =
            spec.tags.iter().map(|name| adopted.tag_ids[name]).collect();
        assert_eq!(
            item.tags.iter().map(|tag| tag.tag_id).collect::<Vec<_>>(),
            expected_tags,
            "tag ids for {}",
            spec.eagle_id
        );
        for assignment in &item.tags {
            assert!(!assignment.suggested, "adopted tags are confirmed tags");
            assert_eq!(assignment.provenance.source, "eagle-import");
            assert_eq!(assignment.provenance.updated_at_ms, IMPORT_TS_MS);
        }

        assert_eq!(item.palettes.len(), spec.palettes.len());
        for (swatch, (rgb, ratio)) in item.palettes.iter().zip(&spec.palettes) {
            assert_eq!((swatch.r, swatch.g, swatch.b), (rgb[0], rgb[1], rgb[2]));
            assert_eq!(swatch.ratio, *ratio / 100.0);
            assert!((0.0..=1.0).contains(&swatch.ratio));
        }

        let expected_extra = serde_json::to_string(&spec.extra).expect("expected extra serializes");
        assert_eq!(
            item.eagle_extra_json.as_deref(),
            Some(expected_extra.as_str()),
            "preserved extra keys for {}",
            spec.eagle_id
        );
    }
}

/// Re-adopts an exported library and asserts 100% parity with the source adoption: root
/// metadata (folder tree, tag groups, smart folders, unknown keys), every item's raw
/// metadata (durations, palettes, tags, folders, extras), the mapped Phoenix items, and
/// the exported asset layout.
fn assert_export_parity(
    label: &str,
    root: &Path,
    adopted: &Adopted,
    specs: &[ItemSpec],
    expected_skipped: u64,
) {
    let re = adopt(root);
    assert_eq!(
        re.progress.parsed_items, ITEM_COUNT as u64,
        "{label}: parsed item count"
    );
    assert_eq!(
        re.progress.skipped_items, expected_skipped,
        "{label}: skipped item count"
    );
    assert_eq!(
        re.root_meta, adopted.root_meta,
        "{label}: root metadata parity"
    );
    assert_eq!(
        re.folders, adopted.folders,
        "{label}: flattened folder tree parity"
    );
    assert_eq!(
        re.tag_groups, adopted.tag_groups,
        "{label}: tag group parity"
    );

    let original_items: HashMap<&str, &Item> = adopted
        .items
        .iter()
        .map(|item| (item.eagle_id.0.as_str(), item))
        .collect();
    let exported_items: HashMap<&str, &Item> = re
        .items
        .iter()
        .map(|item| (item.eagle_id.0.as_str(), item))
        .collect();

    for (index, spec) in specs.iter().enumerate() {
        let meta = re
            .parsed
            .get(&spec.eagle_id)
            .unwrap_or_else(|| panic!("{label}: exported item {} missing", spec.eagle_id));
        assert_eq!(
            meta,
            &expected_metadata(spec),
            "{label}: metadata parity for {}",
            spec.eagle_id
        );

        let exported = exported_items
            .get(spec.eagle_id.as_str())
            .unwrap_or_else(|| panic!("{label}: exported Phoenix item {} missing", spec.eagle_id));
        let original = original_items[spec.eagle_id.as_str()];
        assert_eq!(
            *exported, original,
            "{label}: Phoenix item parity for {}",
            spec.eagle_id
        );

        let info_dir = root.join("images").join(format!("{}.info", spec.eagle_id));
        assert!(
            info_dir.join("metadata.json").is_file(),
            "{label}: item dir for {} missing",
            spec.eagle_id
        );
        if spec.has_asset {
            let asset = info_dir.join(format!("{}.{}", spec.name, spec.ext));
            assert!(
                asset.is_file(),
                "{label}: missing exported asset {}",
                asset.display()
            );
            // Content parity on a deterministic sample keeps the check cheap at this scale.
            if index % 500 == 0 {
                assert_eq!(
                    fs::read(&asset).expect("exported asset readable"),
                    format!("payload-{}", spec.eagle_id).into_bytes(),
                    "{label}: asset content parity for {}",
                    spec.eagle_id
                );
            }
        }
        if spec.has_thumbnail {
            let thumbnail = info_dir.join(format!("{}_thumbnail.jpg", spec.name));
            assert!(
                thumbnail.is_file(),
                "{label}: missing exported thumbnail {}",
                thumbnail.display()
            );
        }
    }
}

/// The raw Eagle metadata the synthesized spec must parse back into.
fn expected_metadata(spec: &ItemSpec) -> EagleItemMetadata {
    EagleItemMetadata {
        id: spec.eagle_id.clone(),
        name: spec.name.clone(),
        size: spec.size,
        btime: spec.btime,
        mtime: spec.mtime,
        ext: spec.ext.clone(),
        tags: spec.tags.clone(),
        folders: spec.folders.clone(),
        is_deleted: spec.is_deleted,
        url: spec.url.clone(),
        annotation: spec.annotation.clone(),
        width: spec.width,
        height: spec.height,
        star: spec.star,
        duration: spec.duration_ms.map(|ms| ms as f64 / 1000.0),
        palettes: spec
            .palettes
            .iter()
            .map(|(color, ratio)| EaglePaletteEntry {
                color: *color,
                ratio: *ratio,
            })
            .collect(),
        extra: spec.extra.clone(),
    }
}

fn expected_kind(ext: &str) -> MediaKind {
    match ext {
        "mp4" | "mov" => MediaKind::Video,
        "gif" => MediaKind::AnimatedImage,
        _ => MediaKind::Image,
    }
}

/// Longest root-to-leaf path through the flat folder rows.
fn max_folder_depth(folders: &[Folder]) -> usize {
    folders
        .iter()
        .map(|folder| {
            let mut depth = 1;
            let mut parent = folder.parent_id;
            while let Some(id) = parent {
                depth += 1;
                parent = folders[id.0 as usize - 1].parent_id;
            }
            depth
        })
        .max()
        .unwrap_or(0)
}

fn root_metadata_backups(root: &Path) -> Vec<PathBuf> {
    let mut backups: Vec<PathBuf> = fs::read_dir(root)
        .expect("library root readable")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("metadata.json.phoenix-backup-"))
        })
        .collect();
    backups.sort();
    backups
}

// ---------------------------------------------------------------------------
// Synthetic library generation
// ---------------------------------------------------------------------------

fn synthesize_library(root: &Path) -> (Vec<ItemSpec>, Vec<FolderSpec>) {
    let folder_specs = folder_specs();
    let folder_nodes: Vec<Value> = folder_specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.parent.is_none())
        .map(|(index, _)| folder_node_json(&folder_specs, index, &format!("I{:012}", 0)))
        .collect();
    let tag_group_nodes: Vec<Value> = TAG_GROUPS
        .iter()
        .enumerate()
        .map(|(index, (name, tags, color))| {
            json!({
                "id": format!("G{index:012}"),
                "name": name,
                "tags": tags,
                "color": color,
            })
        })
        .collect();
    let root_metadata = json!({
        "folders": folder_nodes,
        "smartFolders": [{
            "id": "SF000000000001",
            "name": "自動: 未整理",
            "children": [],
            "conditions": [{"field": "tags", "op": "contain", "value": ["未整理"]}],
        }],
        "quickAccess": [],
        "tagsGroups": tag_group_nodes,
        "modificationTime": 1_796_373_561_240i64,
        "applicationVersion": "4.0.0",
        "phoenixTestLibrary": {"synthesized": true, "items": ITEM_COUNT},
    });

    fs::create_dir_all(root.join("images")).expect("images dir");
    fs::write(
        root.join("metadata.json"),
        serde_json::to_vec(&root_metadata).expect("root metadata serializes"),
    )
    .expect("root metadata written");

    let specs = item_specs(&folder_specs);
    for spec in &specs {
        write_item(root, spec);
    }
    write_corrupt_dirs(root);
    (specs, folder_specs)
}

/// Four roots, three children each, two grandchildren each: 40 folders in a 3-level tree.
fn folder_specs() -> Vec<FolderSpec> {
    let roots = ["参照", "制作資料", "アーカイブ", "未整理"];
    let mut specs: Vec<FolderSpec> = Vec::new();
    for root_name in roots {
        let root_index = specs.len();
        specs.push(FolderSpec {
            eagle_id: format!("F{root_index:012}"),
            name: root_name.to_string(),
            parent: None,
            depth: 0,
        });
        for child in 0..3 {
            let child_index = specs.len();
            specs.push(FolderSpec {
                eagle_id: format!("F{child_index:012}"),
                name: format!("{root_name}・第二階層{child}"),
                parent: Some(root_index),
                depth: 1,
            });
            for leaf in 0..2 {
                let leaf_index = specs.len();
                specs.push(FolderSpec {
                    eagle_id: format!("F{leaf_index:012}"),
                    name: format!("{root_name}・第二階層{child}・第三階層{leaf}"),
                    parent: Some(child_index),
                    depth: 2,
                });
            }
        }
    }
    specs
}

fn folder_children(specs: &[FolderSpec], parent: usize) -> Vec<usize> {
    specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.parent == Some(parent))
        .map(|(index, _)| index)
        .collect()
}

fn folder_node_json(specs: &[FolderSpec], index: usize, cover_item_id: &str) -> Value {
    let spec = &specs[index];
    let children: Vec<Value> = folder_children(specs, index)
        .into_iter()
        .map(|child| folder_node_json(specs, child, cover_item_id))
        .collect();
    let description = if spec.depth == 1 {
        format!("{}のコレクション", spec.name)
    } else {
        String::new()
    };
    let tags = if spec.depth == 2 {
        vec!["深い階層"]
    } else {
        Vec::new()
    };
    let mut node = json!({
        "id": &spec.eagle_id,
        "name": &spec.name,
        "description": description,
        "children": children,
        "modificationTime": 1_790_166_804_549i64 + index as i64,
        "tags": tags,
        "password": "",
        "passwordTips": "",
    });
    let map = node
        .as_object_mut()
        .expect("folder node serializes to a JSON object");
    match spec.depth {
        0 => {
            map.insert("orderBy".to_string(), json!("NAME"));
            map.insert("sortIncrease".to_string(), json!(false));
        }
        1 => {
            map.insert("icon".to_string(), json!("custom"));
        }
        _ => {}
    }
    if index == 0 {
        map.insert("coverId".to_string(), json!(cover_item_id));
    }
    node
}

fn item_specs(folders: &[FolderSpec]) -> Vec<ItemSpec> {
    let all_tags: Vec<&str> = TAG_GROUPS
        .iter()
        .flat_map(|(_, tags, _)| tags.iter().copied())
        .collect();
    let leaves: Vec<usize> = folders
        .iter()
        .enumerate()
        .filter(|(_, folder)| folder.depth == 2)
        .map(|(index, _)| index)
        .collect();
    let image_exts = ["jpg", "png", "webp"];

    let mut specs = Vec::with_capacity(ITEM_COUNT);
    for index in 0..ITEM_COUNT {
        let leaf = leaves[index % leaves.len()];
        let mut item_folders = vec![folders[leaf].eagle_id.clone()];
        if index % 3 == 0 {
            let parent = folders[leaf].parent.expect("leaf folder has a parent");
            item_folders.push(folders[parent].eagle_id.clone());
        }

        let video_ms = 1_000 + (index as u64 % 600_000) + (index as u64 % 7);
        let (ext, duration_ms) = match index % 10 {
            0 => ("mp4", Some(video_ms)),
            1 => ("mov", Some(video_ms)),
            9 => ("gif", None),
            _ => (image_exts[index % image_exts.len()], None),
        };

        let name = if index % 97 == 0 {
            format!("Ünïcödé・Σημείωση_{index}")
        } else if index % 11 == 0 {
            format!("招き猫・{index}号")
        } else {
            format!("{}_{index:04}", NAMES[index % NAMES.len()])
        };

        let mut tags: Vec<String> = Vec::new();
        if index % 3 != 0 {
            push_unique(&mut tags, all_tags[index % all_tags.len()]);
        }
        if index % 4 == 0 {
            push_unique(&mut tags, all_tags[(index + 3) % all_tags.len()]);
        }
        if index % 5 == 0 {
            push_unique(&mut tags, all_tags[(index + 6) % all_tags.len()]);
        }

        let palettes: Vec<([u8; 3], f32)> = match index % 4 {
            0 => (0..3)
                .map(|offset| {
                    (
                        PALETTE_RGB[(index + offset) % PALETTE_RGB.len()],
                        PALETTE_PERCENTAGES[(index + offset) % PALETTE_PERCENTAGES.len()],
                    )
                })
                .collect(),
            1 => vec![(
                PALETTE_RGB[index % PALETTE_RGB.len()],
                PALETTE_PERCENTAGES[index % PALETTE_PERCENTAGES.len()],
            )],
            _ => Vec::new(),
        };

        let mut extra: BTreeMap<String, Value> = BTreeMap::new();
        extra.insert("phoenixSeed".to_string(), json!(index));
        if index % 2 == 0 {
            extra.insert(
                "customNested".to_string(),
                json!({"index": index, "flags": [true, false], "labels": ["α", "β"]}),
            );
        }
        if index % 3 == 0 {
            extra.insert("customNote".to_string(), json!(format!("メモ {index}")));
        }
        if index % 5 == 0 {
            extra.insert("customRank".to_string(), json!({"level": index % 4}));
        }

        let btime = 1_700_000_000_000i64 + index as i64 * 1_000;
        specs.push(ItemSpec {
            eagle_id: format!("I{index:012}"),
            name,
            ext: ext.to_string(),
            size: 1_024 + index as u64,
            btime,
            mtime: btime + 5_000,
            tags,
            folders: item_folders,
            is_deleted: index % 37 == 0,
            url: if index % 5 == 0 {
                format!("https://example.com/works/{index}")
            } else {
                String::new()
            },
            annotation: if index % 4 == 0 {
                format!("注釈: {index} 番目の作品")
            } else {
                String::new()
            },
            width: 100 + (index % 1_900) as u32,
            height: 100 + (index % 1_200) as u32,
            star: if index % 7 == 0 {
                None
            } else {
                Some(((index % 5) + 1) as u8)
            },
            duration_ms,
            palettes,
            has_asset: index % 10 == 0,
            has_thumbnail: index % 40 == 0,
            extra,
        });
    }
    specs
}

fn push_unique(tags: &mut Vec<String>, tag: &str) {
    if !tags.iter().any(|existing| existing == tag) {
        tags.push(tag.to_string());
    }
}

fn write_item(root: &Path, spec: &ItemSpec) {
    let info_dir = root.join("images").join(format!("{}.info", spec.eagle_id));
    fs::create_dir_all(&info_dir).expect("item dir");
    fs::write(
        info_dir.join("metadata.json"),
        serde_json::to_vec(&spec.to_json()).expect("item metadata serializes"),
    )
    .expect("item metadata written");
    if spec.has_asset {
        fs::write(
            info_dir.join(format!("{}.{}", spec.name, spec.ext)),
            format!("payload-{}", spec.eagle_id),
        )
        .expect("asset written");
    }
    if spec.has_thumbnail {
        fs::write(
            info_dir.join(format!("{}_thumbnail.jpg", spec.name)),
            format!("thumb-{}", spec.eagle_id),
        )
        .expect("thumbnail written");
    }
}

fn write_corrupt_dirs(root: &Path) {
    let images = root.join("images");
    // Three item dirs missing `metadata.json` but otherwise plausible.
    for index in 0..3 {
        let info_dir = images.join(format!("BROKEN{index:04}.info"));
        fs::create_dir_all(&info_dir).expect("corrupt dir");
        fs::write(info_dir.join("残骸.png"), b"orphan-asset").expect("orphan asset");
    }
    // Two item dirs whose `metadata.json` is truncated, invalid JSON.
    for index in 3..CORRUPT_DIRS {
        let info_dir = images.join(format!("BROKEN{index:04}.info"));
        fs::create_dir_all(&info_dir).expect("corrupt dir");
        fs::write(
            info_dir.join("metadata.json"),
            r#"{"id": "BROKEN", "name": "壊れた"#.as_bytes(),
        )
        .expect("corrupt metadata");
    }
    // Stray entries in `images/` the scanner must ignore.
    fs::write(images.join(".DS_Store"), b"junk").expect("stray file");
    fs::create_dir_all(images.join("not-an-item-directory")).expect("stray dir");
}
