use super::*;
use crate::root_meta::EagleLibraryMetadata;
use serde_json::json;

fn folders() -> HashMap<String, u32> {
    HashMap::from([("FOLDER_A".to_string(), 7), ("FOLDER_B".to_string(), 9)])
}

fn one(folder: Value) -> TranslatedSmartFolder {
    let mut out = translate_smart_folders(&[folder], &folders());
    assert_eq!(out.len(), 1);
    out.remove(0)
}

fn sf(id: &str, name: &str, conditions: Value) -> Value {
    json!({"id": id, "name": name, "conditions": conditions, "children": []})
}

#[test]
fn supported_rules_translate_into_one_preset() {
    let t = one(sf(
        "SF1",
        "Big PNGs",
        json!([{
            "match": "AND", "boolean": "TRUE",
            "rules": [
                {"property": "width", "method": ">", "value": [1920]},
                {"property": "height", "method": "between", "value": [1000, 500]},
                {"property": "type", "method": "equal", "value": "png"},
                {"property": "tags", "method": "union", "value": ["cos", "wig"]},
                {"property": "rating", "method": "equal", "value": "5"},
                {"property": "fileSize", "method": "<=", "value": [2], "unit": "mb"},
                {"property": "duration", "method": ">=", "value": [1.5], "unit": "m"},
                {"property": "btime", "method": "within", "value": [30]},
                {"property": "folders", "method": "union", "value": ["FOLDER_A", "FOLDER_B"]},
                {"property": "url", "method": "contain", "value": "pixiv"},
                {"property": "annotation", "method": "not-empty"}
            ]
        }]),
    ));
    assert!(t.issues.is_empty(), "{:?}", t.issues);
    let p = t.preset.expect("imported");
    assert_eq!(p["id"], "eagle-SF1");
    assert_eq!(p["name"], "Big PNGs");
    assert_eq!(p["extensions"], json!(["png"]));
    assert_eq!(p["tags"], json!(["cos", "wig"]));
    assert_eq!(p["tags_any"], true);
    let x = &p["extra"];
    assert_eq!(x["width"], json!({"min": 1921, "max": null}));
    assert_eq!(x["height"], json!({"min": 500, "max": 1000}));
    assert_eq!(x["rating_set"], 1 << 5);
    assert_eq!(
        x["size_bytes"],
        json!({"min": null, "max": 2 * 1024 * 1024})
    );
    assert_eq!(x["duration_ms"], json!({"min": 90_000, "max": null}));
    assert_eq!(x["added"]["preset"], "Last30Days");
    assert_eq!(x["folders"], json!([7, 9]));
    assert_eq!(x["url_text"], "pixiv");
    assert_eq!(x["has_note"], true);
}

#[test]
fn comment_keywords_become_the_note_keyword_and_presence_is_dropped() {
    let t = one(sf(
        "SFC",
        "Commented",
        json!([{"match": "AND", "rules": [
            {"property": "comments", "method": "contain", "value": "fix hand"}
        ]}]),
    ));
    assert!(t.issues.is_empty(), "{:?}", t.issues);
    assert_eq!(t.preset.unwrap()["extra"]["note_text"], "fix hand");

    let t = one(sf(
        "SFD",
        "Has comments",
        json!([{"match": "AND", "rules": [
            {"property": "width", "method": ">=", "value": [10]},
            {"property": "comments", "method": "not-empty"}
        ]}]),
    ));
    assert_eq!(t.issues.len(), 1, "{:?}", t.issues);
    assert!(t.preset.unwrap()["extra"].get("note_text").is_none());
}

#[test]
fn or_groups_union_and_exclusions_exclude_tags() {
    let t = one(sf(
        "SF2",
        "Video or GIF-free",
        json!([
            {"match": "OR", "rules": [
                {"property": "rating", "method": "equal", "value": "none"},
                {"property": "rating", "method": "equal", "value": 4}
            ]},
            {"match": "OR", "boolean": "FALSE", "rules": [
                {"property": "tags", "method": "union", "value": ["wip"]},
                {"property": "tags", "method": "union", "value": ["nsfw", "wip"]}
            ]},
            {"match": "OR", "rules": [
                {"property": "type", "method": "equal", "value": "jpg"},
                {"property": "type", "method": "equal", "value": "tif"}
            ]},
            {"rules": [{"property": "tags", "method": "empty"}]}
        ]),
    ));
    assert!(t.issues.is_empty(), "{:?}", t.issues);
    let p = t.preset.unwrap();
    assert_eq!(p["extra"]["rating_set"], 0b1_0001);
    assert_eq!(p["excluded_tags"], json!(["wip", "nsfw"]));
    assert_eq!(p["extensions"], json!(["jpg", "tif", "tiff"]));
    assert_eq!(p["untagged_only"], true);
}

#[test]
fn unsupported_rules_are_reported_and_only_widen_the_preset() {
    let t = one(sf(
        "SF3",
        "Mixed",
        json!([
            {"match": "AND", "rules": [
                {"property": "width", "method": ">=", "value": [100]},
                {"property": "name", "method": "contain", "value": "draft"},
                {"property": "flash", "method": "equal", "value": "fired"},
                {"property": "type", "method": "unequal", "value": "png"}
            ]},
            // Dropping one rule of an OR would narrow it: the whole group goes.
            {"match": "OR", "rules": [
                {"property": "tags", "method": "union", "value": ["a"]},
                {"property": "name", "method": "contain", "value": "b"}
            ]},
            {"match": "AND", "boolean": "FALSE", "rules": [
                {"property": "width", "method": ">", "value": [10]}
            ]},
            {"field": "tags", "op": "contain", "value": ["legacy"]}
        ]),
    ));
    let p = t.preset.expect("width still translates");
    assert_eq!(p["extra"]["width"], json!({"min": 100, "max": null}));
    assert!(
        p["tags"].as_array().unwrap().is_empty(),
        "OR group dropped whole"
    );
    let rules: Vec<&str> = t.issues.iter().map(|i| i.rule.as_str()).collect();
    assert_eq!(t.issues.len(), 7, "{rules:?}");
    assert!(rules.contains(&"name contain \"draft\""));
    assert!(rules.contains(&"flash equal \"fired\""));
    assert!(rules.contains(&"type unequal \"png\""));
    assert!(rules.contains(&"tags union [\"a\"]"));
    assert!(rules.contains(&"width > [10]"));
    assert!(
        t.issues
            .iter()
            .any(|i| i.reason == "unreadable condition group")
    );
    assert!(t.issues.iter().all(|i| i.folder == "Mixed"));
}

#[test]
fn exact_sizes_are_refused_and_huge_dimensions_clamp() {
    let t = one(sf(
        "SF6",
        "Edges",
        json!([{"rules": [
            {"property": "fileSize", "method": "=", "value": [2], "unit": "mb"},
            {"property": "duration", "method": "=", "value": [3], "unit": "s"},
            {"property": "width", "method": "=", "value": [640]},
            {"property": "height", "method": ">", "value": [1e12]}
        ]}]),
    ));
    assert_eq!(t.issues.len(), 2, "{:?}", t.issues);
    let p = t.preset.unwrap();
    assert_eq!(p["extra"]["width"], json!({"min": 640, "max": 640}));
    assert_eq!(p["extra"]["height"]["min"], json!(u32::MAX));
    assert!(p["extra"].get("size_bytes").is_none());
}

#[test]
fn a_folder_with_nothing_translatable_is_skipped_and_reported() {
    let t = one(sf(
        "SF4",
        "Flash",
        json!([{"rules": [{"property": "flash", "method": "equal", "value": "X"}]}]),
    ));
    assert!(t.preset.is_none());
    assert_eq!(t.issues.len(), 2);
    assert!(t.issues[1].reason.contains("not imported"));

    // Unknown folder ids are untranslatable, never silently ignored.
    let t = one(sf(
        "SF5",
        "Gone folder",
        json!([{"rules": [{"property": "folders", "method": "union", "value": ["NOPE"]}]}]),
    ));
    assert!(t.preset.is_none());
    assert!(t.issues[0].reason.contains("NOPE"));
}

#[test]
fn nested_folders_flatten_depth_first_with_parent_names() {
    let tree = json!({
        "id": "P", "name": "Parent",
        "conditions": [{"rules": [{"property": "rating", "method": "equal", "value": 5}]}],
        "children": [{
            "id": "C", "name": "Child",
            "conditions": [{"rules": [{"property": "type", "method": "equal", "value": "video"}]}],
            "children": [{
                "id": "G", "name": "Grandchild",
                "conditions": [{"rules": [{"property": "tags", "method": "intersection", "value": ["x"]}]}]
            }]
        }]
    });
    let out = translate_smart_folders(&[tree, json!("garbage")], &folders());
    let names: Vec<&str> = out.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Parent",
            "Parent / Child",
            "Parent / Child / Grandchild",
            "(unnamed)"
        ]
    );
    let child = out[1].preset.as_ref().unwrap();
    assert_eq!(child["id"], "eagle-C");
    assert_eq!(child["kinds"], json!(["video"]));
    // Own conditions only: the parent's rating is not inherited.
    assert!(child["extra"].get("rating_set").is_none());
    assert_eq!(out[2].preset.as_ref().unwrap()["tags"], json!(["x"]));
    assert!(out[3].preset.is_none() && out[3].eagle_id.is_empty());
}

// ── Import store ──────────────────────────────────────────────────────────────────────────

fn db() -> phoenix_db::PhoenixDb {
    let db = phoenix_db::PhoenixDb::open_in_memory().unwrap();
    db.conn()
        .execute(
            "INSERT INTO folders (id, eagle_id, name) VALUES (7, 'FOLDER_A', 'A')",
            [],
        )
        .unwrap();
    db
}

fn root(smart_folders: Vec<Value>) -> EagleLibraryMetadata {
    EagleLibraryMetadata {
        smart_folders,
        ..Default::default()
    }
}

fn presets(db: &phoenix_db::PhoenixDb) -> Vec<Value> {
    let raw = read_meta(db.conn(), PRESETS_META_KEY).unwrap().unwrap();
    serde_json::from_str::<Value>(&raw)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn ids(db: &phoenix_db::PhoenixDb) -> Vec<String> {
    presets(db)
        .iter()
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect()
}

fn sample() -> Vec<Value> {
    vec![
        sf(
            "SF1",
            "Five stars",
            json!([{"rules": [{"property": "rating", "method": "equal", "value": 5}]}]),
        ),
        sf(
            "SF2",
            "In A",
            json!([{"rules": [
                {"property": "folders", "method": "union", "value": ["FOLDER_A"]},
                {"property": "flash", "method": "equal", "value": "fired"}
            ]}]),
        ),
        sf(
            "SF3",
            "Untranslatable",
            json!([{"rules": [{"property": "bpm", "method": ">", "value": [120]}]}]),
        ),
    ]
}

#[test]
fn import_keeps_the_defaults_and_is_idempotent() {
    let db = db();
    let first = import_smart_folders(db.conn(), &root(sample())).unwrap();
    assert_eq!((first.added, first.updated, first.skipped), (2, 0, 1));
    assert_eq!(first.issues.len(), 3, "{:?}", first.issues);
    assert_eq!(
        ids(&db),
        [
            "top-rated",
            "unseen-videos",
            "portrait-shots",
            "eagle-SF1",
            "eagle-SF2"
        ]
    );
    assert_eq!(presets(&db)[4]["extra"]["folders"], json!([7]));

    let again = import_smart_folders(db.conn(), &root(sample())).unwrap();
    assert_eq!(
        again,
        SmartFolderImport::default(),
        "second pass changes nothing"
    );
    assert_eq!(ids(&db).len(), 5, "no duplicates");

    let book = read_imported(db.conn());
    assert!(book["SF1"].imported && book["SF1"].issues.is_empty());
    assert_eq!(book["SF2"].issues.len(), 1);
    assert!(!book["SF3"].imported);
}

#[test]
fn import_appends_to_a_saved_list_and_respects_renames_and_deletes() {
    let db = db();
    write_meta(
        db.conn(),
        PRESETS_META_KEY,
        &json!([{"id": "smart-1", "name": "Mine"}]).to_string(),
    )
    .unwrap();
    import_smart_folders(db.conn(), &root(sample())).unwrap();
    assert_eq!(ids(&db), ["smart-1", "eagle-SF1", "eagle-SF2"]);

    // The user renames SF1 and deletes SF2 in Suzaku.
    let mut list = presets(&db);
    list[1]["name"] = json!("Best");
    list.remove(2);
    write_meta(db.conn(), PRESETS_META_KEY, &Value::Array(list).to_string()).unwrap();

    // Eagle edits SF1's rule (not its name) and SF2's rule.
    let mut edited = sample();
    edited[0]["conditions"][0]["rules"][0]["value"] = json!(4);
    edited[1]["conditions"][0]["rules"][1]["value"] = json!([1600]);
    let r = import_smart_folders(db.conn(), &root(edited.clone())).unwrap();
    assert_eq!((r.added, r.updated), (0, 1));
    let list = presets(&db);
    assert_eq!(
        ids(&db),
        ["smart-1", "eagle-SF1"],
        "a deleted preset stays deleted"
    );
    assert_eq!(list[1]["name"], "Best", "the Suzaku rename survives");
    assert_eq!(list[1]["extra"]["rating_set"], 1 << 4);

    // An Eagle rename wins.
    edited[0]["name"] = json!("Four stars");
    let r = import_smart_folders(db.conn(), &root(edited)).unwrap();
    assert_eq!(r.updated, 1);
    assert_eq!(presets(&db)[1]["name"], "Four stars");
}

#[test]
fn a_skipped_folder_imports_once_it_becomes_translatable() {
    let db = db();
    let gone = vec![sf(
        "SF9",
        "Later",
        json!([{"rules": [{"property": "folders", "method": "union", "value": ["FOLDER_B"]}]}]),
    )];
    let r = import_smart_folders(db.conn(), &root(gone.clone())).unwrap();
    assert_eq!((r.added, r.skipped), (0, 1));
    assert!(
        read_meta(db.conn(), PRESETS_META_KEY).unwrap().is_none(),
        "nothing imported: the defaults stay implicit"
    );
    db.conn()
        .execute(
            "INSERT INTO folders (id, eagle_id, name) VALUES (9, 'FOLDER_B', 'B')",
            [],
        )
        .unwrap();
    let r = import_smart_folders(db.conn(), &root(gone)).unwrap();
    assert_eq!(r.added, 1);
    assert_eq!(ids(&db).last().unwrap(), "eagle-SF9");
}

#[test]
fn no_smart_folders_writes_nothing() {
    let db = db();
    let r = import_smart_folders(db.conn(), &root(Vec::new())).unwrap();
    assert_eq!(r, SmartFolderImport::default());
    assert!(read_meta(db.conn(), PRESETS_META_KEY).unwrap().is_none());
    assert!(read_meta(db.conn(), IMPORTED_META_KEY).unwrap().is_none());
}

/// One numeric rule on `property` → the translated range, or the reason it was dropped.
fn range_of(
    property: &str,
    method: &str,
    value: Value,
    unit: Option<&str>,
) -> std::result::Result<Value, String> {
    let mut rule = json!({"property": property, "method": method, "value": value});
    if let Some(u) = unit {
        rule["unit"] = json!(u);
    }
    let t = one(sf(
        "N",
        "Numbers",
        json!([{"rules": [rule, {"property": "rating", "method": "equal", "value": 1}]}]),
    ));
    match t.issues.first() {
        Some(issue) => Err(issue.reason.clone()),
        None => {
            let key = match property {
                "fileSize" => "size_bytes",
                "duration" => "duration_ms",
                p => p,
            };
            Ok(t.preset.unwrap()["extra"][key].clone())
        }
    }
}

#[test]
fn numeric_bounds_never_overflow_or_narrow() {
    // Far past any real value: dropped (the preset only widens), never a panic or a wrap.
    assert!(range_of("height", ">", json!([1e20]), None).is_err());
    assert!(range_of("fileSize", ">=", json!([1e308]), Some("mb")).is_err());
    assert!(range_of("fileSize", ">", json!([1e300]), Some("gb")).is_err());
    // An upper bound that far out is simply no limit worth keeping beyond i64::MAX.
    assert_eq!(
        range_of("duration", "<=", json!([1e300]), Some("h")).unwrap(),
        json!({"min": null, "max": i64::MAX as u64})
    );
    // A negative lower bound keeps zero in.
    assert_eq!(
        range_of("width", ">", json!([-5]), None).unwrap(),
        json!({"min": 0, "max": null})
    );
    assert_eq!(
        range_of("width", ">=", json!([-5]), None).unwrap(),
        json!({"min": 0, "max": null})
    );
    // Negative exact values and negative ranges match nothing: refused, not turned into 0.
    assert!(range_of("width", "=", json!([-1]), None).is_err());
    assert!(range_of("width", "between", json!([-10, -5]), None).is_err());
    assert_eq!(
        range_of("width", "between", json!([-10, 5]), None).unwrap(),
        json!({"min": 0, "max": 5})
    );
    assert_eq!(
        range_of("fileSize", "between", json!([0.5, 1]), Some("kb")).unwrap(),
        json!({"min": 512, "max": 1024})
    );
}

#[test]
fn several_values_in_a_single_value_rule_are_refused() {
    for rule in [
        json!({"property": "type", "method": "equal", "value": ["png", "jpg"]}),
        json!({"property": "rating", "method": "equal", "value": [4, 5]}),
        json!({"property": "type", "method": "equal", "value": []}),
    ] {
        let t = one(sf(
            "M",
            "Multi",
            json!([{"rules": [rule.clone(), {"property": "width", "method": ">", "value": [1]}]}]),
        ));
        assert_eq!(t.issues.len(), 1, "{rule}: {:?}", t.issues);
        let p = t.preset.unwrap();
        assert!(p["extensions"].as_array().unwrap().is_empty(), "{rule}");
        assert!(p["extra"].get("rating_set").is_none(), "{rule}");
    }
    // One-element arrays are the documented shape and still work.
    let t = one(sf(
        "M1",
        "One",
        json!([{"rules": [
            {"property": "type", "method": "equal", "value": ["png"]},
            {"property": "rating", "method": "equal", "value": ["5"]}
        ]}]),
    ));
    assert!(t.issues.is_empty(), "{:?}", t.issues);
}

#[test]
fn fractional_day_windows_are_refused() {
    let t = one(sf(
        "D",
        "Days",
        json!([{"rules": [
            {"property": "btime", "method": "within", "value": [7.5]},
            {"property": "rating", "method": "equal", "value": 1}
        ]}]),
    ));
    assert_eq!(t.issues.len(), 1);
    assert!(t.preset.unwrap()["extra"].get("added").is_none());
}

#[test]
fn changed_untranslated_rules_are_reported_again_without_touching_the_preset() {
    let db = db();
    let with = |extra: Vec<Value>| {
        let mut rules = vec![json!({"property": "rating", "method": "equal", "value": 5})];
        rules.extend(extra);
        vec![sf("SF1", "Fives", json!([{"rules": rules}]))]
    };
    let flash = json!({"property": "flash", "method": "equal", "value": "fired"});
    let bpm = json!({"property": "bpm", "method": ">", "value": [120]});

    let r = import_smart_folders(db.conn(), &root(with(vec![flash.clone()]))).unwrap();
    assert_eq!((r.added, r.issues.len()), (1, 1));
    // The user renames it; the stored preset must not be rewritten by an issue-only change.
    let mut list = presets(&db);
    list[3]["name"] = json!("Best");
    write_meta(db.conn(), PRESETS_META_KEY, &Value::Array(list).to_string()).unwrap();

    // Another untranslatable rule appears in Eagle: reported, the preset is untouched.
    let r = import_smart_folders(db.conn(), &root(with(vec![flash.clone(), bpm]))).unwrap();
    assert_eq!((r.added, r.updated), (0, 0));
    assert_eq!(r.issues.len(), 2, "{:?}", r.issues);
    assert_eq!(read_imported(db.conn())["SF1"].issues.len(), 2);
    assert_eq!(presets(&db)[3]["name"], "Best");

    // Both are removed in Eagle: the stale warnings go away.
    let r = import_smart_folders(db.conn(), &root(with(Vec::new()))).unwrap();
    assert_eq!((r.added, r.updated, r.issues.len()), (0, 0, 0));
    assert!(read_imported(db.conn())["SF1"].issues.is_empty());
    assert_eq!(presets(&db)[3]["name"], "Best");

    // And nothing more happens once it is settled.
    let r = import_smart_folders(db.conn(), &root(with(Vec::new()))).unwrap();
    assert_eq!(r, SmartFolderImport::default());

    // A skipped folder whose untranslatable rule changes is re-reported too.
    let skipped = |value: &str| {
        vec![sf(
            "SK",
            "Flash",
            json!([{"rules": [{"property": "flash", "method": "equal", "value": value}]}]),
        )]
    };
    let mut both = with(Vec::new());
    both.extend(skipped("A"));
    import_smart_folders(db.conn(), &root(both)).unwrap();
    let mut both = with(Vec::new());
    both.extend(skipped("B"));
    let r = import_smart_folders(db.conn(), &root(both)).unwrap();
    assert_eq!(r.skipped, 1);
    assert!(
        read_imported(db.conn())["SK"].issues[0]
            .rule
            .contains("\"B\"")
    );
}

#[test]
fn skipped_folders_deleted_in_eagle_are_forgotten() {
    let db = db();
    import_smart_folders(db.conn(), &root(sample())).unwrap();
    assert!(read_imported(db.conn()).contains_key("SF3"));
    // SF3 (never imported) is deleted in Eagle; SF1 / SF2 (imported) stay as delete guards.
    let r = import_smart_folders(db.conn(), &root(sample()[..2].to_vec())).unwrap();
    assert_eq!(r, SmartFolderImport::default());
    let book = read_imported(db.conn());
    assert!(!book.contains_key("SF3"));
    assert!(book.contains_key("SF1") && book.contains_key("SF2"));
    // Also when the last smart folder goes.
    import_smart_folders(db.conn(), &root(sample())).unwrap();
    import_smart_folders(db.conn(), &root(Vec::new())).unwrap();
    let book = read_imported(db.conn());
    assert!(!book.contains_key("SF3") && book.contains_key("SF1"));
}

#[test]
fn translates_exif_camera_iso_aperture_focal_and_shutter_rules() {
    let t = one(sf(
        "SF_EXIF",
        "Sony Prime Shots",
        json!([{"match": "AND", "rules": [
            {"property": "camera", "method": "contain", "value": "ILCE-7M4"},
            {"property": "lens", "method": "contain", "value": "50mm"},
            {"property": "iso", "method": "between", "value": [400, 1600]},
            {"property": "aperture", "method": "<=", "value": "f/2.8"},
            {"property": "focalLength", "method": "equal", "value": "50mm"},
            {"property": "shutterSpeed", "method": "<=", "value": "1/125"}
        ]}]),
    ));
    assert!(
        t.issues.is_empty(),
        "expected clean EXIF translation: {:?}",
        t.issues
    );
    let preset = t.preset.expect("preset created");
    let exif = &preset["extra"]["exif"];
    assert_eq!(exif["camera_text"], json!("ILCE-7M4"));
    assert_eq!(exif["lens_text"], json!("50mm"));
    assert_eq!(exif["iso"], json!({"min": 400, "max": 1600}));
    assert_eq!(exif["aperture"], json!({"min": null, "max": 2.8}));
    assert_eq!(exif["focal_length_mm"], json!({"min": 50.0, "max": 50.0}));
    assert_eq!(exif["exposure_secs"], json!({"min": null, "max": 0.008}));
}
