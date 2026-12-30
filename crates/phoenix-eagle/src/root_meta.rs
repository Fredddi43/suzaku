//! Parser and flattener for root `Eagle.library/metadata.json` (folders tree, smart folders,
//! tag groups). Flattens the nested folder tree into dense `Folder` rows for the DB/index,
//! normalizes tag-group colours, and can rebuild the nested `EagleFolderNode` tree so the
//! exporter can emit lossless `metadata.json` (D1/D19).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use phoenix_core::{EagleId, Folder, FolderId, PhoenixError, Result, TagGroup, TagGroupId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EagleFolderNode {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub children: Vec<EagleFolderNode>,
    #[serde(default)]
    pub modification_time: i64,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_tips: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EagleTagGroupNode {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EagleLibraryMetadata {
    #[serde(default)]
    pub folders: Vec<EagleFolderNode>,
    #[serde(default)]
    pub smart_folders: Vec<Value>,
    #[serde(default)]
    pub tags_groups: Vec<EagleTagGroupNode>,
    #[serde(default)]
    pub modification_time: i64,
    #[serde(default)]
    pub application_version: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub fn parse_root_metadata_json(raw: &str) -> Result<EagleLibraryMetadata> {
    serde_json::from_str(raw)
        .map_err(|e| PhoenixError::InvalidInput(format!("parse eagle root metadata.json: {e}")))
}

/// Reads the root `metadata.json` file (stripping a UTF-8 BOM if present) and parses it.
pub fn parse_root_metadata_file(path: &Path) -> Result<EagleLibraryMetadata> {
    read_root_with_digest(path).map(|(root, _)| root)
}

/// Hash the exact bytes parsed by incoming sync. Reopening the path later
/// could inadvertently acknowledge a second edit made during import.
pub fn read_root_with_digest(path: &Path) -> Result<(EagleLibraryMetadata, blake3::Hash)> {
    let bytes = std::fs::read(path)?;
    let digest = blake3::hash(&bytes);
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let raw = std::str::from_utf8(bytes).map_err(|e| {
        PhoenixError::InvalidInput(format!("parse eagle root metadata.json: not UTF-8: {e}"))
    })?;
    Ok((parse_root_metadata_json(raw)?, digest))
}

pub(crate) const ROOT_DIGEST_KEY: &str = "eagle_root_blake3";

/// Record only completed imports and publications, without a new SQLite
/// commit when a forced incoming scan has re-read identical bytes.
pub fn remember_root(conn: &rusqlite::Connection, digest: blake3::Hash) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value != excluded.value",
        [ROOT_DIGEST_KEY, digest.to_hex().as_str()],
    )
    .map_err(|e| PhoenixError::Storage(format!("record Eagle folder metadata: {e}")))?;
    Ok(())
}

/// Flattened, dense-id view of an Eagle root `metadata.json`, ready for the DB and index.
#[derive(Debug, Clone, PartialEq)]
pub struct FlattenedEagleRoot {
    /// Folder rows in depth-first (pre-order) traversal order, with dense `FolderId(1..)`.
    pub folders: Vec<Folder>,
    /// Eagle (external) folder id -> dense internal `FolderId`.
    pub eagle_folder_id_to: HashMap<String, FolderId>,
    /// Tag groups with dense `TagGroupId(1..)` and CSS-hex colours.
    pub tag_groups: Vec<TagGroup>,
    /// Tag name -> dense `TagGroupId` of the group owning it (later groups win on overlap).
    pub tag_to_group: HashMap<String, TagGroupId>,
}

impl FlattenedEagleRoot {
    /// Rewrites the dense flattened folder ids onto the ids the rows got in the database
    /// (`flat id -> stored id`, from `phoenix_db::folders::reconcile_eagle_folders`), so item
    /// placement built from `eagle_folder_id_to` points at the stored folders.
    pub fn remap_folder_ids(&mut self, flat_to_real: &HashMap<FolderId, FolderId>) {
        let map = |id: FolderId| flat_to_real.get(&id).copied().unwrap_or(id);
        for folder in &mut self.folders {
            folder.id = map(folder.id);
            folder.parent_id = folder.parent_id.map(map);
        }
        // A folder with no entry has no row (deleted in Suzaku): items listing it are placed
        // in no folder rather than under a dense id that names some other folder.
        self.eagle_folder_id_to
            .retain(|_, id| flat_to_real.contains_key(id));
        for id in self.eagle_folder_id_to.values_mut() {
            *id = map(*id);
        }
    }
}

/// Flattens the nested `metadata.json` folder tree into dense `Folder` rows.
///
/// Sibling `sort_order` is the exact position in the JSON `children` array (Eagle stores no
/// explicit order field), `parent_id` is derived during the traversal, and unknown folder
/// fields (plus `coverId`) are preserved verbatim in `eagle_extra_json`. Tag-group colours are
/// normalized to CSS hex. Smart folders are not folded into folder rows; they stay untouched on
/// `root.smart_folders` for the exporter, and `crate::smart_folders` turns them into Suzaku
/// Smart Folder presets.
pub fn flatten_root_metadata(root: &EagleLibraryMetadata) -> FlattenedEagleRoot {
    let mut flat = FlattenedEagleRoot {
        folders: Vec::with_capacity(root.folders.len()),
        eagle_folder_id_to: HashMap::new(),
        tag_groups: Vec::with_capacity(root.tags_groups.len()),
        tag_to_group: HashMap::new(),
    };

    for group in &root.tags_groups {
        let id = TagGroupId(flat.tag_groups.len() as u32 + 1);
        for tag in &group.tags {
            flat.tag_to_group.insert(tag.clone(), id);
        }
        flat.tag_groups.push(TagGroup {
            id,
            name: group.name.clone(),
            color_hex: normalize_eagle_color(group.color.as_deref()),
            collapsed_by_default: false,
        });
    }

    let mut next_id: u32 = 1;
    let mut stack: Vec<(&EagleFolderNode, Option<FolderId>, i32)> = root
        .folders
        .iter()
        .enumerate()
        .rev()
        .map(|(i, node)| (node, None, i as i32))
        .collect();
    while let Some((node, parent, sibling_index)) = stack.pop() {
        let id = FolderId(next_id);
        next_id += 1;
        flat.eagle_folder_id_to.insert(node.id.clone(), id);

        let mut extra = node.extra.clone();
        if let Some(cover) = &node.cover_id {
            extra.insert("coverId".to_string(), Value::String(cover.clone()));
        }
        if let Some(icon) = node
            .icon
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            extra.insert("icon".to_string(), Value::String(icon.to_string()));
        }
        if let Some(password) = &node.password {
            extra.insert("password".to_string(), Value::String(password.clone()));
        }
        if let Some(tips) = &node.password_tips {
            extra.insert("passwordTips".to_string(), Value::String(tips.clone()));
        }
        let eagle_extra_json = if extra.is_empty() {
            None
        } else {
            // `serde_json::Value` maps always serialize; this cannot fail.
            Some(serde_json::to_string(&extra).expect("folder extra serializes to JSON"))
        };

        flat.folders.push(Folder {
            id,
            eagle_id: Some(EagleId(node.id.clone())),
            parent_id: parent,
            name: node.name.clone(),
            description: (!node.description.is_empty()).then(|| node.description.clone()),
            tags: node.tags.clone(),
            modified_at_ms: node.modification_time,
            sort_order: sibling_index,
            cover_item_id: None,
            pinned: false,
            unseen_count: 0,
            item_count: 0,
            eagle_extra_json,
        });

        for (i, child) in node.children.iter().enumerate().rev() {
            stack.push((child, Some(id), i as i32));
        }
    }
    flat
}

/// Reconstructs the nested `EagleFolderNode` tree from flat `Folder` rows, ordering every
/// sibling level by `sort_order`. Folders whose `parent_id` is missing from the slice are
/// dropped (orphans), matching the DB's orphan policy.
pub fn unflatten_folders_to_eagle(folders: &[Folder]) -> Vec<EagleFolderNode> {
    let mut children: HashMap<Option<FolderId>, Vec<&Folder>> = HashMap::new();
    for folder in folders {
        children.entry(folder.parent_id).or_default().push(folder);
    }

    let mut roots = children.remove(&None).unwrap_or_default();
    roots.sort_by_key(|f| f.sort_order);

    struct BuildFrame<'a> {
        node: EagleFolderNode,
        remaining_children: Vec<&'a Folder>,
    }

    fn take_children_rev<'a>(
        children: &mut HashMap<Option<FolderId>, Vec<&'a Folder>>,
        parent_id: FolderId,
    ) -> Vec<&'a Folder> {
        let mut rows = children.remove(&Some(parent_id)).unwrap_or_default();
        rows.sort_by_key(|f| f.sort_order);
        rows.reverse();
        rows
    }

    let mut out = Vec::with_capacity(roots.len());
    let mut stack: Vec<BuildFrame<'_>> = Vec::new();
    for root in roots {
        stack.push(BuildFrame {
            node: init_folder_node(root),
            remaining_children: take_children_rev(&mut children, root.id),
        });
        while let Some(top) = stack.last_mut() {
            if let Some(child) = top.remaining_children.pop() {
                let child_frame = BuildFrame {
                    node: init_folder_node(child),
                    remaining_children: take_children_rev(&mut children, child.id),
                };
                stack.push(child_frame);
            } else {
                let completed = stack.pop().expect("non-empty stack").node;
                if let Some(parent) = stack.last_mut() {
                    parent.node.children.push(completed);
                } else {
                    out.push(completed);
                }
            }
        }
    }
    out
}

fn init_folder_node(folder: &Folder) -> EagleFolderNode {
    let id = folder
        .eagle_id
        .as_ref()
        .map(|eagle| eagle.0.clone())
        .unwrap_or_else(|| folder.id.0.to_string());

    let mut extra = folder
        .eagle_extra_json
        .as_deref()
        // Tolerate malformed stored JSON objects by treating them as absent.
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, Value>>(raw).ok())
        .unwrap_or_default();

    // Flatten stores `coverId`, `icon`, `password` and `passwordTips` inside `eagle_extra_json`;
    // lift them back into the typed fields so serialization emits each key at most once.
    let cover_id = extra
        .remove("coverId")
        .and_then(|v| v.as_str().map(str::to_string));
    let icon = extra.remove("icon").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let password = extra
        .remove("password")
        .and_then(|v| v.as_str().map(str::to_string));
    let password_tips = extra
        .remove("passwordTips")
        .and_then(|v| v.as_str().map(str::to_string));

    EagleFolderNode {
        id,
        name: folder.name.clone(),
        description: folder.description.clone().unwrap_or_default(),
        children: Vec::new(),
        modification_time: folder.modified_at_ms,
        tags: folder.tags.clone(),
        cover_id,
        icon,
        password,
        password_tips,
        extra,
    }
}

/// Normalizes an Eagle colour token (`"blue"`, `"teal"`, `"#00BCD4"`, `"00bcd4"`, `"#abc"`)
/// into a canonical lowercase CSS hex string. Unknown tokens pass through verbatim; a missing
/// or empty colour maps to `""` (Eagle's own convention for an unset colour).
fn normalize_eagle_color(color: Option<&str>) -> String {
    let Some(raw) = color else {
        return String::new();
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if let Some(hex) = crate::sync_back::eagle_color_hex(&raw.to_ascii_lowercase()) {
        return hex.to_string();
    }
    css_hex_from(raw).unwrap_or_else(|| raw.to_string())
}

fn css_hex_from(raw: &str) -> Option<String> {
    let tail = raw.strip_prefix('#').unwrap_or(raw);
    if (tail.len() != 3 && tail.len() != 6) || !tail.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let tail = tail.to_ascii_lowercase();
    let expanded = if tail.len() == 3 {
        tail.chars().flat_map(|c| [c, c]).collect::<String>()
    } else {
        tail
    };
    Some(format!("#{expanded}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn remapping_drops_the_placement_of_a_folder_without_a_row() {
        let mut flat = FlattenedEagleRoot {
            folders: Vec::new(),
            eagle_folder_id_to: HashMap::new(),
            tag_groups: Vec::new(),
            tag_to_group: HashMap::new(),
        };
        flat.eagle_folder_id_to.insert("KEPT".into(), FolderId(1));
        flat.eagle_folder_id_to
            .insert("DELETED".into(), FolderId(2));
        let map = HashMap::from([(FolderId(1), FolderId(40))]);
        flat.remap_folder_ids(&map);
        assert_eq!(flat.eagle_folder_id_to.get("KEPT"), Some(&FolderId(40)));
        assert!(
            !flat.eagle_folder_id_to.contains_key("DELETED"),
            "an item must not land under a dense id that names some other folder"
        );
    }

    use super::*;

    /// Synthetic library metadata: a 5-level nested folder tree, sibling order that is not
    /// alphabetical, folder extras incl. `coverId`, smart folders and mixed tag-group colours.
    fn sample_metadata_json() -> &'static str {
        r##"{
            "folders": [
                {
                    "id": "MUE33EP8XXD9C",
                    "name": "Reference",
                    "description": "Root collection",
                    "children": [
                        {
                            "id": "MUE33EPA1B2C3",
                            "name": "Sub",
                            "description": "",
                            "modificationTime": 1790166804551,
                            "tags": ["ref", "sub"],
                            "password": "",
                            "passwordTips": ""
                        },
                        {
                            "id": "MUE33EPB2C3D4",
                            "name": "Alpha",
                            "description": "",
                            "modificationTime": 1790166804552,
                            "tags": [],
                            "children": [
                                {
                                    "id": "MUE33EPC1D2E3",
                                    "name": "Alpha.1",
                                    "description": "Nested",
                                    "modificationTime": 1790166804553,
                                    "tags": ["deep"],
                                    "children": [
                                        {
                                            "id": "MUE33EPD1E2F3",
                                            "name": "Alpha.1.a",
                                            "description": "",
                                            "modificationTime": 1790166804554,
                                            "tags": [],
                                            "children": [
                                                {
                                                    "id": "MUE33EPE1F2G3",
                                                    "name": "Alpha.1.a.x",
                                                    "description": "Deepest",
                                                    "modificationTime": 1790166804555,
                                                    "tags": ["leaf"],
                                                    "children": [],
                                                    "icon": "custom"
                                                }
                                            ]
                                        }
                                    ]
                                }
                            ]
                        }
                    ],
                    "modificationTime": 1790166804549,
                    "tags": [],
                    "password": "",
                    "passwordTips": "",
                    "orderBy": "NAME",
                    "sortIncrease": false,
                    "coverId": "ITM000000000001"
                },
                {
                    "id": "MUE33EPF1G2H3",
                    "name": "Inbox",
                    "description": "",
                    "children": [],
                    "modificationTime": 1790166804556,
                    "tags": []
                },
                {
                    "id": "MUE33EPG1H2I3",
                    "name": "Archive",
                    "description": "Old work",
                    "modificationTime": 1790166804557,
                    "tags": [],
                    "children": [
                        {
                            "id": "MUE33EPH1I2J3",
                            "name": "Archive.old",
                            "description": "",
                            "modificationTime": 1790166804558,
                            "tags": [],
                            "children": []
                        }
                    ]
                }
            ],
            "smartFolders": [
                {
                    "id": "MUE33SFA1B2C3",
                    "name": "Auto: Renders",
                    "children": [],
                    "conditions": [{"field": "tags", "op": "contain", "value": ["render"]}]
                }
            ],
            "quickAccess": [],
            "tagsGroups": [
                {"id": "MUEGWGJ48A7AY", "name": "Medium", "tags": ["3d render", "illustration", "photo"], "color": "blue"},
                {"id": "MUEGWGJ48A7BZ", "name": "Mood", "tags": ["calm", "dark"], "color": "#00BCD4"},
                {"id": "MUEGWGJ48A7CX", "name": "Status", "tags": ["wip"], "color": "teal"},
                {"id": "MUEGWGJ48A7DY", "name": "Extra", "tags": ["plain"], "color": "electric"},
                {"id": "MUEGWGJ48A7EZ", "name": "Uncolored", "tags": ["plain"]}
            ],
            "modificationTime": 1796373561240,
            "applicationVersion": "4.0.0"
        }"##
    }

    fn sample_root() -> EagleLibraryMetadata {
        parse_root_metadata_json(sample_metadata_json()).expect("sample parses")
    }

    #[test]
    fn parse_root_metadata_file_reads_file_and_strips_bom() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("metadata.json");
        std::fs::write(&path, format!("\u{feff}{}", sample_metadata_json())).expect("write");
        let root = parse_root_metadata_file(&path).expect("parse with BOM");
        assert_eq!(root.folders.len(), 3);
        assert_eq!(root.folders[0].name, "Reference");
        assert_eq!(root.application_version, "4.0.0");
        assert_eq!(root.modification_time, 1796373561240);

        assert!(matches!(
            parse_root_metadata_file(&dir.path().join("missing.json")),
            Err(PhoenixError::Io(_))
        ));

        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "\u{feff}{oops").expect("write");
        assert!(matches!(
            parse_root_metadata_file(&bad),
            Err(PhoenixError::InvalidInput(_))
        ));
    }

    #[test]
    fn flatten_assigns_dense_ids_preserving_tree_and_sibling_order() {
        let flat = flatten_root_metadata(&sample_root());

        // Depth-first pre-order traversal: parents before children, array order kept.
        let names: Vec<&str> = flat.folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Reference",
                "Sub",
                "Alpha",
                "Alpha.1",
                "Alpha.1.a",
                "Alpha.1.a.x",
                "Inbox",
                "Archive",
                "Archive.old"
            ]
        );
        for (i, folder) in flat.folders.iter().enumerate() {
            assert_eq!(folder.id, FolderId(i as u32 + 1));
        }

        // Derived parent links.
        assert_eq!(flat.folders[0].parent_id, None);
        assert_eq!(flat.folders[1].parent_id, Some(FolderId(1)));
        assert_eq!(flat.folders[2].parent_id, Some(FolderId(1)));
        assert_eq!(flat.folders[3].parent_id, Some(FolderId(3)));
        assert_eq!(flat.folders[4].parent_id, Some(FolderId(4)));
        assert_eq!(flat.folders[5].parent_id, Some(FolderId(5)));
        assert_eq!(flat.folders[6].parent_id, None);
        assert_eq!(flat.folders[7].parent_id, None);
        assert_eq!(flat.folders[8].parent_id, Some(FolderId(8)));

        // True five-level nesting: Reference -> Alpha -> Alpha.1 -> Alpha.1.a -> Alpha.1.a.x.
        let mut cursor = Some(FolderId(6));
        let mut depth = 0;
        while let Some(id) = cursor {
            depth += 1;
            cursor = flat.folders[id.0 as usize - 1].parent_id;
        }
        assert_eq!(depth, 5);

        // sort_order = exact sibling position in the JSON array (`"Sub"` before `"Alpha"`),
        // independent per parent level.
        let orders: Vec<i32> = flat.folders.iter().map(|f| f.sort_order).collect();
        assert_eq!(
            orders,
            [0, 0, 1, 0, 0, 0, 1, 2, 0] // roots: Reference=0, Inbox=1, Archive=2
        );

        // Eagle id -> dense id map covers every row.
        assert_eq!(flat.eagle_folder_id_to.len(), 9);
        assert_eq!(flat.eagle_folder_id_to["MUE33EP8XXD9C"], FolderId(1));
        assert_eq!(flat.eagle_folder_id_to["MUE33EPA1B2C3"], FolderId(2));
        assert_eq!(flat.eagle_folder_id_to["MUE33EPG1H2I3"], FolderId(8));

        // Field preservation.
        assert_eq!(
            flat.folders[0].description.as_deref(),
            Some("Root collection")
        );
        assert_eq!(flat.folders[1].description, None); // "" is canonicalized to None
        assert_eq!(flat.folders[6].description, None);
        assert_eq!(flat.folders[5].description.as_deref(), Some("Deepest"));
        assert_eq!(flat.folders[1].tags, vec!["ref", "sub"]);
        assert_eq!(flat.folders[5].tags, vec!["leaf"]);
        assert!(flat.folders[2].tags.is_empty());
        assert_eq!(flat.folders[0].modified_at_ms, 1790166804549);
        assert_eq!(flat.folders[1].modified_at_ms, 1790166804551);
        assert_eq!(
            flat.folders[0].eagle_id.as_ref().map(|e| e.0.as_str()),
            Some("MUE33EP8XXD9C")
        );

        // Non-derivable DB fields stay defaulted.
        for folder in &flat.folders {
            assert_eq!(folder.cover_item_id, None);
            assert!(!folder.pinned);
            assert_eq!(folder.unseen_count, 0);
            assert_eq!(folder.item_count, 0);
        }
    }

    #[test]
    fn extra_and_cover_id_are_serialized_into_eagle_extra_json() {
        let flat = flatten_root_metadata(&sample_root());

        let reference: Value =
            serde_json::from_str(flat.folders[0].eagle_extra_json.as_deref().expect("extra"))
                .expect("valid JSON");
        assert_eq!(reference["coverId"], "ITM000000000001");
        assert_eq!(reference["orderBy"], "NAME");
        assert_eq!(reference["sortIncrease"], Value::Bool(false));
        assert_eq!(reference["password"], "");
        assert_eq!(reference["passwordTips"], "");

        assert_eq!(
            flat.folders[1].eagle_extra_json.as_deref(),
            Some(r#"{"password":"","passwordTips":""}"#)
        );

        let leaf: Value =
            serde_json::from_str(flat.folders[5].eagle_extra_json.as_deref().expect("extra"))
                .expect("valid JSON");
        assert_eq!(leaf["icon"], "custom");
        assert_eq!(flat.folders[5].icon().as_deref(), Some("custom"));

        // A node with no unknown keys and no cover id has no extra blob.
        assert_eq!(flat.folders[6].eagle_extra_json, None);
    }

    #[test]
    fn tag_group_colors_are_normalized_and_tags_map_to_groups() {
        let flat = flatten_root_metadata(&sample_root());

        let groups = &flat.tag_groups;
        assert_eq!(groups.len(), 5);
        for (i, group) in groups.iter().enumerate() {
            assert_eq!(group.id, TagGroupId(i as u32 + 1));
            assert!(!group.collapsed_by_default);
        }
        let colors: Vec<&str> = groups.iter().map(|g| g.color_hex.as_str()).collect();
        assert_eq!(
            colors,
            ["#2196f3", "#00bcd4", "#009688", "electric", ""] // blue, #00BCD4, teal, unknown, missing
        );
        assert_eq!(groups[0].name, "Medium");

        assert_eq!(flat.tag_to_group["3d render"], TagGroupId(1));
        assert_eq!(flat.tag_to_group["illustration"], TagGroupId(1));
        assert_eq!(flat.tag_to_group["photo"], TagGroupId(1));
        assert_eq!(flat.tag_to_group["calm"], TagGroupId(2));
        assert_eq!(flat.tag_to_group["wip"], TagGroupId(3));
        assert_eq!(flat.tag_to_group["plain"], TagGroupId(5)); // later group wins
        assert_eq!(flat.tag_to_group.len(), 7); // "plain" counted once
    }

    #[test]
    fn smart_folders_survive_flatten_untouched() {
        let root = sample_root();
        let smart_before = root.smart_folders.clone();
        let flat = flatten_root_metadata(&root);

        // Smart folders are not folded into ordinary folder rows...
        assert!(!flat.eagle_folder_id_to.contains_key("MUE33SFA1B2C3"));
        assert!(flat.folders.iter().all(|f| f.name != "Auto: Renders"));
        assert_eq!(flat.folders.len(), 9);

        // ...and stay verbatim on the metadata for the exporter.
        assert_eq!(root.smart_folders, smart_before);
        assert_eq!(root.smart_folders[0]["id"], "MUE33SFA1B2C3");

        let rebuilt_root = EagleLibraryMetadata {
            folders: unflatten_folders_to_eagle(&flat.folders),
            ..root.clone()
        };
        assert_eq!(rebuilt_root.smart_folders, smart_before);
    }

    #[test]
    fn flatten_unflatten_round_trip_is_lossless() {
        let root = sample_root();
        let flat = flatten_root_metadata(&root);
        let rebuilt = unflatten_folders_to_eagle(&flat.folders);

        // The rebuilt folder tree serializes to the same JSON object set as the source
        // (object key order is irrelevant for `serde_json::Value` equality).
        assert_eq!(
            serde_json::to_value(&root.folders).expect("serialize"),
            serde_json::to_value(&rebuilt).expect("serialize")
        );

        // JSON-string re-import: serialization must emit `coverId` and `icon` exactly once
        // (typed fields only, never duplicated via flattened extras) and parse cleanly.
        let rebuilt_root = EagleLibraryMetadata {
            folders: rebuilt.clone(),
            ..root.clone()
        };
        let rebuilt_json = serde_json::to_string(&rebuilt_root).expect("serialize");
        assert_eq!(rebuilt_json.matches("\"coverId\"").count(), 1);
        assert_eq!(rebuilt_json.matches("\"icon\"").count(), 1);
        let reparsed = parse_root_metadata_json(&rebuilt_json).expect("re-import parses");
        assert_eq!(reparsed.folders[0].extra.get("coverId"), None);
        assert_eq!(
            reparsed.folders[0].cover_id.as_deref(),
            Some("ITM000000000001")
        );
        let leaf_node = &reparsed.folders[0].children[1].children[0].children[0].children[0];
        assert_eq!(leaf_node.icon.as_deref(), Some("custom"));
        assert_eq!(leaf_node.extra.get("icon"), None);
        assert_eq!(
            serde_json::to_string(&reparsed.folders).expect("serialize"),
            serde_json::to_string(&rebuilt).expect("serialize")
        );

        // Rebuilding the whole root and re-flattening is a fixed point.
        let flat2 = flatten_root_metadata(&reparsed);
        assert_eq!(flat2.folders, flat.folders);
        assert_eq!(flat2.eagle_folder_id_to, flat.eagle_folder_id_to);
        assert_eq!(flat2.tag_groups, flat.tag_groups);
        assert_eq!(flat2.tag_to_group, flat.tag_to_group);
    }
}
