import assert from "node:assert/strict";
import test from "node:test";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { NetworkError, normalizeBatchUpdate, PhoenixClient } from "../src/ui/api.ts";
import { normalizeItem, normalizeLibraryInfo } from "../src/ui/protocol.ts";

const row = (id, patch = {}) => normalizeItem({ id, name: id, ...patch });
const map = () => { const data = new Map(); return { data, set: (k, v) => data.set(k, v), getString: k => data.get(k), remove: k => data.delete(k) }; };

function batchClient(limit = 256, answer = (ids) => ids.map(id => ({ id, ok: true, updated: true, modifiedAt: 7 }))) {
  const calls = [];
  return {
    calls,
    batchUpdateLimit: () => limit,
    updateItem: async (id, update) => { calls.push({ single: id, update }); return null; },
    updateItems: async (ids, update) => { calls.push({ ids: [...ids], update }); return answer(ids, update); },
  };
}

test("contiguous uniform edits replay as one call and one checkpoint per chunk after a single probe", async () => {
  const lib = new OfflineLibrary("batch-uniform", map());
  lib.upsert(Array.from({ length: 600 }, (_, i) => row(String(i))));
  lib.enqueueEdits(Array.from({ length: 600 }, (_, i) => ({ id: String(i), update: { star: 4 } })));
  const client = batchClient();
  const replayed = [];
  await lib.flush(client, () => true, changed => replayed.push(changed.size));
  assert.deepEqual(client.calls.map(c => c.single ?? c.ids.length), ["0", 256, 256, 87]);
  assert.deepEqual(client.calls[1].ids.slice(0, 2), ["1", "2"]);
  assert.deepEqual(replayed, [257, 256, 87], "one checkpoint per chunk (the probe joins the first)");
  assert.deepEqual(lib.queue, []);
  assert.equal(lib.getItem("300").rating ?? lib.getItem("300").star, 4);
  assert.equal(lib.getItem("300").modifiedAt, 7, "the daemon's modification time is kept");
});

test("a batch stops at a different edit, a repeated id and an upload", async () => {
  const lib = new OfflineLibrary("batch-split", map());
  lib.enqueueEdits([
    { id: "a", update: { seen: true } },
    { id: "b", update: { seen: true } },
    { id: "c", update: { seen: true } },
    { id: "d", update: { star: 2 } },
    { id: "e", update: { star: 2 } },
    { id: "d", update: { star: 2 } },
  ]);
  const client = batchClient();
  await lib.flush(client);
  assert.deepEqual(client.calls.map(c => c.single ?? c.ids), ["a", ["b", "c"], ["d", "e"], "d"]);
  assert.deepEqual(lib.queue, []);
});

test("a per-item rejection parks only that edit; the others are acknowledged", async () => {
  const lib = new OfflineLibrary("batch-reject", map());
  lib.enqueueEdits(["p", "x", "y", "gone"].map(id => ({ id, update: { favourite: true } })));
  const client = batchClient(256, ids => ids.map(id => id === "gone"
    ? { id, ok: false, status: 404, error: "item gone not found" }
    : { id, ok: true, updated: true }));
  await lib.flush(client);
  assert.deepEqual(lib.queue.map(e => [e.id, e.error]), [["gone", "item gone not found"]]);
});

test("a network failure keeps the whole chunk queued", async () => {
  const lib = new OfflineLibrary("batch-network", map());
  lib.enqueueEdits(["p", "x", "y"].map(id => ({ id, update: { seen: true } })));
  const client = batchClient();
  client.updateItems = async () => { throw new NetworkError("offline"); };
  await assert.rejects(lib.flush(client), NetworkError);
  assert.deepEqual(lib.queue.map(e => [e.id, e.error]), [["x", undefined], ["y", undefined]]);
});

test("an older daemon gets single updates: no limit, or a batch route that answers null", async () => {
  for (const client of [batchClient(0), batchClient(256, () => null)]) {
    const lib = new OfflineLibrary("batch-legacy-" + client.batchUpdateLimit(), map());
    lib.enqueueEdits(["a", "b", "c"].map(id => ({ id, update: { seen: true } })));
    await lib.flush(client);
    assert.deepEqual(client.calls.filter(c => c.single).map(c => c.single), ["a", "b", "c"]);
    assert.ok(client.calls.filter(c => c.ids).length <= 1);
    assert.deepEqual(lib.queue, []);
  }
});

test("image edits never batch", async () => {
  const lib = new OfflineLibrary("batch-image", map());
  const imageEdit = { rotate: 90 };
  lib.enqueueEdits(["a", "b", "c"].map(id => ({ id, update: { imageEdit } })));
  const client = batchClient();
  await lib.flush(client);
  assert.deepEqual(client.calls.map(c => c.single), ["a", "b", "c"]);
});

test("the batch capability and reply are validated", async () => {
  assert.equal(normalizeLibraryInfo({ itemBatchUpdate: { version: 1, maxItems: 256 } }).itemBatchUpdateMax, 256);
  assert.equal(normalizeLibraryInfo({ itemBatchUpdate: { version: 1, maxItems: 5000 } }).itemBatchUpdateMax, 256);
  assert.equal(normalizeLibraryInfo({ itemBatchUpdate: { version: 2, maxItems: 256 } }).itemBatchUpdateMax, undefined);
  assert.equal(normalizeLibraryInfo({}).itemBatchUpdateMax, undefined);
  assert.deepEqual(normalizeBatchUpdate({ results: [{ id: "a", updated: false, modifiedAt: 3 }, { id: "b", status: 404, error: "gone" }] }, ["a", "b"]),
    [{ id: "a", ok: true, updated: false, modifiedAt: 3 }, { id: "b", ok: false, status: 404, error: "gone" }]);
  assert.throws(() => normalizeBatchUpdate({ results: [{ id: "b" }] }, ["a"]));
  assert.throws(() => normalizeBatchUpdate({ results: [] }, ["a"]));
  // A client that never saw the capability declines to batch.
  assert.equal(await new PhoenixClient("http://127.0.0.1:9", "t").updateItems(["a", "b"], { seen: true }), null);
});

test("mixed edits on a batch-capable daemon keep four single requests in flight", async () => {
  const lib = new OfflineLibrary("batch-mixed", map());
  lib.enqueueEdits(Array.from({ length: 9 }, (_, i) => ({ id: String(i), update: { star: i % 5 } })));
  let inFlight = 0, peak = 0;
  const client = batchClient();
  client.updateItem = async id => {
    client.calls.push({ single: id });
    peak = Math.max(peak, ++inFlight);
    await new Promise(resolve => setTimeout(resolve, 1));
    inFlight--;
    return null;
  };
  await lib.flush(client);
  assert.equal(client.calls.filter(c => c.ids).length, 0);
  assert.equal(peak, 4);
  assert.deepEqual(lib.queue, []);
});

test("a malformed batch reply retries the chunk one by one instead of parking it", async () => {
  const lib = new OfflineLibrary("batch-malformed", map());
  lib.enqueueEdits(["p", "x", "y"].map(id => ({ id, update: { seen: true } })));
  const client = batchClient();
  client.updateItems = async ids => { client.calls.push({ ids: [...ids] }); throw new Error("Invalid batch update reply"); };
  await lib.flush(client);
  assert.deepEqual(client.calls.map(c => c.single ?? c.ids), ["p", ["x", "y"], "x", "y"]);
  assert.deepEqual(lib.queue, []);
});

test("a sync row with the acknowledged modification time still replaces the local copy", async () => {
  const lib = new OfflineLibrary("batch-stamp", map());
  lib.upsert([row("a", { modifiedAt: 1 }), row("b", { modifiedAt: 1 })]);
  lib.enqueueEdits(["p", "a", "b"].map(id => ({ id, update: { seen: true } })));
  await lib.flush(batchClient(256, ids => ids.map(id => ({ id, ok: true, updated: true, modifiedAt: 50 }))));
  assert.equal(lib.getItem("a").modifiedAt, 50);
  assert.equal(lib.getItem("a").seen, true);
  lib.upsert([row("a", { modifiedAt: 50, seen: true, name: "renamed on desktop" })]);
  assert.equal(lib.getItem("a").name, "renamed on desktop");
});

test("a slow batch that falls back after a timed checkpoint keeps each id's edits in order", async () => {
  const lib = new OfflineLibrary("batch-slow-fallback", map());
  lib.enqueueEdits([
    { id: "p", update: { seen: true } },
    { id: "x", update: { star: 4 } },
    { id: "y", update: { star: 4 } },
    { id: "z", update: { star: 4 } },
    { id: "x", update: { star: 2 } },
  ]);
  const sent = [];
  const client = batchClient();
  client.updateItem = async (id, update) => { sent.push(id + ":" + (update.star ?? "seen")); return null; };
  client.updateItems = async ids => {
    sent.push("batch:" + ids.join(","));
    // The probe's 2 s timed checkpoint fires during the call and shifts the queue.
    await new Promise(resolve => setTimeout(resolve, 2300));
    throw new Error("Invalid batch update reply");
  };
  await lib.flush(client);
  assert.deepEqual(sent, ["p:seen", "batch:x,y,z", "x:4", "y:4", "z:4", "x:2"]);
  assert.deepEqual(lib.queue, []);
});

test("a parked edit inside a run is skipped and its id held, the rest still batch", async () => {
  const lib = new OfflineLibrary("batch-held", map());
  lib.enqueueEdits(["p", "a", "b", "c"].map(id => ({ id, update: { seen: true } })));
  await lib.flush({ updateItem: async id => { if (id === "b") throw new Error("rejected"); return null; } });
  assert.deepEqual(lib.queue.map(e => e.id), ["b"]);
  lib.enqueueEdits(["q", "a", "b", "c"].map(id => ({ id, update: { seen: false } })));
  const client = batchClient();
  await lib.flush(client);
  assert.deepEqual(client.calls.map(c => c.single ?? c.ids), ["q", ["a", "c"]]);
  assert.deepEqual(lib.queue.map(e => e.id), ["b", "b"], "the held id keeps its later edit queued behind the parked one");
});
