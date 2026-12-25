use super::*;
use crate::validate::{json_type, validate_item_metadata, validate_mtime, validate_root_metadata};
use std::path::Path;

// Embed fixtures so a cross-compiled test binary exercises the native
// filesystem without needing the source checkout on the test machine.
fn fixture(name: &str) -> String {
    macro_rules! fixtures {
        ($($name:literal),+ $(,)?) => {
            match name {
                $($name => include_str!(concat!("../../tests/fixtures/eagle4/", $name)),)+
                _ => panic!("unknown fixture {name}"),
            }
        };
    }
    fixtures!(
        "item_image.json",
        "item_image_small_nothumb.json",
        "item_other_nopreview.json",
        "item_trashed.json",
        "item_video.json",
        "mtime.json",
        "root_metadata.json",
    )
    .to_owned()
}

fn json(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).unwrap()
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    db: PathBuf,
}

const IMG: &str = "MX27WCY67882G";
const SMALL: &str = "MX27WCY6AB12C";
const VIDEO: &str = "MX27WCY6VID01";

fn put_item(root: &Path, meta_fixture: &str, payload: &[u8], thumb: bool) -> Value {
    let v = json(meta_fixture);
    let id = v["id"].as_str().unwrap();
    let dir = root.join("images").join(format!("{id}.info"));
    std::fs::create_dir_all(&dir).unwrap();
    let name = v["name"].as_str().unwrap();
    let ext = v["ext"].as_str().unwrap();
    std::fs::write(dir.join(format!("{name}.{ext}")), payload).unwrap();
    if thumb {
        std::fs::write(dir.join(format!("{name}_thumbnail.png")), b"RIFFxxxxWEBP").unwrap();
    }
    std::fs::write(dir.join("metadata.json"), fixture(meta_fixture)).unwrap();
    v
}

/// An Eagle library with three items, a Suzaku database holding them as the adopt would have, and
/// an empty Suzaku data folder.
fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Lib.library");
    std::fs::create_dir_all(root.join("images")).unwrap();
    std::fs::write(root.join("metadata.json"), fixture("root_metadata.json")).unwrap();
    std::fs::write(root.join("mtime.json"), fixture("mtime.json")).unwrap();
    std::fs::write(
        root.join("tags.json"),
        br#"{"historyTags":[],"starredTags":[]}"#,
    )
    .unwrap();
    // Eagle's own unknown key must survive.
    let mut img = put_item(&root, "item_image.json", b"jpeg bytes", true);
    img["foo"] = json!({"keep": [1, 2]});
    std::fs::write(
        root.join("images")
            .join(format!("{IMG}.info/metadata.json")),
        serde_json::to_vec(&img).unwrap(),
    )
    .unwrap();
    put_item(&root, "item_image_small_nothumb.json", b"png bytes", false);
    put_item(&root, "item_video.json", b"mp4 bytes", true);
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let db_path = data.join("suzaku.db");
    let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
    let c = db.conn();
    c.execute_batch(
        "INSERT INTO tag_groups (id, name, color_hex) VALUES (1, 'Medium', '#2196f3'), (2, 'Plain', '');
         INSERT INTO tags (id, name, group_id) VALUES (1, 'portrait', NULL), (2, 'outdoors', NULL),
            (3, 'video', NULL), (4, 'misc', 2), (5, '3d render', 1), (6, 'illustration', 1), (7, 'photo', 1);
         INSERT INTO folders (id, eagle_id, parent_id, name, description, tags_json, modified_at_ms, sort_order)
            VALUES (1, 'MUE33EP8XXD9C', NULL, 'Reference', '', '[]', 1790166804549, 0),
                   (2, 'MUE33EPA1B2C3', 1, 'Sub', '', '[]', 1790166804551, 0);",
    )
    .unwrap();
    for (id, fixture_name) in [
        (1, "item_image.json"),
        (2, "item_image_small_nothumb.json"),
        (3, "item_video.json"),
    ] {
        let v = json(fixture_name);
        let extra =
            json!({"modificationTime": v["modificationTime"], "lastModified": v["lastModified"]})
                .to_string();
        c.execute(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, duration_ms,
                                created_at_ms, modified_at_ms, rating, url, annotation, tags_text, eagle_extra_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,'',?15)",
            rusqlite::params![
                id,
                v["id"].as_str().unwrap(),
                v["name"].as_str().unwrap(),
                v["ext"].as_str().unwrap(),
                if fixture_name.contains("video") { "video" } else { "image" },
                v["size"].as_i64().unwrap(),
                v["width"].as_i64().unwrap_or(0),
                v["height"].as_i64().unwrap_or(0),
                v["duration"].as_f64().map(|d| (d * 1000.0) as i64),
                v["btime"].as_i64().unwrap(),
                v["mtime"].as_i64().unwrap(),
                v["star"].as_i64().unwrap_or(0),
                v["url"].as_str().unwrap(),
                v["annotation"].as_str().unwrap(),
                extra
            ],
        )
        .unwrap();
        for tag in v["tags"].as_array().unwrap() {
            c.execute(
                "INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
                 SELECT ?1, id, 0, 'eagle-import', 1 FROM tags WHERE name = ?2",
                rusqlite::params![id, tag.as_str().unwrap()],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO item_folders (item_id, folder_id, position) VALUES (?1, 2, 0)",
            [id],
        )
        .unwrap();
    }
    // The adopt leaves no changes behind.
    c.execute("DELETE FROM eagle_dirty", []).unwrap();
    c.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
        [root.to_string_lossy().as_ref()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('eagle_dirty_seeded', '1')",
        [],
    )
    .unwrap();
    c.execute(
        "INSERT INTO schema_meta (key, value) VALUES ('eagle_sync_watermark', '1795979673300')",
        [],
    )
    .unwrap();
    drop(db);
    Fx {
        _tmp: tmp,
        root,
        data,
        db: db_path,
    }
}

fn opts(f: &Fx) -> SyncOptions {
    SyncOptions {
        gate: GateOptions::disabled(),
        now_ms: Some(1_800_000_000_000),
        ..SyncOptions::new(&f.data)
    }
}

fn sql(f: &Fx, statement: &str) {
    let c = rusqlite::Connection::open(&f.db).unwrap();
    c.execute_batch(statement).unwrap();
}

fn no_cancel() -> AtomicBool {
    AtomicBool::new(false)
}

fn dry(f: &Fx, o: &SyncOptions) -> Result<SyncPlan> {
    plan(&f.db, &f.root, o, &mut |_| {}, &no_cancel())
}

fn run_apply(f: &Fx, o: &SyncOptions) -> Result<(SyncPlan, SyncReport)> {
    apply(&f.db, &f.root, o, &mut |_| {}, &no_cancel())
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.insert(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(&p).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn item_json(f: &Fx, id: &str) -> Map<String, Value> {
    serde_json::from_slice::<Value>(
        &std::fs::read(
            f.root
                .join("images")
                .join(format!("{id}.info/metadata.json")),
        )
        .unwrap(),
    )
    .unwrap()
    .as_object()
    .unwrap()
    .clone()
}

/// A new Suzaku-made item: a row, an uploads folder with a JPEG thumbnail.
fn add_new_item(f: &Fx, id: i64, eagle_id: &str) {
    let info = f.data.join("uploads").join(format!("{eagle_id}.info"));
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("fresh.png"), b"fresh bytes").unwrap();
    let mut jpg = Vec::new();
    image::DynamicImage::new_rgb8(8, 8)
        .write_to(
            &mut std::io::Cursor::new(&mut jpg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    std::fs::write(info.join("fresh_thumbnail.jpg"), jpg).unwrap();
    sql(
        f,
        &format!(
            "INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height, created_at_ms, modified_at_ms, rating, tags_text)
             VALUES ({id}, '{eagle_id}', 'fresh', 'png', 'image', 11, 8, 8, 1799999999000, 1799999999000, 2, '');
             INSERT INTO item_palettes (item_id, rank, r, g, b, ratio, oklab_bin) VALUES ({id}, 0, 1, 2, 3, 0.5, 0);
             INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES ({id}, 1, 0, 'user', 1);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES ({id}, 2, 0);"
        ),
    );
}

#[test]
fn the_fixtures_are_valid_eagle_4_data() {
    for name in [
        "item_image.json",
        "item_image_small_nothumb.json",
        "item_video.json",
        "item_trashed.json",
        "item_other_nopreview.json",
    ] {
        assert_eq!(
            validate_item_metadata(&json(name)),
            Vec::<String>::new(),
            "{name}"
        );
    }
    assert_eq!(
        validate_root_metadata(&json("root_metadata.json")),
        Vec::<String>::new()
    );
    assert_eq!(validate_mtime(&json("mtime.json")), Vec::<String>::new());
    // And the validator is not a rubber stamp.
    let mut bad = json("item_image.json");
    bad["star"] = json!(0);
    bad["tags"] = json!("x");
    bad.as_object_mut().unwrap().remove("lastModified");
    assert_eq!(validate_item_metadata(&bad).len(), 3);
}

#[test]
fn a_dry_run_counts_everything_and_writes_nothing() {
    let f = fx();
    sql(&f, "UPDATE items SET rating = 3 WHERE id = 1;
             INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (1, 3, 0, 'user', 1);
             UPDATE items SET trashed_at_ms = 1799999000000 WHERE id = 2;
             INSERT INTO folders (id, parent_id, name, sort_order, modified_at_ms) VALUES (3, 1, 'Made in Suzaku', 1, 1799999000000);");
    add_new_item(&f, 10, "MY00000000001");
    let before = snapshot(&f.root);
    let p = dry(&f, &opts(&f)).unwrap();
    assert_eq!(p.new_items.len(), 1, "{p:?}");
    assert_eq!(p.changed_items.len(), 2, "{p:?}");
    assert_eq!(p.new_folders, 1);
    assert!(p.folders_changed && !p.is_empty());
    assert!(
        p.summary().contains("1 new") && p.summary().contains("2 changed"),
        "{}",
        p.summary()
    );
    assert_eq!(snapshot(&f.root), before, "a dry run never writes to Eagle");
    assert!(!f.data.join("eagle-sync/backups").exists());
}

#[test]
fn a_confirmed_sync_reuses_the_previewed_folder_and_tag_group_ids() {
    let f = fx();
    sql(
        &f,
        "INSERT INTO folders (id, name, modified_at_ms) VALUES (3, 'Local', 123);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 3, 0);
             INSERT INTO tag_groups (id, name, color_hex) VALUES (3, 'Local tags', '');
             UPDATE items SET rating=5 WHERE id=2;",
    );
    add_new_item(&f, 10, "NEW01");
    let mut o = opts(&f);
    let preview = dry(&f, &o).unwrap();
    assert!(preview.tag_groups_changed && preview.folders_changed);
    o.confirmed = Some(preview.confirmation.clone());
    o.now_ms = Some(o.now_ms.unwrap() + 60_000);
    let (_, report) = run_apply(&f, &o).unwrap();
    assert!(report.folders_written && report.tag_groups_written);
    assert_eq!((report.changed_items, report.new_items), (2, 1));
    let folder = item_json(&f, IMG)["folders"][1].clone();
    let root = read_json(&f.root.join("metadata.json")).unwrap();
    assert!(
        root["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == folder && node["name"] == "Local")
    );
}

#[test]
fn confirmation_rechecks_writes_even_when_the_index_and_file_timestamp_do_not_change() {
    for case in [
        "note",
        "no longer changed",
        "deleted",
        "upload",
        "local",
        "new action",
        "settings",
    ] {
        let f = fx();
        let mut o = opts(&f);
        match case {
            "deleted" => sql(&f, "DELETE FROM items WHERE id=1"),
            "upload" => add_new_item(&f, 10, "NEW02"),
            "new action" => o.full = true,
            _ => sql(&f, "UPDATE items SET rating=5 WHERE id=1"),
        }
        let preview = dry(&f, &o).unwrap();
        o.confirmed = Some(preview.confirmation);
        let path = f.root.join(format!("images/{IMG}.info/metadata.json"));
        match case {
            "upload" => {
                let path = f.data.join("uploads/NEW02.info/fresh.png");
                let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(123456))
                    .unwrap();
            }
            "local" => sql(&f, "UPDATE items SET rating=4 WHERE id=1"),
            "settings" => {
                o.allow_eagle_newer = true;
                o.overwrite_conflicts = true;
            }
            _ => {
                let mut meta = item_json(&f, IMG);
                if case == "no longer changed" {
                    meta.insert("star".into(), json!(5));
                } else {
                    meta.insert("annotation".into(), json!("new note"));
                }
                std::fs::write(path, Value::Object(meta).to_string()).unwrap();
            }
        }
        let before = snapshot(&f.root);
        let err = run_apply(&f, &o).unwrap_err();
        assert!(err.to_string().contains("preview"), "{case} {err}");
        assert_eq!(before, snapshot(&f.root), "{case}");
    }
}

#[test]
fn comments_suzaku_edited_are_written_to_eagle_and_others_are_left_alone() {
    use phoenix_core::comment::{CommentAnchor, ItemComment};
    let f = fx();
    {
        let c = rusqlite::Connection::open(&f.db).unwrap();
        phoenix_db::comments::upsert_comment(
            &c,
            &ItemComment {
                id: "C1".into(),
                item_id: phoenix_core::ItemId(1),
                anchor: CommentAnchor::Region {
                    x: 5.0,
                    y: 6.0,
                    width: 70.0,
                    height: 80.0,
                },
                text: "the hat".into(),
                created_at_ms: 1,
                modified_at_ms: 2,
                eagle_extra_json: None,
            },
        )
        .unwrap();
    }
    let o = opts(&f);
    let (plan, report) = run_apply(&f, &o).unwrap();
    assert_eq!(report.changed_items, 1, "{plan:?} {report:?}");
    let img = item_json(&f, IMG);
    assert_eq!(
        img["comments"],
        json!([{"id": "C1", "x": 5, "y": 6, "width": 70, "height": 80,
                "annotation": "the hat", "lastModified": 2}])
    );
    assert!(validate_item_metadata(&Value::Object(img)).is_empty());
    assert!(
        item_json(&f, VIDEO).get("comments").is_none(),
        "an item whose comments Suzaku never edited is not given the key"
    );

    // Eagle adds a comment, then Suzaku deletes C1: only C1 leaves Eagle's list.
    let path = f
        .root
        .join("images")
        .join(format!("{IMG}.info/metadata.json"));
    let mut img = Value::Object(item_json(&f, IMG));
    img["comments"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "E2", "annotation": "from eagle", "lastModified": 3}));
    std::fs::write(&path, serde_json::to_vec(&img).unwrap()).unwrap();
    {
        let c = rusqlite::Connection::open(&f.db).unwrap();
        phoenix_db::comments::delete_comment(&c, phoenix_core::ItemId(1), "C1").unwrap();
    }
    run_apply(&f, &o).unwrap();
    assert_eq!(
        item_json(&f, IMG)["comments"],
        json!([{"id": "E2", "annotation": "from eagle", "lastModified": 3}])
    );

    // Deleting Suzaku's last pending comment removes it from Eagle too.
    {
        let c = rusqlite::Connection::open(&f.db).unwrap();
        let e2 = phoenix_db::comments::from_eagle_value(
            phoenix_core::ItemId(1),
            &json!({"id": "E2", "annotation": "from eagle", "lastModified": 3}),
            1,
        )
        .unwrap();
        phoenix_db::comments::upsert_comment(&c, &e2).unwrap();
        phoenix_db::comments::delete_comment(&c, phoenix_core::ItemId(1), "E2").unwrap();
    }
    run_apply(&f, &o).unwrap();
    assert_eq!(item_json(&f, IMG)["comments"], json!([]));
}

#[test]
fn apply_writes_only_the_differences_keeps_unknown_keys_and_backs_up_first() {
    let f = fx();
    sql(&f, "UPDATE items SET rating = 3, annotation = 'new note' WHERE id = 1;
             INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (1, 3, 0, 'user', 1);
             DELETE FROM item_tags WHERE item_id = 1 AND tag_id = 1;
             UPDATE items SET trashed_at_ms = 1799999000000 WHERE id = 2;
             INSERT INTO folders (id, parent_id, name, sort_order, modified_at_ms) VALUES (3, 1, 'Made in Suzaku', 1, 1799999000000);
             INSERT INTO item_folders (item_id, folder_id, position) VALUES (1, 3, 0);");
    add_new_item(&f, 10, "MY00000000001");
    let before = snapshot(&f.root);
    let o = opts(&f);
    let (plan, report) = run_apply(&f, &o).unwrap();
    assert_eq!(
        (report.new_items, report.changed_items),
        (1, 2),
        "{plan:?} {report:?}"
    );

    let img = item_json(&f, IMG);
    assert_eq!(img["star"], 3);
    assert_eq!(img["annotation"], "new note");
    assert_eq!(img["tags"], json!(["outdoors", "video"]));
    assert_eq!(
        img["foo"],
        json!({"keep": [1, 2]}),
        "keys Suzaku does not know are kept"
    );
    assert_eq!(
        img["palettes"],
        json("item_image.json")["palettes"],
        "palettes of existing items are Eagle's"
    );
    assert_eq!(img["lastModified"], 1_800_000_000_000i64);
    let new_folder = item_json(&f, IMG)["folders"].as_array().unwrap()[1]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(new_folder.len(), 13);
    let small = item_json(&f, SMALL);
    assert_eq!(small["isDeleted"], true);
    assert_eq!(small["deletedTime"], 1799999000000i64);
    assert_eq!(
        item_json(&f, VIDEO),
        json("item_video.json").as_object().unwrap().clone(),
        "untouched items are not rewritten"
    );

    // The new item: Eagle layout, a real PNG thumbnail, metadata.json, valid.
    let fresh = item_json(&f, "MY00000000001");
    assert_eq!(
        validate_item_metadata(&Value::Object(fresh.clone())),
        Vec::<String>::new()
    );
    assert_eq!(fresh["star"], 2);
    assert_eq!(fresh["tags"], json!(["portrait"]));
    assert_eq!(
        fresh["palettes"][0]["ratio"], 50.0,
        "fractions become Eagle's percentages"
    );
    let dir = f.root.join("images/MY00000000001.info");
    assert_eq!(
        std::fs::read(dir.join("fresh.png")).unwrap(),
        b"fresh bytes"
    );
    assert!(image::open(dir.join("fresh_thumbnail.png")).is_ok());
    assert!(
        !f.root.join("images/.szsync-MY00000000001").exists(),
        "staging is gone"
    );

    // Root metadata and mtime.json.
    let root_meta =
        serde_json::from_slice::<Value>(&std::fs::read(f.root.join("metadata.json")).unwrap())
            .unwrap();
    assert_eq!(validate_root_metadata(&root_meta), Vec::<String>::new());
    let sub = &root_meta["folders"][0]["children"];
    assert_eq!(sub.as_array().unwrap().len(), 2);
    assert_eq!(sub[1]["name"], "Made in Suzaku");
    assert_eq!(sub[1]["id"], new_folder.as_str());
    assert_eq!(
        root_meta["folders"][0]["orderBy"], "NAME",
        "unknown folder keys survive"
    );
    let mtime = serde_json::from_slice::<Value>(&std::fs::read(f.root.join("mtime.json")).unwrap())
        .unwrap();
    assert_eq!(validate_mtime(&mtime), Vec::<String>::new());
    assert_eq!(mtime[IMG], 1_800_000_000_000i64);
    assert_eq!(mtime["MY00000000001"], 1_800_000_000_000i64);
    assert_eq!(mtime["all"], 6, "5 + the new item");

    // The folder id is remembered by Suzaku, so Eagle's own folder keeps matching.
    let c = rusqlite::Connection::open(&f.db).unwrap();
    let eid: String = c
        .query_row("SELECT eagle_id FROM folders WHERE id = 3", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(eid, new_folder);

    // One backup set holds every rewritten file as it was.
    let backup = report.backup_dir.clone().unwrap();
    for rel in [
        "metadata.json",
        "mtime.json",
        &format!("images/{IMG}.info/metadata.json"),
        &format!("images/{SMALL}.info/metadata.json"),
    ] {
        assert_eq!(
            std::fs::read(backup.join("library").join(rel)).unwrap(),
            before[rel],
            "{rel}"
        );
    }
    assert_eq!(list_backups(&f.data).len(), 1);

    // Nothing is left to do, and the changes are cleared.
    let again = dry(&f, &o).unwrap();
    assert!(again.is_empty(), "{again:?}");
    assert!(last_sync_ms(&f.data).is_some());
    assert!(!f.data.join("eagle-sync/run.json").exists());
}

#[test]
fn new_items_validate_against_the_shapes_of_real_eagle_items() {
    let f = fx();
    add_new_item(&f, 10, "MY00000000001");
    run_apply(&f, &opts(&f)).unwrap();
    let fresh = item_json(&f, "MY00000000001");
    let real = json("item_image.json");
    for (key, value) in &fresh {
        if let Some(r) = real.get(key) {
            assert_eq!(
                json_type(value),
                json_type(r),
                "`{key}` has Eagle's JSON type"
            );
        }
    }
    for key in real.as_object().unwrap().keys() {
        assert!(
            fresh.contains_key(key),
            "a real Eagle image item always has `{key}`"
        );
    }
}

#[test]
fn outgoing_names_match_the_actual_files_without_renaming_the_local_display() {
    let f = fx();
    add_new_item(&f, 10, "NEW01");
    sql(
        &f,
        "UPDATE items SET name='  Photo: 7?*. ' WHERE id=1;
             UPDATE items SET name='NUL. ' WHERE id=10;",
    );
    let (_, report) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!((report.new_items, report.changed_items), (1, 1));
    for (id, name, ext) in [(IMG, "Photo_ 7__", "jpg"), ("NEW01", "_NUL", "png")] {
        assert_eq!(item_json(&f, id)["name"], name);
        let dir = f.root.join(format!("images/{id}.info"));
        assert!(dir.join(format!("{name}.{ext}")).is_file());
        assert!(dir.join(format!("{name}_thumbnail.png")).is_file());
    }
    let conn = rusqlite::Connection::open(&f.db).unwrap();
    let name: String = conn
        .query_row("SELECT name FROM items WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(name, "  Photo: 7?*. ");
    let mut o = opts(&f);
    o.full = true;
    assert!(
        dry(&f, &o).unwrap().is_empty(),
        "a sanitized name must not stay dirty"
    );
}

#[test]
fn mismatched_old_names_use_one_unambiguous_original_and_record_the_actual_moves() {
    let f = fx();
    let dir = f.root.join(format!("images/{IMG}.info"));
    std::fs::rename(dir.join("sample_photo_002.jpg"), dir.join("odd.JPG")).unwrap();
    std::fs::rename(
        dir.join("sample_photo_002_thumbnail.png"),
        dir.join("odd_thumbnail.png"),
    )
    .unwrap();
    sql(&f, "UPDATE items SET name='renamed' WHERE id=1;");
    let before = snapshot(&dir);
    let preview = dry(&f, &opts(&f)).unwrap();
    assert_eq!(preview.changed_items.len(), 1);
    assert_eq!(snapshot(&dir), before);
    let (_, report) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(report.changed_items, 1, "{report:?}");
    assert_eq!(
        std::fs::read(dir.join("renamed.jpg")).unwrap(),
        b"jpeg bytes"
    );
    assert!(dir.join("renamed_thumbnail.png").is_file());
    let backup = report.backup_dir.unwrap();
    let record = read_json(&backup.join(format!("renames/{IMG}.json"))).unwrap();
    let moves = record["batches"][0]["moves"].as_array().unwrap();
    assert_eq!(moves.len(), 2);
    for step in moves.iter().rev() {
        crate::exporter::rename_guarded(
            &dir.join(step["to"].as_str().unwrap()),
            &dir.join(step["from"].as_str().unwrap()),
        )
        .unwrap();
    }
    std::fs::copy(
        backup.join(format!("library/images/{IMG}.info/metadata.json")),
        dir.join("metadata.json"),
    )
    .unwrap();
    assert_eq!(snapshot(&dir), before);
}

#[test]
fn missing_and_ambiguous_originals_are_skipped_in_both_preview_and_apply() {
    for extra in [false, true] {
        let f = fx();
        let dir = f.root.join(format!("images/{IMG}.info"));
        std::fs::remove_file(dir.join("sample_photo_002.jpg")).unwrap();
        std::fs::write(dir.join("sample_photo_002_thumbnail.jpg"), b"jpeg thumb").unwrap();
        if extra {
            std::fs::write(dir.join("other.jpg"), b"a").unwrap();
            std::fs::write(dir.join("another.jpg"), b"b").unwrap();
        }
        sql(&f, "UPDATE items SET name='new name' WHERE id=1;");
        let before = snapshot(&dir);
        let preview = dry(&f, &opts(&f)).unwrap();
        assert_eq!(
            (preview.unreadable.len(), preview.changed_items.len()),
            (1, 0)
        );
        let (_, report) = run_apply(&f, &opts(&f)).unwrap();
        assert_eq!((report.skipped.len(), report.changed_items), (1, 0));
        assert_eq!(snapshot(&dir), before);
    }
}

#[test]
fn case_only_renames_move_both_files_and_preserve_an_independent_target() {
    for collision in [false, true] {
        let f = fx();
        let dir = f.root.join(format!("images/{IMG}.info"));
        let dest = dir.join("SAMPLE_PHOTO_002.jpg");
        if collision {
            if dest.exists() {
                continue;
            } // case-insensitive volume
            std::fs::write(&dest, b"separate asset").unwrap();
        }
        sql(&f, "UPDATE items SET name='SAMPLE_PHOTO_002' WHERE id=1;");
        let before = snapshot(&dir);
        let (_, report) = run_apply(&f, &opts(&f)).unwrap();
        if collision {
            assert_eq!(report.skipped.len(), 1);
            assert_eq!(snapshot(&dir), before);
        } else {
            let saved = snapshot(&dir);
            assert_eq!(saved["SAMPLE_PHOTO_002.jpg"], b"jpeg bytes");
            assert_eq!(saved["SAMPLE_PHOTO_002_thumbnail.png"], b"RIFFxxxxWEBP");
            assert_eq!(saved.len(), 3);
            assert_eq!(item_json(&f, IMG)["name"], "SAMPLE_PHOTO_002");
            let ledger = read_json(
                &report
                    .backup_dir
                    .unwrap()
                    .join(format!("renames/{IMG}.json")),
            )
            .unwrap();
            assert_eq!(ledger["batches"][0]["moves"].as_array().unwrap().len(), 4);
        }
    }
}

#[test]
fn a_rename_renames_the_files_and_survives_an_interrupted_run() {
    let f = fx();
    sql(&f, "UPDATE items SET name = 'renamed photo' WHERE id = 1;");
    run_apply(&f, &opts(&f)).unwrap();
    let dir = f.root.join(format!("images/{IMG}.info"));
    assert_eq!(item_json(&f, IMG)["name"], "renamed photo");
    assert!(
        dir.join("renamed photo.jpg").is_file()
            && dir.join("renamed photo_thumbnail.png").is_file()
    );
    assert!(!dir.join("sample_photo_002.jpg").exists());

    // A previous run renamed the files but died before writing metadata.json.
    let g = fx();
    let gdir = g.root.join(format!("images/{IMG}.info"));
    std::fs::rename(
        gdir.join("sample_photo_002.jpg"),
        gdir.join("renamed photo.jpg"),
    )
    .unwrap();
    std::fs::rename(
        gdir.join("sample_photo_002_thumbnail.png"),
        gdir.join("renamed photo_thumbnail.png"),
    )
    .unwrap();
    sql(&g, "UPDATE items SET name = 'renamed photo' WHERE id = 1;");
    run_apply(&g, &opts(&g)).unwrap();
    assert_eq!(item_json(&g, IMG)["name"], "renamed photo");
}

#[test]
fn it_refuses_while_eagle_runs_and_when_eagle_holds_unimported_changes() {
    let f = fx();
    sql(&f, "UPDATE items SET rating = 5 WHERE id = 1;");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut o = opts(&f);
    o.gate = GateOptions {
        api_port: listener.local_addr().unwrap().port(),
        probe_api: true,
        probe_processes: false,
        recent_write: std::time::Duration::ZERO,
    };
    let err = run_apply(&f, &o).unwrap_err();
    assert!(matches!(err, SyncError::EagleRunning(_)), "{err}");
    assert!(
        dry(&f, &o).unwrap().eagle_in_use.is_some(),
        "the dry run reports it instead of failing"
    );
    drop(listener);

    // Eagle changed an item after Suzaku's last import: newer value in mtime.json.
    let mtime_path = f.root.join("mtime.json");
    let mut mtime: Value = serde_json::from_slice(&std::fs::read(&mtime_path).unwrap()).unwrap();
    mtime[VIDEO] = json!(1_795_979_999_999i64);
    std::fs::write(&mtime_path, serde_json::to_vec(&mtime).unwrap()).unwrap();
    let o = opts(&f);
    let err = run_apply(&f, &o).unwrap_err();
    assert!(matches!(err, SyncError::EagleNewer(_)), "{err}");
    assert!(dry(&f, &o).unwrap().eagle_newer.is_some());
    assert!(
        item_json(&f, IMG).get("star").is_none(),
        "nothing was written"
    );
    let mut allowed = opts(&f);
    allowed.allow_eagle_newer = true;
    run_apply(&f, &allowed).unwrap();
    assert_eq!(item_json(&f, IMG)["star"], 5);
}

#[test]
fn an_item_eagle_changed_after_suzaku_read_it_is_a_conflict_and_is_left_alone() {
    let f = fx();
    sql(&f, "UPDATE items SET rating = 5 WHERE id = 1;");
    let path = f.root.join(format!("images/{IMG}.info/metadata.json"));
    let mut meta = item_json(&f, IMG);
    meta["annotation"] = json!("edited in Eagle");
    meta["lastModified"] = json!(1_795_979_800_000i64);
    std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
    let (plan, report) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(report.conflicts, 1);
    assert_eq!(item_json(&f, IMG)["annotation"], "edited in Eagle");
    assert!(item_json(&f, IMG).get("star").is_none());
    // Still dirty, so it is offered again once Eagle's change has been imported.
    let c = rusqlite::Connection::open(&f.db).unwrap();
    let dirty: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM eagle_dirty WHERE item_id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dirty, 1);
}

#[test]
fn a_cancelled_run_resumes_with_its_first_backups_and_finishes() {
    let f = fx();
    sql(
        &f,
        "UPDATE items SET rating = 1 WHERE id = 1; UPDATE items SET rating = 2 WHERE id = 2; UPDATE items SET rating = 3 WHERE id = 3;",
    );
    let o = opts(&f);
    let cancel = AtomicBool::new(false);
    let (_, first) = apply(
        &f.db,
        &f.root,
        &o,
        &mut |p| {
            if p.phase == "Comparing items" && p.done >= 1 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
        &cancel,
    )
    .unwrap();
    assert!(first.cancelled && first.changed_items < 3, "{first:?}");
    assert!(
        f.data.join("eagle-sync/run.json").exists(),
        "the run can be resumed"
    );
    let backup = first.backup_dir.clone().unwrap();
    let original = std::fs::read(backup.join("library/metadata.json")).ok();

    let (_, second) = run_apply(&f, &o).unwrap();
    assert!(second.resumed);
    assert_eq!(
        second.backup_dir.as_ref(),
        Some(&backup),
        "the same backup set"
    );
    assert_eq!(item_json(&f, IMG)["star"], 1);
    assert_eq!(item_json(&f, SMALL)["star"], 2);
    assert_eq!(item_json(&f, VIDEO)["star"], 3);
    let mtime: Value =
        serde_json::from_slice(&std::fs::read(f.root.join("mtime.json")).unwrap()).unwrap();
    for id in [IMG, SMALL, VIDEO] {
        assert!(
            mtime[id].as_i64().unwrap() >= 1_800_000_000_000,
            "{id} is in mtime.json"
        );
    }
    assert_eq!(
        original,
        std::fs::read(backup.join("library/metadata.json")).ok()
    );
    assert!(dry(&f, &o).unwrap().is_empty());
}

#[test]
fn deleted_items_go_to_eagles_trash_and_old_backup_sets_can_be_pruned() {
    let f = fx();
    sql(&f, "DELETE FROM items WHERE id = 3;");
    let mut real_clock = opts(&f);
    real_clock.now_ms = None;
    let (plan, report) = run_apply(&f, &real_clock).unwrap();
    assert_eq!(plan.deleted_items.len(), 1);
    assert_eq!(report.deleted_items, 1);
    assert_eq!(item_json(&f, VIDEO)["isDeleted"], true);
    assert!(
        f.root
            .join(format!("images/{VIDEO}.info/clip.mp4"))
            .is_file(),
        "Eagle's files are never removed"
    );
    for n in 0..3 {
        let mut o = opts(&f);
        o.now_ms = Some(now_ms() + 1000 * (n + 1));
        sql(
            &f,
            &format!("UPDATE items SET rating = {} WHERE id = 1;", n + 1),
        );
        run_apply(&f, &o).unwrap();
    }
    assert_eq!(list_backups(&f.data).len(), 4);
    assert_eq!(prune_backups(&f.data, 2), 2);
    assert_eq!(list_backups(&f.data).len(), 2);
}

#[test]
fn cancelled_new_items_keep_the_original_backup_and_each_counts_only_once() {
    let f = fx();
    add_new_item(&f, 10, "MY00000000001");
    add_new_item(&f, 11, "MY00000000002");
    let o = opts(&f);
    let cancel = no_cancel();
    let stamps = f.root.join("mtime.json");
    let original = std::fs::read(&stamps).unwrap();
    let (_, first) = apply(
        &f.db,
        &f.root,
        &o,
        &mut |p| {
            if p.phase == "Comparing items" && p.done == 1 {
                cancel.store(true, Ordering::Release);
            }
        },
        &cancel,
    )
    .unwrap();
    assert!(first.cancelled);
    assert_eq!(first.new_items, 1);
    assert_eq!(std::fs::read(&stamps).unwrap(), original);
    assert_eq!(prune_backups(&f.data, 0), 0);
    let preview = dry(&f, &o).unwrap();
    assert!(preview.resume_pending);
    assert_eq!(preview.new_items.len(), 1);
    let (_, next) = run_apply(&f, &o).unwrap();
    assert!(next.resumed);
    assert_eq!(next.backup_dir, first.backup_dir);
    assert_eq!(
        std::fs::read(next.backup_dir.unwrap().join("library/mtime.json")).unwrap(),
        original
    );
    let index = read_json(&stamps).unwrap();
    assert_eq!(index["all"], 7);
    for id in ["MY00000000001", "MY00000000002"] {
        assert_eq!(index[id], o.now_ms.unwrap());
    }
    // Simulate a process exit after the index swap but before clearing the ledger.
    sql(
        &f,
        "INSERT INTO eagle_sync_pending VALUES('MY00000000001',1800000000000,1)",
    );
    run_apply(&f, &o).unwrap();
    assert_eq!(read_json(&stamps).unwrap(), index);
    assert!(dry(&f, &o).unwrap().is_empty());
}

#[test]
fn preview_and_precancel_do_not_seed_dirty_rows_or_leave_a_ledger() {
    let f = fx();
    sql(
        &f,
        "DELETE FROM schema_meta WHERE key='eagle_dirty_seeded';
        UPDATE items SET suzaku_edited = 1, name = 'renamed' WHERE id = 1;
        DELETE FROM eagle_dirty;",
    );
    let before = snapshot(&f.root);
    let mut o = opts(&f);
    assert_eq!(dry(&f, &o).unwrap().changed_items.len(), 1);
    o.full = true;
    assert_eq!(dry(&f, &o).unwrap().checked_items, 3);
    let cancel = AtomicBool::new(true);
    let (_, r) = apply(&f.db, &f.root, &o, &mut |_| panic!(), &cancel).unwrap();
    assert!(r.cancelled);
    let c = rusqlite::Connection::open(&f.db).unwrap();
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM eagle_dirty", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(
        meta_value(&c, phoenix_db::sync_tracking::SEEDED_KEY)
            .unwrap()
            .is_none()
    );
    assert!(!f.data.join("eagle-sync").exists());
    assert_eq!(snapshot(&f.root), before);
}

#[test]
fn refuses_stale_or_malformed_index_and_external_edits_during_apply() {
    let f = fx();
    sql(&f, "UPDATE items SET rating=3 WHERE id=1;");
    let mut o = opts(&f);
    o.expected_root = Some(dry(&f, &o).unwrap().root_digest);
    let path = f.root.join("mtime.json");
    for edited in [r#"{"all":5}"#, "[]", "{", r#"{"all":"5"}"#] {
        std::fs::write(&path, edited).unwrap();
        assert!(matches!(run_apply(&f, &o), Err(SyncError::Invalid(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert!(!item_json(&f, IMG).contains_key("star"));
    }
    std::fs::write(&path, fixture("mtime.json")).unwrap();
    let modified = r#"{"all":5,"OTHER":195}"#;
    let error = apply(
        &f.db,
        &f.root,
        &o,
        &mut |p| {
            if p.phase == "Comparing items" {
                std::fs::write(&path, modified).unwrap();
            }
        },
        &no_cancel(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("changed while syncing"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), modified);
    let (_, resumed) = run_apply(&f, &opts(&f)).unwrap();
    assert!(resumed.resumed);
    assert_eq!(read_json(&path).unwrap()["OTHER"], 195);
    assert_eq!(read_json(&path).unwrap()[IMG], o.now_ms.unwrap());
}

#[test]
fn a_returning_drive_does_not_send_missing_items_to_trash() {
    let f = fx();
    sql(
        &f,
        "UPDATE items SET trashed_at_ms=100 WHERE id IN (1,2);
        UPDATE items SET suzaku_edited=32 WHERE id IN (1,2);
        DELETE FROM items WHERE id=2;",
    );
    let (plan, r) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(r.deleted_items, 0);
    assert_eq!(plan.deleted_items.len(), 0);
    for id in [IMG, SMALL] {
        assert_eq!(item_json(&f, id)["isDeleted"], false);
    }
}

#[test]
fn portable_marker_only_resumes_a_local_backup_and_pruning_preserves_unrelated_folders() {
    let f = fx();
    let ledger = f.data.join("eagle-sync");
    let external = f._tmp.path().join("elsewhere/20260201-090909");
    let local = ledger.join("backups/20260201-090909");
    let other = ledger.join("backups/keep-me");
    for path in [&external, &other] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        ledger.join("run.json"),
        json!({"backup":external}).to_string(),
    )
    .unwrap();
    assert!(run_apply(&f, &opts(&f)).is_err());
    std::fs::create_dir_all(&local).unwrap();
    sql(&f, "UPDATE items SET rating=3 WHERE id=1;");
    let (_, r) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(r.backup_dir, Some(local));
    assert!(snapshot(&external).is_empty());
    assert_eq!(prune_backups(&f.data, 0), 1);
    assert!(other.is_dir());
}

#[cfg(unix)]
#[test]
fn rejects_linked_backups_and_preserves_linked_item_metadata() {
    let f = fx();
    let outside = f._tmp.path().join("other");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, f.data.join("eagle-sync")).unwrap();
    let original = snapshot(&f.root);
    assert!(run_apply(&f, &opts(&f)).is_err());
    assert_eq!(snapshot(&f.root), original);
    assert!(snapshot(&outside).is_empty());
    std::fs::remove_file(f.data.join("eagle-sync")).unwrap();
    let meta = f.root.join(format!("images/{IMG}.info/metadata.json"));
    std::fs::rename(&meta, outside.join("metadata.json")).unwrap();
    std::os::unix::fs::symlink(outside.join("metadata.json"), &meta).unwrap();
    sql(&f, "UPDATE items SET rating=3 WHERE id=1;");
    let (p, r) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(p.unreadable.len(), 1);
    assert_eq!(r.skipped.len(), 1);
    assert!(meta.is_symlink());
    assert!(!item_json(&f, IMG).contains_key("star"));
}

#[test]
fn review_counts_millions_without_collecting_millions_of_rows() {
    let mut count: Counted<_> = (0..2_000_000).collect();
    assert_eq!(count.len(), 2_000_000);
    count.discard_last();
    assert_eq!(count.len(), 1_999_999);
    assert_eq!(count.examples, (0..200).collect::<Vec<_>>());
}

#[test]
fn upload_names_and_sidecars_cannot_replace_the_wrong_original() {
    let f = fx();
    for (key, id) in [
        (10, "MY00000000001"),
        (11, "MY00000000002"),
        (12, "MY00000000003"),
    ] {
        add_new_item(&f, key, id);
    }
    let uploads = f.data.join("uploads");
    let special = uploads.join("MY00000000001.info");
    std::fs::rename(
        special.join("fresh.png"),
        special.join("fresh_thumbnail.png"),
    )
    .unwrap();
    std::fs::rename(
        special.join("fresh_thumbnail.jpg"),
        special.join("fresh_thumbnail_thumbnail.jpg"),
    )
    .unwrap();
    let ambiguous = uploads.join("MY00000000002.info");
    std::fs::write(ambiguous.join("other.png"), b"wrong bytes").unwrap();
    let no_ext = uploads.join("MY00000000003.info");
    std::fs::rename(no_ext.join("fresh.png"), no_ext.join("fresh")).unwrap();
    sql(
        &f,
        "UPDATE items SET name='renamed' WHERE id=10; UPDATE items SET ext='' WHERE id=12;",
    );
    let preview = dry(&f, &opts(&f)).unwrap();
    assert_eq!(preview.new_items.len(), 2);
    assert_eq!(preview.unreadable.len(), 1);
    let (_, report) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!(report.skipped.len(), 1);
    let images = f.root.join("images");
    let exported = images.join("MY00000000001.info/renamed.png");
    assert_eq!(std::fs::read(&exported).unwrap(), b"fresh bytes");
    assert!(image::open(images.join("MY00000000001.info/renamed_thumbnail.png")).is_ok());
    assert!(!images.join("MY00000000002.info").exists());
    assert_eq!(
        std::fs::read(images.join("MY00000000003.info/fresh")).unwrap(),
        b"fresh bytes"
    );
    std::fs::write(&exported, b"changed independently").unwrap();
    assert_eq!(
        std::fs::read(special.join("fresh_thumbnail.png")).unwrap(),
        b"fresh bytes"
    );
}

#[test]
fn rename_never_replaces_metadata_nested_directories_or_unrelated_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let backup_dir = tempfile::tempdir().unwrap();
    let backup = BackupSet {
        dir: backup_dir.path().to_path_buf(),
    };
    let rename_item_files =
        |dir: &Path, old: &str, new: &str, ext: &str| -> Result<renames::Plan> {
            let plan =
                renames::Plan::inspect(dir, old, new, ext, blake3::hash(b"original"), None, IMG)?;
            plan.execute(dir, &backup, IMG)?;
            Ok(plan)
        };
    std::fs::write(dir.join("metadata.json"), b"original").unwrap();
    assert!(rename_item_files(dir, "metadata", "moved", "json").is_err());
    std::fs::create_dir(dir.join("a.png")).unwrap();
    assert!(rename_item_files(dir, "a", "b", "png").is_err());
    assert!(dir.join("a.png").is_dir());
    for (name, bytes) in [
        ("x.png", "original"),
        ("x_thumbnail.png", "thumb"),
        ("x_thumbnail-note.png", "note"),
    ] {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    let before = snapshot(dir);
    let moves = rename_item_files(dir, "x", "x_thumbnail", "png").unwrap();
    assert_eq!(
        std::fs::read(dir.join("x_thumbnail.png")).unwrap(),
        b"original"
    );
    assert_eq!(
        std::fs::read(dir.join("x_thumbnail_thumbnail.png")).unwrap(),
        b"thumb"
    );
    assert!(dir.join("x_thumbnail-note.png").is_file());
    moves.rollback(dir).unwrap();
    assert_eq!(before, snapshot(dir));
    std::fs::write(dir.join("y_thumbnail.png"), b"collision").unwrap();
    assert!(rename_item_files(dir, "x", "y", "png").is_err());
    assert!(dir.join("x.png").is_file());
    assert_eq!(
        std::fs::read(dir.join("y_thumbnail.png")).unwrap(),
        b"collision"
    );
}

#[test]
fn a_long_copy_requires_another_process_check_before_publication() {
    let f = fx();
    let conn = open_db(&f.db, Mode::Apply).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut gate = WriteGate {
        root: &f.root,
        options: GateOptions {
            api_port: listener.local_addr().unwrap().port(),
            probe_api: true,
            ..GateOptions::disabled()
        },
        last: std::time::Instant::now() - std::time::Duration::from_secs(11),
        db_version: conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap(),
    };
    assert!(matches!(
        gate.check(&conn, false),
        Err(SyncError::EagleRunning(_))
    ));
    drop(listener);
    gate.check(&conn, false).unwrap();
}

#[test]
fn refuses_a_second_writer_and_detects_eagle_starting_before_publish() {
    let f = fx();
    let ledger = Ledger::new(&f.data);
    let lock = ledger.lock().unwrap();
    assert!(
        run_apply(&f, &opts(&f))
            .unwrap_err()
            .to_string()
            .contains("already running")
    );
    drop(lock);
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let mut o = opts(&f);
    o.gate.api_port = port;
    o.gate.probe_api = true;
    sql(&f, "UPDATE items SET rating=3 WHERE id=1;");
    let mut listener = None;
    let error = apply(
        &f.db,
        &f.root,
        &o,
        &mut |p| {
            if p.phase == "Comparing items" && listener.is_none() {
                listener = Some(std::net::TcpListener::bind(("127.0.0.1", port)).unwrap());
            }
        },
        &no_cancel(),
    )
    .unwrap_err();
    assert!(matches!(error, SyncError::EagleRunning(_)));
    assert_eq!(
        read_json(&f.root.join("mtime.json")).unwrap(),
        json("mtime.json")
    );
    drop(listener);
    assert!(run_apply(&f, &opts(&f)).unwrap().1.resumed);
}

#[test]
fn root_edits_before_preview_require_import_or_explicit_override() {
    for (with_digest, group) in [(false, false), (true, false), (true, true)] {
        let f = fx();
        let path = f.root.join("metadata.json");
        let mut root = read_json(&path).unwrap();
        if with_digest {
            let (_, digest) = crate::root_meta::read_root_with_digest(&path).unwrap();
            crate::root_meta::remember_root(&rusqlite::Connection::open(&f.db).unwrap(), digest)
                .unwrap();
        }
        if group {
            root["tagsGroups"][0]["tags"] = json!(["photo"]);
        } else {
            root["folders"][0]["name"] = json!("edited externally");
            if !with_digest {
                root["folders"][0]["modificationTime"] = json!(1_800_000_000_000i64);
            }
        }
        std::fs::write(&path, root.to_string()).unwrap();
        let mut o = opts(&f);
        let preview = dry(&f, &o).unwrap();
        let warning = preview.eagle_newer.unwrap();
        assert!(warning.root_changed && !warning.summary().contains("0 items"));
        assert!(matches!(run_apply(&f, &o), Err(SyncError::EagleNewer(_))));
        assert!(!f.data.join("eagle-sync/run.json").exists());
        assert_eq!(read_json(&path).unwrap(), root);
        o.allow_eagle_newer = true;
        o.expected_root = Some(preview.root_digest);
        let (_, report) = run_apply(&f, &o).unwrap();
        assert!(report.folders_written || report.tag_groups_written);
        let backup = report.backup_dir.unwrap().join("library/metadata.json");
        assert_eq!(read_json(&backup).unwrap(), root);
        sql(&f, "UPDATE folders SET name='local edit' WHERE id=1");
        assert!(dry(&f, &opts(&f)).unwrap().eagle_newer.is_none());
    }
}

#[test]
fn reparenting_below_a_retained_eagle_branch_emits_each_folder_once() {
    let f = fx();
    let path = f.root.join("metadata.json");
    let mut root = read_json(&path).unwrap();
    let child = root["folders"][0]["children"][0].take();
    root["folders"][0]["children"] = json!([{
        "id":"ONLYEAGLE", "name":"Only in Eagle", "future":true,
        "children":[child, {"id":"OTHER", "name":"Other", "custom": {"a": 2}}]
    }]);
    root["tagsGroups"][1]["tags"] = json!(["misc", "photo"]);
    std::fs::write(&path, root.to_string()).unwrap();
    sql(
        &f,
        "UPDATE folders SET parent_id=NULL WHERE id=2; DELETE FROM folders WHERE id=1;",
    );
    let (_, report) = run_apply(&f, &opts(&f)).unwrap();
    assert!(report.folders_written && !report.tag_groups_written);
    let out = read_json(&path).unwrap();
    assert_eq!(out["folders"][0]["id"], "MUE33EPA1B2C3");
    assert_eq!(out["folders"][1]["id"], "MUE33EP8XXD9C");
    let kept = &out["folders"][1]["children"][0];
    assert_eq!(kept["future"], true);
    assert_eq!(
        kept["children"],
        json!([{"id":"OTHER", "name":"Other", "custom": {"a": 2}}])
    );
    assert_eq!(out["tagsGroups"], root["tagsGroups"]);
    assert!(dry(&f, &opts(&f)).unwrap().is_empty());
}

#[test]
fn malformed_or_unrepresentable_folder_trees_are_never_published() {
    let f = fx();
    let path = f.root.join("metadata.json");
    let root = read_json(&path).unwrap();
    for malformed in [
        json!({"name":"no id"}),
        json!({"id":"MUE33EP8XXD9C","name":"duplicate"}),
        json!({"id":"A","name":"broken", "children":{}}),
        json!({"id":"B","name":"broken", "tags":[1]}),
    ] {
        let mut source = root.clone();
        source["folders"].as_array_mut().unwrap().push(malformed);
        std::fs::write(&path, source.to_string()).unwrap();
        assert!(matches!(
            run_apply(&f, &opts(&f)),
            Err(SyncError::Invalid(_))
        ));
        assert_eq!(read_json(&path).unwrap(), source);
    }
    std::fs::write(&path, root.to_string()).unwrap();
    sql(&f, "UPDATE folders SET parent_id=2 WHERE id=1;");
    assert!(matches!(
        run_apply(&f, &opts(&f)),
        Err(SyncError::Invalid(_))
    ));
    sql(
        &f,
        "UPDATE folders SET parent_id=NULL WHERE id=1;
        WITH RECURSIVE tree(n) AS (VALUES(3) UNION ALL SELECT n+1 FROM tree WHERE n<70)
        INSERT INTO folders(id,parent_id,name) SELECT n,n-1,'child' FROM tree;",
    );
    let error = run_apply(&f, &opts(&f)).unwrap_err();
    assert!(error.to_string().contains("too deep"), "{error}");
    assert_eq!(read_json(&path).unwrap(), root);
    assert!(!f.data.join("eagle-sync/run.json").exists());
}

#[test]
fn a_deletion_is_checked_against_its_own_version_even_below_the_import_watermark() {
    for (change_file, change_index) in [(true, true), (true, false), (false, true)] {
        let f = fx();
        sql(
            &f,
            "DELETE FROM items WHERE id=1;
                 UPDATE items SET rating=3 WHERE id=2;
                 UPDATE folders SET description='pending local change' WHERE id=1;
                 UPDATE schema_meta SET value='1900000000000' WHERE key='eagle_sync_watermark';",
        );
        let later = 1_801_000_000_000i64;
        if change_file {
            let mut meta = item_json(&f, IMG);
            meta["lastModified"] = json!(later);
            meta["annotation"] = json!("new source note");
            std::fs::write(
                f.root.join(format!("images/{IMG}.info/metadata.json")),
                Value::Object(meta).to_string(),
            )
            .unwrap();
        }
        if change_index {
            let mut index = json("mtime.json");
            index[IMG] = json!(later);
            std::fs::write(f.root.join("mtime.json"), index.to_string()).unwrap();
        }
        let before = snapshot(&f.root);
        let mut o = opts(&f);
        let plan = dry(&f, &o).unwrap();
        assert!(plan.deleted_items.is_empty());
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.eagle_newer.unwrap().items, 1);
        assert!(matches!(run_apply(&f, &o), Err(SyncError::EagleNewer(_))));
        assert_eq!(
            before,
            snapshot(&f.root),
            "stop before writing even unrelated changes"
        );
        o.allow_eagle_newer = true;
        let safe = dry(&f, &o).unwrap();
        assert_eq!(
            (safe.deleted_items.len(), safe.conflicting_deletions.len()),
            (0, 1)
        );
        let (_, partial) = run_apply(&f, &o).unwrap();
        assert_eq!(
            (
                partial.deleted_items,
                partial.changed_items,
                partial.conflicts
            ),
            (0, 1, 1)
        );
        assert_ne!(item_json(&f, IMG).get("isDeleted"), Some(&json!(true)));
        o.overwrite_conflicts = true;
        assert_eq!(dry(&f, &o).unwrap().deleted_items.len(), 1);
        let (_, report) = run_apply(&f, &o).unwrap();
        assert_eq!(report.deleted_items, 1);
        let after = item_json(&f, IMG);
        assert_eq!(after["isDeleted"], true);
        assert_eq!(after["lastModified"], later + 1);
        assert_eq!(
            read_json(&f.root.join("mtime.json")).unwrap()[IMG],
            after["lastModified"]
        );
        if change_file {
            assert_eq!(after["annotation"], "new source note");
        }
    }
}

#[test]
fn a_tombstone_without_a_verified_source_version_cannot_trash_a_colliding_item() {
    for old_schema in [false, true] {
        let f = fx();
        if old_schema {
            sql(
                &f,
                "DROP TRIGGER eagle_dirty_items_delete; DROP TABLE eagle_deleted_versions;",
            );
        } else {
            sql(&f, "UPDATE items SET eagle_extra_json=NULL WHERE id=1;");
        }
        sql(&f, "DELETE FROM items WHERE id=1;");
        let before = snapshot(&f.root);
        let mut o = opts(&f);
        o.allow_eagle_newer = true;
        o.overwrite_conflicts = true;
        assert_eq!(dry(&f, &o).unwrap().conflicts.len(), 1);
        let (_, report) = run_apply(&f, &o).unwrap();
        assert_eq!((report.deleted_items, report.conflicts), (0, 1));
        assert_eq!(before, snapshot(&f.root));
    }
}

#[test]
fn editing_the_source_after_deletion_preflight_aborts_the_trash_write() {
    let f = fx();
    sql(
        &f,
        "DELETE FROM items WHERE id=1; UPDATE items SET rating=4 WHERE id=2;",
    );
    let path = f.root.join(format!("images/{IMG}.info/metadata.json"));
    let mut edit = item_json(&f, IMG);
    edit["annotation"] = json!("edited while syncing");
    edit["lastModified"] = json!(1_805_000_000_000i64);
    let edited = Value::Object(edit).to_string();
    let err = apply(
        &f.db,
        &f.root,
        &opts(&f),
        &mut |p| {
            if p.phase == "Comparing items" {
                std::fs::write(&path, &edited).unwrap();
            }
        },
        &no_cancel(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("changed during sync"), "{err}");
    assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
    assert!(dry(&f, &opts(&f)).unwrap().eagle_newer.is_some());
}

#[test]
fn an_index_change_after_preflight_stops_the_deletion_before_touching_the_item() {
    let f = fx();
    sql(
        &f,
        "DELETE FROM items WHERE id=1; UPDATE items SET rating=4 WHERE id=2;",
    );
    let before = item_json(&f, IMG);
    let path = f.root.join("mtime.json");
    let mut edited = json("mtime.json");
    edited[IMG] = json!(1_805_000_000_000i64);
    let err = apply(
        &f.db,
        &f.root,
        &opts(&f),
        &mut |p| {
            if p.phase == "Comparing items" {
                std::fs::write(&path, edited.to_string()).unwrap();
            }
        },
        &no_cancel(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("mtime.json"), "{err}");
    assert_eq!(item_json(&f, IMG), before);
    assert_eq!(read_json(&path).unwrap(), edited);
    assert_eq!(dry(&f, &opts(&f)).unwrap().conflicts.len(), 1);
}

// Leave the staging directory renamed, but interrupt the writer before
// the chunk commits its per-item metadata and timestamp index receipts.
fn interrupt_after_upload(f: &Fx) {
    add_new_item(f, 10, "UPLOAD01");
    let exit = std::panic::catch_unwind(|| {
        let _ = apply(
            &f.db,
            &f.root,
            &opts(f),
            &mut |p| {
                if p.phase == "Comparing items" && p.done == 1 {
                    panic!("simulated process exit");
                }
            },
            &no_cancel(),
        );
    });
    assert!(exit.is_err());
    assert!(f.root.join("images/UPLOAD01.info/fresh.png").is_file());
    assert!(f.data.join("eagle-sync/run.json").is_file());
    assert_eq!(
        read_json(&f.root.join("mtime.json")).unwrap(),
        json("mtime.json")
    );
}

#[test]
fn an_interrupted_upload_recovers_an_exact_match_even_without_a_dirty_row() {
    for has_dirty in [true, false] {
        let f = fx();
        interrupt_after_upload(&f);
        if !has_dirty {
            // Older local uploads can be found by the directory scan alone.
            sql(&f, "DELETE FROM eagle_dirty;");
        }
        let mut o = opts(&f);
        o.now_ms = Some(1_801_000_000_000);
        let before = snapshot(&f.root);
        let preview = dry(&f, &o).unwrap();
        assert!(preview.resume_pending);
        assert_eq!(preview.conflicts.len(), 0);
        assert_eq!(preview.new_items.len(), 1);
        assert_eq!(before, snapshot(&f.root));
        let (plan, report) = run_apply(&f, &o).unwrap();
        assert!(report.resumed);
        assert_eq!(
            (plan.new_items.len(), report.new_items, report.conflicts),
            (1, 1, 0)
        );
        let after = read_json(&f.root.join("mtime.json")).unwrap();
        assert_eq!(after["all"], 6);
        assert_eq!(after["UPLOAD01"], opts(&f).now_ms.unwrap());
        let c = rusqlite::Connection::open(&f.db).unwrap();
        let extra: String = c
            .query_row("SELECT eagle_extra_json FROM items WHERE id=10", [], |r| {
                r.get(0)
            })
            .unwrap();
        let extra: Value = serde_json::from_str(&extra).unwrap();
        assert_eq!(extra["modificationTime"], 1_799_999_999_000i64);
        assert_eq!(extra["lastModified"], after["UPLOAD01"]);
        for table in ["eagle_sync_publishing", "eagle_sync_pending"] {
            assert_eq!(
                c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        assert!(dry(&f, &o).unwrap().is_empty());
        run_apply(&f, &o).unwrap();
        assert_eq!(read_json(&f.root.join("mtime.json")).unwrap(), after);
    }
}

#[test]
fn a_matching_name_and_size_never_prove_an_interrupted_upload() {
    for case in [
        "destination",
        "source",
        "missing",
        "metadata",
        "no-proof",
        "wrong-set",
        "other-item",
        "old-schema",
        "untracked",
        "unrelated",
    ] {
        let f = fx();
        interrupt_after_upload(&f);
        let dir = f.root.join("images/UPLOAD01.info");
        match case {
            "destination" => std::fs::write(dir.join("fresh.png"), b"other bytes").unwrap(),
            "source" => std::fs::write(
                f.data.join("uploads/UPLOAD01.info/fresh.png"),
                b"other bytes",
            )
            .unwrap(),
            "missing" => std::fs::remove_file(dir.join("fresh.png")).unwrap(),
            "metadata" => {
                let mut meta = item_json(&f, "UPLOAD01");
                meta.insert(
                    "unknown".into(),
                    json!("same editable values, different file"),
                );
                std::fs::write(dir.join("metadata.json"), Value::Object(meta).to_string()).unwrap();
            }
            "no-proof" => sql(&f, "DELETE FROM eagle_sync_publishing"),
            "wrong-set" => sql(
                &f,
                "UPDATE eagle_sync_publishing SET backup='20000101-000000'",
            ),
            "other-item" => sql(&f, "UPDATE eagle_sync_publishing SET item_id=88"),
            "old-schema" => sql(&f, "DROP TABLE eagle_sync_publishing"),
            "untracked" => sql(
                &f,
                "DELETE FROM eagle_sync_publishing; DELETE FROM eagle_dirty;",
            ),
            "unrelated" => std::fs::remove_file(f.data.join("eagle-sync/run.json")).unwrap(),
            _ => unreachable!(),
        }
        let before = snapshot(&f.root);
        let mut o = opts(&f);
        o.allow_eagle_newer = true;
        o.overwrite_conflicts = true;
        let preview = dry(&f, &o).unwrap();
        assert_eq!(
            (preview.new_items.len(), preview.conflicts.len()),
            (0, 1),
            "{case}"
        );
        let (plan, report) = run_apply(&f, &o).unwrap();
        assert_eq!(
            (plan.conflicts.len(), report.conflicts, report.new_items),
            (1, 1, 0),
            "{case}"
        );
        assert_eq!(snapshot(&f.root), before, "{case}");
        let c = rusqlite::Connection::open(&f.db).unwrap();
        assert!(
            c.query_row(
                "SELECT eagle_extra_json IS NULL FROM items WHERE id=10",
                [],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
        );
        assert_eq!(dry(&f, &o).unwrap().conflicts.len(), 1, "{case}");
    }
}

#[cfg(unix)]
#[test]
fn interrupted_upload_rejects_a_link_even_to_identical_bytes() {
    let f = fx();
    interrupt_after_upload(&f);
    let path = f.root.join("images/UPLOAD01.info/fresh.png");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(f.data.join("uploads/UPLOAD01.info/fresh.png"), &path).unwrap();
    assert_eq!(dry(&f, &opts(&f)).unwrap().conflicts.len(), 1);
    let (_, report) = run_apply(&f, &opts(&f)).unwrap();
    assert_eq!((report.new_items, report.conflicts), (0, 1));
    assert!(path.is_symlink());
    assert_eq!(
        read_json(&f.root.join("mtime.json")).unwrap(),
        json("mtime.json")
    );
}

#[test]
fn an_interrupted_upload_can_resume_after_a_local_rename_and_rating() {
    let f = fx();
    interrupt_after_upload(&f);
    sql(&f, "UPDATE items SET name='after', rating=4 WHERE id=10;");
    let mut o = opts(&f);
    o.now_ms = Some(1_801_000_000_000);
    let preview = dry(&f, &o).unwrap();
    assert_eq!((preview.new_items.len(), preview.conflicts.len()), (1, 0));
    let (_, report) = run_apply(&f, &o).unwrap();
    assert_eq!((report.new_items, report.conflicts), (1, 0));
    let dir = f.root.join("images/UPLOAD01.info");
    assert_eq!(
        std::fs::read(dir.join("after.png")).unwrap(),
        b"fresh bytes"
    );
    assert!(!dir.join("fresh.png").exists());
    let item = item_json(&f, "UPLOAD01");
    assert_eq!(item["name"], "after");
    assert_eq!(item["star"], 4);
    let index = read_json(&f.root.join("mtime.json")).unwrap();
    assert_eq!(index["UPLOAD01"], item["lastModified"]);
    assert_eq!(index["all"], 6);
    assert!(dry(&f, &o).unwrap().is_empty());
}

#[test]
fn a_confirmed_tag_on_an_already_dirty_item_survives_a_concurrent_sync() {
    let f = fx();
    sql(
        &f,
        "UPDATE items SET rating=3 WHERE id=1; UPDATE eagle_dirty SET at_ms=1;",
    );
    let mut tagged = false;
    let err = apply(
        &f.db,
        &f.root,
        &opts(&f),
        &mut |p| {
            if !tagged && p.phase == "Comparing items" {
                tagged = true;
                sql(
                    &f,
                    "INSERT INTO item_tags(item_id, tag_id, suggested, source, updated_at_ms)
                     VALUES (1, 3, 0, 'ai:local', 100);",
                );
            }
        },
        &no_cancel(),
    )
    .unwrap_err();
    assert!(tagged && err.to_string().contains("edited Suzaku"), "{err}");
    let c = rusqlite::Connection::open(&f.db).unwrap();
    assert_eq!(
        c.query_row("SELECT at_ms FROM eagle_dirty WHERE item_id=1", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        1
    );
    assert!(
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM item_tags WHERE item_id=1 AND tag_id=3)",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
}

#[test]
fn a_concurrent_catalog_edit_cannot_be_overwritten_by_chunk_progress() {
    let f = fx();
    sql(&f, "UPDATE items SET rating=3 WHERE id=1");
    let mut edited = false;
    let err = apply(&f.db, &f.root, &opts(&f), &mut |p| {
        if !edited && p.phase == "Comparing items" {
            edited = true;
            sql(&f, r#"UPDATE items SET rating=4, eagle_extra_json=json_set(eagle_extra_json,'$.local',42) WHERE id=1"#);
        }
    }, &no_cancel()).unwrap_err();
    assert!(edited && err.to_string().contains("edited Suzaku"), "{err}");
    let c = rusqlite::Connection::open(&f.db).unwrap();
    let (rating, extra, dirty): (i64, Option<i64>, bool) = c.query_row(
        "SELECT rating, json_extract(eagle_extra_json,'$.local'), EXISTS(SELECT 1 FROM eagle_dirty WHERE item_id=1)
         FROM items WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    ).unwrap();
    assert_eq!((rating, extra, dirty), (4, Some(42), true));
    assert_eq!(
        read_json(&f.root.join("mtime.json")).unwrap(),
        json("mtime.json")
    );
    assert!(f.data.join("eagle-sync/run.json").is_file());
}

#[test]
fn an_absent_index_total_is_rebuilt_from_item_directories_not_sparse_timestamps() {
    for partial in [true, false] {
        let f = fx();
        let path = f.root.join("mtime.json");
        if partial {
            let mut index = json("mtime.json");
            index.as_object_mut().unwrap().remove("all");
            std::fs::write(&path, index.to_string()).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(f.root.join("images/.szsync-unpublished")).unwrap();
        std::fs::write(f.root.join("images/not_a_directory.info"), b"ignore").unwrap();
        add_new_item(&f, 10, "NEWITEM1");
        let before = snapshot(&f.root);
        assert_eq!(dry(&f, &opts(&f)).unwrap().new_items.len(), 1);
        assert_eq!(snapshot(&f.root), before);
        run_apply(&f, &opts(&f)).unwrap();
        let after = read_json(&path).unwrap();
        assert_eq!(after["all"], 4);
        assert_eq!(after["NEWITEM1"], opts(&f).now_ms.unwrap());
        if partial {
            assert_eq!(after[IMG], json("mtime.json")[IMG]);
        }
        run_apply(&f, &opts(&f)).unwrap();
        assert_eq!(read_json(&path).unwrap(), after);
    }
}

#[test]
fn cancelling_a_missing_total_recount_keeps_the_upload_and_resumes_without_duplicates() {
    let f = fx();
    let path = f.root.join("mtime.json");
    std::fs::remove_file(&path).unwrap();
    add_new_item(&f, 10, "NEWITEM1");
    let stop = no_cancel();
    let (_, first) = apply(
        &f.db,
        &f.root,
        &opts(&f),
        &mut |p| {
            if p.phase == "Counting library items" {
                stop.store(true, Ordering::Release);
            }
        },
        &stop,
    )
    .unwrap();
    assert!(first.cancelled);
    assert!(!path.exists());
    let (_, second) = run_apply(&f, &opts(&f)).unwrap();
    assert!(second.resumed);
    assert_eq!(read_json(&path).unwrap()["all"], 4);
}

#[test]
fn a_changed_item_checks_the_index_even_below_the_global_watermark() {
    let f = fx();
    sql(
        &f,
        "UPDATE items SET rating=3 WHERE id=1;
             UPDATE schema_meta SET value='1900000000000' WHERE key='eagle_sync_watermark'",
    );
    let newer = 1_805_000_000_000i64;
    let mut index = json("mtime.json");
    index[IMG] = json!(newer);
    let path = f.root.join("mtime.json");
    std::fs::write(&path, index.to_string()).unwrap();
    let before = snapshot(&f.root);
    let mut o = opts(&f);
    let preview = dry(&f, &o).unwrap();
    assert_eq!(
        (preview.changed_items.len(), preview.conflicts.len()),
        (0, 1)
    );
    let (_, report) = run_apply(&f, &o).unwrap();
    assert_eq!((report.changed_items, report.conflicts), (0, 1));
    assert_eq!(snapshot(&f.root), before);
    o.allow_eagle_newer = true;
    let safe = dry(&f, &o).unwrap();
    assert_eq!(
        (safe.changed_items.len(), safe.conflicting_edits.len()),
        (0, 1)
    );
    assert_eq!(run_apply(&f, &o).unwrap().1.changed_items, 0);
    assert_eq!(snapshot(&f.root), before);
    o.overwrite_conflicts = true;
    assert_eq!(run_apply(&f, &o).unwrap().1.changed_items, 1);
    assert_eq!(read_json(&path).unwrap()[IMG], newer + 1);
    assert_eq!(item_json(&f, IMG)["lastModified"], newer + 1);
}

#[test]
fn unfamiliar_shapes_are_never_discarded_to_make_an_edit() {
    for (field, value) in [
        ("tags", json!(["portrait", {"name":"external"}])),
        ("folders", json!([{"future":"value"}])),
        ("annotation", json!({"text":"external"})),
        ("lastModified", json!("unknown")),
    ] {
        let f = fx();
        sql(&f, "UPDATE items SET annotation='local' WHERE id=1;
                 INSERT INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms) VALUES (1, 3, 0, 'user', 1);");
        let mut item = item_json(&f, IMG);
        item.insert(field.into(), value);
        let path = f.root.join(format!("images/{IMG}.info/metadata.json"));
        std::fs::write(path, Value::Object(item).to_string()).unwrap();
        let before = snapshot(&f.root);
        let mut o = opts(&f);
        o.allow_eagle_newer = true;
        let preview = dry(&f, &o).unwrap();
        assert_eq!(
            (preview.changed_items.len(), preview.unreadable.len()),
            (0, 1),
            "{field}"
        );
        assert_eq!(run_apply(&f, &o).unwrap().1.skipped.len(), 1);
        assert_eq!(snapshot(&f.root), before);
        assert_eq!(dry(&f, &o).unwrap().unreadable.len(), 1);
    }
}

#[test]
fn deletion_preflight_honors_db_watermark_when_state_json_is_missing_and_versions_pruned() {
    let f = fx();
    // Hard-delete item 1 and sync the deletion to Eagle (sets isDeleted=true, keeps the
    // item folder on disk, and records both state.json and schema_meta['eagle_sync_back_watermark_ms']).
    sql(&f, "DELETE FROM items WHERE id=1;");
    let mut o = opts(&f);
    o.allow_eagle_newer = true;
    let (_, report) = run_apply(&f, &o).unwrap();
    assert_eq!(report.deleted_items, 1);

    // Simulate state.json being removed/reset and maintenance pruning the now-synced
    // `eagle_deleted_versions` row while retaining `deleted_items` (since `images/<id>.info`
    // is still in Eagle's trash).
    std::fs::remove_file(f.data.join("eagle-sync/state.json")).unwrap();
    assert!(last_sync_ms(&f.data).is_none());

    let mut conn = rusqlite::Connection::open(&f.db).unwrap();
    let wm: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM schema_meta WHERE key = ?1",
            [phoenix_db::maintenance::EAGLE_SYNC_BACK_WATERMARK_KEY],
            |r| r.get(0),
        )
        .unwrap();
    // Backdate deleted_at_ms strictly before the recorded sync-back watermark and prune.
    conn.execute(
        "UPDATE deleted_items SET deleted_at_ms = ?1 WHERE eagle_id = ?2",
        rusqlite::params![wm - 10_000, IMG],
    )
    .unwrap();
    let pruned = phoenix_db::maintenance::prune_tombstones(
        &mut conn,
        phoenix_db::maintenance::TombstonePruneOptions {
            cutoff_ms: wm + 10_000,
            eagle_sync_back_ms: None,
            client_sync_watermark_ms: None,
        },
    )
    .unwrap();
    assert_eq!(
        pruned.deleted_items_pruned, 0,
        "deleted_items row must stay while images/<id>.info is in Eagle's trash"
    );
    assert_eq!(
        pruned.eagle_deleted_versions_pruned, 1,
        "synced eagle_deleted_versions row may be pruned once past watermark and cutoff"
    );
    drop(conn);

    // A subsequent preflight must consult `schema_meta['eagle_sync_back_watermark_ms']` and
    // skip the already-synced deletion without reporting a missing-version conflict.
    let preview = dry(&f, &o).unwrap();
    assert!(
        preview.conflicts.is_empty(),
        "unexpected conflicts after state.json removal: {:?}",
        preview.conflicts
    );
    assert!(preview.deleted_items.is_empty());
}

#[test]
fn load_items_batches_a_chunk_and_keeps_its_order() {
    let f = fx();
    add_new_item(&f, 9, "NEWITEM000009");
    let conn = open_db(&f.db, Mode::DryRun).unwrap();
    let folders: HashMap<i64, String> = [
        (1, "MUE33EP8XXD9C".to_string()),
        (2, "MUE33EPA1B2C3".to_string()),
    ]
    .into();
    let items = load_items(&conn, &[3, 99, 9, 1, 2], &folders).unwrap();
    assert_eq!(
        items.iter().map(|i| i.id).collect::<Vec<_>>(),
        [3, 9, 1, 2],
        "input order, missing ids skipped"
    );
    let fresh = &items[1];
    assert_eq!(fresh.eagle_id, "NEWITEM000009");
    assert_eq!(fresh.tags, ["portrait"]);
    assert_eq!(fresh.folders, ["MUE33EPA1B2C3"]);
    assert_eq!(fresh.palettes, [([1, 2, 3], 0.5)]);
    assert!(fresh.extra.is_none());
    // Each item gets its own sorted confirmed tags, never a neighbour's.
    for item in &items {
        let expected: Vec<String> = conn
            .prepare(
                "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
                  WHERE it.item_id = ?1 AND it.suggested = 0 ORDER BY t.name",
            )
            .unwrap()
            .query_map([item.id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(item.tags, expected, "item {}", item.id);
        assert!(item.extra.is_some() || item.id == 9);
    }
    assert!(load_items(&conn, &[], &folders).unwrap().is_empty());
    assert!(load_items(&conn, &[404], &folders).unwrap().is_empty());
    // A folder Suzaku cannot name is an error for an item that is loaded.
    let partial: HashMap<i64, String> = [(1, "MUE33EP8XXD9C".to_string())].into();
    assert!(matches!(
        load_items(&conn, &[9], &partial),
        Err(SyncError::Invalid(_))
    ));
}

#[test]
fn eagle_newer_counts_like_one_lookup_per_entry() {
    let f = fx();
    // Known items with an older, newer, or no stored lastModified; tombstones that block a
    // re-import or do not; and many unknown ids, so several 500-entry batches run.
    sql(
        &f,
        "UPDATE items SET eagle_extra_json = '{\"lastModified\":1795979673400}' WHERE id = 1;
         UPDATE items SET eagle_extra_json = '{\"lastModified\":1795979679999}' WHERE id = 2;
         UPDATE items SET eagle_extra_json = NULL WHERE id = 3;
         INSERT INTO deleted_items (eagle_id, item_id, deleted_at_ms, reimportable)
              VALUES ('GONE0000000001', 50, 1, 0), ('GONE0000000002', 51, 1, 1);",
    );
    let conn = open_db(&f.db, Mode::DryRun).unwrap();
    let eagle_ids: Vec<String> = conn
        .prepare("SELECT eagle_id FROM items ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let above = 1_795_979_673_301_i64;
    let mut obj = Map::new();
    obj.insert("all".into(), json!(above + 10));
    obj.insert("BELOW000000001".into(), json!(1));
    for id in &eagle_ids {
        obj.insert(id.clone(), json!(above + 500));
    }
    obj.insert("GONE0000000001".into(), json!(above));
    obj.insert("GONE0000000002".into(), json!(above));
    for n in 0..1_234 {
        obj.insert(format!("UNKNOWN{n:07}"), json!(above + n));
    }

    // The old per-entry rule, as a reference.
    let watermark: i64 = 1_795_979_673_300;
    let expected = obj
        .iter()
        .filter(|(id, v)| *id != "all" && v.as_i64().is_some_and(|lm| lm > watermark))
        .filter(|(id, v)| {
            let lm = v.as_i64().unwrap();
            let known: Option<Option<i64>> = conn
                .query_row(
                    "SELECT json_extract(eagle_extra_json, '$.lastModified') FROM items WHERE eagle_id = ?1",
                    [id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .unwrap();
            match known {
                Some(Some(s)) => lm > s,
                Some(None) => true,
                None => !conn
                    .prepare("SELECT 1 FROM deleted_items WHERE eagle_id = ?1 AND reimportable = 0")
                    .unwrap()
                    .exists([id.as_str()])
                    .unwrap(),
            }
        })
        .count();
    let newer = eagle_newer(&conn, &obj, &no_cancel())
        .unwrap()
        .expect("newer");
    assert_eq!(newer.items, expected);
    assert_eq!(
        newer.items,
        1_234 + 1 + 1 + 1,
        "unknowns, item 1, item 3, re-importable tombstone"
    );
    assert!(!newer.capped);

    let cancelled = AtomicBool::new(true);
    assert!(eagle_newer(&conn, &obj, &cancelled).unwrap().is_none());
}

#[test]
fn progress_writes_land_in_one_batch_per_kind() {
    let f = fx();
    let conn = open_db(&f.db, Mode::Apply).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS eagle_sync_pending (
            eagle_id TEXT PRIMARY KEY, stamp INTEGER NOT NULL, is_new INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS eagle_sync_publishing (
            eagle_id TEXT PRIMARY KEY, item_id INTEGER NOT NULL,
            backup TEXT NOT NULL, metadata_digest BLOB NOT NULL
         ) WITHOUT ROWID;
         INSERT INTO eagle_sync_pending VALUES ('KEEPSTAMP0001', 900, 1), ('RAISE00000001', 5, 0);
         INSERT INTO eagle_sync_publishing VALUES ('NEW0000000001', 1, 'b', x'00'),
                                                  ('OLD0000000001', 2, 'b', x'00');
         INSERT INTO eagle_dirty (item_id, at_ms) VALUES (1, 10), (2, 10), (3, 5000);",
    )
    .unwrap();
    let gate = WriteGate {
        root: &f.root,
        options: GateOptions::disabled(),
        last: std::time::Instant::now(),
        db_version: conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap(),
    };
    let mut pending = BTreeMap::from([
        ("KEEPSTAMP0001".to_string(), (100, false)),
        ("RAISE00000001".to_string(), (50, true)),
        ("NEW0000000001".to_string(), (7, true)),
        ("OLD0000000001".to_string(), (8, false)),
    ]);
    let extras = vec![
        (1, "{\"lastModified\":1}".to_string()),
        (2, "{\"lastModified\":2}".to_string()),
        (1, "{\"lastModified\":3}".to_string()),
    ];
    write_db_progress(
        &conn,
        &gate,
        (&[1, 3, 404], &[404]),
        &extras,
        1_000,
        &mut pending,
    )
    .unwrap();
    assert!(pending.is_empty());

    let pending_rows: Vec<(String, i64, i64)> = conn
        .prepare("SELECT eagle_id, stamp, is_new FROM eagle_sync_pending ORDER BY eagle_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        pending_rows,
        [
            ("KEEPSTAMP0001".to_string(), 900, 1),
            ("NEW0000000001".to_string(), 7, 1),
            ("OLD0000000001".to_string(), 8, 0),
            ("RAISE00000001".to_string(), 50, 1),
        ]
    );
    let publishing: Vec<String> = conn
        .prepare("SELECT eagle_id FROM eagle_sync_publishing ORDER BY eagle_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(publishing, ["OLD0000000001"]);
    let extra = |id: i64| -> String {
        conn.query_row(
            "SELECT eagle_extra_json FROM items WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        extra(1),
        "{\"lastModified\":3}",
        "the last update of an item wins"
    );
    assert_eq!(extra(2), "{\"lastModified\":2}");
    let dirty: Vec<i64> = conn
        .prepare("SELECT item_id FROM eagle_dirty ORDER BY item_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(dirty, [2, 3], "only cleared rows older than the load go");

    // Relation edits of a cleared item are in Eagle now, unless Eagle never got the item
    // or a newer edit keeps it queued.
    conn.execute_batch(
        "DELETE FROM eagle_dirty;
         DELETE FROM eagle_tag_edits;
         DELETE FROM eagle_folder_edits;
         INSERT INTO eagle_dirty (item_id, at_ms) VALUES (1, 10), (2, 10), (3, 5000);
         INSERT INTO eagle_tag_edits (item_id, tag_id, added) VALUES (1, 1, 1), (2, 1, 1), (3, 1, 0);
         INSERT INTO eagle_folder_edits (item_id, folder_id, added) VALUES (1, 1, 0), (3, 1, 1);",
    )
    .unwrap();
    write_db_progress(
        &conn,
        &gate,
        (&[1, 2, 3], &[2]),
        &[],
        1_000,
        &mut BTreeMap::new(),
    )
    .unwrap();
    let edited = |table: &str| -> Vec<i64> {
        conn.prepare(&format!("SELECT item_id FROM {table} ORDER BY item_id"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert_eq!(edited("eagle_tag_edits"), [2, 3]);
    assert_eq!(edited("eagle_folder_edits"), [3]);

    // Nothing to write: no transaction at all.
    write_db_progress(&conn, &gate, (&[], &[]), &[], 1_000, &mut BTreeMap::new()).unwrap();
}

#[test]
fn folder_icon_syncs_to_and_clears_from_eagle_root_metadata() {
    let f = fx();
    sql(
        &f,
        r#"UPDATE folders SET eagle_extra_json = '{"icon":"palette","password":""}' WHERE id = 1;"#,
    );
    run_apply(&f, &opts(&f)).unwrap();
    let root = read_json(&f.root.join("metadata.json")).unwrap();
    assert_eq!(root["folders"][0]["icon"], "palette");
    assert!(
        crate::validate::validate_root_metadata(&root).is_empty(),
        "root metadata with custom folder icon must validate cleanly"
    );

    // Clearing the icon removes it from Eagle metadata.json on the next sync-back.
    sql(
        &f,
        r#"UPDATE folders SET eagle_extra_json = '{"password":""}' WHERE id = 1;"#,
    );
    run_apply(&f, &opts(&f)).unwrap();
    let root = read_json(&f.root.join("metadata.json")).unwrap();
    assert!(
        root["folders"][0].get("icon").is_none(),
        "cleared icon should be removed on sync-back: {}",
        root["folders"][0]
    );
}
