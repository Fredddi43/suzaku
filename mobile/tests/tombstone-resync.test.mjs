// phoenixd prunes old tombstones. An incremental sync asks for 410 Gone when its cursor is older
// than the pruned range; the library then syncs everything again and deletes what did not come back.
import assert from "node:assert/strict";
import test from "node:test";
import { OfflineLibrary, reconcileSyncWindow } from "../src/ui/offline.ts";
import { SuzakuApiError, normalizeItem, syncDeltaUrl } from "../src/ui/protocol.ts";
import { nativeCatalog } from "./native-catalog.mjs";

function memory() {
  const map = new Map();
  return { map, getString: (k) => map.get(k), set: (k, v) => map.set(k, v), remove: (k) => map.delete(k) };
}
const server = "https://resync.test";
const item = (id, time) => normalizeItem({ id, name: id, modificationTime: time });

/** A server holding `rows` (sorted by time) that pages one item at a time and answers 410 to a
 * tombstone check. `calls` records each request; `failAt` throws on that call. */
function prunedServer(rows, { failAt } = {}) {
  const calls = [];
  return {
    calls,
    syncDelta: async (since, _limit, afterId, options) => {
      calls.push({ since, afterId, check: !!options?.checkTombstones });
      if (calls.length === failAt) throw new Error("network down");
      if (options?.checkTombstones) throw new SuzakuApiError("deletions are no longer recorded", 410);
      const rest = since === undefined ? rows : rows.filter((r) => r.modifiedAt > since);
      const page = rest.slice(0, 1);
      return { items: page, deletedIds: [], serverEpoch: 1, hasMore: rest.length > 1,
        nextSince: page[0]?.modifiedAt ?? 9000, nextAfterId: 0 };
    },
  };
}
async function seed(lib, rows) {
  await lib.sync({ syncDelta: async () => ({ items: rows, deletedIds: [], serverEpoch: 1, hasMore: false, nextSince: 50, nextAfterId: 0 }) });
}

test("the tombstone check goes only on the query string of an incremental sync", () => {
  assert.doesNotMatch(syncDeltaUrl("https://h", 5, 500, 2), /checkTombstones/);
  assert.match(syncDeltaUrl("https://h", 5, 500, 2, true), /[?&]checkTombstones=1(&|$)/);
});

test("410 Gone resyncs from the start, deletes the items that did not come back and keeps queued edits", async (t) => {
  const native = nativeCatalog(t);
  const lib = new OfflineLibrary(server, memory());
  assert.equal(await lib.indexed, true);
  await seed(lib, [item("a", 10), item("ghost", 20), item("c", 30)]);
  assert.equal(lib.count, 3);
  lib.enqueueEdit("ghost", { star: 4 });
  lib.enqueueEdit("a", { star: 2 });

  const remote = prunedServer([item("a", 10), item("c", 30), item("d", 40)]);
  const result = await lib.sync(remote);
  assert.deepEqual(remote.calls[0], { since: 50, afterId: 0, check: true }, "an incremental sync asks for the check");
  assert.deepEqual(remote.calls[1], { since: undefined, afterId: undefined, check: false }, "the resync starts from the top");
  assert.ok(remote.calls.slice(1).every((c) => !c.check), "a resync never asks for the check");
  assert.equal(result.fullReconcile, true, "the window reloads whole");
  assert.equal(lib.count, 3);
  assert.deepEqual([...(await lib.ensure(["a", "ghost", "c", "d"])).keys()].sort(), ["a", "c", "d"]);
  assert.equal(lib.getItem("ghost"), null);
  assert.deepEqual(lib.queue.filter((e) => e.type === "edit").map((e) => e.id), ["ghost", "a"], "queued edits stay");
  const db = native.db(server);
  assert.equal(db.prepare("SELECT rating FROM media WHERE id='a'").get().rating, 2, "the catalog keeps the queued edit");
  assert.equal(db.prepare("SELECT count(*) AS n FROM resync_seen").get().n, 0);
  assert.equal(db.prepare("SELECT count(*) AS n FROM media WHERE id='ghost'").get().n, 0, "derived rows go too");

  // The finished resync is an ordinary checkpoint again.
  const next = prunedServer([]);
  next.syncDelta = async (since, _limit, afterId, options) => {
    next.calls.push({ since, afterId, check: !!options?.checkTombstones });
    return { items: [], deletedIds: [], serverEpoch: 1, hasMore: false, nextSince: 9000, nextAfterId: 0 };
  };
  await lib.sync(next);
  assert.deepEqual(next.calls, [{ since: 40, afterId: 0, check: true }], "the next sync is incremental again");
});

test("a resync interrupted by a restart resumes from its cursor and still deletes what did not come back", async (t) => {
  const native = nativeCatalog(t);
  const first = new OfflineLibrary(server, memory());
  assert.equal(await first.indexed, true);
  await seed(first, [item("a", 10), item("ghost", 20), item("c", 30)]);

  // 410, page "a", then the network drops before page "c".
  const rows = [item("a", 10), item("c", 30)];
  await assert.rejects(first.sync(prunedServer(rows, { failAt: 3 })), /network down/);
  assert.deepEqual(native.db(server).prepare("SELECT id FROM resync_seen").all().map((r) => r.id), ["a"]);

  const cold = new OfflineLibrary(server, memory());
  assert.equal(await cold.indexed, true);
  assert.equal(cold.count, 3, "nothing is deleted before the resync ends");
  cold.ackPendingWindowChanges(cold.peekPendingWindowChanges().revision);
  const remote = prunedServer(rows);
  const result = await cold.sync(remote);
  assert.deepEqual(remote.calls[0], { since: 10, afterId: 0, check: false }, "resumes after page a without the check");
  assert.equal(result.fullReconcile, true);
  assert.equal(cold.count, 2);

  // The open window drops the ghost, as the store reconciles it after a sync.
  const window = [item("a", 10), item("ghost", 20), item("c", 30)];
  const pending = cold.peekPendingWindowChanges();
  assert.equal(pending.fullReconcile, true);
  await cold.ensure(window.map((i) => i.id));
  const reconciled = reconcileSyncWindow(window, new Set(window.map((i) => i.id)), cold.peekPendingWindowChanges(),
    () => cold.snapshot().items, (id) => cold.projectedItem(id), (id) => cold.knows(id));
  assert.deepEqual(reconciled.window.map((i) => i.id), ["a", "c"]);
});

test("an item fetched while a resync runs is not deleted with the ghosts", async (t) => {
  nativeCatalog(t);
  const lib = new OfflineLibrary(server, memory());
  assert.equal(await lib.indexed, true);
  await seed(lib, [item("a", 10), item("ghost", 20)]);
  const rows = [item("a", 10), item("c", 30)];
  await assert.rejects(lib.sync(prunedServer(rows, { failAt: 3 })), /network down/);
  // A folder listing loads "late", which the resync has already passed.
  lib.upsert([item("late", 5)]);
  await lib.sync(prunedServer(rows));
  assert.deepEqual([...(await lib.ensure(["a", "ghost", "late", "c"])).keys()].sort(), ["a", "c", "late"]);
});

test("a first sync and a resumed first sync never ask for the check", async (t) => {
  nativeCatalog(t);
  const lib = new OfflineLibrary(server, memory());
  assert.equal(await lib.indexed, true);
  const rows = [item("a", 10), item("b", 20), item("c", 30)];
  await assert.rejects(lib.sync(prunedServer(rows, { failAt: 2 })), /network down/);
  assert.equal(lib.initialSyncComplete, false);
  const remote = prunedServer(rows);
  await lib.sync(remote);
  assert.deepEqual(remote.calls[0], { since: 10, afterId: 0, check: false });
  assert.equal(lib.count, 3);
  assert.equal(lib.initialSyncComplete, true);
});

test("without SQLite the resync deletes from memory", async () => {
  const lib = new OfflineLibrary(server, memory());
  await seed(lib, [item("a", 10), item("ghost", 20)]);
  const result = await lib.sync(prunedServer([item("a", 10), item("b", 30)]));
  assert.equal(result.fullReconcile, true);
  assert.equal(lib.count, 2);
  assert.equal(lib.getItem("ghost"), null);
  assert.ok(lib.getItem("b"));
});
