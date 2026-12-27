use std::time::Instant;

use phoenix_core::{ContentRating, Item};
use serde_json::json;

use super::test_support::*;
use super::*;

mod readoption {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../phoenix-eagle/tests/support/readoption.rs"
    ));
}

#[test]
fn re_adopt_preserves_local_relations() {
    readoption::exercise(|path, _| {
        LiveLibrary::open(path)
            .unwrap()
            .sync_from_eagle()
            .map(|_| ())
    });
}

#[test]
fn mtime_delta_adds_new_and_updates_modified_items_only() {
    let f = fixture("delta");
    let beta = id_of(&f.lib, "ITEMAAAAAAAA2");
    let gamma = id_of(&f.lib, "ITEMAAAAAAAA3");
    // A local rename of an unchanged item proves the sync never rewrites it.
    f.lib.set_name(gamma, "gamma-local").unwrap();

    write_item(
        &f.root,
        "ITEMAAAAAAAA2",
        "beta-renamed",
        5_000,
        &["F1"],
        &["warm"],
    );
    write_item(
        &f.root,
        "ITEMAAAAAAAA4",
        "delta",
        5_100,
        &["F2"],
        &["fresh"],
    );
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 5_000),
            ("ITEMAAAAAAAA3", 1_200),
            ("ITEMAAAAAAAA4", 5_100),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        report,
        EagleSyncReport {
            added: 1,
            updated: 1,
            new_tags: 1,
            ..EagleSyncReport::default()
        }
    );
    assert!(report.has_changes());
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", beta.0),
        "beta-renamed"
    );
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", gamma.0),
        "gamma-local"
    );
    let delta = id_of(&f.lib, "ITEMAAAAAAAA4");
    assert!(delta.0 > beta.0.max(gamma.0), "new ids go above MAX(id)");
    assert_eq!(tag_names(&f.lib, delta), vec!["fresh".to_string()]);
    assert_eq!(
        col::<i64>(&f.lib, "SELECT width FROM items WHERE id = ?1", delta.0),
        640
    );
    assert_eq!(
        col::<i64>(
            &f.lib,
            "SELECT COUNT(*) FROM item_palettes WHERE item_id = ?1",
            delta.0
        ),
        1
    );
    // FTS sees the new name.
    let hits: i64 = {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM items_fts WHERE items_fts MATCH '\"renamed\"'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(hits, 1);

    // A second pass with nothing new writes nothing.
    let again = f.lib.sync_from_eagle().unwrap();
    assert!(!again.has_changes(), "{again:?}");
}

#[test]
fn sync_keeps_suzaku_only_item_state() {
    let f = fixture("preserve");
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    f.lib.set_favourite(alpha, true).unwrap();
    f.lib.set_seen(alpha, true).unwrap();
    f.lib.add_tag(alpha, "mine", 10).unwrap();
    let local = f.lib.create_folder("Suzaku only", None).unwrap();
    f.lib.add_items_to_folder(&[alpha], local.id).unwrap();

    // Eagle drops "warm", adds "hot" and bumps lastModified.
    write_item(&f.root, "ITEMAAAAAAAA1", "alpha", 9_000, &["F1"], &["hot"]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 9_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.updated, 1, "{report:?}");
    assert_eq!(
        col::<i64>(&f.lib, "SELECT favourite FROM items WHERE id = ?1", alpha.0),
        1
    );
    assert_eq!(
        col::<i64>(&f.lib, "SELECT seen FROM items WHERE id = ?1", alpha.0),
        1
    );
    assert_eq!(
        tag_names(&f.lib, alpha),
        vec!["hot".to_string(), "mine".to_string()],
        "Suzaku tag kept, Eagle tags follow Eagle"
    );
    let in_local: i64 = col(
        &f.lib,
        "SELECT COUNT(*) FROM item_folders WHERE folder_id = ?1",
        local.id.0,
    );
    assert_eq!(in_local, 1, "membership of the Suzaku-only folder survives");
}

#[test]
fn incoming_sync_advances_the_root_baseline_for_the_outgoing_preview() {
    use phoenix_eagle::sync_back::{self, GateOptions, SyncOptions};
    let f = fixture("root-baseline");
    let mut options = SyncOptions::new(f.lib.data_dir());
    options.gate = GateOptions::disabled();
    let preview = || {
        sync_back::plan(
            &f.lib.db_path,
            &f.root,
            &options,
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap()
    };
    assert!(preview().eagle_newer.is_none());
    let later = now_ms() + 60_000;
    write_root_meta(
        &f.root,
        json!([folder_node(
            "F1",
            "External",
            later,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
    );
    assert!(preview().eagle_newer.unwrap().root_changed);
    f.lib.sync_from_eagle().unwrap();
    let f1 = folder_id_for(f.lib.db.lock().unwrap().conn(), "F1")
        .unwrap()
        .unwrap();
    f.lib
        .update_folder_description(f1, "Local notes".into())
        .unwrap();
    let plan = preview();
    assert!(plan.folders_changed);
    assert!(plan.eagle_newer.is_none());
}

#[test]
fn root_metadata_adds_and_renames_folders_without_clobbering_local_state() {
    let f = fixture("folders");
    let f1: u32 = {
        let db = f.lib.db.lock().unwrap();
        folder_id_for(db.conn(), "F1").unwrap().unwrap().0
    };
    f.lib.toggle_folder_pinned(FolderId(f1), true).unwrap();
    f.lib
        .update_folder_description(FolderId(f1), "my notes".into())
        .unwrap();
    f.lib
        .set_folder_color(FolderId(f1), Some("#ff0000".into()))
        .unwrap();

    // Eagle renames F1 (newer than Suzaku's local edits) and adds F3 under it.
    let later = now_ms() + 60_000;
    write_root_meta(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay 2026",
            later,
            json!([
                folder_node("F2", "Kyoto", 100, json!([])),
                folder_node("F3", "Osaka", later, json!([]))
            ])
        )]),
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.folders_synced, 2, "{report:?}");
    let db = f.lib.db.lock().unwrap();
    let (name, pinned, desc): (String, i64, Option<String>) = db
        .conn()
        .query_row(
            "SELECT name, pinned, description FROM folders WHERE id = ?1",
            [f1],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(name, "Cosplay 2026");
    assert_eq!(pinned, 1);
    assert_eq!(desc.as_deref(), Some("my notes"));
    let f3_parent: Option<u32> = db
        .conn()
        .query_row(
            "SELECT parent_id FROM folders WHERE eagle_id = 'F3'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(f3_parent, Some(f1));
    drop(db);
    assert_eq!(
        f.lib.folder_colors().get(&FolderId(f1)).map(String::as_str),
        Some("#FF0000")
    );
}

#[test]
fn eagle_smart_folders_become_presets_once_even_on_an_already_adopted_library() {
    let fx = fixture("smart-folders");
    let path = fx.root.join("metadata.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    meta["smartFolders"] = json!([{
        "id": "SFK",
        "name": "Kyoto picks",
        "conditions": [{"match": "AND", "boolean": "TRUE", "rules": [
            {"property": "folders", "method": "union", "value": ["F2"]},
            {"property": "flash", "method": "equal", "value": "fired"}
        ]}],
        "children": []
    }, {
        "id": "SFCAM",
        "name": "Flash only",
        "conditions": [{"rules": [{"property": "flash", "method": "equal", "value": "fired"}]}],
        "children": []
    }]);
    std::fs::write(&path, meta.to_string()).unwrap();
    assert!(fx.lib.load_smart_folders().is_none(), "nothing saved yet");

    // A fresh process (an upgraded Suzaku) re-reads the root file on its first pass.
    let lib = LiveLibrary::open(&fx.lib.db_path).unwrap();
    let report = lib.sync_from_eagle().unwrap();
    assert_eq!(
        (report.smart_folders, report.smart_folder_issues),
        (1, 3),
        "{report:?}"
    );
    assert!(report.has_changes());
    let presets = lib.load_smart_folders().expect("saved");
    let names: Vec<&str> = presets.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Top Rated (4★+)",
            "Unseen Videos",
            "Portraits",
            "Kyoto picks"
        ]
    );
    let kyoto = presets.last().unwrap();
    assert_eq!(kyoto.id, "eagle-SFK");
    let f2 = {
        let db = lib.db.lock().unwrap();
        folder_id_for(db.conn(), "F2").unwrap().unwrap()
    };
    assert_eq!(kyoto.extra.folders, vec![f2]);
    let notes = lib.load_smart_folder_notes();
    assert!(
        notes.per_preset["eagle-SFK"].contains("flash equal"),
        "{notes:?}"
    );
    assert_eq!((notes.imported, notes.dropped_rules), (1, 1));
    assert_eq!(notes.skipped.len(), 1, "{notes:?}");
    assert!(notes.skipped[0].starts_with("Flash only: flash equal"));

    // Every later pass, forced or not, leaves the list alone.
    let again = lib.sync_from_eagle().unwrap();
    assert_eq!((again.smart_folders, again.smart_folder_issues), (0, 0));
    assert_eq!(lib.load_smart_folders().unwrap().len(), 4, "no duplicates");
}

#[test]
fn a_smart_folder_that_cannot_be_imported_still_counts_as_a_change() {
    let fx = fixture("smart-folders-skipped");
    let path = fx.root.join("metadata.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    meta["smartFolders"] = json!([{
        "id": "SFCAM",
        "name": "Flash only",
        "conditions": [{"rules": [{"property": "flash", "method": "equal", "value": "fired"}]}],
        "children": []
    }]);
    std::fs::write(&path, meta.to_string()).unwrap();
    let report = fx.lib.sync_from_eagle().unwrap();
    assert_eq!(
        (report.smart_folders, report.smart_folder_issues),
        (0, 2),
        "{report:?}"
    );
    // The live watcher only delivers (and announces) reports with changes.
    assert!(report.has_changes());
    assert!(
        fx.lib.load_smart_folders().is_none(),
        "no preset was written"
    );
    assert_eq!(fx.lib.load_smart_folder_notes().skipped.len(), 1);
    // Settled: the next pass reports nothing.
    let again = fx.lib.sync_from_eagle().unwrap();
    assert!(!again.has_changes(), "{again:?}");
}

#[test]
fn fallback_dir_scan_finds_new_items_without_mtime_json() {
    let f = fixture("fallback");
    std::fs::remove_file(f.root.join("mtime.json")).unwrap();
    write_item(&f.root, "ITEMAAAAAAAA5", "epsilon", 7_000, &[], &[]);
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 1, "{report:?}");
    assert_eq!(
        report.updated, 0,
        "unchanged items are not rewritten: {report:?}"
    );
    id_of(&f.lib, "ITEMAAAAAAAA5");
}

#[test]
fn targeted_id_sync_is_fast_and_refreshes_the_catalog() {
    let f = fixture("targeted");
    crate::library::tests::install_catalog(&f.lib);
    assert_eq!(f.lib.library_counts().total_items, 3);

    // A targeted sync reads one item's files and writes its rows: a few small file reads and
    // database transactions. The guard is calibrated against writing that same item to disk plus
    // one row update (same I/O, timed right beside it), so a loaded machine or a slow disk
    // inflates both sides and only a real regression (a full rescan per id) trips it. Each
    // attempt syncs a fresh item, because a repeat of the same id is a no-op.
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    let synced = std::cell::RefCell::new(Vec::<String>::new());
    let next_id = |n: usize| {
        if n == 0 {
            "ITEMAAAAAAAA6".to_string()
        } else {
            format!("ITEMAAAAAAA{:02}", 10 + n)
        }
    };
    crate::perf_guard::assert_fast(
        "targeted id sync",
        Duration::from_millis(500),
        60.0,
        5,
        || {
            let id = next_id(synced.borrow().len());
            write_item(&f.root, &id, "zeta", 8_000, &["F1"], &["warm"]);
            f.lib.set_name(alpha, "alpha-touched").unwrap();
        },
        || {
            let id = next_id(synced.borrow().len());
            let report = f
                .lib
                .sync_eagle_ids(std::slice::from_ref(&id), false)
                .unwrap();
            assert_eq!(report.added, 1, "{report:?}");
            synced.borrow_mut().push(id);
        },
    );
    let synced = synced.into_inner();
    assert!(
        f.lib.with_fresh_catalog(|_| ()).is_some(),
        "catalog rebuilt for the new dv"
    );
    assert_eq!(f.lib.library_counts().total_items, 3 + synced.len() as u32);

    // Re-syncing the same, unchanged item writes nothing.
    let again = f.lib.sync_eagle_ids(&synced[..1], false).unwrap();
    assert!(!again.has_changes(), "{again:?}");
    // Junk and missing ids are skipped, never joined onto the path.
    let junk = f
        .lib
        .sync_eagle_ids(&["../etc".to_string(), "NOSUCHITEM001".to_string()], false)
        .unwrap();
    assert_eq!(junk.skipped, 1, "{junk:?}");
}

#[test]
fn tombstoned_items_are_not_resurrected() {
    let f = fixture("tombstone");
    let gamma = id_of(&f.lib, "ITEMAAAAAAAA3");
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE id = ?1", [gamma.0])
            .unwrap();
    }
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 0, "{report:?}");
    assert!(!report.has_changes(), "{report:?}");
    write_item(&f.root, "ITEMAAAAAAAA7", "eta", 9_500, &[], &[]);
    f.lib
        .sync_eagle_ids(&["ITEMAAAAAAAA7".to_string()], false)
        .unwrap();
    assert!(
        id_of(&f.lib, "ITEMAAAAAAAA7").0 > gamma.0,
        "deleted ids are never reused"
    );
}

#[test]
fn sync_never_writes_to_the_eagle_library() {
    let f = fixture("readonly");
    let before = listing(&f.root);
    write_item(&f.root, "ITEMAAAAAAAA8", "theta", 9_900, &["F2"], &[]);
    let before_second = listing(&f.root);
    assert_ne!(before, before_second);
    f.lib.sync_from_eagle().unwrap();
    f.lib
        .sync_eagle_ids(&["ITEMAAAAAAAA8".to_string()], true)
        .unwrap();
    assert_eq!(listing(&f.root), before_second, "library root untouched");
}

fn parsed_mtime(bytes: &[u8]) -> Result<Vec<(String, i64)>, String> {
    let mut out = Vec::new();
    parse_mtime_json(bytes, |id, ms| out.push((id.to_string(), ms)))?;
    Ok(out)
}

#[test]
fn mtime_json_skips_all_key_and_non_integer_values() {
    let raw = br#"{"ITEMAAAAAAAA1": 10, "all": 3, "ITEMAAAAAAAA2": "x", "../x": 4, "ITEMAAAAAAAA3": 2.5}"#;
    assert_eq!(
        parsed_mtime(raw).unwrap(),
        vec![("ITEMAAAAAAAA1".to_string(), 10)]
    );
    let with_bom = [&[0xEF, 0xBB, 0xBF][..], br#"{"ITEMAAAAAAAA1": 1}"#].concat();
    assert_eq!(parsed_mtime(&with_bom).unwrap().len(), 1);
    assert!(parsed_mtime(b"{\"ITEM").is_err(), "truncated mid-write");
    assert!(
        parsed_mtime(br#"{"ITEMAAAAAAAA1": 1} trailing"#).is_err(),
        "garbage after the object"
    );
}

#[test]
fn folders_deleted_in_suzaku_are_not_recreated() {
    let f = fixture("folder-delete");
    let f2 = {
        let db = f.lib.db.lock().unwrap();
        folder_id_for(db.conn(), "F2").unwrap().unwrap()
    };
    f.lib
        .delete_folder(f2, crate::library::FolderDeleteMode::Cascade)
        .unwrap();
    // Eagle touches the tree (adds F3) and still lists F2.
    let later = now_ms() + 60_000;
    write_root_meta(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([
                folder_node("F2", "Kyoto", 100, json!([])),
                folder_node("F3", "Osaka", later, json!([]))
            ])
        )]),
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.folders_synced, 1, "only F3 is new: {report:?}");
    let db = f.lib.db.lock().unwrap();
    assert!(
        folder_id_for(db.conn(), "F2").unwrap().is_none(),
        "F2 stays deleted"
    );
    assert!(folder_id_for(db.conn(), "F3").unwrap().is_some());
}

#[test]
fn eagle_reparent_moves_the_folder() {
    let f = fixture("reparent");
    let later = now_ms() + 60_000;
    // F2 moves from under F1 to the top level; Eagle stamps the moved node.
    write_root_meta(
        &f.root,
        json!([
            folder_node("F1", "Cosplay", 100, json!([])),
            folder_node("F2", "Kyoto", later, json!([]))
        ]),
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.folders_synced, 1, "{report:?}");
    let db = f.lib.db.lock().unwrap();
    let parent: Option<u32> = db
        .conn()
        .query_row(
            "SELECT parent_id FROM folders WHERE eagle_id = 'F2'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(parent, None);
}

#[test]
fn half_written_mtime_json_skips_the_item_delta_instead_of_scanning() {
    let f = fixture("mtime-midwrite");
    write_item(&f.root, "ITEMAAAAAAAA9", "iota", 9_000, &[], &[]);
    std::fs::write(f.root.join("mtime.json"), b"{\"ITEMAAAAAAAA1\": 10").unwrap();
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        report.added, 0,
        "no directory sweep on a torn mtime.json: {report:?}"
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA9", 9_000)]);
    assert_eq!(f.lib.sync_from_eagle().unwrap().added, 1);
}

// ── Single writer, shared gate ──────────────────────────────────────────────────────────

fn many_new_items(root: &Path, prefix: &str, n: usize, lm: i64) -> Vec<String> {
    (0..n)
        .map(|i| {
            let id = format!("{prefix}{i:05}");
            write_item(root, &id, &format!("n{i}"), lm, &["F1"], &["warm"]);
            id
        })
        .collect()
}

#[test]
fn every_library_object_on_one_database_shares_one_sync_gate() {
    let f = fixture("gate-shared");
    let second = LiveLibrary::open(&f.lib.db_path).unwrap();
    assert!(Arc::ptr_eq(&f.lib.eagle_sync_gate, &second.eagle_sync_gate));
    let other = fixture("gate-other");
    assert!(!Arc::ptr_eq(
        &f.lib.eagle_sync_gate,
        &other.lib.eagle_sync_gate
    ));
}

#[test]
fn two_library_objects_syncing_one_database_never_overwrite_each_other() {
    let f = fixture("two-writers");
    let ids_a = many_new_items(&f.root, "AAAAAAAA", 60, 7_000);
    let ids_b = many_new_items(&f.root, "BBBBBBBB", 60, 7_000);
    let second = Arc::new(LiveLibrary::open(&f.lib.db_path).unwrap());
    let first = Arc::new(LiveLibrary::open(&f.lib.db_path).unwrap());
    let all: Vec<String> = ids_a.iter().chain(&ids_b).cloned().collect();
    let handles: Vec<_> = [first, second]
        .into_iter()
        .map(|lib| {
            // Both objects are asked for *every* id, racing each other.
            let all = all.clone();
            std::thread::spawn(move || lib.sync_eagle_ids(&all, false).unwrap())
        })
        .collect();
    let added: usize = handles.into_iter().map(|h| h.join().unwrap().added).sum();
    assert_eq!(added, 120, "each item inserted exactly once");
    assert_eq!(item_count(&f.lib), 3 + 120);
    let distinct_ids: i64 = {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .query_row("SELECT COUNT(DISTINCT id) FROM items", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(distinct_ids, 3 + 120);
    for id in &all {
        id_of(&f.lib, id);
    }
}

// ── Fields edited in Suzaku win ─────────────────────────────────────────────────────────

#[test]
fn suzaku_edits_survive_an_eagle_update_while_other_fields_follow_eagle() {
    let f = fixture("edits");
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    f.lib.set_name(alpha, "my name").unwrap();
    f.lib.set_rating(alpha, 4).unwrap();
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA1"), EDIT_NAME | EDIT_RATING);

    write_item_with(
        &f.root,
        "ITEMAAAAAAAA1",
        "eagle name",
        9_000,
        &["F1"],
        &["warm"],
        json!({ "star": 2, "annotation": "eagle note", "url": "https://eagle.example" }),
    );
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 9_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.updated, 1, "{report:?}");
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", alpha.0),
        "my name",
        "edited in Suzaku"
    );
    assert_eq!(
        col::<i64>(&f.lib, "SELECT rating FROM items WHERE id = ?1", alpha.0),
        4,
        "edited in Suzaku"
    );
    assert_eq!(
        col::<String>(
            &f.lib,
            "SELECT annotation FROM items WHERE id = ?1",
            alpha.0
        ),
        "eagle note",
        "untouched in Suzaku: Eagle's value applies"
    );
    assert_eq!(
        col::<String>(&f.lib, "SELECT url FROM items WHERE id = ?1", alpha.0),
        "https://eagle.example"
    );
    assert_eq!(
        edit_mask(&f.lib, "ITEMAAAAAAAA1"),
        EDIT_NAME | EDIT_RATING,
        "the sync never marks a field itself"
    );

    // A second Eagle bump still cannot revert the Suzaku edits.
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA1",
        "eagle name 2",
        9_500,
        &["F1"],
        &["warm"],
        json!({ "star": 5, "annotation": "eagle note 2" }),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 9_500)]);
    f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", alpha.0),
        "my name"
    );
    assert_eq!(
        col::<i64>(&f.lib, "SELECT rating FROM items WHERE id = ?1", alpha.0),
        4
    );
    assert_eq!(
        col::<String>(
            &f.lib,
            "SELECT annotation FROM items WHERE id = ?1",
            alpha.0
        ),
        "eagle note 2"
    );

    // An item never edited in Suzaku follows Eagle completely.
    let beta = id_of(&f.lib, "ITEMAAAAAAAA2");
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA2",
        "beta eagle",
        9_600,
        &["F2"],
        &[],
        json!({ "star": 3 }),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA2", 9_600)]);
    f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", beta.0),
        "beta eagle"
    );
    assert_eq!(
        col::<i64>(&f.lib, "SELECT rating FROM items WHERE id = ?1", beta.0),
        3
    );
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA2"), 0);
}

#[test]
fn eagles_trash_is_mirrored_unless_the_user_changed_it() {
    let f = fixture("isdeleted");
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    let beta = id_of(&f.lib, "ITEMAAAAAAAA2");
    // Eagle trashes both. For alpha the lastModified does not even move.
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha",
        1_000,
        &["F1"],
        &["warm"],
        json!({ "isDeleted": true }),
    );
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA2",
        "beta",
        9_000,
        &["F2"],
        &[],
        json!({ "isDeleted": true }),
    );
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 9_000),
            ("ITEMAAAAAAAA2", 9_000),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    // The user restores beta in Suzaku before the sync? (not yet trashed there: no-op)
    f.lib.sync_from_eagle().unwrap();
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA2").is_some(), "mirrored");
    let _ = (alpha, beta);

    // Eagle restores beta; the user restored nothing: it comes back.
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA2",
        "beta",
        9_700,
        &["F2"],
        &[],
        json!({ "isDeleted": false }),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA2", 9_700)]);
    f.lib.sync_from_eagle().unwrap();
    assert!(
        trashed_at(&f.lib, "ITEMAAAAAAAA2").is_none(),
        "restored with Eagle"
    );
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA2"), 0);

    // The user trashes gamma in Suzaku; Eagle (never trashed it) bumps the item: it stays trashed.
    let gamma = id_of(&f.lib, "ITEMAAAAAAAA3");
    f.lib.move_to_trash(gamma, now_ms()).unwrap();
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA3",
        "gamma",
        9_800,
        &[],
        &["cold"],
        json!({}),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA3", 9_800)]);
    f.lib.sync_from_eagle().unwrap();
    assert!(
        trashed_at(&f.lib, "ITEMAAAAAAAA3").is_some(),
        "the user's trash wins"
    );
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA3") & EDIT_TRASH, EDIT_TRASH);
}

// ── Items deleted in Eagle ──────────────────────────────────────────────────────────────

fn remove_item_dir(root: &Path, id: &str) {
    std::fs::remove_dir_all(root.join("images").join(format!("{id}.info"))).unwrap();
}

#[test]
fn items_whose_folder_is_gone_go_to_the_trash_flagged_missing_and_come_back() {
    let f = fixture("missing");
    let gamma = id_of(&f.lib, "ITEMAAAAAAAA3");
    // A Suzaku upload (no Eagle JSON) is never an Eagle item, whatever the index says.
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET eagle_extra_json = NULL WHERE eagle_id = 'ITEMAAAAAAAA2'",
                [],
            )
            .unwrap();
    }
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    remove_item_dir(&f.root, "ITEMAAAAAAAA2");
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_000)]);
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 1, "{report:?}");
    assert!(report.has_changes());
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_some());
    assert_eq!(
        edit_mask(&f.lib, "ITEMAAAAAAAA3") & EDIT_MISSING,
        EDIT_MISSING
    );
    assert!(
        trashed_at(&f.lib, "ITEMAAAAAAAA2").is_none(),
        "not an Eagle item"
    );
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA1").is_none());
    let stamp = trashed_at(&f.lib, "ITEMAAAAAAAA3");

    // Settled: another pass neither re-trashes nor rewrites.
    let again = f.lib.sync_from_eagle().unwrap();
    assert!(!again.has_changes(), "{again:?}");
    assert_eq!(trashed_at(&f.lib, "ITEMAAAAAAAA3"), stamp, "timestamp kept");

    // The folder reappears: the item is restored by itself.
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    f.lib
        .sync_eagle_ids(&["ITEMAAAAAAAA3".to_string()], false)
        .unwrap();
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA3") & EDIT_MISSING, 0);
    let _ = gamma;
}

#[test]
fn a_targeted_pass_on_a_removed_item_folder_trashes_it() {
    let f = fixture("missing-targeted");
    remove_item_dir(&f.root, "ITEMAAAAAAAA1");
    let report = f
        .lib
        .sync_eagle_ids(&["ITEMAAAAAAAA1".to_string()], false)
        .unwrap();
    assert_eq!(report.trashed, 1, "{report:?}");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA1").is_some());
}

#[test]
fn an_unreachable_library_never_trashes_anything() {
    let f = fixture("unreachable");
    let moved = f.dir.join("Moved.library");
    std::fs::rename(&f.root, &moved).unwrap();
    // The adopted root is gone (drive removed / library renamed): the pass errors out.
    assert!(f.lib.sync_from_eagle().is_err());
    assert!(
        f.lib
            .sync_eagle_ids(&["ITEMAAAAAAAA1".to_string()], false)
            .is_err()
    );
    // `images/` unreadable while the root exists (a remounting volume): nothing is trashed.
    std::fs::create_dir_all(&f.root).unwrap();
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_000)]);
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 0, "{report:?}");
    for id in ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"] {
        assert!(trashed_at(&f.lib, id).is_none(), "{id}");
    }
}

#[test]
fn a_library_that_lost_nearly_everything_at_once_is_refused_but_a_big_delete_is_not() {
    let f = fixture("missing-share");
    for id in ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"] {
        remove_item_dir(&f.root, id);
    }
    let gone: Vec<String> = ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    // 230 of 250 (92%) vanished at once: the library looks moved or unreadable. Nothing is
    // trashed, and the ids wait (no relisting is needed to look at them again).
    let mut many = gone.clone();
    many.extend((0..227).map(|i| format!("GONEGONEGONE{i}")));
    let mut state = MissingState::default();
    let refused = f
        .lib
        .trash_missing(&f.root, &many, 250, &mut state, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(refused.report.trashed, 0);
    assert_eq!(refused.report.skipped, 230, "refused as a whole");
    assert_eq!(state.pending.len(), 230, "kept for the next forced pass");
    for id in &gone {
        assert!(trashed_at(&f.lib, id).is_none());
    }
    // A big delete (60 of 400, 15%: Eagle emptied its trash) is mirrored; ids with no row
    // (purged since the cache was read) are reported for the cache to forget.
    let mut big = gone.clone();
    big.extend((0..57).map(|i| format!("GONEGONEGONE{i}")));
    let mut state = MissingState::default();
    let out = f
        .lib
        .trash_missing(&f.root, &big, 400, &mut state, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(out.report.trashed, 3);
    assert_eq!(out.no_row.len(), 57);
    assert!(state.pending.is_empty());
}

#[test]
fn a_chunk_where_most_items_vanish_at_once_is_not_trashed() {
    let mk = |gone: bool| Candidate {
        eagle_id: "X".into(),
        stamp: None,
        existing: gone,
    };
    let candidates: Vec<Candidate> = (0..30).map(|_| mk(true)).collect();
    let parsed: Vec<Parsed> = candidates
        .iter()
        .map(|c| Parsed {
            candidate: c,
            meta: None,
            dir: DirState::Gone,
        })
        .collect();
    assert!(!missing_share_is_plausible(&parsed));
    assert!(missing_share_is_plausible(&parsed[..10]));
}

// ── Torn reads ──────────────────────────────────────────────────────────────────────────

fn watermark_of(lib: &LiveLibrary) -> i64 {
    let conn = open_read_only(&lib.db_path).unwrap();
    read_meta_i64(&conn, META_WATERMARK).expect("watermark")
}

#[test]
fn a_metadata_file_older_than_the_index_stamp_is_retried_and_the_watermark_waits() {
    let f = fixture("torn");
    let before = watermark_of(&f.lib);
    let now = now_ms();
    // Eagle bumped the index first: mtime.json says `now`, metadata.json still has the old save.
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", now),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    let pass = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert_eq!(pass.report.updated, 0, "{:?}", pass.report);
    assert_eq!(pass.retry, vec!["ITEMAAAAAAAA1".to_string()]);
    assert!(
        watermark_of(&f.lib) < now,
        "the watermark stays below the unread item (was {before})"
    );

    // Eagle finishes writing: the next pass ingests it and only then moves on.
    write_item(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-new",
        now,
        &["F1"],
        &["warm"],
    );
    let pass = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert_eq!(pass.report.updated, 1, "{:?}", pass.report);
    assert!(pass.retry.is_empty());
    assert_eq!(
        col::<String>(&f.lib, "SELECT name FROM items WHERE id = ?1", alpha.0),
        "alpha-new"
    );
    assert_eq!(watermark_of(&f.lib), now);
}

#[test]
fn a_stamp_that_stays_ahead_does_not_pin_the_watermark_forever() {
    let f = fixture("torn-old");
    let old = now_ms() - TORN_GRACE_MS - 60_000;
    // The stamp is old and still ahead of the item's own lastModified: take the item as it is.
    write_item(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-v2",
        old - 5_000,
        &["F1"],
        &["warm"],
    );
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", old),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let pass = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert_eq!(pass.report.updated, 1, "{:?}", pass.report);
    assert!(pass.retry.is_empty());
    assert_eq!(watermark_of(&f.lib), old);
}

// ── Cached state between passes ─────────────────────────────────────────────────────────

#[test]
fn unchanged_index_files_are_not_parsed_again_until_forced() {
    let f = fixture("sig");
    // Age both index files so their signatures count as settled, then run a clean pass.
    age_file(&f.root.join("mtime.json"), 60);
    age_file(&f.root.join("metadata.json"), 60);
    let clean = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert!(!clean.report.has_changes(), "{:?}", clean.report);
    {
        let cache = f.lib.eagle_sync_cache.lock().unwrap();
        assert!(cache.mtime_sig.is_some(), "recorded after a clean pass");
        assert!(cache.root_sig.is_some());
    }

    // Replace the index with different content of the same size and mtime: an unforced pass
    // trusts the signature and does not even read it; a forced one (the reconcile) does.
    write_item(&f.root, "ITEMAAAAAAAA9", "iota", 9_000, &[], &[]);
    let path = f.root.join("mtime.json");
    let sig_before = FileSig::of(&path).unwrap();
    let same_len = {
        let mut map = serde_json::Map::new();
        map.insert("ITEMAAAAAAAA9".into(), json!(9_000));
        let mut text = serde_json::Value::Object(map).to_string();
        while (text.len() as u64) < sig_before.len {
            text.push(' ');
        }
        text
    };
    assert_eq!(same_len.len() as u64, sig_before.len, "fixture sizing");
    std::fs::write(&path, same_len).unwrap();
    age_file(&path, 60);
    // Align the mtime exactly with the recorded one.
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(sig_before.modified)
        .unwrap();
    let skipped = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), false)
        .unwrap();
    assert!(
        !skipped.report.has_changes(),
        "not parsed: {:?}",
        skipped.report
    );
    let forced = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert_eq!(forced.report.added, 1, "{:?}", forced.report);
}

#[test]
fn a_pass_with_unread_items_does_not_record_the_index_signature() {
    let f = fixture("sig-dirty");
    age_file(&f.root.join("mtime.json"), 60);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
            ("ITEMNOTYETTHERE", 9_000),
        ],
    );
    age_file(&f.root.join("mtime.json"), 60);
    let pass = f
        .lib
        .sync_from_eagle_pass(&AtomicBool::new(false), true)
        .unwrap();
    assert!(
        pass.retry.is_empty(),
        "nothing to read yet, nothing to retry"
    );
    assert!(f.lib.eagle_sync_cache.lock().unwrap().mtime_sig.is_none());
}

#[test]
fn the_id_cache_follows_the_passes_so_a_pass_never_reloads_every_id() {
    let f = fixture("cache");
    {
        let cache = f.lib.eagle_sync_cache.lock().unwrap();
        let known = cache.known.as_ref().expect("loaded by the first pass");
        assert_eq!(known.len(), 3);
    }
    write_item(&f.root, "ITEMAAAAAAAA4", "delta", 5_100, &[], &[]);
    f.lib
        .sync_eagle_ids(&["ITEMAAAAAAAA4".to_string()], false)
        .unwrap();
    let cache = f.lib.eagle_sync_cache.lock().unwrap();
    assert!(cache.known.as_ref().unwrap().contains("ITEMAAAAAAAA4"));
}

#[test]
fn the_watermark_and_seen_folders_live_in_the_database() {
    let f = fixture("meta");
    assert_eq!(
        watermark_of(&f.lib),
        1_200,
        "the newest lastModified handled"
    );
    let conn = open_read_only(&f.lib.db_path).unwrap();
    let seen = read_seen_folders(&conn).expect("seen folders recorded");
    assert!(seen.contains("F1") && seen.contains("F2"));
    // No sidecar files beside the database any more.
    let leftovers: Vec<_> = std::fs::read_dir(&f.dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains("eagle-sync"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // A database restored from a backup brings its own (older) watermark with it.
    drop(conn);
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE schema_meta SET value = '0' WHERE key = ?1",
                [META_WATERMARK],
            )
            .unwrap();
    }
    write_item(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-newer",
        500,
        &["F1"],
        &["warm"],
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_500)]);
    write_item(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-newer",
        1_500,
        &["F1"],
        &["warm"],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.updated, 1, "{report:?}");
}

// ── Cancellation ────────────────────────────────────────────────────────────────────────

#[test]
fn a_cancelled_pass_writes_nothing() {
    let f = fixture("cancel-pre");
    many_new_items(&f.root, "CANCELCANCEL", 30, 7_000);
    let cancel = AtomicBool::new(true);
    let before = item_count(&f.lib);
    let pass = f.lib.sync_from_eagle_pass(&cancel, true).unwrap();
    assert!(pass.report.cancelled);
    assert_eq!(item_count(&f.lib), before);
    let targeted = f
        .lib
        .sync_eagle_ids_pass(&["CANCELCANCEL00000".to_string()], false, &cancel)
        .unwrap();
    assert!(targeted.report.cancelled);
    assert_eq!(item_count(&f.lib), before);
}

#[test]
fn cancelling_mid_pass_stops_between_chunks_and_keeps_the_watermark() {
    let f = fixture("cancel-mid");
    let ids = many_new_items(&f.root, "MIDPASSMID", 350, 7_000);
    let mut entries: Vec<(String, i64)> = ids.iter().map(|i| (i.clone(), 7_000)).collect();
    entries.extend([
        ("ITEMAAAAAAAA1".to_string(), 1_000),
        ("ITEMAAAAAAAA2".to_string(), 1_100),
        ("ITEMAAAAAAAA3".to_string(), 1_200),
    ]);
    let refs: Vec<(&str, i64)> = entries.iter().map(|(i, m)| (i.as_str(), *m)).collect();
    write_mtime(&f.root, &refs);
    let before_mark = watermark_of(&f.lib);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    AFTER_CHUNK
        .with(|h| *h.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::Release))));
    let pass = f.lib.sync_from_eagle_pass(&cancel, true).unwrap();
    AFTER_CHUNK.with(|h| *h.borrow_mut() = None);
    assert!(pass.report.cancelled, "{:?}", pass.report);
    assert_eq!(
        pass.report.added, SYNC_CHUNK,
        "exactly the chunk in flight landed"
    );
    assert_eq!(item_count(&f.lib), 3 + SYNC_CHUNK as i64);
    assert_eq!(
        watermark_of(&f.lib),
        before_mark,
        "no watermark after a cancel"
    );
}

// ── Catalog rebuild coalescing ──────────────────────────────────────────────────────────

#[test]
fn writes_mark_the_catalog_dirty_and_one_flush_rebuilds_it() {
    let f = fixture("refresh");
    crate::library::tests::install_catalog(&f.lib);
    let cancel = AtomicBool::new(false);
    f.lib.flush_catalog(true, &cancel); // settle the fixture's own writes
    assert!(!f.lib.catalog_refresh_pending());
    write_item(&f.root, "ITEMAAAAAAAA6", "zeta", 8_000, &["F1"], &[]);
    let pass = f
        .lib
        .sync_eagle_ids_pass(&["ITEMAAAAAAAA6".to_string()], false, &cancel)
        .unwrap();
    assert_eq!(pass.report.added, 1);
    assert!(
        f.lib.catalog_refresh_pending(),
        "a pass only marks it dirty"
    );
    assert!(
        f.lib.with_fresh_catalog(|_| ()).is_none(),
        "stale until flushed"
    );
    f.lib.flush_catalog(true, &cancel);
    assert!(!f.lib.catalog_refresh_pending());
    assert!(f.lib.with_fresh_catalog(|_| ()).is_some());
    // The affected folder's count is reported once, with a fresh number.
    let counts = f.lib.take_eagle_folder_counts().expect("few folders");
    assert!(counts.iter().any(|(_, n)| *n >= 1));
    assert!(
        f.lib.take_eagle_folder_counts().unwrap().is_empty(),
        "taken"
    );
}

#[test]
fn a_burst_holds_the_stale_catalog_between_rebuilds() {
    let refresh = CatalogRefresh::default();
    assert!(!refresh.holds_catalog(), "clean: nothing to hold");
    refresh.mark_dirty();
    assert!(!refresh.holds_catalog(), "never built yet: rebuild at once");
    assert!(refresh.take_due(false), "first rebuild is due immediately");
    refresh.mark_dirty();
    assert!(
        refresh.holds_catalog(),
        "a rebuild just started: hold the next one"
    );
    assert!(!refresh.take_due(false), "not due inside the interval");
    assert!(refresh.take_due(true), "a settled burst forces it");
    assert!(!refresh.is_dirty());
}

#[test]
fn a_database_migrated_from_before_edit_tracking_keeps_its_trash() {
    let f = fixture("old-trash");
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    // As the v6 migration leaves an item that was already in the trash: bit set, no history.
    f.lib.move_to_trash(alpha, now_ms()).unwrap();
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET suzaku_edited = ?1 WHERE id = ?2",
                params![EDIT_TRASH, alpha.0],
            )
            .unwrap();
    }
    write_item(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-new",
        9_000,
        &["F1"],
        &["warm"],
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 9_000)]);
    f.lib.sync_from_eagle().unwrap();
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA1").is_some());
}

// ── Recoverable trash, real absence, burst budget (findings B2, S1, S2) ──────────────────

fn stats_of(lib: &LiveLibrary) -> SyncStats {
    lib.eagle_sync_cache.lock().unwrap().missing.stats
}

/// Item `ITEMAAAAAAAA3` trashed as missing: folder gone and not in the index.
fn trash_gamma(f: &Fixture) {
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA1", 1_000), ("ITEMAAAAAAAA2", 1_100)],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 1, "{report:?}");
}

#[test]
fn ambiguous_probe_errors_are_unknown_never_gone() {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    // ENOENT / ERROR_FILE_NOT_FOUND: the name is not in a directory that exists.
    assert_eq!(classify_probe_error(NotFound, Some(2)), DirState::Gone);
    // Windows maps ERROR_PATH_NOT_FOUND (3), ERROR_INVALID_DRIVE (15) and ERROR_BAD_NETPATH
    // (53) to the same `NotFound` kind: a missing drive or share, not a deleted item.
    for raw in [3, 15, 53, 67] {
        assert_eq!(
            classify_probe_error(NotFound, Some(raw)),
            DirState::Unknown,
            "raw {raw}"
        );
    }
    assert_eq!(classify_probe_error(NotFound, None), DirState::Unknown);
    assert_eq!(
        classify_probe_error(PermissionDenied, Some(13)),
        DirState::Unknown
    );
}

#[test]
fn the_missing_budget_is_burst_wide_and_resets_with_its_window() {
    let t0 = Instant::now();
    let mut guard = MissingGuard::default();
    assert_eq!(guard.remaining(t0), MISSING_BUDGET);
    guard.consume(MISSING_BUDGET - 3, t0);
    assert_eq!(guard.remaining(t0 + Duration::from_secs(60)), 3);
    guard.consume(10, t0 + Duration::from_secs(60));
    assert_eq!(guard.remaining(t0 + Duration::from_secs(61)), 0);
    assert_eq!(
        guard.remaining(t0 + MISSING_WINDOW + Duration::from_secs(1)),
        MISSING_BUDGET,
        "a new window starts a new budget"
    );
}

#[test]
fn a_used_up_budget_trashes_what_fits_and_defers_the_rest() {
    let f = fixture("budget");
    for id in ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"] {
        remove_item_dir(&f.root, id);
    }
    let gone: Vec<String> = ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"]
        .map(String::from)
        .to_vec();
    let mut state = MissingState::default();
    state.guard.consume(MISSING_BUDGET - 1, Instant::now());
    let out = f
        .lib
        .trash_missing(&f.root, &gone, 1_000, &mut state, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(out.report.trashed, 1, "the budget allows one more");
    assert_eq!(out.report.skipped, 2);
    assert_eq!(
        state.pending.len(),
        2,
        "the rest waits for the next forced pass, which needs no relisting"
    );
    let trashed = gone
        .iter()
        .filter(|id| trashed_at(&f.lib, id).is_some())
        .count();
    assert_eq!(trashed, 1);
}

#[test]
fn watcher_batches_share_the_burst_budget() {
    let f = fixture("budget-ids");
    f.lib
        .eagle_sync_cache
        .lock()
        .unwrap()
        .missing
        .guard
        .consume(MISSING_BUDGET, Instant::now());
    remove_item_dir(&f.root, "ITEMAAAAAAAA1");
    let report = f
        .lib
        .sync_eagle_ids(&["ITEMAAAAAAAA1".to_string()], false)
        .unwrap();
    assert_eq!(report.trashed, 0, "{report:?}");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA1").is_none());
    assert_eq!(
        f.lib.eagle_sync_cache.lock().unwrap().missing.pending,
        vec!["ITEMAAAAAAAA1".to_string()],
        "held back, waiting for a window with budget"
    );
    // A new window: the next forced pass finds it and trashes it.
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA2", 1_100), ("ITEMAAAAAAAA3", 1_200)],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 1, "{report:?}");
}

#[test]
fn a_flagged_missing_item_comes_back_on_a_forced_pass_even_if_its_stamp_never_moved() {
    let f = fixture("missing-restore");
    trash_gamma(&f);
    assert_ne!(edit_mask(&f.lib, "ITEMAAAAAAAA3") & EDIT_MISSING, 0);
    // The folder reappears with its old metadata (a drive that hiccuped, a library copied
    // back) and the index lists it with the old stamp: neither a candidate by stamp.
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.updated, 1, "{report:?}");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
    assert_eq!(edit_mask(&f.lib, "ITEMAAAAAAAA3") & EDIT_MISSING, 0);
}

#[test]
fn purged_sync_trash_is_imported_again_when_the_item_is_live_in_eagle() {
    let f = fixture("missing-purged");
    trash_gamma(&f);
    // Empty Trash / the 30-day purge.
    {
        let db = f.lib.db.lock().unwrap();
        let n = db
            .conn()
            .execute("DELETE FROM items WHERE trashed_at_ms IS NOT NULL", [])
            .unwrap();
        assert_eq!(n, 1);
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    // Still gone: stays gone, nothing re-imported or re-trashed.
    let report = f.lib.sync_from_eagle().unwrap();
    assert!(!report.has_changes(), "{report:?}");
    // The folder is back and live: the item is imported again (under a fresh id).
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 1, "{report:?}");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
}

#[test]
fn purged_eagle_trash_stays_purged_while_eagle_still_has_it_trashed() {
    let f = fixture("eagle-trash-purged");
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA3",
        "gamma",
        2_000,
        &[],
        &["cold"],
        json!({ "isDeleted": true }),
    );
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 2_000),
        ],
    );
    f.lib.sync_from_eagle().unwrap();
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_some(), "mirrored");
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE trashed_at_ms IS NOT NULL", [])
            .unwrap();
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 0, "still in Eagle's trash: not resurrected");
    // Eagle restores it: it comes back.
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 3_000, &[], &["cold"]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 3_000),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 1, "{report:?}");
}

#[test]
fn items_the_user_trashed_leave_a_hard_tombstone_even_after_the_folder_is_live() {
    let f = fixture("user-trash-purged");
    let gamma = id_of(&f.lib, "ITEMAAAAAAAA3");
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET trashed_at_ms = 5 WHERE id = ?1",
                [gamma.0],
            )
            .unwrap();
        db.conn()
            .execute("DELETE FROM items WHERE trashed_at_ms IS NOT NULL", [])
            .unwrap();
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 0, "{report:?}");
}

#[test]
fn a_forced_pass_does_not_stat_items_that_are_merely_unlisted_and_skips_an_unchanged_listing() {
    let f = fixture("unlisted");
    // The index lists only one of the three items; the other two are present on disk.
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_000)]);
    std::fs::File::open(f.root.join("images"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let before = stats_of(&f.lib);
    let report = f.lib.sync_from_eagle().unwrap();
    assert!(!report.has_changes(), "{report:?}");
    let after = stats_of(&f.lib);
    assert_eq!(
        after.probes, before.probes,
        "present items are never stat'ed"
    );
    assert_eq!(
        after.listings,
        before.listings + 1,
        "one listing of images/"
    );
    assert_eq!(
        after.mtime_parses,
        before.mtime_parses + 1,
        "mtime.json parsed once"
    );
    // Nothing changed in images/: the next forced pass does not list it again.
    f.lib.sync_from_eagle().unwrap();
    let again = stats_of(&f.lib);
    assert_eq!(again.listings, after.listings);
    assert_eq!(again.mtime_parses, after.mtime_parses + 1);
    // An item folder going away changes images/ and is noticed.
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 1, "{report:?}");
}

#[test]
fn a_cancelled_sweep_trashes_nothing() {
    let f = fixture("sweep-cancel");
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_000)]);
    let cancel = AtomicBool::new(true);
    let result = f.lib.sync_from_eagle_pass(&cancel, true).unwrap();
    assert!(result.report.cancelled);
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
}

#[test]
fn suzaku_uploads_are_never_candidates_for_missing() {
    let f = fixture("local-only");
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET eagle_extra_json = NULL WHERE eagle_id = 'ITEMAAAAAAAA2'",
                [],
            )
            .unwrap();
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    remove_item_dir(&f.root, "ITEMAAAAAAAA2");
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA1", 1_000), ("ITEMAAAAAAAA3", 1_200)],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 0, "{report:?}");
    assert_eq!(stats_of(&f.lib).probes, 0, "not even looked at");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA2").is_none());
}

#[test]
fn a_sync_racing_another_process_allocating_ids_never_overwrites_it() {
    // The daemon is a separate process with its own connection and no access to the sync
    // gate: model it with a second connection allocating ids one after another.
    let f = fixture("cross-process");
    let ids = many_new_items(&f.root, "XPROCESS", 150, 8_000);
    let db_path = f.lib.db_path.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let racer_stop = Arc::clone(&stop);
    let allocated = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let racer_allocated = Arc::clone(&allocated);
    let racer = std::thread::spawn(move || {
        let mut db = PhoenixDb::open(&db_path).unwrap();
        let mut n = 0u32;
        while !racer_stop.load(Ordering::Acquire) {
            let item = Item {
                id: ItemId(0),
                eagle_id: EagleId(format!("DAEMON{n:07}")),
                name: format!("upload {n}"),
                ext: "png".into(),
                kind: phoenix_core::MediaKind::Image,
                size_bytes: 1,
                width: 1,
                height: 1,
                duration_ms: None,
                created_at_ms: 1,
                modified_at_ms: 1,
                rating: 0,
                content_rating: ContentRating::Unrated,
                favourite: true,
                seen: false,
                trashed_at_ms: None,
                url: None,
                annotation: None,
                blake3_hash: None,
                phash: None,
                thumbhash: None,
                folders: Vec::new(),
                tags: Vec::new(),
                palettes: Vec::new(),
                eagle_extra_json: None,
            };
            phoenix_db::items::insert_item_allocating_id(&mut db, &item).unwrap();
            n += 1;
            racer_allocated.store(n, Ordering::Release);
            // SQLite does not queue writers. A loop that takes the write lock back at once can
            // keep the sync out past its 5 s busy timeout on a loaded machine (its busy handler
            // sleeps between tries); the daemon lets go between requests, and so does this.
            std::thread::sleep(Duration::from_millis(2));
        }
        n
    });
    // The sync starts, and every chunk after the first, only once the daemon allocated another
    // id, so the race is exercised however the threads are scheduled.
    let another_allocation = move || {
        let seen = allocated.load(Ordering::Acquire);
        let deadline = Instant::now() + Duration::from_secs(30);
        while allocated.load(Ordering::Acquire) == seen {
            assert!(Instant::now() < deadline, "the daemon stopped allocating");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    another_allocation();
    let chunks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chunks_seen = Arc::clone(&chunks);
    AFTER_CHUNK.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            chunks_seen.fetch_add(1, Ordering::AcqRel);
            another_allocation();
        }))
    });
    let report = f.lib.sync_eagle_ids(&ids, false);
    AFTER_CHUNK.with(|h| *h.borrow_mut() = None);
    let report = report.unwrap();
    stop.store(true, Ordering::Release);
    let uploaded = racer.join().unwrap();
    assert_eq!(
        chunks.load(Ordering::Acquire),
        150usize.div_ceil(SYNC_CHUNK)
    );
    assert_eq!(report.added, 150);
    assert_eq!(item_count(&f.lib), 3 + 150 + i64::from(uploaded));
    let favourites: i64 = f
        .lib
        .db
        .lock()
        .unwrap()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE eagle_id LIKE 'DAEMON%' AND favourite = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(favourites, i64::from(uploaded), "no upload was replaced");
}

#[test]
fn a_cancelled_pass_still_invalidates_the_caches_of_rows_it_committed() {
    let f = fixture("cancel-invalidate");
    let id = id_of(&f.lib, "ITEMAAAAAAAA1");
    f.lib
        .path_hints
        .lock()
        .unwrap()
        .insert(id, ("a".into(), "b".into(), "c".into()));
    f.lib
        .resolved_thumbs
        .lock()
        .unwrap()
        .insert(id, PathBuf::from("/stale/thumb.png"));
    let outcome = ChunkOutcome {
        touched: vec![(id, "ITEMAAAAAAAA1".into(), "alpha".into(), "jpg".into())],
        ..ChunkOutcome::default()
    };
    f.lib.after_write(&outcome, false, &AtomicBool::new(true));
    assert!(f.lib.path_hints.lock().unwrap().get(&id).is_none());
    assert!(
        f.lib.resolved_thumbs.lock().unwrap().get(&id).is_none(),
        "a renamed item must not keep its old thumbnail"
    );
    assert!(
        f.lib.catalog_refresh_pending(),
        "and the catalog still learns of it"
    );
}

#[test]
fn folder_counts_fall_back_to_a_full_recount_and_never_lose_the_dirty_set() {
    let f = fixture("folder-counts");
    // A burst touching absurdly many folders: every folder's count is recomputed (the old code
    // dropped the dirty set and told the UI to keep its stale counts).
    {
        let mut dirty = f.lib.eagle_refresh.dirty_folders.lock().unwrap();
        for i in 0..20_001u32 {
            dirty.insert(FolderId(1_000_000 + i));
        }
    }
    let counts = f.lib.take_eagle_folder_counts().expect("full recount");
    let by: HashMap<FolderId, u32> = counts.into_iter().collect();
    let f1 = f.lib.db.lock().unwrap().conn().query_row(
        "SELECT id FROM folders WHERE eagle_id = 'F1'",
        [],
        |r| r.get::<_, u32>(0),
    );
    let f1 = FolderId(f1.unwrap());
    assert_eq!(by.get(&f1), Some(&1), "Cosplay holds one item");
    assert!(f.lib.eagle_refresh.dirty_folders.lock().unwrap().is_empty());

    // A failed read keeps the set so the next delivery retries.
    f.lib.eagle_refresh.dirty_folders.lock().unwrap().insert(f1);
    let moved = f.dir.join("moved.db");
    let original = f.lib.db_path.clone();
    std::fs::rename(&original, &moved).unwrap();
    assert!(f.lib.take_eagle_folder_counts().is_none());
    assert_eq!(f.lib.eagle_refresh.dirty_folders.lock().unwrap().len(), 1);
    std::fs::rename(&moved, &original).unwrap();
    assert!(f.lib.take_eagle_folder_counts().is_some());
}

fn item_exists(lib: &LiveLibrary, eagle: &str) -> bool {
    let db = lib.db.lock().unwrap();
    db.conn()
        .query_row("SELECT 1 FROM items WHERE eagle_id = ?1", [eagle], |_| {
            Ok(())
        })
        .is_ok()
}

#[test]
fn empty_trash_deletes_missing_and_user_trash_but_leaves_eagles_own_trash() {
    let f = fixture("empty-trash");
    // ITEM3: flagged missing by the sync (its folder is gone from Eagle for good).
    trash_gamma(&f);
    // ITEM2: Eagle's own trash, mirrored in; Eagle still has it.
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA2",
        "beta",
        9_000,
        &["F2"],
        &[],
        json!({ "isDeleted": true }),
    );
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA1", 1_000), ("ITEMAAAAAAAA2", 9_000)],
    );
    f.lib.sync_from_eagle().unwrap();
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA2").is_some(), "mirrored");
    // ITEM1: trashed by the user in Suzaku.
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE items SET trashed_at_ms = 5 WHERE eagle_id = 'ITEMAAAAAAAA1'",
                [],
            )
            .unwrap();
    }
    let plan = f.lib.trash_plan().unwrap();
    assert_eq!(
        (plan.purge, plan.kept),
        (2, 1),
        "the dialog states the real numbers"
    );
    let report = f.lib.empty_trash().unwrap();
    assert_eq!(report.rows_deleted, 2, "{report:?}");
    assert_eq!(report.kept_synced, 1, "{report:?}");
    assert_eq!(item_count(&f.lib), 1);
    assert!(
        trashed_at(&f.lib, "ITEMAAAAAAAA2").is_some(),
        "Eagle's trash is still there"
    );
    // The item Eagle lost for good is gone from the trash, yet comes back if it reappears.
    assert!(!item_exists(&f.lib, "ITEMAAAAAAAA3"));
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA2", 9_000), ("ITEMAAAAAAAA3", 1_200)],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.added, 1, "re-imported after reappearing: {report:?}");
    assert!(item_exists(&f.lib, "ITEMAAAAAAAA3"));
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
}

#[test]
fn flagged_missing_items_are_not_stat_ed_again_while_images_is_unchanged() {
    let f = fixture("recheck-gate");
    trash_gamma(&f);
    let images = f.root.join("images");
    let age = || {
        std::fs::File::open(&images)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    };
    age();
    // This pass checks the flagged item (folder still gone) and remembers images/'s signature.
    f.lib.sync_from_eagle().unwrap();
    let before = stats_of(&f.lib).probes;
    f.lib.sync_from_eagle().unwrap();
    f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        stats_of(&f.lib).probes,
        before,
        "forced passes over an unchanged images/ do not touch the flagged items again"
    );
    // The folder coming back changes images/: the next forced pass notices and restores it.
    write_item(&f.root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.updated, 1, "{report:?}");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
}

#[test]
fn a_catalog_is_only_restamped_over_a_commit_that_was_ours_alone() {
    let f = fixture("restamp-exact");
    let build = || {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        crate::fast_catalog::FastCatalog::build_from_conn(&conn).unwrap()
    };
    let version = || {
        f.lib
            .catalog
            .read()
            .unwrap()
            .as_ref()
            .map(|(dv, _)| dv.load(std::sync::atomic::Ordering::Acquire))
    };
    let foreign_commit = |name: &'static str| {
        PhoenixDb::open(&f.lib.db_path)
            .unwrap()
            .conn()
            .execute(
                "INSERT INTO tags (name, group_id) VALUES (?1, NULL)",
                [name],
            )
            .unwrap();
    };
    // A watermark write restamps a fresh catalog…
    let dv = f.lib.current_data_version();
    *f.lib.catalog.write().unwrap() = Some((std::sync::atomic::AtomicI64::new(dv), build()));
    f.lib.write_watermark(5_000).unwrap();
    assert_eq!(version(), Some(f.lib.current_data_version()));
    // …a catalog that was already stale before it is not made current by it…
    foreign_commit("stale-before");
    let stale = version();
    f.lib.write_watermark(5_001).unwrap();
    assert_eq!(version(), stale);
    assert_ne!(version(), Some(f.lib.current_data_version()));

    // …and neither is one hit by another process's commit right after ours. Two commits (ours
    // and theirs) can read as a single `data_version` step on the catalog's connection, so the
    // version arithmetic alone would call this "ours alone" and hide the other process's rows.
    let dv = f.lib.current_data_version();
    *f.lib.catalog.write().unwrap() = Some((std::sync::atomic::AtomicI64::new(dv), build()));
    let db_path = f.lib.db_path.clone();
    AFTER_OWN_COMMIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            PhoenixDb::open(&db_path)
                .unwrap()
                .conn()
                .execute(
                    "INSERT INTO tags (name, group_id) VALUES ('daemon-wrote', NULL)",
                    [],
                )
                .unwrap();
        }));
    });
    f.lib.write_watermark(5_002).unwrap();
    AFTER_OWN_COMMIT.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(
        version(),
        Some(dv),
        "left stale: the next rebuild picks the foreign rows up"
    );
}

#[test]
fn a_busy_images_dir_is_not_listed_again_on_every_forced_pass() {
    // Eagle importing: images/ is written to all the time, so its signature never settles and
    // every forced pass (overflow, reconnect, a "deaf" watcher, Sync Now) would otherwise read
    // all 1.5M directory entries again.
    let f = fixture("busy-images");
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 1_000)]);
    f.lib
        .eagle_sync_cache
        .lock()
        .unwrap()
        .missing
        .busy_relist_after = Some(Duration::from_secs(120));
    f.lib.sync_from_eagle().unwrap();
    let first = stats_of(&f.lib).listings;
    assert_eq!(first, 1);
    // Another item folder appears (images/ is fresh again) and more forced passes come.
    write_item(&f.root, "ITEMBUSY00001", "busy", 9_000, &[], &[]);
    for _ in 0..3 {
        f.lib.sync_from_eagle().unwrap();
    }
    assert_eq!(stats_of(&f.lib).listings, first, "no relisting while busy");
}

#[test]
fn many_flagged_missing_items_cost_no_stats_when_images_changes() {
    let f = fixture("flagged-many");
    // Eagle-origin items, all trashed as missing (folders gone, not in the index).
    {
        let db = f.lib.db.lock().unwrap();
        for n in 0..200 {
            db.conn()
                .execute(
                    "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                        trashed_at_ms, eagle_extra_json, suzaku_edited)
                     VALUES (?1, ?2, 'gone', 'jpg', 'image', 0, 0, 5, '{\"lastModified\":1}', 32)",
                    rusqlite::params![1_000 + n, format!("FLAGGED{n:06}")],
                )
                .unwrap();
        }
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    let before = stats_of(&f.lib);
    // images/ changes (a new item folder), then a forced pass.
    write_item(&f.root, "ITEMNEWFOLDER", "new", 9_000, &[], &[]);
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
            ("ITEMNEWFOLDER", 9_000),
        ],
    );
    f.lib.sync_from_eagle().unwrap();
    let after = stats_of(&f.lib);
    assert_eq!(
        after.listings,
        before.listings + 1,
        "one listing answers everything"
    );
    assert_eq!(
        after.probes, before.probes,
        "no stat per flagged item and none per leftover (they are already trashed and flagged)"
    );
}

// ── Large Eagle deletes ─────────────────────────────────────────────────────────────────

/// Rows for Eagle-origin items that are not on disk (as if Eagle deleted their folders).
fn insert_vanished(
    f: &Fixture,
    prefix: &str,
    n: usize,
    extra: Option<&str>,
    mask: i64,
    trashed: Option<i64>,
) {
    let db = f.lib.db.lock().unwrap();
    for i in 0..n {
        db.conn()
            .execute(
                "INSERT INTO items (id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms,
                                    trashed_at_ms, eagle_extra_json)
                 VALUES (?1, ?2, 'gone', 'jpg', 'image', 0, 0, ?3, ?4)",
                rusqlite::params![
                    next_row_id(db.conn()),
                    format!("{prefix}{i:06}"),
                    trashed,
                    extra
                ],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE items SET suzaku_edited = ?2 WHERE eagle_id = ?1",
                rusqlite::params![format!("{prefix}{i:06}"), mask],
            )
            .unwrap();
    }
}

fn next_row_id(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM items", [], |r| {
        r.get(0)
    })
    .unwrap()
}

fn age_images(f: &Fixture) {
    std::fs::File::open(f.root.join("images"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

const ORIGIN: &str = r#"{"lastModified":1}"#;

#[test]
fn a_large_eagle_delete_drains_through_the_budget_without_relisting_images() {
    let f = fixture("big-delete");
    // 300 Eagle items vanish at once (9% of the library: more than the 1-in-5 share that used
    // to be refused outright is not needed to hit it, and a deferred pass relisted 1.5M
    // entries again every 12 minutes). 3,000 others are present: `mtime.json` lists them.
    insert_vanished(&f, "VANISH", 300, Some(ORIGIN), 0, None);
    insert_vanished(&f, "KEEPING", 3_000, Some(ORIGIN), 0, None);
    let mut listed: Vec<(String, i64)> =
        (0..3_000).map(|n| (format!("KEEPING{n:06}"), 1)).collect();
    listed
        .extend(["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"].map(|id| (id.to_string(), 1)));
    let listed_refs: Vec<(&str, i64)> = listed.iter().map(|(id, ms)| (id.as_str(), *ms)).collect();
    write_mtime(&f.root, &listed_refs);
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    age_images(&f);
    f.lib
        .eagle_sync_cache
        .lock()
        .unwrap()
        .missing
        .guard
        .consume(MISSING_BUDGET - 120, Instant::now());

    let first = f.lib.sync_from_eagle().unwrap();
    assert_eq!(first.trashed, 120, "the budget of this window: {first:?}");
    let after_first = stats_of(&f.lib);
    assert_eq!(after_first.listings, 1);
    assert_eq!(
        f.lib.eagle_sync_cache.lock().unwrap().missing.pending.len(),
        180
    );

    // A new window: the rest is worked through, images/ is not listed again.
    f.lib.eagle_sync_cache.lock().unwrap().missing.guard = MissingGuard::default();
    let second = f.lib.sync_from_eagle().unwrap();
    assert_eq!(second.trashed, 180, "{second:?}");
    let after_second = stats_of(&f.lib);
    assert_eq!(
        after_second.listings, 1,
        "no relisting for what is already known gone"
    );
    assert!(
        after_second.probes - after_first.probes <= 180,
        "only the items about to be trashed are looked at again"
    );
    // Nothing is left: further forced passes cost nothing.
    let third = f.lib.sync_from_eagle().unwrap();
    assert_eq!(third.trashed, 0);
    let after_third = stats_of(&f.lib);
    assert_eq!(
        (after_third.listings, after_third.probes),
        (after_second.listings, after_second.probes)
    );
    let trashed: i64 = f
        .lib
        .db
        .lock()
        .unwrap()
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE trashed_at_ms IS NOT NULL AND (suzaku_edited & 32) != 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(trashed, 300);
}

#[test]
fn ids_that_can_never_be_trashed_do_not_count_towards_the_vanished_share_or_cost_probes() {
    let f = fixture("never-missing");
    // 270 rows that are not Eagle's to trash, not on disk: uploads, Eagle rows without a
    // lastModified, and Eagle items the user trashed in Suzaku. Plus three real vanished ones.
    insert_vanished(&f, "UPLOAD", 90, None, 0, None);
    insert_vanished(&f, "NOSTAMP", 90, Some(r#"{"id":"x"}"#), 0, None);
    insert_vanished(&f, "USERTRASH", 90, Some(ORIGIN), 16, Some(5));
    for id in ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"] {
        remove_item_dir(&f.root, id);
    }
    write_mtime(&f.root, &[]);
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    let before = stats_of(&f.lib);
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 3, "{report:?}");
    assert_eq!(
        stats_of(&f.lib).probes - before.probes,
        3,
        "no stat for the ids that can never be missing"
    );
    for n in 0..90 {
        assert!(trashed_at(&f.lib, &format!("UPLOAD{n:06}")).is_none());
        assert_eq!(trashed_at(&f.lib, &format!("USERTRASH{n:06}")), Some(5));
    }
}

#[test]
fn ids_whose_rows_were_purged_are_forgotten_instead_of_probed_every_pass() {
    let f = fixture("purged-ids");
    insert_vanished(&f, "PURGED", 50, Some(ORIGIN), 32, Some(5));
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    // Load the id cache (the flagged rows are known), then another process purges them.
    f.lib.sync_from_eagle().unwrap();
    assert!(
        f.lib
            .eagle_sync_cache
            .lock()
            .unwrap()
            .known
            .as_ref()
            .unwrap()
            .contains("PURGED000007")
    );
    f.lib
        .db
        .lock()
        .unwrap()
        .conn()
        .execute("DELETE FROM items WHERE eagle_id LIKE 'PURGED%'", [])
        .unwrap();
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA1", 1_000), ("ITEMAAAAAAAA2", 1_100)],
    );
    let report = f.lib.sync_from_eagle().unwrap();
    assert_eq!(report.trashed, 1, "only the real vanished item: {report:?}");
    assert!(
        !f.lib
            .eagle_sync_cache
            .lock()
            .unwrap()
            .known
            .as_ref()
            .unwrap()
            .contains("PURGED000007"),
        "the id cache forgot the purged rows"
    );
    let probes = stats_of(&f.lib).probes;
    f.lib.sync_from_eagle().unwrap();
    assert_eq!(
        stats_of(&f.lib).probes,
        probes,
        "and does not stat them again"
    );
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "APFS changes a directory's size when an entry is removed, so images/ cannot keep its signature"
)]
fn a_watcher_batch_at_zero_budget_does_not_make_the_next_forced_pass_relist() {
    let f = fixture("big-delete-watcher");
    insert_vanished(&f, "VANISH", 300, Some(ORIGIN), 0, None);
    insert_vanished(&f, "KEEPING", 3_000, Some(ORIGIN), 0, None);
    let mut listed: Vec<(String, i64)> =
        (0..3_000).map(|n| (format!("KEEPING{n:06}"), 1)).collect();
    listed
        .extend(["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"].map(|id| (id.to_string(), 1)));
    let listed_refs: Vec<(&str, i64)> = listed.iter().map(|(id, ms)| (id.as_str(), *ms)).collect();
    write_mtime(&f.root, &listed_refs);
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    age_images(&f);
    f.lib
        .eagle_sync_cache
        .lock()
        .unwrap()
        .missing
        .guard
        .consume(MISSING_BUDGET - 100, Instant::now());
    let first = f.lib.sync_from_eagle().unwrap();
    assert_eq!(first.trashed, 100);
    // The window is used up. Eagle deletes one more item and the watcher reports it: held back.
    f.lib
        .eagle_sync_cache
        .lock()
        .unwrap()
        .missing
        .guard
        .consume(MISSING_BUDGET, Instant::now());
    // (images/ keeps its signature: only what changed in it matters here, not its mtime.)
    let images = f.root.join("images");
    let signature = std::fs::metadata(&images).unwrap().modified().unwrap();
    remove_item_dir(&f.root, "ITEMAAAAAAAA1");
    std::fs::File::open(&images)
        .unwrap()
        .set_modified(signature)
        .unwrap();
    let watcher = f
        .lib
        .sync_eagle_ids(&["ITEMAAAAAAAA1".to_string()], false)
        .unwrap();
    assert_eq!(watcher.trashed, 0);
    let before = stats_of(&f.lib);
    let pending = f.lib.eagle_sync_cache.lock().unwrap().missing.pending.len();
    assert_eq!(pending, 201, "200 left over + the watcher's item");
    // A forced pass at zero budget neither relists images/ nor stats anything again.
    f.lib.sync_from_eagle().unwrap();
    let after = stats_of(&f.lib);
    assert_eq!(
        (after.listings, after.probes),
        (before.listings, before.probes)
    );
    assert_eq!(
        f.lib.eagle_sync_cache.lock().unwrap().missing.pending.len(),
        201
    );
    // A new window drains it all.
    f.lib.eagle_sync_cache.lock().unwrap().missing.guard = MissingGuard::default();
    let drained = f.lib.sync_from_eagle().unwrap();
    assert_eq!(drained.trashed, 201, "{drained:?}");
    assert_eq!(stats_of(&f.lib).listings, before.listings);
}

#[test]
fn emptying_the_trash_keeps_the_burst_budget_and_the_waiting_ids() {
    let f = fixture("stale-keeps-budget");
    {
        let mut cache = f.lib.eagle_sync_cache.lock().unwrap();
        cache.missing.guard.consume(MISSING_BUDGET, Instant::now());
        cache.missing.pending = vec!["WAITING".to_string()];
    }
    f.lib.empty_trash().unwrap();
    f.lib.sync_from_eagle().unwrap();
    let mut cache = f.lib.eagle_sync_cache.lock().unwrap();
    assert_eq!(cache.missing.pending, vec!["WAITING".to_string()]);
    assert_eq!(
        cache.missing.guard.remaining(Instant::now()),
        0,
        "the window's budget was not reset"
    );
}

#[test]
fn launch_auto_sync_skips_unchanged_eagle_files_across_reopen_and_detects_mutations() {
    let f = fixture("launch-incremental");
    let age_all = |root: &Path| {
        age_file(&root.join("metadata.json"), 60);
        age_file(&root.join("mtime.json"), 60);
        std::fs::File::open(root.join("images"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    };
    age_all(&f.root);
    let initial = f.lib.sync_from_eagle().unwrap();
    assert!(!initial.has_changes(), "{initial:?}");

    // Verify all three settled signatures were persisted to `schema_meta`.
    {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        let persisted = read_persisted_sigs(&conn);
        assert!(persisted.root.is_some(), "root_sig persisted");
        assert!(persisted.mtime.is_some(), "mtime_sig persisted");
        assert!(persisted.images.is_some(), "images_sig persisted");
    }

    // Reopen a fresh `LiveLibrary` (empty in-memory `SyncCache`) against unchanged files.
    let reopened = LiveLibrary::open(&f.lib.db_path).unwrap();
    let cancel = AtomicBool::new(false);
    let unchanged = reopened
        .sync_from_eagle_launch_cancellable(&cancel)
        .unwrap();
    assert!(!unchanged.has_changes(), "{unchanged:?}");
    let stats = stats_of(&reopened);
    assert_eq!(
        stats.mtime_parses, 0,
        "no mtime.json parse on unchanged launch"
    );
    assert_eq!(stats.listings, 0, "no images/ listing on unchanged launch");
    assert_eq!(stats.probes, 0, "no per-item probes on unchanged launch");
    assert!(
        reopened.eagle_sync_cache.lock().unwrap().known.is_none(),
        "no full SQLite items scan on unchanged launch"
    );

    // Mutate `mtime.json`, add a new `.info` dir, and delete an existing `.info` dir.
    write_item(&f.root, "ITEMAAAAAAAA4", "delta", 2_000, &["F1"], &["warm"]);
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    write_mtime(
        &f.root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA4", 2_000),
        ],
    );
    let after_reopen = LiveLibrary::open(&f.lib.db_path).unwrap();
    let report = after_reopen
        .sync_from_eagle_launch_cancellable(&cancel)
        .unwrap();
    assert_eq!(report.added, 1, "added ITEMAAAAAAAA4: {report:?}");
    assert_eq!(
        report.trashed, 1,
        "trashed deleted ITEMAAAAAAAA3: {report:?}"
    );
    assert!(item_exists(&after_reopen, "ITEMAAAAAAAA4"));
    assert!(trashed_at(&after_reopen, "ITEMAAAAAAAA3").is_some());

    // After settling and syncing again, changing ONLY `metadata.json` syncs folders without
    // scanning `items`, parsing `mtime.json`, or listing `images/`.
    age_all(&f.root);
    after_reopen
        .sync_from_eagle_launch_cancellable(&cancel)
        .unwrap();
    write_root_meta(
        &f.root,
        json!([
            folder_node(
                "F1",
                "Cosplay",
                100,
                json!([folder_node("F2", "Kyoto", 100, json!([]))])
            ),
            folder_node("F3", "Landscapes", 200, json!([]))
        ]),
    );
    let folder_only = LiveLibrary::open(&f.lib.db_path).unwrap();
    let folder_report = folder_only
        .sync_from_eagle_launch_cancellable(&cancel)
        .unwrap();
    assert!(folder_report.folders_synced >= 1, "{folder_report:?}");
    let folder_stats = stats_of(&folder_only);
    assert_eq!(folder_stats.mtime_parses, 0);
    assert_eq!(folder_stats.listings, 0);
    assert_eq!(folder_stats.probes, 0);
    assert!(folder_only.eagle_sync_cache.lock().unwrap().known.is_none());
}

#[test]
fn launch_auto_sync_runs_full_check_when_persisted_sigs_are_absent_or_cancelled() {
    let f = fixture("launch-invalidation");
    // Clear any signatures that `fixture()`'s initial sync may have persisted under load.
    {
        let db = f.lib.db.lock().unwrap();
        for key in [META_ROOT_SIG, META_MTIME_SIG, META_IMAGES_SIG] {
            db.conn()
                .execute("DELETE FROM schema_meta WHERE key = ?1", [key])
                .unwrap();
        }
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();
    age_file(&f.root.join("metadata.json"), 60);
    age_file(&f.root.join("mtime.json"), 60);
    std::fs::File::open(f.root.join("images"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();

    // A cancelled pass must not persist signatures.
    let cancelled = AtomicBool::new(true);
    let report = f
        .lib
        .sync_from_eagle_launch_cancellable(&cancelled)
        .unwrap();
    assert!(report.cancelled);
    {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        let persisted = read_persisted_sigs(&conn);
        assert_eq!(persisted, PersistedSigs::default());
    }

    // With no persisted signatures yet, launch sync performs a real check and persists them.
    let fresh = LiveLibrary::open(&f.lib.db_path).unwrap();
    let cancel = AtomicBool::new(false);
    let report = fresh.sync_from_eagle_launch_cancellable(&cancel).unwrap();
    assert!(!report.cancelled);
    assert_eq!(stats_of(&fresh).mtime_parses, 1);
    {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        let persisted = read_persisted_sigs(&conn);
        assert!(persisted.root.is_some());
        assert!(persisted.mtime.is_some());
        assert!(persisted.images.is_some());
    }
}

#[test]
fn unverified_images_dir_does_not_persist_images_sig_and_next_launch_detects_deletions() {
    let f = fixture("unverified-images-sig");
    let images_dir = f.root.join("images");
    let images_backup = f.root.join("images.bak");

    // Delete an item on disk and omit it from `mtime.json` so `find_gone` must list `images/`.
    remove_item_dir(&f.root, "ITEMAAAAAAAA3");
    write_mtime(
        &f.root,
        &[("ITEMAAAAAAAA1", 1_000), ("ITEMAAAAAAAA2", 1_100)],
    );

    // Replace `images/` with a regular file and age everything so `FileSig::trusted(&images_dir)`
    // returns `Some(...)`, while `read_dir(&images_dir)` fails on every platform.
    std::fs::rename(&images_dir, &images_backup).unwrap();
    std::fs::write(&images_dir, b"not-a-directory").unwrap();
    age_file(&f.root.join("metadata.json"), 60);
    age_file(&f.root.join("mtime.json"), 60);
    age_file(&images_dir, 60);
    assert!(
        FileSig::trusted(&images_dir).is_some(),
        "test precondition: FileSig::trusted must succeed on the aged placeholder"
    );

    // Clear persisted sigs and cache so launch sync runs a fresh pass.
    {
        let db = f.lib.db.lock().unwrap();
        for key in [META_ROOT_SIG, META_MTIME_SIG, META_IMAGES_SIG] {
            db.conn()
                .execute("DELETE FROM schema_meta WHERE key = ?1", [key])
                .unwrap();
        }
    }
    *f.lib.eagle_sync_cache.lock().unwrap() = SyncCache::default();

    let cancel = AtomicBool::new(false);
    let report = f.lib.sync_from_eagle_launch_cancellable(&cancel).unwrap();
    assert_eq!(report.trashed, 0, "unreadable images/ must not trash items");
    assert!(trashed_at(&f.lib, "ITEMAAAAAAAA3").is_none());
    {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        let persisted = read_persisted_sigs(&conn);
        assert!(
            persisted.images.is_none(),
            "META_IMAGES_SIG must NOT be persisted when images/ could not be listed: {persisted:?}"
        );
    }
    assert!(
        f.lib.eagle_sync_cache.lock().unwrap().images_sig.is_none(),
        "in-memory images_sig must remain None when unverified"
    );

    // Also verify `find_gone` returns `verified == false` when `busy_wait` skips listing.
    {
        let known: HashSet<Box<str>> = ["ITEMAAAAAAAA1", "ITEMAAAAAAAA2", "ITEMAAAAAAAA3"]
            .into_iter()
            .map(Box::<str>::from)
            .collect();
        let local_only: HashSet<Box<str>> = HashSet::new();
        let flagged: HashSet<String> = HashSet::new();
        let presence = Presence::Listed(ListedIds::from_hashes(vec![ListedIds::hash(
            "ITEMAAAAAAAA1",
        )]));
        // Restore real `images/` temporarily with a fresh (unsettled) mtime to trigger `busy_wait`.
        std::fs::remove_file(&images_dir).unwrap();
        std::fs::rename(&images_backup, &images_dir).unwrap();
        let _ = std::fs::File::open(&images_dir)
            .unwrap()
            .set_modified(std::time::SystemTime::now());
        let mut missing = MissingState {
            listed_at: Some(Instant::now()),
            busy_relist_after: Some(Duration::from_secs(120)),
            ..MissingState::default()
        };
        let skipped = find_gone(
            &f.root,
            &known,
            &local_only,
            &flagged,
            &presence,
            &mut missing,
            &cancel,
            true,
        );
        assert!(
            !skipped.verified,
            "busy_wait skip must leave GoneScan::verified == false"
        );
    }

    // With `images/` restored and settled, the next launch sync must NOT skip and must detect
    // the missing item, then persist `META_IMAGES_SIG`.
    std::fs::File::open(&images_dir)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    let reopened = LiveLibrary::open(&f.lib.db_path).unwrap();
    let recovery = reopened
        .sync_from_eagle_launch_cancellable(&cancel)
        .unwrap();
    assert_eq!(
        recovery.trashed, 1,
        "next launch sync must detect missing ITEMAAAAAAAA3: {recovery:?}"
    );
    assert!(trashed_at(&reopened, "ITEMAAAAAAAA3").is_some());
    {
        let conn = open_read_only(&f.lib.db_path).unwrap();
        let persisted = read_persisted_sigs(&conn);
        assert!(
            persisted.images.is_some(),
            "META_IMAGES_SIG persisted once images/ is verified"
        );
    }
}

#[test]
fn eagle_comments_follow_eagle_until_suzaku_edits_them() {
    let f = fixture("comments");
    let alpha = id_of(&f.lib, "ITEMAAAAAAAA1");
    let region = json!({ "id": "C1", "x": 5, "y": 6, "width": 7, "height": 8,
                         "annotation": "eagle note", "lastModified": 1 });
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha",
        9_000,
        &["F1"],
        &["warm"],
        json!({ "comments": [region] }),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 9_000)]);
    f.lib.sync_from_eagle().unwrap();
    let texts = |lib: &LiveLibrary| -> Vec<String> {
        let db = lib.db.lock().unwrap();
        phoenix_db::comments::list_comments(db.conn(), alpha)
            .unwrap()
            .into_iter()
            .map(|c| c.text)
            .collect()
    };
    assert_eq!(texts(&f.lib), ["eagle note"]);

    // Suzaku edits the comment; Eagle's next change to the item must not revert it.
    {
        let db = f.lib.db.lock().unwrap();
        let mut c = phoenix_db::comments::get_comment(db.conn(), alpha, "C1")
            .unwrap()
            .unwrap();
        c.text = "suzaku note".into();
        phoenix_db::comments::upsert_comment(db.conn(), &c).unwrap();
    }
    // Meanwhile Eagle adds a comment of its own.
    let added = json!({ "id": "C2", "annotation": "added in eagle", "lastModified": 2 });
    write_item_with(
        &f.root,
        "ITEMAAAAAAAA1",
        "alpha-renamed",
        9_500,
        &["F1"],
        &["warm"],
        json!({ "comments": [region, added] }),
    );
    write_mtime(&f.root, &[("ITEMAAAAAAAA1", 9_500)]);
    f.lib.sync_from_eagle().unwrap();
    assert_eq!(texts(&f.lib), ["suzaku note", "added in eagle"]);
    let mask = |lib: &LiveLibrary| -> i64 {
        let db = lib.db.lock().unwrap();
        db.conn()
            .query_row(
                "SELECT suzaku_edited FROM items WHERE id = ?1",
                [alpha.0],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_ne!(
        mask(&f.lib) & EDIT_COMMENTS,
        0,
        "the sync keeps the comment edit bit"
    );

    // Sync to Eagle writes Suzaku's edit into Eagle's current list: both comments survive.
    use phoenix_eagle::sync_back::{self, GateOptions, SyncOptions};
    let mut options = SyncOptions::new(f.lib.data_dir());
    options.gate = GateOptions::disabled();
    sync_back::apply(
        &f.lib.db_path,
        &f.root,
        &options,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let meta: serde_json::Value = serde_json::from_slice(
        &std::fs::read(f.root.join("images/ITEMAAAAAAAA1.info/metadata.json")).unwrap(),
    )
    .unwrap();
    let eagle: Vec<(&str, &str)> = meta["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap(), c["annotation"].as_str().unwrap()))
        .collect();
    assert_eq!(eagle, [("C1", "suzaku note"), ("C2", "added in eagle")]);
    assert_eq!(
        mask(&f.lib) & EDIT_COMMENTS,
        0,
        "once Eagle has the edit, Eagle's later comment changes are taken again"
    );
}

fn write_root_meta_with_tag_groups(
    root: &Path,
    folders: serde_json::Value,
    tag_groups: serde_json::Value,
) {
    let meta = json!({
        "folders": folders,
        "smartFolders": [],
        "quickAccess": [],
        "tagsGroups": tag_groups,
        "modificationTime": 1,
        "applicationVersion": "4.0.0"
    });
    std::fs::write(root.join("metadata.json"), meta.to_string()).unwrap();
}

#[test]
fn tag_group_sync_batches_initial_multi_group_sync_in_one_transaction() {
    use std::sync::atomic::AtomicUsize;

    let f = fixture("tag-groups-multi");
    // Seed an ungrouped tag in `tags` to confirm its `group_id` gets populated.
    {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "INSERT INTO tags (name, group_id) VALUES ('amber', NULL)",
                [],
            )
            .unwrap();
    }

    write_root_meta_with_tag_groups(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
        json!([
            { "id": "TG1", "name": "Mood", "tags": ["warm"], "color": "red" },
            { "id": "TG2", "name": "Palette", "tags": ["amber", "crimson"], "color": "orange" },
            { "id": "TG3", "name": "Camera", "tags": ["35mm", "50mm", "85mm"], "color": "blue" },
            { "id": "TG4", "name": "EmptyGroup", "tags": [], "color": "green" }
        ]),
    );

    let (parsed, _) = read_root_with_digest(&f.root.join("metadata.json")).unwrap();
    let flat = flatten_root_metadata(&parsed);

    let ro = open_read_only(&f.lib.db_path).unwrap();
    let existing = tag_group_ids_by_name(&ro).unwrap();
    let grouped = load_grouped_tags(&ro).unwrap();
    drop(ro);

    let plan = plan_tag_groups(&existing, &grouped, &flat);
    assert_eq!(plan.new_groups.len(), 3, "Palette, Camera, EmptyGroup");
    assert_eq!(
        plan.tag_assignments.len(),
        5,
        "amber, crimson, 35mm, 50mm, 85mm"
    );

    let commits = Arc::new(AtomicUsize::new(0));
    let commits_hook = Arc::clone(&commits);
    let written = {
        let mut db = f.lib.db.lock().unwrap();
        db.conn_mut()
            .commit_hook(Some(move || {
                commits_hook.fetch_add(1, Ordering::Relaxed);
                false
            }))
            .unwrap();
        let res = apply_tag_group_plan(&mut db, plan).unwrap();
        db.conn_mut().commit_hook(None::<fn() -> bool>).unwrap();
        res
    };

    assert_eq!(written, 8, "3 new groups + 5 grouped tags");
    assert_eq!(
        commits.load(Ordering::Relaxed),
        1,
        "all group inserts and tag updates commit in one transaction"
    );

    let db = f.lib.db.lock().unwrap();
    let ids = tag_group_ids_by_name(db.conn()).unwrap();
    assert!(ids.contains_key("Palette"));
    assert!(ids.contains_key("Camera"));
    assert!(ids.contains_key("EmptyGroup"));
    let collapsed: i64 = db
        .conn()
        .query_row(
            "SELECT collapsed_by_default FROM tag_groups WHERE name = 'Palette'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(collapsed, 0);
    for (tag, expected_group) in [
        ("amber", "Palette"),
        ("crimson", "Palette"),
        ("35mm", "Camera"),
        ("50mm", "Camera"),
        ("85mm", "Camera"),
    ] {
        let gid: u32 = db
            .conn()
            .query_row("SELECT group_id FROM tags WHERE name = ?1", [tag], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(gid, ids[expected_group], "tag `{tag}` group mismatch");
    }
}

#[test]
fn tag_group_sync_repeat_noop_performs_zero_sqlite_work() {
    use std::sync::atomic::AtomicUsize;

    let f = fixture("tag-groups-noop");
    let (parsed, _) = read_root_with_digest(&f.root.join("metadata.json")).unwrap();
    let flat = flatten_root_metadata(&parsed);

    let ro = open_read_only(&f.lib.db_path).unwrap();
    let existing = tag_group_ids_by_name(&ro).unwrap();
    let grouped = load_grouped_tags(&ro).unwrap();
    drop(ro);

    let plan = plan_tag_groups(&existing, &grouped, &flat);
    assert!(
        plan.is_empty(),
        "unchanged tag groups produce an empty plan"
    );

    let auth_calls = Arc::new(AtomicUsize::new(0));
    let auth_hook = Arc::clone(&auth_calls);
    let commits = Arc::new(AtomicUsize::new(0));
    let commits_hook = Arc::clone(&commits);
    let written = {
        let mut db = f.lib.db.lock().unwrap();
        db.conn_mut()
            .authorizer(Some(move |_: rusqlite::hooks::AuthContext<'_>| {
                auth_hook.fetch_add(1, Ordering::Relaxed);
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
        db.conn_mut()
            .commit_hook(Some(move || {
                commits_hook.fetch_add(1, Ordering::Relaxed);
                false
            }))
            .unwrap();
        let res = apply_tag_group_plan(&mut db, plan).unwrap();
        db.conn_mut().commit_hook(None::<fn() -> bool>).unwrap();
        db.conn_mut()
            .authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
        res
    };

    assert_eq!(written, 0);
    assert_eq!(commits.load(Ordering::Relaxed), 0);
    assert_eq!(
        auth_calls.load(Ordering::Relaxed),
        0,
        "steady-state sync performs zero SQLite statements while holding self.db"
    );

    // Forced sync_root_meta also reports zero rows written when nothing changed.
    let mut cache = SyncCache::default();
    let root_sync = f
        .lib
        .sync_root_meta(&f.root, true, &mut cache, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(root_sync.written, 0);
}

#[test]
fn tag_group_sync_preserves_existing_suzaku_groups_and_tag_assignments() {
    let f = fixture("tag-groups-preserve");
    let (mood_id, custom_id) = {
        let db = f.lib.db.lock().unwrap();
        db.conn()
            .execute(
                "UPDATE tag_groups SET color_hex = '#123456', collapsed_by_default = 1
                 WHERE name = 'Mood'",
                [],
            )
            .unwrap();
        let mood_id: u32 = db
            .conn()
            .query_row("SELECT id FROM tag_groups WHERE name = 'Mood'", [], |r| {
                r.get(0)
            })
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO tag_groups (name, color_hex, collapsed_by_default)
                 VALUES ('Custom', '#654321', 1)",
                [],
            )
            .unwrap();
        let custom_id: u32 = db
            .conn()
            .query_row("SELECT id FROM tag_groups WHERE name = 'Custom'", [], |r| {
                r.get(0)
            })
            .unwrap();
        db.conn()
            .execute(
                "UPDATE tags SET group_id = ?1 WHERE name = 'warm'",
                [custom_id],
            )
            .unwrap();
        (mood_id, custom_id)
    };

    write_root_meta_with_tag_groups(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
        json!([
            { "id": "TG1", "name": "Mood", "tags": ["warm", "cozy"], "color": "blue" }
        ]),
    );

    let mut cache = SyncCache::default();
    let root_sync = f
        .lib
        .sync_root_meta(&f.root, true, &mut cache, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(root_sync.written, 1, "only newly grouped tag `cozy` writes");

    let db = f.lib.db.lock().unwrap();
    let (color, collapsed): (String, i64) = db
        .conn()
        .query_row(
            "SELECT color_hex, collapsed_by_default FROM tag_groups WHERE id = ?1",
            [mood_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(color, "#123456", "Suzaku group colour is preserved");
    assert_eq!(collapsed, 1, "Suzaku collapsed_by_default is preserved");

    let warm_gid: u32 = db
        .conn()
        .query_row("SELECT group_id FROM tags WHERE name = 'warm'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        warm_gid, custom_id,
        "Suzaku tag group assignment is preserved"
    );

    let cozy_gid: u32 = db
        .conn()
        .query_row("SELECT group_id FROM tags WHERE name = 'cozy'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cozy_gid, mood_id);
}

#[test]
fn tag_group_sync_does_not_assign_to_a_concurrently_renamed_group() {
    let f = fixture("tag-group-rename");
    let mut db = f.lib.db.lock().unwrap();
    let plan = TagGroupSyncPlan {
        new_groups: Vec::new(),
        tag_assignments: vec![("late".into(), "Mood".into())],
    };
    assert_eq!(
        db.conn()
            .execute(
                "UPDATE tag_groups SET name = 'Private' WHERE name = 'Mood'",
                []
            )
            .unwrap(),
        1
    );
    assert_eq!(apply_tag_group_plan(&mut db, plan).unwrap(), 0);
    assert_eq!(
        db.conn()
            .query_row("SELECT count(*) FROM tags WHERE name = 'late'", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
}

#[test]
fn tag_group_sync_handles_concurrent_group_and_tag_edits() {
    let f = fixture("tag-groups-concurrent");
    write_root_meta_with_tag_groups(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
        json!([
            { "id": "TG1", "name": "Mood", "tags": ["warm"], "color": "red" },
            { "id": "TG2", "name": "Lighting", "tags": ["sunset", "sunrise"], "color": "blue" }
        ]),
    );

    // 1. Read-only snapshot taken before a concurrent desktop edit.
    let (parsed, _) = read_root_with_digest(&f.root.join("metadata.json")).unwrap();
    let flat = flatten_root_metadata(&parsed);
    let ro = open_read_only(&f.lib.db_path).unwrap();
    let existing = tag_group_ids_by_name(&ro).unwrap();
    let grouped = load_grouped_tags(&ro).unwrap();
    drop(ro);
    let plan = plan_tag_groups(&existing, &grouped, &flat);
    assert_eq!(plan.new_groups.len(), 1);
    assert_eq!(plan.tag_assignments.len(), 2);

    // 2. Concurrent desktop edit inserts `Lighting` with custom settings and assigns `sunset` to `Mood`.
    let (mood_id, lighting_id) = {
        let db = f.lib.db.lock().unwrap();
        let mood_id: u32 = db
            .conn()
            .query_row("SELECT id FROM tag_groups WHERE name = 'Mood'", [], |r| {
                r.get(0)
            })
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO tag_groups (name, color_hex, collapsed_by_default)
                 VALUES ('Lighting', '#abcdef', 1)",
                [],
            )
            .unwrap();
        let lighting_id: u32 = db
            .conn()
            .query_row(
                "SELECT id FROM tag_groups WHERE name = 'Lighting'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO tags (name, group_id) VALUES ('sunset', ?1)",
                [mood_id],
            )
            .unwrap();
        (mood_id, lighting_id)
    };

    // 3. Apply the stale plan under the writer lock.
    let written = {
        let mut db = f.lib.db.lock().unwrap();
        apply_tag_group_plan(&mut db, plan).unwrap()
    };
    assert_eq!(
        written, 1,
        "only `sunrise` was inserted; concurrent group and tag were skipped"
    );

    let db = f.lib.db.lock().unwrap();
    let (color, collapsed): (String, i64) = db
        .conn()
        .query_row(
            "SELECT color_hex, collapsed_by_default FROM tag_groups WHERE id = ?1",
            [lighting_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(color, "#abcdef");
    assert_eq!(collapsed, 1);

    let sunset_gid: u32 = db
        .conn()
        .query_row("SELECT group_id FROM tags WHERE name = 'sunset'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(sunset_gid, mood_id);

    let sunrise_gid: u32 = db
        .conn()
        .query_row(
            "SELECT group_id FROM tags WHERE name = 'sunrise'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sunrise_gid, lighting_id);
}

#[test]
fn tag_group_sync_large_fixture_batches_writes_and_skips_steady_state() {
    use std::sync::atomic::AtomicUsize;

    let f = fixture("tag-groups-large");
    let group_count = 200usize;
    let tags_per_group = 10usize;
    let groups_json: Vec<serde_json::Value> = (0..group_count)
        .map(|g| {
            let tags: Vec<String> = (0..tags_per_group)
                .map(|t| format!("tag_g{g}_t{t}"))
                .collect();
            json!({
                "id": format!("TGL{g}"),
                "name": format!("Group {g}"),
                "tags": tags,
                "color": "red"
            })
        })
        .collect();

    write_root_meta_with_tag_groups(
        &f.root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
        serde_json::Value::Array(groups_json),
    );

    let (parsed, _) = read_root_with_digest(&f.root.join("metadata.json")).unwrap();
    let flat = flatten_root_metadata(&parsed);

    // Initial large sync: 1 transaction, 2,200 rows written.
    let ro = open_read_only(&f.lib.db_path).unwrap();
    let existing = tag_group_ids_by_name(&ro).unwrap();
    let grouped = load_grouped_tags(&ro).unwrap();
    drop(ro);
    let plan = plan_tag_groups(&existing, &grouped, &flat);

    let commits = Arc::new(AtomicUsize::new(0));
    let commits_hook = Arc::clone(&commits);
    let written = {
        let mut db = f.lib.db.lock().unwrap();
        db.conn_mut()
            .commit_hook(Some(move || {
                commits_hook.fetch_add(1, Ordering::Relaxed);
                false
            }))
            .unwrap();
        let res = apply_tag_group_plan(&mut db, plan).unwrap();
        db.conn_mut().commit_hook(None::<fn() -> bool>).unwrap();
        res
    };
    assert_eq!(written, group_count + group_count * tags_per_group);
    assert_eq!(commits.load(Ordering::Relaxed), 1);

    // Steady-state repeat sync: 0 commits, 0 SQLite work under lock.
    let ro = open_read_only(&f.lib.db_path).unwrap();
    let existing = tag_group_ids_by_name(&ro).unwrap();
    let grouped = load_grouped_tags(&ro).unwrap();
    drop(ro);
    let noop_plan = plan_tag_groups(&existing, &grouped, &flat);
    assert!(noop_plan.is_empty());

    let auth_calls = Arc::new(AtomicUsize::new(0));
    let auth_hook = Arc::clone(&auth_calls);
    let noop_written = {
        let mut db = f.lib.db.lock().unwrap();
        db.conn_mut()
            .authorizer(Some(move |_: rusqlite::hooks::AuthContext<'_>| {
                auth_hook.fetch_add(1, Ordering::Relaxed);
                rusqlite::hooks::Authorization::Allow
            }))
            .unwrap();
        let res = apply_tag_group_plan(&mut db, noop_plan).unwrap();
        db.conn_mut()
            .authorizer(
                None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
            )
            .unwrap();
        res
    };
    assert_eq!(noop_written, 0);
    assert_eq!(auth_calls.load(Ordering::Relaxed), 0);
}
