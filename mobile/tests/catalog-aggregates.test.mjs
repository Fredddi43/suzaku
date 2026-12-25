// Aggregate catalog reads on the mobile SQLite index: query plans without ANALYZE (phones
// never run it), digest normalization, the tag `active` mirror, random-image range seeks,
// the one-time layout rebuild and the write-invalidated read cache.
import { DatabaseSync } from "node:sqlite";
import assert from "node:assert/strict";
import test from "node:test";
import {
  assignedTagsSql,
  CATALOG_FORMAT,
  duplicateClustersSql,
  duplicateMembersSql,
  randomImageIdSql,
  schema,
  selectCatalog,
  sidebarCountsSql,
  updateCatalog,
} from "../src/ui/catalog.ts";
import { shuffleKey } from "../src/ui/logic.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { resolveRefine } from "../src/ui/refine.ts";

function run(db, batch) {
  const result = [];
  db.exec("BEGIN");
  try {
    for (const [sql, rows = [[]]] of batch) {
      const stmt = db.prepare(sql);
      for (const values of rows) for (const row of stmt.all(...values)) result.push(String(Object.values(row)[0]));
    }
    db.exec("COMMIT");
    return result;
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }
}

function plan(db, [sql, rows = [[]]]) {
  return db.prepare("EXPLAIN QUERY PLAN " + sql).all(...rows[0]).map((row) => row.detail);
}

const HASH = "ab".repeat(32);
function item(n, extra = {}) {
  return {
    id: "m" + n, name: "Frame " + n, ext: "jpg", kind: n % 4 ? "image" : "video", size: 1000 + n,
    width: 640, height: 480, star: n % 6, tags: ["t" + (n % 7), "set" + (n % 3)], folders: n % 5 ? ["f1"] : [],
    url: "", annotation: "", palettes: [], seen: false, trashed: false, createdAt: 1_000_000 + n, modifiedAt: 1_000_000 + n,
    blake3: (n % 11).toString(16).padStart(64, "0"),
    ...extra,
  };
}

test("aggregate reads use indexes, not full scans, on a fresh index without ANALYZE", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  run(db, updateCatalog(Array.from({ length: 400 }, (_, n) => ["m" + n, item(n)]), 1));

  const counts = plan(db, sidebarCountsSql).join("\n");
  assert.doesNotMatch(counts, /SCAN media$/m, counts);
  assert.doesNotMatch(counts, /TEMP B-TREE FOR (GROUP BY|count\(DISTINCT\))/, counts);
  assert.match(counts, /COVERING INDEX active_digest/, counts);
  assert.doesNotMatch(counts, /tags_item/, "tag counts must not join media");

  assert.deepEqual(plan(db, assignedTagsSql), ["SCAN tags"]);

  const clusters = plan(db, duplicateClustersSql(50, 0)).join("\n");
  assert.match(clusters, /SCAN media USING COVERING INDEX active_digest/, clusters);
  assert.doesNotMatch(clusters, /GROUP BY/, clusters);

  const members = plan(db, duplicateMembersSql([HASH])).join("\n");
  assert.match(members, /SEARCH media USING INDEX active_digest \(digest=\?\)/, members);

  for (const exclude of [undefined, "m3"]) {
    const random = plan(db, randomImageIdSql(123, exclude)).join("\n");
    assert.match(random, /SEARCH media USING INDEX browse9 \(trash=\? AND shuffled>\?\)/, random);
    assert.doesNotMatch(random, /TEMP B-TREE/, random);
  }

  const refine = resolveRefine({ digest: HASH.toUpperCase() }, [], [], Date.now());
  const constraints = { include: [], exclude: [], kinds: [], extensions: [], terms: [], min: 0, max: 5,
    fav: false, unseen: false, untagged: false, unsorted: false, after: -Infinity, before: Infinity, refine };
  const same = plan(db, selectCatalog({ constraints }, 50)).join("\n");
  assert.match(same, /active_digest \(digest=\?\)/, same);
});

test("digests are stored lowercase so mixed-case hashes form one duplicate cluster", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  run(db, updateCatalog([
    ["a", item(1, { blake3: HASH.toUpperCase(), createdAt: 3 })],
    ["b", item(2, { blake3: HASH, createdAt: 2 })],
    ["c", item(3, { blake3: HASH, trashed: true })],
    ["d", item(4, { blake3: "short" })],
    ["e", item(5, { blake3: "short" })],
  ], 1));
  assert.deepEqual(run(db, [duplicateClustersSql(10)]).map((r) => JSON.parse(r)), [[HASH, 2]]);
  assert.deepEqual(run(db, [duplicateMembersSql([HASH.toUpperCase()])]), ["a", "b"]);
  assert.equal(JSON.parse(run(db, [sidebarCountsSql])[0]).duplicates, 1);

  const constraints = { include: [], exclude: [], kinds: [], extensions: [], terms: [], min: 0, max: 5,
    fav: false, unseen: false, untagged: false, unsorted: false, after: -Infinity, before: Infinity };
  const same = (digest, trash = false) => run(db, [selectCatalog(
    { constraints: { ...constraints, refine: resolveRefine({ digest }, [], [], Date.now()) } }, 10, 0, trash)]);
  assert.deepEqual(same(HASH.toUpperCase()), ["a", "b"]);
  assert.deepEqual(same(HASH, true), ["c"]);
  assert.deepEqual(same("SHORT"), ["e", "d"]);
  const matches = resolveRefine({ digest: HASH }, [], [], Date.now()).matches;
  assert.equal(matches(item(1, { blake3: HASH.toUpperCase() })), true, "JS matcher agrees with SQLite");
});

test("tag counts follow trash through the active mirror without joining media", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  run(db, updateCatalog([
    ["a", item(1, { tags: ["Red", "favourite"] })],
    ["b", item(2, { tags: ["red", "Blue"] })],
    ["c", item(3, { tags: ["blue"], trashed: true })],
  ], 1));
  const tags = () => Object.fromEntries(run(db, [assignedTagsSql]).map((r) => JSON.parse(r)));
  assert.deepEqual(tags(), { blue: 1, red: 2 });
  assert.equal(JSON.parse(run(db, [sidebarCountsSql])[0]).tags, 2);
  run(db, updateCatalog([["b", item(2, { tags: ["red", "Blue"], trashed: true })]]));
  assert.deepEqual(tags(), { red: 1 });
  run(db, updateCatalog([["c", item(3, { tags: ["blue"] })]]));
  assert.deepEqual(tags(), { blue: 1, red: 1 });
});

test("random image seeks forward from the target and wraps to the lowest shuffle key", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  run(db, schema);
  const items = Array.from({ length: 12 }, (_, n) => item(n));
  run(db, updateCatalog(items.map((i) => [i.id, i]), 1));
  const images = items.filter((i) => i.kind === "image")
    .map((i) => ({ id: i.id, key: shuffleKey(i.id) }))
    .sort((a, b) => a.key - b.key || (a.id < b.id ? -1 : 1));
  const [low, next] = images;
  const high = images.at(-1);
  assert.deepEqual(run(db, [randomImageIdSql(low.key)]), [low.id]);
  assert.deepEqual(run(db, [randomImageIdSql(low.key, low.id)]), [next.id]);
  assert.deepEqual(run(db, [randomImageIdSql(high.key + 1)]), [low.id], "wraps past the largest key");
  assert.deepEqual(run(db, [randomImageIdSql(0xffffffff, low.id)]), [next.id], "wraps and still excludes");
  assert.deepEqual(run(db, [randomImageIdSql(-5)]), [low.id]);
});

// A node:sqlite stand-in for the native module that honours `rebuild` by dropping the file.
function nativeCatalog(t) {
  const state = { db: new DatabaseSync(":memory:"), rebuilds: 0, reads: [] };
  t.after(() => { setNativeModuleForTests(undefined); state.db.close(); });
  setNativeModuleForTests({
    catalog: async (_server, request, rebuild) => {
      if (rebuild) { state.db.close(); state.db = new DatabaseSync(":memory:"); state.rebuilds++; }
      const batch = JSON.parse(request);
      state.reads.push(...batch.map(([sql]) => sql));
      return JSON.stringify(run(state.db, batch));
    },
  });
  return state;
}

// The catalog layout before CATALOG_FORMAT: mixed-case digests and two-column tags.
const LEGACY = [
  "CREATE TABLE revision(value INTEGER NOT NULL)",
  "CREATE TABLE media(id TEXT UNIQUE NOT NULL, name TEXT, body TEXT, ext TEXT, kind TEXT, created INTEGER, size INTEGER, rating INTEGER, fav INTEGER, seen INTEGER, trash INTEGER, shape TEXT, shuffled INTEGER, colors TEXT, tagged INTEGER, filed INTEGER, width INTEGER,height INTEGER,duration_ms INTEGER,modified INTEGER,rawname TEXT,url TEXT,notes TEXT,digest TEXT)",
  "CREATE INDEX matching_hash ON media(digest) WHERE digest<>''",
  "CREATE TABLE tags(tag TEXT, item TEXT REFERENCES media(id) ON DELETE CASCADE, PRIMARY KEY(tag,item)) WITHOUT ROWID",
  "CREATE TABLE dirty(id TEXT PRIMARY KEY)",
];

test("an index in the previous layout is dropped and rebuilt once from the older install's item store", async (t) => {
  const native = nativeCatalog(t);
  const items = [item(1, { blake3: HASH.toUpperCase() }), item(2, { blake3: HASH })];
  // The older install: bodies in MMKV, a derived index in the legacy layout at the same revision.
  const map = new Map();
  const kv = { getString: (k) => map.get(k), set: (k, v) => map.set(k, v), remove: (k) => map.delete(k) };
  const key = (k) => "suzaku/1/" + encodeURIComponent("https://legacy.test") + "/" + k;
  kv.set(key("directory"), JSON.stringify({ count: 2 }));
  kv.set(key("ids/0"), JSON.stringify(items.map((i) => i.id)));
  for (const i of items) kv.set(key("item/" + i.id), JSON.stringify(i));
  kv.set(key("revision"), "7");
  for (const sql of LEGACY) native.db.exec(sql);
  native.db.exec("INSERT INTO revision VALUES(7)");
  native.db.exec("INSERT INTO media(id,trash,digest) VALUES('m1',0,'" + HASH.toUpperCase() + "'),('m2',0,'" + HASH + "')");
  const before = native.rebuilds;

  const lib = new OfflineLibrary("https://legacy.test", kv);
  const counts = await lib.readCounts();
  assert.equal(native.rebuilds, before + 1);
  assert.equal(counts.duplicates, 1);
  assert.deepEqual(run(native.db, [["SELECT value FROM format"]]), [String(CATALOG_FORMAT)]);
  assert.deepEqual(run(native.db, [["SELECT count(*) FROM sqlite_master WHERE name='matching_hash'"]]), ["0"]);

  assert.equal(map.has(key("directory")), false, "the MMKV item store is gone");
  const again = new OfflineLibrary("https://legacy.test", kv);
  await again.readCounts();
  assert.equal(native.rebuilds, before + 1, "a current index is reused");
});

test("an empty library on a fresh file creates the layout without a reserve-space rebuild", async (t) => {
  const native = nativeCatalog(t);
  const lib = new OfflineLibrary("https://fresh.test");
  const counts = await lib.readCounts();
  assert.equal(counts.all, 0);
  assert.equal(native.rebuilds, 0);
});

test("aggregate reads are cached until the next catalog write, including optimistic edits", async (t) => {
  const native = nativeCatalog(t);
  const lib = new OfflineLibrary("https://cache.test");
  lib.upsert(Array.from({ length: 6 }, (_, n) => item(n, { tags: ["Shared", "solo" + n] })));
  const aggregate = () => native.reads.filter((sql) => /json_object|FROM tags WHERE active|INDEXED BY active_digest/.test(sql) && !/FROM meta/.test(sql)).length;

  const first = await lib.readCounts();
  await lib.readCounts();
  await lib.readTagPage("", 0, 2);
  await lib.readTagPage("", 2, 2);
  await lib.readTagPage("sol", 0, 50);
  await lib.readTagPage("shar", 0, 50);
  await lib.readDuplicatePage(0, 50);
  await lib.readDuplicatePage(0, 50);
  assert.equal(aggregate(), 3, "one counts read, one tag read, one duplicate page read");
  assert.equal(first.all, 6);
  assert.deepEqual((await lib.readTagPage("shar", 0, 50)).entries.map((e) => [e.name, e.count]), [["shared", 6]]);
  const page = await lib.readTagPage("", 0, 2);
  assert.equal(page.nextCursor, "2");
  assert.equal((await lib.readTagPage("", 6, 2)).nextCursor, null);

  // An optimistic trash changes derived rows without a new sync revision.
  lib.enqueueEdit("m1", { trash: true });
  const after = await lib.readCounts();
  assert.equal(after.all, 5);
  assert.equal(after.trash, 1);
  assert.deepEqual((await lib.readTagPage("shar", 0, 50)).entries.map((e) => e.count), [5]);
  assert.equal(aggregate(), 5);
});

test("incremental auto_vacuum reclaims freed catalog pages and PRAGMA optimize preserves plans", async (t) => {
  const fs = await import("node:fs");
  const os = await import("node:os");
  const path = await import("node:path");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "suzaku-mobile-vacuum-"));
  const file = path.join(dir, "catalog.db");
  const db = new DatabaseSync(file);
  t.after(() => {
    db.close();
    fs.rmSync(dir, { recursive: true, force: true });
  });

  // Match Catalog.swift / Catalog.kt pragma order: auto_vacuum=INCREMENTAL before journal_mode=WAL.
  db.exec(
    "PRAGMA auto_vacuum=INCREMENTAL; PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA analysis_limit=400;"
  );
  assert.equal(db.prepare("PRAGMA auto_vacuum").get().auto_vacuum, 2);

  run(db, schema);
  const all = Array.from({ length: 600 }, (_, n) => [
    "m" + n,
    item(n, { name: "Frame " + n + " " + "alpha ".repeat(20), annotation: "note ".repeat(20) }),
  ]);
  run(db, updateCatalog(all, 1));
  const pagesAfterInsert = db.prepare("PRAGMA page_count").get().page_count;

  // Delete 550 items via updateCatalog to populate the freelist.
  run(db, updateCatalog(all.slice(0, 550).map(([id]) => [id, null]), 2));
  const freelistBefore = db.prepare("PRAGMA freelist_count").get().freelist_count;
  assert.ok(freelistBefore > 0, `expected freed pages after deletes, got ${freelistBefore}`);

  const reclaimed = db.prepare("PRAGMA incremental_vacuum(256)").all();
  const pagesAfterVacuum = db.prepare("PRAGMA page_count").get().page_count;
  const freelistAfter = db.prepare("PRAGMA freelist_count").get().freelist_count;
  assert.ok(reclaimed.length > 1, `expected multi-page incremental_vacuum, got ${reclaimed.length}`);
  assert.ok(
    pagesAfterVacuum < pagesAfterInsert,
    `expected page_count to shrink (${pagesAfterInsert} -> ${pagesAfterVacuum})`
  );
  assert.ok(
    freelistAfter < freelistBefore - 1,
    `expected freelist_count to shrink by >1 page (${freelistBefore} -> ${freelistAfter})`
  );

  // Run queries and PRAGMA optimize; aggregate plans must remain indexed without temp sorts.
  run(db, [sidebarCountsSql]);
  run(db, [duplicateClustersSql(50, 0)]);
  db.exec("PRAGMA optimize;");
  const counts = plan(db, sidebarCountsSql).join("\n");
  assert.doesNotMatch(counts, /SCAN media$/m, counts);
  assert.match(counts, /COVERING INDEX active_digest/, counts);
  const clusters = plan(db, duplicateClustersSql(50, 0)).join("\n");
  assert.match(clusters, /COVERING INDEX active_digest/, clusters);
});
