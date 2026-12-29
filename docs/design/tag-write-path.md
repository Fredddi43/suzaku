# Local tag writes

The desktop tagger connects over loopback with the primary per-run daemon token. Paired phones can edit their own item lists as described in [the mobile API](mobile-v2.md). They cannot choose a source, set confidence, manage the vocabulary or call the batch tag route. Check `GET /api/library/info` for `tagProvenanceVersion`, `tagManageVersion`, `tagBatchVersion` and the `tagWrite` options.

## Vocabulary

| Request | Behaviour |
| --- | --- |
| `GET /api/tag/list` | List all tags with `id`, `name`, `group`, `groupId`, and `parentId`. |
| `POST /api/tag` | Create a tag with `name`, optional `group`, and optional `parentId`, or send `tags` as an array of names or objects. Existing exact names keep their groups. |
| `POST /api/tag/group` | Set the group for each named tag. Send an explicit JSON null to clear a group. |
| `POST /api/tag/parent` | Reparent a tag by `id` or `name` to `parentId` (or `null` for root). Rejects self-parenting and cycles with 400. |
| `POST /api/tag/delete` | Send `name`, `names` or `tags`. A tag with any assignment makes the whole request fail with 409. An explicit `force: true` also removes assignments. Deleting a parent promotes its direct children to its former parent. |

A group can be a name or an id. New groups require `createGroup: true`. Returned tags include their name, numeric id, group name, group id, and optional `parentId`. Creation also returns a `created` flag per tag.

## Item assignments

`POST /api/item/update` accepts `source` and optional `confidence` for additions from a trusted caller. A phone's additions use the source `mobile`. A model adding an existing tag preserves its source, confidence and suggestion state.

`POST /api/item/tags` accepts up to 10,000 items in one transaction. Send a shared delta with `ids` or per-item deltas with `items`. The shared form limits the expanded request to 250,000 changes and 16 MiB of tag names. Each addition needs a source on the batch or the item. A confidence in the range 0 to 1 can accompany an individual tag or its source. Database values use basis points.

```json
{
  "requestId": "d3c4d86c-ebf3-4fb8-9734-8c0644237146",
  "source": "ai:example",
  "createTags": false,
  "suggested": true,
  "removeSource": "ai:example",
  "items": [
    {"id": "example", "addTags": [{"name": "cloud", "confidence": 0.94}], "removeTags": ["mist"]}
  ]
}
```

The response reports `added`, `removed` and `skipped` names in `data.results`, in request order. A missing item or, with creation disabled, an unknown tag leaves that item unchanged and returns a per-item error. SQLite errors roll back the transaction. Record only actual additions in an undo ledger.

When `tagWrite.sourceGuard` is available, use `removeSource` for cleanup and undo. This requires the exact tag spelling, source and matching `suggested` state. A confirmed suggestion survives a rollback of pending suggestions. Without the guard, removals use SQLite's case-insensitive name match. `tagWrite.suggestions` enables `suggested: true` on the whole batch. The default is confirmed.

When `tagWrite.receipts` is available, supply a unique `requestId` of up to 96 ASCII letters, digits, dots, underscores or hyphens. The daemon keeps the last eight named results in the library. Sending the same body again retrieves the original result. Reusing an id with a different body returns 409. Send only `{"receipt":"<id>"}` to retrieve a result without applying anything. A missing or expired receipt returns 404.

## Responsiveness

The daemon recommends 2,000 items per flush and a 45-second minimum quiet interval between flushes. Clients can read these values from `tagWrite.recommendedFlushItems` and `tagWrite.recommendedMinGapMs`. The desktop uses quiet intervals to refresh its catalog after another process writes.

Batch writes and change sets refresh search text for the affected ids in one SQL statement and advance sync timestamps within the transaction. Tag-only changes update a hydrated index in place. Library pages, metadata, originals and thumbnails can read committed WAL snapshots while a large change set is underway. A cold daemon can apply and undo changes without building the full index.

Schema 13 restores SQLite’s default row estimate for the full-text index when the only statistics describe a tiny, newly created table. That lets a segment merge find its rows by primary key. Larger samples stay intact. Updating an item without changing its indexed text leaves the full-text index alone.

### Reproducing a large library run

The ignored `tag_write_bench` test generates 12,000 tags and six assignments per item.
Item and tag names use deterministic hexadecimal strings to spread full-text
updates across many trigrams. Use an empty directory with several GiB free.
The benchmark edits a fresh copy each time. The desktop reads the original fixture.

```sh
scratch=$(mktemp -d)
export D9_FIXTURE="$scratch/fixture.db" D9_WORK="$scratch/work.db" D9_ITEMS=1500000
cargo test --locked --release -p phoenixd --test tag_write_bench build_fixture -- --ignored --nocapture
cargo test --locked --release -p phoenixd --test tag_write_bench bench_tag_writes -- --ignored --nocapture
cargo test --locked --release -p phoenix-desktop catalog_build_time_on_a_large_library -- --ignored --nocapture
```

Three consecutive runs on a shared Linux machine with a Ryzen 7 5800H and
Rust 1.99 used the same 1.5 million item fixture. Each run started a fresh
daemon state. We left the operating system's file cache in place between runs.

| Operation | Median | Range |
| --- | ---: | ---: |
| Apply 100 changes before building the index | 27.5 ms | 26.3–144.5 ms |
| Build the in-memory index | 7.3 s | 7.0–10.9 s |
| Single-item tag edit, median of 20 | 1.5 ms | 0.7–1.7 ms |
| First query after those edits | 15.8 ms | 14.8–19.6 ms |
| Apply 100 changes with the index loaded | 14.0 ms | 11.5–14.4 ms |
| Undo 20,000 changes | 1.29 s | 1.29–1.55 s |
| Tag 2,000 items over loopback | 145.9 ms | 127.5–190.8 ms |
| First query after the batch | 14.5 ms | 14.3–16.0 ms |
| Build the desktop catalog and preload six smart views | 8.9 s | 4.8–9.2 s |

All 192 item reads during undo returned the expected ID. The slowest took
1.2 ms. Each daemon retained its index after the single-item edits and
reported 1,304 MiB of resident memory just after loading it. The fixture
measures metadata operations only. Media decoding, model inference, remote
clients and real library storage can change end-to-end timings.
