// Folder pins download four files at a time, reserve the storage limit before each download,
// write membership to MMKV before a download for an item not yet recorded, and write the byte
// estimate with it or at most every two seconds instead of per file.
import assert from "node:assert/strict";
import test from "node:test";
import { OfflineLibrary, pinHooks } from "../src/ui/offline.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { mediaPath, normalizeItem, touchThumbnail } from "../src/ui/api.ts";

const server = "https://pins.test";
const item = (id, size = 10) => normalizeItem({ id, name: id, size, modificationTime: 1 });
function memory() {
  const map = new Map(), sets = [];
  return { map, sets, getString: (k) => map.get(k), set: (k, v) => { sets.push(k); map.set(k, v); }, remove: (k) => map.delete(k) };
}
const pinKeyOf = (folder) => (k) => k.endsWith("/pin/" + folder);
const listing = (rows) => ({ baseUrl: server, token: "t", items: async (q) => rows.slice(q.offset, q.offset + q.limit) });
/** Downloads that wait for `release()`, recording how many run at once. */
function slowCache() {
  const files = new Set(), waiting = [];
  const state = { files, active: 0, peak: 0, started: [], waiting };
  state.release = () => { for (const go of waiting.splice(0)) go(); };
  state.hasCacheFile = async (p) => files.has(p);
  state.deleteCacheFile = async (p) => files.delete(p);
  state.downloadToCache = async (_url, _token, p) => {
    state.started.push(p);
    state.active++;
    state.peak = Math.max(state.peak, state.active);
    await new Promise((go) => waiting.push(go));
    state.active--;
    files.add(p);
    return 10;
  };
  return state;
}
async function drain(pin, cache) {
  let finished = false;
  pin.then(() => { finished = true; }, () => { finished = true; });
  while (!finished) {
    await new Promise((r) => setTimeout(r, 1));
    cache.release();
  }
  return pin;
}

test("a pin downloads four files at a time and finishes the whole folder", async () => {
  const rows = Array.from({ length: 300 }, (_, n) => item("i" + n));
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = slowCache();
  const progress = [];
  await drain(lib.pinFolderOffline("f", listing(rows), (p) => progress.push(p), cache), cache);
  assert.equal(cache.peak, 4);
  assert.equal(cache.files.size, 600);
  assert.deepEqual(lib.pinnedFolderIds, ["f"]);
  assert.deepEqual(lib.pendingPins, []);
  assert.deepEqual(progress.at(-1), { folderId: "f", done: 300, total: 300, bytes: 6000 });
  assert.equal(lib.pinnedBytes("f"), 3000);
});

test("membership is written before any of its files download; the byte estimate is not written per file", async () => {
  const rows = Array.from({ length: 600 }, (_, n) => item("i" + n));
  const kv = memory(), lib = new OfflineLibrary(server, kv);
  const isPin = pinKeyOf("f");
  const files = new Set();
  const cache = {
    hasCacheFile: async (p) => files.has(p), deleteCacheFile: async (p) => files.delete(p),
    downloadToCache: async (_url, _token, p) => {
      const key = [...kv.map.keys()].find(isPin);
      const owned = JSON.parse(kv.map.get(key) ?? "[]");
      const id = rows.find((r) => p === mediaPath(server, r.id, "original") || p === mediaPath(server, r.id, "thumbnail")).id;
      assert.ok(owned.includes(id), "ownership of " + id + " is written before its download");
      files.add(p);
      return 1;
    },
  };
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  const membershipWrites = kv.sets.filter(isPin).length;
  assert.ok(membershipWrites <= 6, "at most one write per listed page plus the final one: " + membershipWrites);
  const byteWrites = kv.sets.filter((k) => k.includes("pinBytes/")).length;
  assert.ok(byteWrites <= membershipWrites + 1, "the byte estimate goes with the checkpoints, not per file: " + byteWrites);
  assert.equal(lib.pinnedBytes("f"), 6000);

  // Resuming over cached files writes membership only at the end.
  kv.sets.length = 0;
  lib.requeuePins();
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  assert.equal(kv.sets.filter(isPin).length, 1);
});

test("the lister stays at most 240 items ahead of the downloads", async () => {
  const rows = Array.from({ length: 1200 }, (_, n) => item("i" + n));
  const lib = new OfflineLibrary(server, memory()), cache = slowCache();
  let listed = 0, maxAhead = 0;
  const client = { baseUrl: server, token: "t", items: async (q) => {
    const page = rows.slice(q.offset, q.offset + q.limit);
    listed += page.length;
    return page;
  } };
  const pin = lib.pinFolderOffline("f", client, undefined, cache);
  let finished = false;
  pin.then(() => { finished = true; });
  while (!finished) {
    await new Promise((r) => setTimeout(r, 1));
    // Items listed minus items whose downloads have started (two files each, four in flight).
    maxAhead = Math.max(maxAhead, listed - Math.ceil(cache.started.length / 2));
    cache.release();
  }
  assert.ok(maxAhead <= 240 + 4, "look-ahead " + maxAhead);
  assert.equal(cache.files.size, 2400);
});

test("a pin that stops before finishing anything keeps the stored byte estimate", async () => {
  const rows = [item("a", 40), item("b", 60)];
  const kv = memory(), lib = new OfflineLibrary(server, kv);
  const files = new Set();
  const cache = { hasCacheFile: async (p) => files.has(p), deleteCacheFile: async (p) => files.delete(p),
    downloadToCache: async (_u, _t, p) => { files.add(p); return 1; } };
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  assert.equal(lib.pinnedBytes("f"), 100);
  files.clear();
  lib.requeuePins();
  const down = { ...listing(rows), items: async () => { throw new Error("offline"); } };
  await assert.rejects(lib.pinFolderOffline("f", down, undefined, cache), /offline/);
  assert.equal(lib.pinnedBytes("f"), 100);
  let live = true;
  await lib.pinFolderOffline("f", listing(rows), undefined, cache, () => { const was = live; live = false; return was; });
  assert.equal(lib.pinnedBytes("f"), 100, "a session that ends before any item finishes");
});

test("a listing failure while downloads run stops the pool and reports it; every cached file is owned", async () => {
  const rows = Array.from({ length: 400 }, (_, n) => item("i" + n));
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = slowCache();
  const client = { baseUrl: server, token: "t", items: async (q) => {
    if (q.offset >= 240) throw new Error("listing failed");
    return rows.slice(q.offset, q.offset + q.limit);
  } };
  await assert.rejects(drain(lib.pinFolderOffline("f", client, undefined, cache), cache), /listing failed/);
  assert.ok(cache.files.size < 800);
  const owned = JSON.parse(kv.map.get([...kv.map.keys()].find(pinKeyOf("f"))));
  for (const p of cache.files) assert.ok(owned.includes(p.split("/item-").at(-1)), "owned: " + p);
  assert.deepEqual(lib.pendingPins, ["f"]);
});

test("parallel downloads reserve the storage limit before they start", async (t) => {
  setNativeModuleForTests({ getCacheSizeBytes: async () => 0, waitingForWifi: () => false });
  t.after(() => setNativeModuleForTests(undefined));
  const kv = memory();
  kv.map.set("cache/limitGiB", String(35 / 1024 ** 3));
  const lib = new OfflineLibrary(server, kv), cache = slowCache();
  const rows = [item("a"), item("b"), item("c"), item("d")];
  await assert.rejects(drain(lib.pinFolderOffline("f", listing(rows), undefined, cache), cache), /storage limit/);
  const originals = cache.started.filter((p) => p.includes("original"));
  assert.ok(originals.length <= 3, "a fourth 10-byte original never starts under a 35-byte limit: " + originals.length);
  assert.deepEqual(lib.pinnedFolderIds, []);
  assert.deepEqual(lib.pendingPins, ["f"], "a failed pin stays resumable");
});

test("one failed download stops the others after their current file and reports the error", async () => {
  const rows = Array.from({ length: 40 }, (_, n) => item("i" + n));
  const kv = memory(), lib = new OfflineLibrary(server, kv);
  let calls = 0;
  const files = new Set();
  const cache = {
    hasCacheFile: async (p) => files.has(p), deleteCacheFile: async (p) => files.delete(p),
    downloadToCache: async (_u, _t, p) => {
      calls++;
      await new Promise((r) => setTimeout(r, 1));
      if (p.endsWith("/original/item-i2")) return -1;
      files.add(p);
      return 1;
    },
  };
  await assert.rejects(lib.pinFolderOffline("f", listing(rows), undefined, cache), /Could not cache original for i2/);
  assert.ok(calls < 20, "the pool stopped early: " + calls);
  const owned = JSON.parse(kv.map.get([...kv.map.keys()].find(pinKeyOf("f"))));
  for (const p of files) assert.ok(owned.includes(p.split("/item-").at(-1)), "every cached file is owned: " + p);
});

test("waiting for Wi-Fi pauses the pin without an error and keeps it pending", async (t) => {
  let wifi = false;
  setNativeModuleForTests({ waitingForWifi: () => wifi, getCacheSizeBytes: async () => 0 });
  t.after(() => setNativeModuleForTests(undefined));
  const rows = Array.from({ length: 20 }, (_, n) => item("i" + n));
  const kv = memory(), lib = new OfflineLibrary(server, kv);
  const files = new Set();
  const cache = {
    hasCacheFile: async (p) => files.has(p), deleteCacheFile: async (p) => files.delete(p),
    downloadToCache: async (_u, _t, p) => { files.add(p); if (files.size === 6) wifi = true; return 1; },
  };
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  assert.ok(files.size < 40);
  assert.deepEqual(lib.pinnedFolderIds, []);
  assert.deepEqual(lib.pendingPins, ["f"]);
});

function immediateCache() {
  const files = new Set();
  return {
    files,
    hasCacheFile: async path => files.has(path),
    deleteCacheFile: async path => files.delete(path),
    downloadToCache: async (_url, _token, path) => { files.add(path); return 10; },
  };
}

test("unpin drains four removals before dropping membership or starting a queued pin", async () => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const rows = Array.from({ length: 12 }, (_, i) => item("i" + i));
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  const gate = Promise.withResolvers();
  let active = 0, peak = 0, listed = false;
  cache.deleteCacheFile = async path => {
    peak = Math.max(peak, ++active);
    await gate.promise;
    active--;
    return cache.files.delete(path);
  };
  const unpin = lib.unpinFolderOffline("f", cache);
  const next = lib.pinFolderOffline("g", { ...listing([]), items: async () => {
    listed = true;
    assert.equal(active, 0);
    assert.equal(cache.files.size, 0);
    return [rows[0]];
  } }, undefined, cache);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(active, 4);
  assert.deepEqual(lib.pinnedFolderIds, ["f"]);
  assert.equal(listed, false);
  gate.resolve();
  await Promise.all([unpin, next]);
  assert.equal(peak, 4);
  assert.deepEqual(lib.pinnedFolderIds, ["g"]);
  assert.equal(cache.files.size, 2);
});

test("failed unpin stops new work, drains in-flight deletes and can retry after restart", async () => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const rows = Array.from({ length: 8 }, (_, i) => item("i" + i));
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  const gate = Promise.withResolvers(), started = [];
  const unpin = lib.unpinFolderOffline("f", { ...cache, deleteCacheFile: async path => {
    started.push(path);
    if (path === mediaPath(server, "i0", "original")) return false;
    await gate.promise;
    return cache.files.delete(path);
  } });
  let settled = false;
  const rejected = assert.rejects(unpin, /Could not remove cached original/).then(() => { settled = true; });
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(settled, false);
  assert.equal(started.length, 4);
  gate.resolve();
  await rejected;
  assert.equal(started.length, 4);
  assert.equal(cache.files.size, 13);
  const restarted = new OfflineLibrary(server, kv);
  assert.deepEqual(restarted.pinnedFolderIds, ["f"]);
  assert.equal(restarted.pinnedBytes("f"), 80);
  await restarted.unpinFolderOffline("f", cache);
  assert.equal(cache.files.size, 0);
  assert.equal(restarted.pinnedBytes("f"), 0);
  assert.deepEqual(restarted.pinnedFolderIds, []);
});

test("release skips other pins and unfinished jobs, runs hooks first and keeps recent thumbnails", async t => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const rows = ["shared", "pending", "recent", "visible", "other"].map(id => item(id));
  await lib.pinFolderOffline("f", listing(rows), undefined, cache);
  await lib.pinFolderOffline("g", listing([rows[0]]), undefined, cache);
  await assert.rejects(lib.pinFolderOffline("h", listing([rows[1], item("missing")]), undefined,
    { ...cache, downloadToCache: async () => -1 }), /Could not cache/);
  const recent = mediaPath(server, "recent", "thumbnail");
  const visible = mediaPath(server, "visible", "thumbnail");
  await touchThumbnail(recent, kv, cache);
  const released = [];
  const previous = pinHooks.released;
  t.after(() => { pinHooks.released = previous; });
  pinHooks.released = async id => {
    if (cache.files.has(mediaPath(server, id, "original"))) released.push(id);
    throw new Error("optional sidecar unavailable");
  };
  await new OfflineLibrary(server, kv).unpinFolderOffline("f", { ...cache, hasCacheFile: async path => {
    if (path === visible) await touchThumbnail(path, kv, cache);
    return cache.files.has(path);
  } });
  assert.deepEqual(released.sort(), ["other", "recent", "visible"]);
  assert.deepEqual(lib.pendingPins, ["h"]);
  assert.deepEqual(cache.files, new Set([recent, visible, ...["shared", "pending"].flatMap(id =>
    [mediaPath(server, id, "original"), mediaPath(server, id, "thumbnail")])]));
});

test("interrupted stale cleanup keeps membership for retry even after an original was removed", async () => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const keep = item("keep"), stale = item("stale");
  await lib.pinFolderOffline("f", listing([keep, stale]), undefined, cache);
  const key = [...kv.map.keys()].find(pinKeyOf("f"));
  const oldMembers = kv.map.get(key);
  const remaining = listing([keep]);
  let current = true;
  await lib.pinFolderOffline("f", remaining, undefined, { ...cache, deleteCacheFile: async path => {
    current = false;
    return cache.files.delete(path);
  } }, () => current);
  assert.equal(cache.files.size, 3);
  assert.equal(kv.map.get(key), oldMembers);
  assert.deepEqual(lib.pendingPins, ["f"]);
  await assert.rejects(lib.pinFolderOffline("f", remaining, undefined, {
    ...cache, deleteCacheFile: async () => false,
  }), /Could not remove cached thumbnail/);
  assert.equal(kv.map.get(key), oldMembers);
  const restarted = new OfflineLibrary(server, kv);
  assert.deepEqual(restarted.pendingPins, ["f"]);
  await restarted.pinFolderOffline("f", remaining, undefined, cache);
  assert.deepEqual(restarted.pendingPins, []);
  assert.deepEqual(JSON.parse(kv.map.get(key)), ["keep"]);
  assert.deepEqual(cache.files, new Set([mediaPath(server, "keep", "original"), mediaPath(server, "keep", "thumbnail")]));
});

test("cancelled stale cleanup protects newly shared cached files across restart and unpin", async () => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const shared = listing([item("shared")]);
  await lib.pinFolderOffline("a", listing([item("old")]), undefined, cache);
  await lib.pinFolderOffline("b", shared, undefined, cache);
  const key = [...kv.map.keys()].find(pinKeyOf("a"));
  let current = true, ownedAtDelete;
  await lib.pinFolderOffline("a", shared, undefined, {
    ...cache,
    downloadToCache: async () => assert.fail("shared files are already cached"),
    deleteCacheFile: async path => {
      assert.equal(path, mediaPath(server, "old", "original"));
      ownedAtDelete = JSON.parse(kv.map.get(key));
      current = false;
      return cache.files.delete(path);
    },
  }, () => current);

  const restarted = new OfflineLibrary(server, kv);
  assert.deepEqual(restarted.pendingPins, ["a"]);
  await restarted.unpinFolderOffline("b", cache);
  const sharedFiles = new Set([mediaPath(server, "shared", "original"), mediaPath(server, "shared", "thumbnail")]);
  assert.deepEqual(cache.files, new Set([...sharedFiles, mediaPath(server, "old", "thumbnail")]));
  assert.deepEqual(ownedAtDelete, ["old", "shared"]);

  await restarted.pinFolderOffline("a", shared, undefined, cache);
  assert.deepEqual(restarted.pendingPins, []);
  assert.deepEqual(JSON.parse(kv.map.get(key)), ["shared"]);
  assert.deepEqual(cache.files, sharedFiles);
});

test("unpinFolderOffline cancels an active download instead of waiting for the full folder", async () => {
  const kv = memory(), lib = new OfflineLibrary(server, kv), cache = immediateCache();
  const items = Array.from({ length: 10 }, (_, i) => item(`i${i}`));
  let started = 0;
  let releaseFirst;
  const firstStarted = new Promise((r) => { releaseFirst = r; });
  let unblockDownload;
  const gate = new Promise((r) => { unblockDownload = r; });

  const slowCache = {
    ...cache,
    downloadToCache: async (_url, _token, path) => {
      started++;
      if (started === 1) releaseFirst();
      await gate;
      cache.files.add(path);
      return 10;
    },
  };

  const pinJob = lib.pinFolderOffline("f", listing(items), undefined, slowCache);
  await firstStarted;
  const unpinJob = lib.unpinFolderOffline("f", cache);
  unblockDownload();
  await Promise.all([pinJob, unpinJob]);

  // Should have halted after the in-flight workers instead of downloading all 10 * 2 files.
  assert.ok(started < 10, `expected pin to stop early after cancel, downloaded ${started} files`);
  assert.deepEqual(lib.pinnedFolderIds, []);
  assert.deepEqual(lib.pendingPins, []);
  assert.equal(cache.files.size, 0);
});
