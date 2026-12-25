//! Scale benchmark for the tag write paths (not run by `cargo test`).
//!
//! Build a synthetic library once, then measure the write paths on a copy of it:
//!
//! ```text
//! D9_FIXTURE=/tmp/d9/fix.db D9_ITEMS=1500000 \
//!   cargo test --release -p phoenixd --test tag_write_bench build_fixture -- --ignored --nocapture
//! D9_FIXTURE=/tmp/d9/fix.db D9_WORK=/tmp/d9/work.db D9_ITEMS=1500000 \
//!   cargo test --release -p phoenixd --test tag_write_bench bench_tag_writes -- --ignored --nocapture
//! ```
//!
//! Each of the `D9_ITEMS` items has six of 12,000 tags, also stored in `tags_text`.
//! Deterministic hexadecimal names avoid giving every item and tag a common prefix.
//! Shared prefixes would concentrate full-text updates on just a few trigram lists.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, Filter, ItemId, Provenance, Query, SortDir,
    SortKey, TagId,
};
use phoenix_db::PhoenixDb;
use phoenix_protocol::{RpcRequest, RpcResponse};
use phoenixd::http::{RouterOptions, build_router_with_options};
use phoenixd::state::DaemonState;
use serde_json::{Value, json};

const TOKEN: &str = "bench-primary-token";
const TAGS: u32 = 12_000;

fn env_path(key: &str) -> PathBuf {
    PathBuf::from(std::env::var(key).unwrap_or_else(|_| panic!("set {key}")))
}

fn items() -> u32 {
    std::env::var("D9_ITEMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300_000)
}

fn rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map(|kb| kb / 1024)
        .unwrap_or(0)
}

fn report(name: &str, value: impl std::fmt::Display) {
    println!("BENCH {name} {value}");
}

fn ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

#[test]
#[ignore = "benchmark fixture builder"]
fn build_fixture() {
    let path = env_path("D9_FIXTURE");
    let n = items();
    assert!(!path.exists(), "{} exists", path.display());
    let started = Instant::now();
    let db = PhoenixDb::open(&path).expect("open");
    let conn = db.conn();
    conn.execute_batch("PRAGMA synchronous=OFF; PRAGMA cache_size=-1000000; BEGIN;")
        .unwrap();
    conn.execute(
        "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n<?1)
         INSERT INTO tags(id, name, group_id) SELECT n, printf('%08x', (n*2654435761)%4294967296), NULL FROM s",
        [TAGS],
    )
    .unwrap();
    let names: Vec<String> = (0..6u32)
        .map(|k| {
            format!(
                "printf('%08x', ((1+((id*7919+{})%{TAGS}))*2654435761)%4294967296)",
                u64::from(k) * 104_729
            )
        })
        .collect();
    let text = names.join("||' '||");
    conn.execute_batch(&format!(
        "WITH RECURSIVE s(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM s WHERE id<{n})
         INSERT INTO items(id, eagle_id, name, ext, kind, created_at_ms, modified_at_ms, tags_text, seen)
         SELECT id, 'EG'||id, printf('%08x%08x', (id*2246822519)%4294967296, (id*3266489917)%4294967296),
                CASE id%5 WHEN 0 THEN 'mp4' WHEN 1 THEN 'png' ELSE 'jpg' END,
                CASE id%5 WHEN 0 THEN 'video' ELSE 'image' END,
                1700000000000+id*1000, 1700000000000+id*1000, {text}, 1 FROM s;"
    ))
    .unwrap();
    for k in 0..6u64 {
        conn.execute_batch(&format!(
            "WITH RECURSIVE s(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM s WHERE id<{n})
             INSERT OR IGNORE INTO item_tags(item_id, tag_id, suggested, source, updated_at_ms)
             SELECT id, 1+((id*7919+{})%{TAGS}), 0, 'eagle-import', 1700000000000 FROM s;",
            k * 104_729
        ))
        .unwrap();
    }
    conn.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    report("fixture_items", n);
    report("fixture_build_s", started.elapsed().as_secs());
}

fn change_set(id: u64, ops: Vec<ChangeOp>) -> ChangeSet {
    ChangeSet {
        id: ChangeSetId(id),
        summary: "bench".into(),
        actor: "bench".into(),
        created_at_ms: 1_800_000_000_000,
        state: ChangeSetState::Proposed,
        ops,
    }
}

/// `count` AddTag ops on items that do not carry `tag` yet (the fixture never gives an item
/// tag ids above `TAGS`, so a tag beyond it is always new).
fn add_ops(first: u32, count: u32, tag: u32) -> Vec<ChangeOp> {
    (0..count)
        .map(|i| ChangeOp::AddTag {
            item_id: ItemId(first + i),
            tag_id: TagId(tag),
            suggested: false,
            provenance: Provenance {
                source: "ai:bench".into(),
                updated_at_ms: 1_800_000_000_000,
                confidence_bps: None,
            },
        })
        .collect()
}

fn open_query(state: &DaemonState) -> Duration {
    let started = Instant::now();
    let response = state.handle_rpc(RpcRequest::OpenQuery {
        query: Query {
            filter: Filter::default(),
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Desc,
        },
    });
    assert!(
        matches!(response, RpcResponse::QueryOpened { .. }),
        "{response:?}"
    );
    started.elapsed()
}

// The HTTP item probe can use a DB reader without taking the index lock. Sample the
// index directly too, on a separate thread so a blocked read cannot stall the runtime.
async fn probe_index<T>(state: &DaemonState, label: &str, write: impl Future<Output = T>) -> T {
    let index = Arc::clone(&state.index);
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let (ready, started) = tokio::sync::oneshot::channel();
    let reader = tokio::task::spawn_blocking(move || {
        let mut samples = Vec::new();
        ready.send(()).unwrap();
        loop {
            let start = Instant::now();
            std::hint::black_box(index.read().unwrap().bitmaps.tagged.contains(10_000));
            samples.push(start.elapsed());
            if !matches!(
                stopped.recv_timeout(Duration::from_millis(1)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
        samples
    });
    started.await.unwrap();
    let result = write.await;
    drop(stop);
    let mut samples = reader.await.unwrap();
    samples.sort_unstable();
    report(&format!("{label}_index_reads"), samples.len());
    for percentile in [50, 95, 100] {
        let sample = samples[(samples.len() * percentile).div_ceil(100) - 1];
        report(
            &format!("{label}_index_p{percentile}_ns"),
            sample.as_nanos(),
        );
    }
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: needs D9_FIXTURE (see the module doc)"]
async fn bench_tag_writes() {
    let fixture = env_path("D9_FIXTURE");
    let work = env_path("D9_WORK");
    for suffix in ["", "-wal", "-shm"] {
        assert!(
            !PathBuf::from(format!("{}{suffix}", work.display())).exists(),
            "D9_WORK must be an unused scratch path"
        );
    }
    let mut copy = std::fs::File::create_new(&work).expect("create scratch copy");
    std::io::copy(&mut std::fs::File::open(&fixture).unwrap(), &mut copy).unwrap();
    drop(copy);
    // The change sets refer to two extra tags that have no assignments in the fixture.
    let db = PhoenixDb::open(&work).unwrap();
    for tag in [TAGS + 1, TAGS + 2] {
        db.conn()
            .execute(
                "INSERT OR IGNORE INTO tags(id,name) VALUES (?1, 'bench-extra-' || ?1)",
                [tag],
            )
            .unwrap();
    }
    let n: u32 = db
        .conn()
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .unwrap();
    drop(db);
    assert_eq!(n, items(), "D9_ITEMS does not match the fixture");
    assert!(n >= 29_999, "the undo benchmark requires item 29,999");
    report("items", n);

    let state = DaemonState::open_lazy(&work).expect("open lazy");
    // Exercise a cold daemon before hydrating the same state used by HTTP and RPC.
    let s = state.clone();
    let cold = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let response = s.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: change_set(9_000_000_001, add_ops(2000, 100, TAGS + 1)),
        });
        assert!(
            matches!(response, RpcResponse::ChangeSetApplied { .. }),
            "{response:?}"
        );
        started.elapsed()
    })
    .await
    .unwrap();
    report("apply_changeset_cold_100_ops", ms(cold));

    let started = Instant::now();
    state.hydrate_index().expect("hydrate");
    report(
        "hydrate_s",
        format!("{:.1}", started.elapsed().as_secs_f64()),
    );
    report("rss_mb_hydrated", rss_mb());

    let router = build_router_with_options(
        state.clone(),
        RouterOptions {
            bearer_token: Some(TOKEN.into()),
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = reqwest::Client::new();
    let post = |path: &'static str, body: Value| {
        let client = client.clone();
        async move {
            let started = Instant::now();
            let response = client
                .post(format!("http://{addr}{path}"))
                .bearer_auth(TOKEN)
                .json(&body)
                .send()
                .await
                .expect("post");
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            (status, text, started.elapsed())
        }
    };

    // A plain item update with the index hydrated, then the first index-backed request.
    let mut times = Vec::new();
    for i in 0..20u32 {
        let id = format!("EG{}", 1000 + i);
        let tag = format!("tag{}", 1 + i);
        let (status, text, took) =
            post("/api/item/update", json!({"id": id, "addTags": [tag]})).await;
        assert!(status.is_success(), "{status} {text}");
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["data"]["tagsAdded"], json!([tag]));
        times.push(took);
    }
    times.sort();
    report(
        "item_update_hydrated_median",
        ms((times[9] + times[10]) / 2),
    );
    report("item_update_hydrated_max", ms(*times.last().unwrap()));
    report("index_hydrated_after_update", state.is_index_hydrated());
    assert!(state.is_index_hydrated());
    let s = state.clone();
    let first_query = tokio::task::spawn_blocking(move || open_query(&s))
        .await
        .unwrap();
    report("first_query_after_item_update", ms(first_query));

    // A change set with the index built.
    let s = state.clone();
    let hot = tokio::task::spawn_blocking(move || {
        s.ensure_index_hydrated().unwrap();
        let started = Instant::now();
        let response = s.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: change_set(9_000_000_002, add_ops(3000, 100, TAGS + 1)),
        });
        assert!(
            matches!(response, RpcResponse::ChangeSetApplied { .. }),
            "{response:?}"
        );
        started.elapsed()
    })
    .await
    .unwrap();
    report("apply_changeset_hot_100_ops", ms(hot));

    // Undo a 20 000-op change set with the index built; probe the library meanwhile.
    let s = state.clone();
    tokio::task::spawn_blocking(move || {
        let response = s.handle_rpc(RpcRequest::ApplyChangeSet {
            change_set: change_set(9_000_000_003, add_ops(10_000, 20_000, TAGS + 2)),
        });
        assert!(
            matches!(response, RpcResponse::ChangeSetApplied { .. }),
            "{response:?}"
        );
    })
    .await
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let probe_stop = Arc::clone(&stop);
    let probe_client = client.clone();
    let probe = tokio::spawn(async move {
        let mut worst = Duration::ZERO;
        let mut reads = 0;
        while !probe_stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            let response = probe_client
                .get(format!("http://{addr}/api/item/info?id=EG5"))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let body = response.bytes().await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["data"]["id"],
                "EG5"
            );
            reads += 1;
            worst = worst.max(started.elapsed());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (reads, worst)
    });
    let s = state.clone();
    let undo = probe_index(&state, "undo", async move {
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let response = s.handle_rpc(RpcRequest::UndoChangeSet {
                id: ChangeSetId(9_000_000_003),
            });
            assert!(
                matches!(response, RpcResponse::ChangeSetUndone { .. }),
                "{response:?}"
            );
            started.elapsed()
        })
        .await
        .unwrap()
    })
    .await;
    stop.store(true, Ordering::Relaxed);
    let (reads, worst) = probe.await.unwrap();
    assert!(reads > 0, "no successful reads during undo");
    report("undo_changeset_20000_ops", ms(undo));
    report("probe_reads_during_undo", reads);
    report("probe_worst_latency_during_undo", ms(worst));
    let s = state.clone();
    let after_undo = tokio::task::spawn_blocking(move || open_query(&s))
        .await
        .unwrap();
    report("first_query_after_undo", ms(after_undo));

    // The local tagger batch route.
    let ids: Vec<String> = (0..2000).map(|i| format!("EG{}", 20_000 + i)).collect();
    let (status, text, took) = post(
        "/api/item/tags",
        json!({"ids": ids, "addTags": ["bench-batch"], "source": "ai:bench"}),
    )
    .await;
    assert!(status.is_success(), "{status} {text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["data"]["updated"],
        2000
    );
    report("batch_route_2000_items", ms(took));
    let s = state.clone();
    let after_batch = tokio::task::spawn_blocking(move || open_query(&s))
        .await
        .unwrap();
    report("first_query_after_batch", ms(after_batch));
    // Two confirmed assignments per item at the route's 10,000-item limit.
    let ids: Vec<_> = (10_000..20_000).map(|id| format!("EG{id}")).collect();
    let tags = ["bench-remove-a", "bench-remove-b"];
    let (status, text, _) = post(
        "/api/item/tags",
        json!({"ids":ids, "addTags":tags, "source":"ai:bench"}),
    )
    .await;
    assert!(status.is_success(), "{status} {text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["data"]["tagsAdded"],
        20_000
    );
    let (status, text, elapsed) = probe_index(
        &state,
        "remove",
        post("/api/item/tags", json!({"ids":ids, "removeTags":tags})),
    )
    .await;
    assert!(status.is_success(), "{status} {text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["data"]["tagsRemoved"],
        20_000
    );
    report("batch_remove_20000_ops", ms(elapsed));

    server.abort();
    let _ = server.await;
    drop(state);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", work.display()));
    }
}
