//! Fixtures shared by the Eagle sync and watcher tests.

use std::path::{Path, PathBuf};

use phoenix_core::ItemId;
use phoenix_db::PhoenixDb;
use serde_json::json;

use super::{LiveLibrary, item_id_for, now_ms};

pub(super) struct Fixture {
    pub(super) dir: PathBuf,
    pub(super) root: PathBuf,
    pub(super) lib: LiveLibrary,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn folder_node(
    id: &str,
    name: &str,
    mt: i64,
    children: serde_json::Value,
) -> serde_json::Value {
    json!({ "id": id, "name": name, "description": "", "children": children,
            "modificationTime": mt, "tags": [] })
}

pub(super) fn write_root_meta(root: &Path, folders: serde_json::Value) {
    let meta = json!({
        "folders": folders,
        "smartFolders": [],
        "quickAccess": [],
        "tagsGroups": [{ "id": "TG1", "name": "Mood", "tags": ["warm"], "color": "red" }],
        "modificationTime": 1,
        "applicationVersion": "4.0.0"
    });
    std::fs::write(root.join("metadata.json"), meta.to_string()).unwrap();
}

pub(super) fn write_item(
    root: &Path,
    id: &str,
    name: &str,
    last_modified: i64,
    folders: &[&str],
    tags: &[&str],
) {
    let info = root.join("images").join(format!("{id}.info"));
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join(format!("{name}.jpg")), b"jpg").unwrap();
    std::fs::write(info.join(format!("{name}_thumbnail.png")), b"png").unwrap();
    let meta = json!({
        "id": id, "name": name, "size": 3, "btime": 1_000, "mtime": 2_000, "ext": "jpg",
        "tags": tags, "folders": folders, "isDeleted": false, "url": "", "annotation": "",
        "modificationTime": last_modified, "width": 640, "height": 480,
        "lastModified": last_modified,
        "palettes": [{ "color": [200, 10, 10], "ratio": 0.5 }]
    });
    std::fs::write(info.join("metadata.json"), meta.to_string()).unwrap();
}

pub(super) fn write_mtime(root: &Path, entries: &[(&str, i64)]) {
    let mut map = serde_json::Map::new();
    for (id, ms) in entries {
        map.insert((*id).to_string(), json!(ms));
    }
    map.insert("all".into(), json!(entries.len()));
    std::fs::write(
        root.join("mtime.json"),
        serde_json::Value::Object(map).to_string(),
    )
    .unwrap();
}

/// A library with folders F1 ⊃ F2, three items and a matching `mtime.json`, fully synced
/// into a fresh Suzaku DB (the first pass acts as the adoption).
pub(super) fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "suzaku-eagle-sync-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let root = dir.join("Test.library");
    std::fs::create_dir_all(root.join("images")).unwrap();
    write_root_meta(
        &root,
        json!([folder_node(
            "F1",
            "Cosplay",
            100,
            json!([folder_node("F2", "Kyoto", 100, json!([]))])
        )]),
    );
    write_item(&root, "ITEMAAAAAAAA1", "alpha", 1_000, &["F1"], &["warm"]);
    write_item(&root, "ITEMAAAAAAAA2", "beta", 1_100, &["F2"], &[]);
    write_item(&root, "ITEMAAAAAAAA3", "gamma", 1_200, &[], &["cold"]);
    write_mtime(
        &root,
        &[
            ("ITEMAAAAAAAA1", 1_000),
            ("ITEMAAAAAAAA2", 1_100),
            ("ITEMAAAAAAAA3", 1_200),
        ],
    );
    let db_path = dir.join("suzaku.db");
    {
        let db = PhoenixDb::open(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [root.to_string_lossy().as_ref()],
            )
            .unwrap();
    }
    let lib = LiveLibrary::open(&db_path).unwrap();
    let report = lib.sync_from_eagle().expect("initial sync");
    assert_eq!(report.added, 3, "{report:?}");
    assert_eq!(
        report.folders_synced, 4,
        "2 folders + 1 tag group + 1 grouped tag: {report:?}"
    );
    Fixture { dir, root, lib }
}

pub(super) fn id_of(lib: &LiveLibrary, eagle: &str) -> ItemId {
    let db = lib.db.lock().unwrap();
    item_id_for(db.conn(), eagle).unwrap().expect("item exists")
}

pub(super) fn col<T: rusqlite::types::FromSql>(lib: &LiveLibrary, sql: &str, id: u32) -> T {
    let db = lib.db.lock().unwrap();
    db.conn().query_row(sql, [id], |r| r.get(0)).unwrap()
}

pub(super) fn tag_names(lib: &LiveLibrary, id: ItemId) -> Vec<String> {
    let db = lib.db.lock().unwrap();
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT t.name FROM item_tags it JOIN tags t ON t.id = it.tag_id
             WHERE it.item_id = ?1 ORDER BY t.name",
        )
        .unwrap();
    stmt.query_map([id.0], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(super) fn listing(dir: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push((p.clone(), std::fs::metadata(&p).unwrap().len()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

/// Like [`write_item`], with extra metadata keys (`star`, `annotation`, `url`, `isDeleted`, …)
/// merged over the defaults.
pub(super) fn write_item_with(
    root: &Path,
    id: &str,
    name: &str,
    last_modified: i64,
    folders: &[&str],
    tags: &[&str],
    extra: serde_json::Value,
) {
    write_item(root, id, name, last_modified, folders, tags);
    let path = root
        .join("images")
        .join(format!("{id}.info"))
        .join("metadata.json");
    let mut meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (k, v) in extra.as_object().unwrap() {
        meta[k] = v.clone();
    }
    std::fs::write(path, meta.to_string()).unwrap();
}

/// Sets a file or directory's modification time `secs` seconds into the past (so a signature taken of it
/// counts as settled).
pub(super) fn age_file(path: &Path, secs: u64) {
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    set_fixture_mtime(path, when);
}

pub(super) fn set_fixture_mtime(path: &Path, when: std::time::SystemTime) {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        // Windows requires a write-capable directory handle for SetFileTime.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        std::fs::File::options()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path).unwrap();
    file.set_modified(when).unwrap();
}

/// The `suzaku_edited` mask of the item with `eagle` id.
pub(super) fn edit_mask(lib: &LiveLibrary, eagle: &str) -> i64 {
    let db = lib.db.lock().unwrap();
    db.conn()
        .query_row(
            "SELECT suzaku_edited FROM items WHERE eagle_id = ?1",
            [eagle],
            |r| r.get(0),
        )
        .unwrap()
}

pub(super) fn item_count(lib: &LiveLibrary) -> i64 {
    let db = lib.db.lock().unwrap();
    db.conn()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .unwrap()
}

pub(super) fn trashed_at(lib: &LiveLibrary, eagle: &str) -> Option<i64> {
    let db = lib.db.lock().unwrap();
    db.conn()
        .query_row(
            "SELECT trashed_at_ms FROM items WHERE eagle_id = ?1",
            [eagle],
            |r| r.get(0),
        )
        .unwrap()
}
