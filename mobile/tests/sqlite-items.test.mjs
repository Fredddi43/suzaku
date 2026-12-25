// SQLite holds the offline library: item bodies, checkpoint and derived rows commit together,
// one transaction per sync page. MMKV keeps preferences, the queue and a cold-start cache.
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { OfflineLibrary, reconcileSyncWindow } from "../src/ui/offline.ts";
import { normalizeItem, SuzakuApiError } from "../src/ui/protocol.ts";
import { nativeCatalog } from "./native-catalog.mjs";

function memory() {
  const map = new Map();
  return { map, getString: (k) => map.get(k), set: (k, v) => map.set(k, v), remove: (k) => map.delete(k) };
}
const server = "https://items.test";
const item = (id, fields = {}) => normalizeItem({ id, name: id, modificationTime: 1, ...fields });
const writes = (batch) => batch.some(([sql]) => !/^\s*SELECT/i.test(sql));

test("a full sync writes each 500-item page in one transaction and keeps item bodies out of MMKV", async (t) => {
  const native = nativeCatalog(t);
  const kv = memory();
  const lib = new OfflineLibrary(server, kv);
  assert.equal(await lib.indexed, true);
  const rows = Array.from({ length: 1200 }, (_, n) => item("i" + n, { modificationTime: 100 + n, annotation: "note " + n }));
  const before = native.batches.length;
  let calls = 0;
  await lib.sync({ syncDelta: async (_since, limit) => {
    const page = rows.slice(calls * limit, ++calls * limit);
    return { items: page, deletedIds: [], serverEpoch: 4, hasMore: calls * limit < rows.length,
      nextSince: page.at(-1).modifiedAt, nextAfterId: calls };
  } });
  const pages = native.batches.slice(before).filter(writes).filter((b) => b.some(([sql]) => sql.startsWith("INSERT INTO item")));
  assert.equal(pages.length, 3, "one write transaction per page");
  for (const batch of pages) {
    const sql = batch.map(([s]) => s);
    assert.ok(sql.includes("INSERT INTO media VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"), "derived rows in the same transaction");
    assert.ok(batch.some(([s, rows]) => s.startsWith("INSERT OR REPLACE INTO meta") && rows[0][0] === "checkpoint"), "checkpoint in the same transaction");
  }
  assert.equal(lib.count, 1200);
  assert.equal(lib.initialSyncComplete, true);
  assert.deepEqual([...kv.map.keys()].filter((k) => /\/(item\/|ids\/|directory|journal)/.test(k)), []);
  const bytes = [...kv.map].reduce((sum, [k, v]) => sum + k.length + v.length, 0);
  assert.ok(bytes < 200 * 1024, "MMKV holds only the bounded cold-start cache: " + bytes);
  const front = JSON.parse(kv.getString("suzaku/1/" + encodeURIComponent(server) + "/front"));
  assert.ok(front.length <= 120 && front[0].annotation.startsWith("note"), "the cold-start cache stores bodies");

  const cold = new OfflineLibrary(server, memory());
  assert.equal(await cold.indexed, true);
  assert.equal(cold.count, 1200, "the library and its checkpoint come from SQLite alone");
  assert.equal(cold.lastSyncedAt > 0, true);
  assert.equal(cold.getItem("i3"), null, "not in memory until loaded");
  assert.deepEqual([...(await cold.ensure(["i3", "gone"])).keys()], ["i3"]);
  assert.equal(cold.getItem("i3").annotation, "note 3");
});

test("a delta merges with the stored row it never loaded: older rows are skipped, omitted fields kept", async (t) => {
  nativeCatalog(t);
  const kv = memory();
  const first = new OfflineLibrary(server, kv);
  first.upsert([item("a", { url: "https://src", annotation: "keep", modificationTime: 10 })]);
  assert.equal(await first.indexed, true);

  const lib = new OfflineLibrary(server, memory());
  assert.equal(await lib.indexed, true);
  const delta = { ...item("a", { name: "renamed", modificationTime: 11 }) };
  delete delta.url;
  delete delta.annotation;
  lib.upsert([delta]);
  lib.upsert([item("a", { name: "stale", modificationTime: 5 })]);
  assert.equal(await lib.indexed, true);
  const stored = (await lib.ensure(["a"])).get("a");
  assert.equal(stored.name, "renamed");
  assert.equal(stored.url, "https://src");
  assert.equal(stored.annotation, "keep");
  assert.equal((await lib.searchAsync({ query: "renamed" })).length, 1);
  assert.equal((await lib.searchAsync({ query: "stale" })).length, 0);
});

test("a cold start shows the cached front page before SQLite answers", async (t) => {
  nativeCatalog(t);
  const kv = memory();
  const lib = new OfflineLibrary(server, kv);
  lib.setFrontPage([item("new", { modificationTime: 3 }), item("old", { modificationTime: 2 })]);
  lib.enqueueEdit("old", { name: "edited" });
  assert.equal(await lib.indexed, true);
  const cold = new OfflineLibrary(server, kv);
  assert.deepEqual(cold.snapshot().items.map((i) => [i.id, i.name]), [["new", "new"], ["old", "edited"]]);
  assert.equal(cold.getItem("new").name, "new");
});

test("window reconciliation keeps a row whose body is not in memory instead of dropping it", () => {
  const rows = [item("a"), item("b")];
  const delta = { applied: 2, changedIds: new Set(["a", "b"]) };
  const result = reconcileSyncWindow(rows, new Set(["a", "b"]), delta, () => [], (id) => (id === "a" ? item("a", { name: "A" }) : undefined),
    (id) => id === "a");
  assert.deepEqual(result.window.map((i) => i.name), ["A", "b"]);
});

test("clearing the media cache keeps the SQLite library", () => {
  const swift = readFileSync(new URL("../Modules/SuzakuNative/ios/HybridSuzakuNative.swift", import.meta.url), "utf8");
  const kotlin = readFileSync(new URL("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/HybridSuzakuNative.kt", import.meta.url), "utf8");
  assert.match(swift, /func clearCache\(\)[^}]*OfflineCache\.clear\(\)/);
  assert.doesNotMatch(swift.match(/func clearCache\(\)[^}]*\}/)[0], /Catalog/);
  assert.doesNotMatch(kotlin.match(/fun clearCache\(\)[^\n]*/)[0], /Catalog/);
});

async function syncAll(lib, rows, deletedIds = []) {
  let calls = 0;
  return lib.sync({ syncDelta: async (_since, limit) => {
    const page = rows.slice(calls * limit, ++calls * limit);
    return { items: page, deletedIds: calls === 1 ? deletedIds : [], serverEpoch: 1, hasMore: calls * limit < rows.length,
      nextSince: 100 + calls, nextAfterId: calls };
  } });
}
function bigLibrary() {
  const rows = [];
  for (let n = 0; n < 4096; n++) rows.push(item("a" + n, { tags: ["alpha"], modificationTime: 10 + n }));
  for (let n = 0; n < 4096; n++) rows.push(item("b" + n, { tags: ["beta"], modificationTime: 10 + n }));
  for (let n = 0; n < 2048; n++) rows.push(item("c" + n, { tags: ["gamma"], modificationTime: 10 + n }));
  return rows;
}

test("with the memory cache full, reads and projections use the bodies they loaded", async (t) => {
  const native = nativeCatalog(t);
  await syncAll(new OfflineLibrary(server, memory()), bigLibrary());
  const cold = new OfflineLibrary(server, memory());
  assert.equal(await cold.indexed, true);
  const counts = [];
  for (const tag of ["alpha", "beta", "gamma", "alpha"]) counts.push((await cold.searchAsync({ tags: [tag] })).length);
  assert.deepEqual(counts, [4096, 4096, 2048, 4096], "no page loses ids the cache evicted while loading it");
  // The oldest cached ids and uncached ones are reprojected with a queued edit.
  const oldest = [...cold["bodies"].keys()].slice(0, 64);
  cold.enqueueEdits([...oldest, ...Array.from({ length: 64 }, (_, n) => "c" + n)].map((id) => ({ id, update: { star: 3 } })));
  assert.equal(await cold.indexed, true);
  const db = native.db(server);
  assert.equal(db.prepare("SELECT count(*) n FROM media").get().n, 10240, "no derived row is deleted for a stored item");
  assert.equal(db.prepare("SELECT count(*) n FROM media WHERE rating=3").get().n, 128);
});

test("a synced delete or trash of a row that is not in memory leaves the window", async (t) => {
  nativeCatalog(t);
  await syncAll(new OfflineLibrary(server, memory()), Array.from({ length: 300 }, (_, n) => item("i" + n, { modificationTime: 10 + n })));
  const cold = new OfflineLibrary(server, memory());
  assert.equal(await cold.indexed, true);
  const window = [item("i0"), item("i1"), item("i2")];
  const result = await cold.sync({ syncDelta: async () => ({ items: [item("i1", { trashed: true, modificationTime: 999 })], deletedIds: ["i0"],
    serverEpoch: 1, hasMore: false, nextSince: 900, nextAfterId: 1 }) });
  assert.equal(cold.knows("i0"), true, "a deletion is known without its body");
  // The store loads the changed window rows before it reconciles (reconcilePendingWindow).
  await cold.ensure(window.filter((i) => result.changedIds.has(i.id)).map((i) => i.id));
  assert.deepEqual(cold.reconcileWindow(window, result.changedIds, new Set()).map((i) => i.id), ["i2"]);
});

test("replay keeps a queue entry until its new body is stored, and applies body-less replies to unloaded rows", async (t) => {
  const native = nativeCatalog(t);
  const kv = memory();
  const seed = new OfflineLibrary(server, kv);
  seed.upsert([item("a"), item("b", { modificationTime: 1 })]);
  assert.equal(await seed.indexed, true);
  const lib = new OfflineLibrary(server, kv);
  assert.equal(await lib.indexed, true);
  lib.enqueueEdit("a", { name: "edited" });
  assert.equal(await lib.indexed, true);
  native.fail = (batch) => { if (batch.some(([sql]) => sql.startsWith("INSERT INTO item"))) throw Error("disk full"); };
  await assert.rejects(lib.flush({ updateItem: async (id, u) => item(id, { name: u.name, modificationTime: 2 }) }), /Could not save/);
  native.fail = undefined;
  assert.equal(lib.queue.length, 1, "the entry stays until the body is stored");

  const cold = new OfflineLibrary(server, kv);
  assert.equal(await cold.indexed, true);
  cold["bodies"].delete("b"); // as if evicted from the memory cache
  cold.enqueueEdit("b", { name: "renamed" });
  assert.equal(cold.getItem("b"), null, "b's body is not in memory");
  await cold.flush({ updateItem: async (id, u) => (id === "a" ? item("a", { name: u.name, modificationTime: 2 }) : null) });
  assert.equal(cold.queue.length, 0);
  const reopened = new OfflineLibrary(server, memory());
  assert.equal(await reopened.indexed, true);
  const stored = await reopened.ensure(["a", "b"]);
  assert.deepEqual([stored.get("a").name, stored.get("b").name], ["edited", "renamed"]);
});

test("an older install's id-only front gets bodies, and an unreadable MMKV body or page drops the checkpoint", async (t) => {
  nativeCatalog(t);
  for (const broken of ["body", "page"]) {
    const url = server + "/" + broken;
    const kv = memory();
    const key = (k) => "suzaku/1/" + encodeURIComponent(url) + "/" + k;
    // Two directory pages; the second page's id list is gone in the "page" case.
    kv.set(key("directory"), JSON.stringify({ count: 257 }));
    kv.set(key("ids/0"), JSON.stringify(["a", "b"]));
    if (broken === "body") kv.set(key("ids/1"), JSON.stringify(["c"]));
    kv.set(key("item/a"), JSON.stringify(item("a")));
    kv.set(key("item/b"), JSON.stringify(broken === "body" ? { id: "b", name: 7 } : item("b")));
    kv.set(key("item/c"), JSON.stringify(item("c")));
    kv.set(key("checkpoint"), JSON.stringify({ serverEpoch: 1, since: 5, afterId: 1, lastSyncedAt: 9 }));
    kv.set(key("front"), JSON.stringify(["a"]));
    const lib = new OfflineLibrary(url, kv);
    assert.equal(await lib.indexed, true);
    assert.equal(lib.lastSyncedAt, 0, broken + ": a full sync follows");
    assert.deepEqual(JSON.parse(kv.getString(key("front"))).map((i) => i.name), ["a"], broken + ": the front holds bodies");
  }
});

test("sync projects cooperatively, overlaps one read and mirrors the committed cursor once", async t => {
  const native = nativeCatalog(t);
  const kv = memory();
  const lib = new OfflineLibrary(server, kv);
  lib.setFrontPage([item("front", { annotation: "z".repeat(105_000) })]);
  assert.ok(await lib.indexed);
  let frontReads = 0, mirrors = 0;
  kv.getString = key => {
    if (key.includes("/front:") || key.endsWith("/front")) frontReads++;
    return kv.map.get(key);
  };
  kv.set = (key, value) => {
    if (key.endsWith("/syncInfo")) mirrors++;
    kv.map.set(key, value);
  };
  const trace = [];
  let yielded = false;
  const inspected = [];
  native.fail = batch => {
    for (const [sql] of batch) {
      inspected.push(sql);
      if (sql.startsWith("SELECT json_array")) {
        yielded = false;
        setTimeout(() => { yielded = true; }, 0);
      }
      if (sql.startsWith("INSERT INTO item")) trace.push(yielded ? "commit" : "blocked");
    }
  };
  let page = 0;
  await lib.sync({ syncDelta: async (since, limit, after, options) => {
    assert.deepEqual(options, { fullSync: true });
    assert.deepEqual([since, after], page ? [page * 20, page] : [undefined, undefined]);
    trace.push("read");
    page++;
    return { items: Array.from({ length: limit }, (_, i) => item(page + "/" + i)), deletedIds: [],
      serverEpoch: 7, nextSince: page * 20, nextAfterId: page, hasMore: page < 3 };
  } });
  assert.deepEqual(trace, ["read", "read", "commit", "read", "commit", "commit"]);
  assert.equal(lib.count, 1501);
  assert.equal(lib.snapshot().items[0].id, "front");
  assert.deepEqual([frontReads, mirrors], [0, 1]);
  assert.ok(!inspected.some(sql => /count\(\*\) FROM item|DELETE FROM item|json_extract/.test(sql)));
});

test("a rejected page wins over a rejected prefetch and retry starts at the committed cursor", async t => {
  const native = nativeCatalog(t);
  const kv = memory();
  const lib = new OfflineLibrary(server, kv);
  await syncAll(lib, [item("saved")]);
  const last = lib.lastSyncedAt;
  let calls = 0;
  native.fail = batch => { if (writes(batch)) throw Error("no space"); };
  await assert.rejects(lib.sync({ syncDelta: async (since, _limit, after, opts) => {
    assert.equal(opts.checkTombstones, true);
    if (++calls === 2) throw Error("abandoned read");
    assert.deepEqual([since, after], [101, 1]);
    return { items: [item("lost")], deletedIds: [], nextSince: 202, nextAfterId: 2, hasMore: true, serverEpoch: 1 };
  } }), /Could not save/);
  assert.deepEqual([calls, lib.count, lib.lastSyncedAt], [2, 1, last]);
  native.fail = undefined;
  const cold = new OfflineLibrary(server, kv);
  assert.ok(await cold.indexed);
  await cold.sync({ syncDelta: async (since, _limit, after) => {
    assert.deepEqual([since, after], [101, 1]);
    return { items: [item("retry")], deletedIds: [], nextSince: 303, nextAfterId: 3, hasMore: false, serverEpoch: 1 };
  } });
  assert.deepEqual([...(await cold.ensure(["lost", "retry", "saved"])).keys()].sort(), ["retry", "saved"]);
});

test("a cancelled sync commits only the page already being projected", async t => {
  const native = nativeCatalog(t);
  const lib = new OfflineLibrary(server, memory());
  let active = true, n = 0;
  await lib.sync({ syncDelta: async () => {
    n++;
    if (n === 2) active = false;
    return { items: [item("p" + n)], deletedIds: [], nextSince: n, nextAfterId: 0, hasMore: n === 1, serverEpoch: 1 };
  } }, () => active);
  assert.equal(n, 2);
  assert.deepEqual(native.db(server).prepare("SELECT id FROM item").all().map(r => r.id), ["p1"]);
  const cold = new OfflineLibrary(server, memory());
  await cold.sync({ syncDelta: async since => {
    assert.equal(since, 1);
    return { items: [item("p2")], deletedIds: [], nextSince: 2, nextAfterId: 0, hasMore: false, serverEpoch: 1 };
  } });
  assert.equal(cold.count, 2);
});

test("repeat IDs, stale updates, tombstones and a prior instance's write preserve count parity", async t => {
  const native = nativeCatalog(t);
  const kv = memory();
  const old = new OfflineLibrary(server, kv);
  assert.ok(await old.indexed);
  const current = new OfflineLibrary(server, kv);
  assert.ok(await current.indexed);
  old.upsert([item("first", { modificationTime: 15 }), item("removed")]);
  assert.ok(await old.indexed);
  await syncAll(current, [item("second")]);
  assert.equal(current.count, 3);
  await syncAll(current, [item("second"), item("second"), item("first", { name: "stale" }), item("gone")],
    ["removed", "removed", "gone", "never-seen"]);
  assert.equal(current.count, 2);
  assert.equal(native.db(server).prepare("SELECT count(*) AS n FROM item").get().n, 2);
  const reopened = new OfflineLibrary(server, kv);
  assert.ok(await reopened.indexed);
  assert.equal(reopened.count, 2);
  assert.equal((await reopened.ensure(["first"])).get("first").name, "first");
});

test("a prefetched 410 starts a fresh scan and clears the abandoned continuation", async t => {
  nativeCatalog(t);
  const lib = new OfflineLibrary(server, memory());
  await syncAll(lib, [item("ghost")]);
  const calls = [];
  const result = await lib.sync({ syncDelta: async (since, _limit, after, opts) => {
    calls.push([since, after, !!opts?.checkTombstones]);
    if (calls.length === 2) throw new SuzakuApiError("expired", 410);
    assert.ok(calls.length <= 4);
    const n = calls.length;
    return { items: [item("p" + n)], deletedIds: [], nextSince: n * 200, nextAfterId: n, hasMore: n < 4, serverEpoch: 1 };
  } });
  assert.deepEqual(calls, [[101, 1, true], [200, 1, true], [undefined, undefined, false], [600, 3, false]]);
  assert.ok(result.fullReconcile);
  assert.deepEqual([...(await lib.ensure(["ghost", "p1", "p3", "p4"])).keys()].sort(), ["p3", "p4"]);
  assert.equal(lib.count, 2);
});
