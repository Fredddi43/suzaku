//! Release-mode timings of the *first* click on every sidebar view of a 1.5M-item library.
//!
//! ```text
//! cargo test --release -p phoenix-desktop --bin suzaku perf_views -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `SUZAKU_PERF_DIR` keeps the generated fixture between runs (default
//! `<temp dir>/suzaku-perf-fixture`, ~1 GB; delete it afterwards), `SUZAKU_PERF_ITEMS` scales it.
//! The click timings use the sidebar, worker and inbox paths with a waker installed. They end at
//! data or decoded tiles, before rendering. Sessions share the process-wide tile cache.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use phoenix_core::{FolderId, TagId, TagPredicate};
use phoenix_db::items::ItemRepository;
use phoenix_db::op_log::OpLogRepository;

use crate::item_store::ItemStore;
use crate::library::{LiveLibrary, LiveQuery, Prewarm};
use crate::sidebar;
use crate::state::{ActiveView, DesktopState, SmartFolderPreset};

const FOLDERS: u32 = 54_625;
const TAGS: u32 = 12_292;
const GROUPS: u32 = TAGS / 300;

fn items_count() -> u32 {
    std::env::var("SUZAKU_PERF_ITEMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_508_099)
}

fn fixture_dir() -> PathBuf {
    std::env::var_os("SUZAKU_PERF_DIR").map_or_else(
        || std::env::temp_dir().join("suzaku-perf-fixture"),
        PathBuf::from,
    )
}

/// Resident set size in MB (Linux only; `0.0` elsewhere).
fn rss_mb() -> f64 {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())
            })
            .map_or(0.0, |kb| kb / 1024.0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0.0
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Builds the library once: ~1.5M items, ~55k folders (3 levels), ~12k tags with a skewed fan-out,
/// confirmed and suggested tag rows, unfiled items, trash, favourites, ratings, videos.
pub(crate) fn build_fixture(dir: &Path, items: u32) -> PathBuf {
    let db_path = dir.join("phoenix.db");
    let marker = dir.join("ready");
    if marker.is_file() {
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            format!("suzaku-perf:{items}"),
            "Choose an empty SUZAKU_PERF_DIR for this fixture size"
        );
        assert!(db_path.is_file(), "Fixture database is missing");
        return db_path;
    }
    // SUZAKU_PERF_DIR may point at an existing directory. Never empty it.
    if dir.exists() {
        assert!(
            std::fs::read_dir(dir).unwrap().next().is_none(),
            "Choose an empty SUZAKU_PERF_DIR"
        );
    }
    std::fs::create_dir_all(dir.join("Perf.library").join("images")).unwrap();
    let started = Instant::now();
    {
        let db = phoenix_db::PhoenixDb::open(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_meta (key, value) VALUES ('library_root', ?1)",
                [dir.join("Perf.library").to_string_lossy().as_ref()],
            )
            .unwrap();
    }
    let c = rusqlite::Connection::open(&db_path).unwrap();
    c.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -400000;
         DROP TRIGGER IF EXISTS items_fts_ai; DROP TRIGGER IF EXISTS items_fts_ad;
         DROP TRIGGER IF EXISTS items_fts_au;",
    )
    .unwrap();
    // A skewed pick in 1..=max: a fat head, a long tail, like real tag and folder usage.
    let skew = |salt: u32, max: u32| {
        // 1_000_003 distinct values so every one of the 55k folders / 12k tags can be hit.
        let r = format!("(((i * 2654435761 + {salt} * 40503) % 1000003 + 1000003) % 1000003)");
        if salt < 100 {
            // Folders: milder, so most of the 55k folders hold something.
            format!("(1 + CAST({r} * {r} / 1000006000009.0 * {max} AS INTEGER))")
        } else {
            format!("(1 + CAST({r} * {r} * {r} / 1000009000027000000.0 * {max} AS INTEGER))")
        }
    };
    c.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {FOLDERS})
         INSERT INTO folders (id, parent_id, name)
         SELECT i,
                CASE WHEN i <= 600 THEN NULL
                     WHEN i <= 9000 THEN 1 + (i % 600)
                     ELSE 601 + (i % 8400) END,
                'Folder ' || i FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {GROUPS})
         INSERT INTO tag_groups (id, name, color_hex) SELECT i, 'Group ' || i, '#336699' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {TAGS})
         INSERT INTO tags (id, name, group_id) SELECT i, 'tag' || i, 1 + (i % {GROUPS}) FROM n;"
    ))
    .unwrap();
    c.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {items})
         INSERT INTO items (id, eagle_id, name, ext, kind, size_bytes, width, height,
                            created_at_ms, modified_at_ms, rating, favourite, seen, trashed_at_ms, tags_text)
         SELECT i, 'E' || i, 'img_' || i,
                CASE WHEN i % 20 = 0 THEN 'mp4' WHEN i % 10 = 1 THEN 'png' ELSE 'jpg' END,
                CASE WHEN i % 20 = 0 THEN 'video' ELSE 'image' END,
                100000 + (i * 37) % 5000000, 800 + (i * 13) % 2200, 600 + (i * 7) % 2000,
                1500000000000 + ((i * 7919) % {items}) * 1000,
                1500000000000 + ((i * 7919) % {items}) * 1000 + (i % 1000) * 5,
                CASE WHEN i % 7 = 0 THEN (i % 5) + 1 ELSE 0 END,
                i % 50 = 0, i % 5 < 2,
                CASE WHEN i % 200 = 0 THEN 1500000000001 ELSE NULL END,
                CASE WHEN i % 5 = 0 THEN '' ELSE 'tag' END
         FROM n;"
    ))
    .unwrap();
    // Folder membership: two thirds are filed (skewed: a few huge folders, a long tail), one in ten
    // lives in a second folder.
    let folder = |salt: u32| skew(salt, FOLDERS);
    c.execute_batch(&format!(
        "INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
         SELECT i, MIN({f1}, {FOLDERS}), i FROM (SELECT id AS i FROM items WHERE id % 3 != 0);
         INSERT OR IGNORE INTO item_folders (item_id, folder_id, position)
         SELECT i, MIN({f2}, {FOLDERS}), i FROM (SELECT id AS i FROM items WHERE id % 10 = 2);",
        f1 = folder(1),
        f2 = folder(2),
    ))
    .unwrap();
    // Three confirmed tags for four items in five, one suggested AI tag for one in ten.
    for j in 1..=3 {
        let tag = skew(100 + j, TAGS);
        c.execute_batch(&format!(
            "INSERT OR IGNORE INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms)
             SELECT i, MIN({tag}, {TAGS}), 0, 'user', 0 FROM (SELECT id AS i FROM items WHERE id % 5 != 0);"
        ))
        .unwrap();
    }
    let tag = skew(200, TAGS);
    c.execute_batch(&format!(
        "INSERT OR IGNORE INTO item_tags (item_id, tag_id, suggested, source, updated_at_ms, confidence_bps)
         SELECT i, MIN({tag}, {TAGS}), 1, 'ai', 0, 8000 FROM (SELECT id AS i FROM items WHERE id % 10 = 3);
         ANALYZE;"
    ))
    .unwrap();
    drop(c);
    eprintln!(
        "fixture built in {:.1}s: {items} items",
        started.elapsed().as_secs_f64()
    );
    std::fs::write(marker, format!("suzaku-perf:{items}")).unwrap();
    db_path
}

/// A tiny real PNG written for every item a view shows, so tile decode has something to read.
fn write_thumbs(dir: &Path, ids: &[u32]) {
    let img = image::RgbImage::from_fn(256, 192, |x, y| {
        image::Rgb([(x % 255) as u8, (y % 255) as u8, 90])
    });
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    for &id in ids {
        let info = dir
            .join("Perf.library")
            .join("images")
            .join(format!("E{id}.info"));
        if info.is_dir() {
            continue;
        }
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join(format!("img_{id}_thumbnail.png")), &png).unwrap();
    }
}

struct Session {
    state: DesktopState,
    lib: Arc<LiveLibrary>,
}

fn open_session(db: &Path) -> Session {
    let lib = Arc::new(LiveLibrary::open(db).unwrap());
    let started = Instant::now();
    let boot = lib.bootstrap().unwrap();
    eprintln!(
        "  bootstrap (folder tree, {} folders): {:.0} ms",
        boot.folders.len(),
        ms(started.elapsed())
    );
    let state = DesktopState {
        live_library: Some(Arc::clone(&lib)),
        folders: boot.folders,
        folder_meta: boot.folder_meta,
        tag_catalog: boot.tag_catalog,
        total_items: boot.total_items,
        waker: Some(Arc::new(|| {})),
        ..DesktopState::default()
    };
    Session { state, lib }
}

/// Waits for the catalog build and returns how long it took.
fn warm_catalog(lib: &LiveLibrary) -> Duration {
    let started = Instant::now();
    lib.spawn_catalog_build();
    while !lib.is_catalog_ready() {
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "catalog never warmed"
        );
    }
    started.elapsed()
}

#[derive(Default, Debug, Clone)]
struct Row {
    ui_ms: f64,
    ids_ms: Option<f64>,
    tiles_ms: Option<f64>,
    items: usize,
}

const CLICK_TIMEOUT: Duration = Duration::from_secs(60);

/// The setup pass needs the first page to know which thumbnails to create.
/// Waiting for a decode then would spend the entire timeout on absent files.
fn click_to_page(
    s: &mut DesktopState,
    open: impl FnOnce(&mut DesktopState),
    tags: bool,
) -> (Instant, Row) {
    s.store = ItemStore::default();
    s.tags_browser_cache = None;
    s.tags_browser_loading = false;
    s.item_media_paths.clear();
    let t0 = Instant::now();
    open(s);
    let mut row = Row {
        ui_ms: ms(t0.elapsed()),
        ..Row::default()
    };
    loop {
        s.drain_live_query();
        s.drain_aux();
        let ready = if tags {
            s.tags_browser_cache.is_some()
        } else {
            !s.store.is_empty()
        };
        if ready {
            row.ids_ms = Some(ms(t0.elapsed()));
            break;
        }
        if t0.elapsed() > CLICK_TIMEOUT {
            return (t0, row);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    row.items = if tags {
        s.tags_browser_cache.as_ref().map_or(0, |c| c.1.len())
    } else {
        s.store.len()
    };
    (t0, row)
}

/// Time through the last visible decode, up to 24 tiles. A partially hydrated
/// page must not count as complete just because all paths so far are cached.
fn click(s: &mut DesktopState, open: impl FnOnce(&mut DesktopState), tags: bool) -> Row {
    let (t0, mut row) = click_to_page(s, open, tags);
    if tags || row.ids_ms.is_none() {
        return row;
    }
    let waker: rune::Waker = Arc::new(|| {});
    let visible = 24.min(s.store.len());
    let mut paths = Vec::new();
    loop {
        s.drain_live_query();
        s.drain_aux();
        s.drain_hydration();
        paths.clear();
        for i in 0..visible {
            if let Some(item) = s.store.get(i)
                && let Some((p, _)) = s.item_media_paths.get(&item.id)
            {
                paths.push(p.clone());
            }
        }
        for p in paths.iter().rev() {
            crate::assets::prefetch_tile_eager(p, Arc::clone(&waker));
        }
        if paths.len() == visible
            && paths
                .iter()
                .all(|p| crate::assets::load_tile_cached(p).is_some())
        {
            row.tiles_ms = Some(ms(t0.elapsed()));
            break;
        }
        if t0.elapsed() > CLICK_TIMEOUT {
            break;
        }
        std::thread::sleep(Duration::from_micros(500));
    }
    row
}

fn fmt(v: Option<f64>) -> String {
    v.map_or_else(|| "    n/a".into(), |v| format!("{v:7.1}"))
}

fn report(label: &str, state: &str, row: &Row) {
    eprintln!(
        "  {label:<26} {state:<9} ui={:7.2}  ids={}  tiles={}  ({} rows)",
        row.ui_ms,
        fmt(row.ids_ms),
        fmt(row.tiles_ms),
        row.items
    );
}

type Open = Box<dyn Fn(&mut DesktopState)>;

fn views(
    mid_folder: FolderId,
    big_folder: FolderId,
    root_folder: FolderId,
) -> Vec<(&'static str, Open, bool)> {
    vec![
        ("All Items", Box::new(sidebar::open_all_items), false),
        ("Recent", Box::new(sidebar::open_recent), false),
        ("Unsorted", Box::new(sidebar::open_unsorted), false),
        ("Favourites", Box::new(sidebar::open_favourites), false),
        ("Untagged", Box::new(sidebar::open_untagged), false),
        ("Trash", Box::new(sidebar::open_trash), false),
        ("All Tags", Box::new(sidebar::open_tags_browser), true),
        (
            "Folder (mid)",
            Box::new(move |s| sidebar::open_folder(s, mid_folder)),
            false,
        ),
        (
            "Folder (big)",
            Box::new(move |s| sidebar::open_folder(s, big_folder)),
            false,
        ),
        (
            "Sets page (root)",
            Box::new(move |s| {
                sidebar::open_folder(s, root_folder);
                s.active_view = ActiveView::SetsGrid;
                s.refresh_live_query();
            }),
            false,
        ),
        (
            "Tag click (tag 7)",
            Box::new(|s| {
                sidebar::open_all_items(s);
                s.filter.tags.push(TagPredicate::Has(TagId(7)));
                s.refresh_live_query();
            }),
            false,
        ),
        (
            "Smart Folder (r>=3,tag5)",
            Box::new(|s| {
                s.smart_folders.push(SmartFolderPreset {
                    id: "perf".into(),
                    name: "Perf".into(),
                    min_rating: Some(3),
                    unseen_only: false,
                    favourites_only: false,
                    kinds: Vec::new(),
                    orientation: None,
                    color: None,
                    extensions: Vec::new(),
                    tags: vec!["tag5".into()],
                    excluded_tags: Vec::new(),
                    exact_tags: Vec::new(),
                    exact_excluded_tags: Vec::new(),
                    tags_any: false,
                    tag_untagged: false,
                    oklab_bins: Vec::new(),
                    search_query: String::new(),
                    untagged_only: false,
                    unsorted_only: false,
                    extra: crate::filters::ExtraQuery::default(),
                });
                s.apply_smart_folder("perf");
            }),
            false,
        ),
    ]
}

/// The folders the views open: a mid-size one, the biggest, and a root.
fn pick_folders(db: &Path) -> (FolderId, FolderId, FolderId) {
    let c = rusqlite::Connection::open(db).unwrap();
    let mid: u32 = c
        .query_row(
            "SELECT folder_id FROM item_folders GROUP BY folder_id HAVING COUNT(*) BETWEEN 60 AND 300 LIMIT 1 OFFSET 20",
            [],
            |r| r.get(0),
        )
        .unwrap_or(1000);
    let big: u32 = c
        .query_row(
            "SELECT folder_id FROM item_folders GROUP BY folder_id ORDER BY COUNT(*) DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(1);
    (FolderId(mid), FolderId(big), FolderId(12))
}

/// The worker chooses its pool after the fixed views were seeded. Give those
/// actual folders thumbnails too, then repeat the normal prewarm outside the
/// timed clicks. Do not replace Random Folder with a preselected folder.
fn seed_random_thumbs(dir: &Path, session: &Session) -> Vec<FolderId> {
    let started = Instant::now();
    let folders = loop {
        let pool = session.state.random_pool();
        if pool.len() >= 3 {
            break pool;
        }
        assert!(
            started.elapsed() < CLICK_TIMEOUT,
            "Random Folder pool never filled"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let queries: Vec<_> = folders
        .iter()
        .take(3)
        .map(|&folder| LiveQuery {
            folder: Some(folder),
            sort_key: session.state.sort_key,
            sort_dir: session.state.sort_dir,
            include_subfolders: session.state.include_subfolders,
            ..LiveQuery::default()
        })
        .collect();
    for query in &queries {
        let ids = session
            .lib
            .catalog_first_page_ids(query, 64)
            .expect("fresh catalog");
        assert!(!ids.is_empty());
        write_thumbs(dir, &ids);
    }
    assert_eq!(
        session.lib.prewarm_queries(&queries, &|| false),
        Prewarm::Done
    );
    folders
}

#[test]
fn perf_fixture_refuses_to_replace_an_unrelated_directory() {
    let temp = tempfile::tempdir().unwrap();
    let sentinel = temp.path().join("keep");
    std::fs::write(&sentinel, "untouched").unwrap();
    assert!(std::panic::catch_unwind(|| build_fixture(temp.path(), 1)).is_err());
    assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "untouched");
}

#[test]
#[ignore = "benchmark: builds a 1.5M-item library under /tmp"]
fn perf_views_first_clicks_on_a_large_library() {
    let dir = fixture_dir();
    let db = build_fixture(&dir, items_count());
    let (mid, big, root) = pick_folders(&db);
    eprintln!(
        "RSS at start: {:.0} MB; folders mid={mid:?} big={big:?} root={root:?}",
        rss_mb()
    );

    // Pre-pass on a throwaway session: learn each view's first page and give those items real
    // thumbnails, so the measured passes decode real files.
    {
        let mut scratch = open_session(&db);
        for (_, open, tags) in views(mid, big, root) {
            if tags {
                continue;
            }
            let _ = click_to_page(&mut scratch.state, open, false);
            let ids: Vec<u32> = (0..64.min(scratch.state.store.len()))
                .filter_map(|i| scratch.state.store.id_at(i).map(|id| id.0))
                .collect();
            write_thumbs(&dir, &ids);
        }
    }

    eprintln!("\n=== STATE A: catalog cold (SQLite fallback) ===");
    {
        let mut s = open_session(&db);
        for (label, open, tags) in views(mid, big, root) {
            let first = click(&mut s.state, |st| open(st), tags);
            report(label, "1st", &first);
            let second = click(&mut s.state, |st| open(st), tags);
            report(label, "2nd", &second);
        }
        eprintln!("  RSS: {:.0} MB", rss_mb());
    }

    eprintln!("\n=== STATE B: catalog warm, new session ===");
    let build = {
        let mut s = open_session(&db);
        let before = rss_mb();
        let took = warm_catalog(&s.lib);
        eprintln!(
            "  catalog build: {:.0} ms; RSS {before:.0} -> {:.0} MB",
            ms(took),
            rss_mb()
        );
        for (label, open, tags) in views(mid, big, root) {
            let first = click(&mut s.state, |st| open(st), tags);
            report(label, "1st", &first);
            let second = click(&mut s.state, |st| open(st), tags);
            report(label, "2nd", &second);
        }
        took
    };
    let _ = build;

    eprintln!("\n=== STATE D: catalog warm and prewarmed (poll_prewarm) ===");
    {
        let mut s = open_session(&db);
        warm_catalog(&s.lib);
        let started = Instant::now();
        let _ = s.state.poll_prewarm();
        eprintln!(
            "  poll_prewarm on the UI thread: {:.2} ms",
            ms(started.elapsed())
        );
        let pool = seed_random_thumbs(&dir, &s);
        for (label, open, tags) in views(mid, big, root) {
            let first = click(&mut s.state, |st| open(st), tags);
            report(label, "1st", &first);
        }
        for (n, folder) in pool.iter().take(3).enumerate() {
            let first = click(&mut s.state, sidebar::open_random_folder, false);
            report(&format!("Random Folder #{n}"), "pool", &first);
            assert_eq!(s.state.active_folder, Some(*folder));
            assert!(first.tiles_ms.is_some(), "missing tiles in {folder:?}");
        }
        eprintln!("  RSS: {:.0} MB", rss_mb());
    }

    eprintln!("\n=== STATE C: catalog stale after a foreign commit (held) ===");
    {
        let mut s = open_session(&db);
        warm_catalog(&s.lib);
        let other = rusqlite::Connection::open(&db).unwrap();
        other
            .execute(
                "UPDATE items SET modified_at_ms = modified_at_ms WHERE id = 1",
                [],
            )
            .unwrap();
        // A real commit that changes pages (the daemon applying an edit).
        other
            .execute(
                "UPDATE items SET size_bytes = size_bytes + 1 WHERE id = 1",
                [],
            )
            .unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let burst = {
            let stop = Arc::clone(&stop);
            let db = db.clone();
            std::thread::spawn(move || {
                let c = rusqlite::Connection::open(&db).unwrap();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = c.execute(
                        "UPDATE items SET size_bytes = size_bytes + 1 WHERE id = 1",
                        [],
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        for (label, open, tags) in views(mid, big, root) {
            let first = click(&mut s.state, |st| open(st), tags);
            report(label, "1st", &first);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        burst.join().unwrap();
    }
    eprintln!("\nRSS at end: {:.0} MB", rss_mb());
}

/// What the idle daemon does to `data_version`: open the library the way the daemon does and
/// watch for commits with nothing happening.
#[test]
#[ignore = "benchmark: needs the fixture"]
fn perf_views_idle_commits() {
    let dir = fixture_dir();
    let db = build_fixture(&dir, items_count());
    let watcher = rusqlite::Connection::open(&db).unwrap();
    let dv = |c: &rusqlite::Connection| {
        c.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = dv(&watcher);
    let _daemon_open = phoenix_db::PhoenixDb::open(&db).unwrap();
    let after_open = dv(&watcher);
    eprintln!("data_version before daemon open {before}, after {after_open}");
    // A retention pass with nothing to purge.
    {
        let mut db_h = phoenix_db::PhoenixDb::open(&db).unwrap();
        let cutoff = 0_i64;
        let t = Instant::now();
        let _ = db_h.conn().execute_batch("BEGIN IMMEDIATE");
        let purged = db_h.purge_expired_trash(cutoff);
        let _ = db_h.conn().execute_batch("COMMIT");
        let pruned = db_h.prune_op_log_before(cutoff);
        eprintln!(
            "empty retention pass {:?} ({purged:?}, {pruned:?}): data_version {} -> {}",
            t.elapsed(),
            after_open,
            dv(&watcher)
        );
    }
}
