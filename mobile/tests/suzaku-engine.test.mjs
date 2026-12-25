import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { PhoenixClient, NetworkError, SuzakuApiError, UPLOAD_TIMEOUT_MS, decodeBase64, encodeBase64, mediaBytes, mediaPath, touchThumbnail, isRecentThumbnail, RECENT_THUMBNAIL_LIMIT } from "../src/ui/api.ts";
import { applyDemoChanges, demoAssistant, undoDemoChanges, DEMO_ITEMS, DEMO_FOLDERS } from "../src/ui/demo.ts";
import { browseItems, breadcrumbFor, childFoldersOf, colorFamilyFor, folderSubtreeIds, itemsInFolder } from "../src/ui/logic.ts";
import { tr } from "../src/i18n/core.ts";
import * as bridge from "../src/ui/nativeBridge.ts";
import { OfflineLibrary, MAX_RESULT_ITEMS, MAX_UPLOAD_ATTEMPTS, MAX_UPLOAD_ENCODED_CHARS, MAX_IMPORT_BYTES, UPLOAD_TIMED_OUT, loadFolderPage, folderPageFromItems } from "../src/ui/offline.ts";
import { normalizeItem, normalizeFolders, normalizeDelta, originalUrl, syncDeltaUrl, itemListUrl, parsePairingUri, isPairingUri } from "../src/ui/protocol.ts";
import { loadBearerToken, saveSettings, migrateToken } from "../src/ui/storage.ts";
import { retainNewest, editedFields } from "../src/ui/logic.ts";
import { nativeCatalog } from "./native-catalog.mjs";
import { CATALOGS } from "../src/i18n/core.ts";

function memory() {
  const map = new Map();
  return { map, getString: key => map.get(key), set: (key, value) => map.set(key, value), remove: key => map.delete(key) };
}
const item = (id, fields = {}) => normalizeItem({ id, name: id, ...fields });
const envelope = data => Response.json({ status: "success", data });
const server = "https://suzaku.test";
const lib = () => new OfflineLibrary(server, memory());
const reopen = kv => new OfflineLibrary(server, kv);
const delay = () => new Promise(resolve => setImmediate(resolve));

test("both pairing schemes preserve encoded URL and replace credentials", () => {
  for (const scheme of ["SUZAKU", "Phoenix"]) {
    const uri = scheme + "://PAIR/?url=https%3A%2F%2Fstudio%3A443&token=a%2Bb";
    assert.ok(isPairingUri(uri));
    assert.deepEqual(parsePairingUri(uri), { url: "https://studio:443", token: "a+b" });
  }
  assert.equal(isPairingUri("suzaku://pairing"), false);
});

test("rich item, folder and delta wire formats preserve explicit values", () => {
  const parsed = item("a", { ext: "webp", kind: "animated_image", tags: ["favourite"], favourite: false,
    seen: true, palettes: ["#ff00cc"], btime: 0, modificationTime: 7, durationMs: 42, isDeleted: true });
  assert.equal(parsed.kind, "animated_image");
  assert.equal(parsed.favourite, false);
  assert.equal(parsed.durationMs, 42);
  assert.equal(parsed.createdAt, 0);
  assert.deepEqual(parsed.palettes, [{ color: [255, 0, 204], ratio: 1 }]);
  assert.ok(parsed.trashed && parsed.seen);
  assert.equal(item("a", { ext: "gif" }).kind, "animated_image");
  assert.equal(item("a", { tags: ["favourite"] }).favourite, true);
  const folders = normalizeFolders([{ id: "f", parentId: "p", itemCount: 2, recursiveItemCount: 7, childCount: 1, coverItemId: "c", pinned: true }]);
  assert.equal(folders[0].parent, "p");
  assert.equal(folders[0].recursiveItemCount, 7);
  assert.equal(folders[0].coverItemId, "c");
  assert.throws(() => normalizeDelta({ items: [], hasMore: true }), /Invalid sync page/);
  assert.equal(originalUrl(server, "a/b"), server + "/api/item/original?id=a%2Fb");
  assert.equal(syncDeltaUrl(server, 2, 10, 31), server + "/api/sync/delta?since=2&limit=10&afterId=31");
  const query = new URL(itemListUrl(server, { includeSubfolders: true, favourite: false, unseen: true, minRating: 4, kind: "video", orientation: "portrait", orderBy: "-MODIFIED" }));
  assert.equal(query.searchParams.get("includeSubfolders"), "true");
  assert.equal(query.searchParams.get("favourite"), "false");
  assert.equal(query.searchParams.get("orderBy"), "-MODIFIED");
});

test("hierarchy traversal at arbitrary depths, cycles and combined filters", () => {
  const folders = normalizeFolders([{ id: "a" }, { id: "b", parent: "a" }, { id: "c", parent: "b" }, { id: "d", parent: "c" }, { id: "e" }]);
  assert.deepEqual(childFoldersOf(folders, "c").map(f => f.id), ["d"]);
  assert.deepEqual(breadcrumbFor(folders, "d").map(f => f.id), ["a", "b", "c", "d"]);
  assert.deepEqual([...folderSubtreeIds(folders, "b")], ["b", "c", "d"]);
  const cycles = normalizeFolders([{ id: "a", parent: "b" }, { id: "b", parent: "a" }]);
  assert.equal(breadcrumbFor(cycles, "a").length, 2);
  assert.equal(folderSubtreeIds(cycles, "a").size, 2);
  const red = item("cover", { folders: ["d"], tags: ["COAST"], star: 4, ext: "gif", palettes: ["#ff0000"],
    width: 640, height: 480, favourite: true });
  const items = [red, item("other", { folders: ["e"] })];
  assert.deepEqual(itemsInFolder(items, folders, "a", false), []);
  assert.deepEqual(itemsInFolder(items, folders, "a", true), [red]);
  assert.deepEqual(browseItems(items, { query: "coast", tags: ["coast"], kind: "animated_image", filter: "images", minRating: 4,
    orientation: "landscape", colorFamily: "red", favourite: true }), [red]);
  assert.deepEqual(browseItems(items, { orientation: "square" }), []);
  assert.equal(colorFamilyFor([200, 200, 200]), "neutral");
  assert.deepEqual(browseItems(DEMO_ITEMS, { sort: "random" }), browseItems(DEMO_ITEMS, { sort: "random" }));
  assert.notDeepEqual(browseItems(DEMO_ITEMS, { sort: "newest" }), browseItems(DEMO_ITEMS, { sort: "random" }));
});

test("demo represents six subject areas, all orientations and playable video metadata", () => {
  assert.deepEqual(childFoldersOf(DEMO_FOLDERS, null).map(f => f.name), ["3D Art", "Architecture", "Motion Clips", "Photography", "Typography", "UI Design"]);
  assert.ok(DEMO_FOLDERS.some(f => breadcrumbFor(DEMO_FOLDERS, f.id).length >= 3));
  for (const orientation of ["square", "portrait", "landscape"]) assert.ok(browseItems(DEMO_ITEMS, { orientation }).length);
  assert.ok(DEMO_ITEMS.filter(i => i.kind === "video").every(i => i.durationMs > 0));
  assert.ok(DEMO_ITEMS.some(i => i.kind === "other"));
});

test("demo assistant previews, applies and undoes only the chosen fields", () => {
  const untouched = structuredClone(DEMO_ITEMS);
  const { reply, changes } = demoAssistant("Tag unseen items as picks", DEMO_ITEMS, [], "p");
  assert.ok(reply.proposal.itemIds.length);
  assert.ok(reply.proposal.itemIds.every(id => !DEMO_ITEMS.find(i => i.id === id).seen));
  assert.deepEqual(DEMO_ITEMS, untouched);
  const applied = applyDemoChanges(DEMO_ITEMS, changes);
  const changed = applied.items.filter(i => i.tags.includes("picks"));
  assert.equal(changed.length, reply.proposal.itemIds.length);
  const edited = applied.items.map(i => ({ ...i, tags: [...i.tags, "manual"] }));
  assert.deepEqual(undoDemoChanges(edited, applied.applied), untouched.map(i => ({ ...i, tags: [...i.tags, "manual"] })));
  const selected = [DEMO_ITEMS[0].id];
  const rating = demoAssistant("Rate these 3 stars", DEMO_ITEMS, selected, "r");
  assert.deepEqual(rating.reply.proposal.itemIds, selected);
  const result = applyDemoChanges(DEMO_ITEMS, rating.changes);
  assert.equal(result.items[0].star, 3);
  assert.deepEqual(undoDemoChanges(result.items, result.applied), untouched);
  assert.equal(demoAssistant("Show my videos", DEMO_ITEMS, [], "v").reply.proposal, undefined);
});

test("secure token migration purges MMKV and a tokenless pairing cannot inherit an old secret", async () => {
  const kv = memory();
  kv.set("bearerToken", "legacy-value");
  let secret = "";
  const secure = {
    getSecret: async key => { assert.equal(key, "bearer_token"); return secret; },
    setSecret: async (key, value) => { assert.equal(key, "bearer_token"); secret = value; return true; },
    deleteSecret: async () => { secret = ""; return true; },
  };
  assert.equal(await loadBearerToken(kv, secure), "legacy-value");
  assert.equal(kv.getString("bearerToken"), undefined);
  assert.equal(secret, "legacy-value");
  kv.set("bearerToken", "obsolete");
  assert.equal(await loadBearerToken(kv, secure), "legacy-value");
  await saveSettings({ serverUrl: server, bearerToken: "paired-value", demoMode: false }, kv, secure);
  assert.ok(![...kv.map.values()].includes("paired-value"));
  await saveSettings({ serverUrl: "http://next", bearerToken: "", demoMode: false }, kv, secure);
  secret = "stale";
  assert.equal(await loadBearerToken(kv, secure), "");
  await assert.rejects(saveSettings({ serverUrl: server, bearerToken: "new", demoMode: false }, kv, { ...secure, setSecret: async () => false }), /storage unavailable/);
  assert.equal(kv.getString("serverUrl"), undefined);
  assert.equal(kv.getString("mode"), "demo");
});

test("JS-only native module is optional, picker JSON is validated", async () => {
  assert.equal(await bridge.getSecret("k"), "");
  assert.equal(await bridge.downloadToCache(server, "", "p"), -1);
  assert.equal(await bridge.pickDocumentFile(), null);
  assert.equal(bridge.parsePickedFile("not json"), null);
  assert.equal(bridge.parsePickedFile('{"filename":"x"}'), null);
  const file = { filename: "a.pdf", mimeType: "application/pdf", sizeBytes: 1, base64Data: "YQ==" };
  assert.deepEqual(bridge.parsePickedFile(JSON.stringify(file)), file);
});

test("sync resumes a timestamp tie after interruption, updates and deletes survive restart", async (t) => {
  nativeCatalog(t);
  const kv = memory(), l = reopen(kv);
  const folders = normalizeFolders([{ id: "p" }, { id: "child", parent: "p" }]);
  l.setFolders(folders);
  const first = { items: [item("a"), item("b")], deletedIds: [], nextSince: 7, nextAfterId: 2, serverEpoch: 9, hasMore: true };
  let calls = 0;
  await assert.rejects(l.sync({ syncDelta: async (since, limit, afterId) => {
    assert.equal(limit, 500);
    if (!calls++) { assert.deepEqual([since, afterId], [undefined, undefined]); return first; }
    throw new NetworkError("offline");
  } }), /offline/);
  const resumed = reopen(kv);
  await resumed.sync({ syncDelta: async (since, limit, afterId) => {
    assert.deepEqual([since, afterId], [7, 2]);
    return { ...first, items: [item("a", { trashed: true }), item("c", { name: "Beacon", ext: "mp4", star: 5, folders: ["child"], tags: ["sea"], favourite: true })],
      deletedIds: ["b"], nextAfterId: 3, hasMore: false };
  } });
  const cold = reopen(kv);
  assert.equal(await cold.indexed, true);
  const snapshot = cold.snapshot();
  assert.equal(snapshot.serverUrl, server);
  assert.equal(snapshot.serverEpoch, 9);
  assert.ok(snapshot.lastSyncedAt > 0);
  assert.deepEqual(snapshot.items.map(i => i.id), ["c"]);
  const options = { folderId: "p", includeSubfolders: true, query: "beac", tags: ["Sea"], kind: "video", minRating: 4, favourite: true };
  const indexed = await resumed.searchAsync(options);
  assert.deepEqual(indexed.map(i => i.id), ["c"]);
  assert.equal(new OfflineLibrary("http://other", kv).count, 0);
  await assert.rejects(resumed.sync({ syncDelta: async () => ({ ...first, nextAfterId: 3 }) }), /advance/);
  // Without the native catalog the library lives in memory; its scan agrees with the SQLite query.
  bridge.setNativeModuleForTests(undefined);
  const scanned = reopen(kv);
  scanned.upsert([item("a", { trashed: true }), item("c", { name: "Beacon", ext: "mp4", star: 5, folders: ["child"], tags: ["sea"], favourite: true })]);
  const plain = items => JSON.parse(JSON.stringify(items));
  assert.deepEqual(plain(scanned.search(options)), plain(indexed));
});

// The MMKV item store of an install before SQLite held the library, written as `Records` did.
function legacyStore(kv, { items, journal, checkpoint }) {
  const key = k => "suzaku/1/" + encodeURIComponent(server) + "/" + k;
  kv.set(key("directory"), JSON.stringify({ count: items.length }));
  kv.set(key("ids/0"), JSON.stringify(items.map(i => i.id)));
  for (const i of items) kv.set(key("item/" + encodeURIComponent(i.id)), JSON.stringify(i));
  if (checkpoint) kv.set(key("checkpoint"), JSON.stringify(checkpoint));
  kv.set(key("initialSyncComplete"), "true");
  kv.set(key("revision"), "4");
  if (journal) kv.set(key("journal"), JSON.stringify(journal));
}
const legacyKeys = kv => [...kv.map.keys()].filter(k => /\/(item\/|ids\/|directory$|journal$|checkpoint$|revision$)/.test(k));

test("an older install's MMKV item store, with an interrupted journal, moves into SQLite once", async (t) => {
  const native = nativeCatalog(t);
  const kv = memory();
  legacyStore(kv, { items: [item("a")], checkpoint: { serverEpoch: 3, since: 5, afterId: 1, lastSyncedAt: 9 },
    // A batch that wrote its journal but not its pages.
    journal: { records: [["b", item("b")]], pages: [[0, ["a", "b"]]], count: 2, checkpoint: { serverEpoch: 3, since: 6, afterId: 2, lastSyncedAt: 10 } } });
  const cold = reopen(kv);
  assert.equal(cold.getItem("a").name, "a", "readable before SQLite answers");
  assert.equal(await cold.indexed, true);
  assert.equal(cold.count, 2);
  assert.deepEqual((await cold.searchAsync({})).map(i => i.id).sort(), ["a", "b"]);
  assert.equal(cold.lastSyncedAt, 10);
  assert.equal(cold.initialSyncComplete, true);
  assert.deepEqual(legacyKeys(kv), [], "the MMKV item store is gone once SQLite holds it");
  cold.upsert([item("b", { name: "Updated" })]);
  assert.equal(await cold.indexed, true);
  assert.equal(cold.count, 2);
  assert.equal(cold.getItem("b").name, "Updated");
  const writes = native.batches.length;
  const again = reopen(kv);
  assert.equal(await again.indexed, true);
  assert.ok(!native.batches.slice(writes).flat().some(([sql]) => sql.startsWith("INSERT INTO item")), "nothing is imported twice");
  assert.equal((await again.searchAsync({ query: "Updated" })).length, 1);
});

test("an interrupted import starts over, and an incomplete MMKV store imports without its checkpoint", async (t) => {
  const native = nativeCatalog(t);
  const kv = memory();
  legacyStore(kv, { items: [item("a"), item("b")], checkpoint: { serverEpoch: 3, since: 5, afterId: 1, lastSyncedAt: 9 } });
  kv.remove("suzaku/1/" + encodeURIComponent(server) + "/item/b");
  native.fail = batch => { if (batch.some(([sql, rows]) => sql.startsWith("INSERT OR REPLACE INTO meta") && rows[0][0] === "imported")) throw Error("killed"); };
  assert.equal(await reopen(kv).indexed, false);
  assert.equal(legacyKeys(kv).length, 5, "the MMKV store stays until the import commits");
  native.fail = undefined;
  const cold = reopen(kv);
  assert.equal(await cold.indexed, true);
  assert.deepEqual((await cold.searchAsync({})).map(i => i.id), ["a"]);
  assert.equal(cold.lastSyncedAt, 0, "a missing body means a full sync");
  assert.equal(cold.initialSyncComplete, false);
  assert.deepEqual(legacyKeys(kv), []);
});

test("large metadata pages stay chunked and a match beyond the visible cap remains searchable", async () => {
  const kv = memory(), l = reopen(kv);
  for (let start = 0; start < MAX_RESULT_ITEMS + 100; start += 250) {
    l.upsert(Array.from({ length: 250 }, (_, i) => item("asset-" + (start + i))));
  }
  l.upsert([item("last", { annotation: "🎞".repeat(100_000) + "needle" })]);
  assert.ok(Math.max(...[...kv.map.values()].map(value => value.length)) <= 96 * 1024);
  assert.equal(l.search({}, Infinity).length, MAX_RESULT_ITEMS);
  assert.equal((await l.searchAsync({ query: "needle" }, 2))[0].id, "last");
});

test("pending edits overlay searches and replay in order once; concurrent enqueues are preserved", async () => {
  const kv = memory(), index = reopen(kv);
  index.setFrontPage([item("a", { name: "before" })]);
  index.enqueueEdit("a", { name: "after", star: 4 });
  index.enqueueEdit("a", { favourite: true });
  const l = reopen(kv);
  assert.equal(l.search({ query: "after", favourite: true, minRating: 4 }).length, 1);
  assert.equal(l.snapshot().items[0].name, "after");
  await assert.rejects(l.flush({ updateItem: async () => { throw new NetworkError("disconnected"); } }), /disconnected/);
  assert.equal(l.queue.length, 2);
  let resume;
  const gate = new Promise(resolve => { resume = resolve; });
  const calls = [];
  const client = { updateItem: async (id, update) => { calls.push(update); await gate; return null; } };
  const a = l.flush(client), b = l.flush(client);
  l.enqueueEdit("a", { tags: ["final"] });
  resume(); await Promise.all([a, b]);
  assert.deepEqual(calls, [{ name: "after", star: 4 }, { favourite: true }, { tags: ["final"] }]);
  assert.deepEqual(l.queue, []);
  assert.equal(reopen(kv).search({ tags: ["final"] }).length, 1);
});

test("upload data persists in chunks; rejected writes remain actionable without blocking unrelated uploads", async () => {
  const kv = memory(), l = reopen(kv);
  l.setFrontPage([item("a")]);
  const key = l.enqueueEdit("a", { name: "invalid" });
  const upload = { filename: "folio.pdf", folderId: "f", mimeType: "application/pdf", tags: ["folio"], annotation: "A", dataBase64: "QUFB".repeat(65_536) };
  await l.enqueueUpload(upload);
  const restored = reopen(kv);
  await restored.flush({ updateItem: async () => { throw new SuzakuApiError("HTTP 400", 400); },
    uploadItem: async body => { assert.deepEqual(body, upload); return item("uploaded"); } });
  assert.equal(restored.queue[0].error, "HTTP 400");
  assert.deepEqual(restored.search({ query: "invalid" }), []);
  assert.ok(restored.snapshot().items.some(i => i.id === "uploaded"));
  assert.ok(![...kv.map.keys()].some(k => k.includes("/upload/")));
  restored.retry(key);
  await restored.flush({ updateItem: async () => item("a", { name: "accepted" }) });
  assert.equal(restored.getItem("a").name, "accepted");
  assert.deepEqual(restored.queue, []);
});

test("pin pages recursive folders and unpin keeps originals owned by another pin", async () => {
  const kv = memory(), l = reopen(kv);
  const pages = Array.from({ length: 121 }, (_, i) => item("id-" + i));
  const files = new Set(), calls = [], progress = [];
  const cache = { hasCacheFile: async path => files.has(path), deleteCacheFile: async path => files.delete(path),
    downloadToCache: async (url, token, path) => { assert.equal(token, "test"); files.add(path); return 23; } };
  const client = { baseUrl: server, token: "test", items: async q => {
    assert.equal(q.includeSubfolders, true); calls.push([q.folderId, q.offset]);
    return q.folderId === "parent" ? pages.slice(q.offset, q.offset + q.limit) : [pages[0]];
  } };
  const pin = l.pinFolderOffline("parent", client, p => progress.push(p), cache);
  assert.equal(l.downloadingPins, true);
  assert.equal(l.pinFolderOffline("parent", client, undefined, cache), pin);
  await pin;
  assert.equal(l.downloadingPins, false);
  assert.deepEqual(calls, [["parent", 0], ["parent", 120]]);
  assert.equal(files.size, 242);
  assert.deepEqual(progress.at(-1), { folderId: "parent", total: 121, done: 121, bytes: 242 * 23 });
  const reloaded = reopen(kv);
  await reloaded.pinFolderOffline("child", client, undefined, cache);
  await reloaded.unpinFolderOffline("parent", cache);
  assert.deepEqual(reloaded.pinnedFolderIds, ["child"]);
  assert.ok(files.has(mediaPath(server, "id-0", "original")));
  assert.ok(!files.has(mediaPath(server, "id-1", "original")));
  assert.equal(files.size, 2);
  await reloaded.unpinFolderOffline("child", cache);
  assert.equal(files.size, 0);
});

test("a partial pin is resumable and its downloaded original can be removed after restart", async () => {
  const kv = memory(), l = reopen(kv), files = new Set();
  const client = { baseUrl: server, token: "", items: async () => [item("../a/b")] };
  const cache = { hasCacheFile: async p => files.has(p), deleteCacheFile: async p => files.delete(p),
    downloadToCache: async (url, token, p) => { if (url.includes("thumbnail")) return -1; files.add(p); return 4; } };
  await assert.rejects(l.pinFolderOffline("f", client, undefined, cache), /thumbnail/);
  assert.deepEqual(l.pinnedFolderIds, []);
  assert.deepEqual(reopen(kv).pendingPins, ["f"]);
  assert.equal(files.size, 1);
  await reopen(kv).unpinFolderOffline("f", cache);
  assert.equal(files.size, 0);
  assert.deepEqual(l.pendingPins, []);
});

test("cached loaders read local bytes, authenticate misses and persist thumbnails", async t => {
  let requests = 0;
  t.mock.method(globalThis, "fetch", async (url, init) => {
    requests++;
    assert.equal(init.headers.Authorization, "Bearer test");
    return new Response(Uint8Array.from([200, 1, 2, 3]));
  });
  const files = new Map([["p", "SGVsbG8="]]);
  const cache = { readCacheFile: async p => files.get(p) ?? "", writeCacheFile: async (p, value) => files.set(p, value),
    deleteCacheFile: async p => files.delete(p) };
  assert.equal(Buffer.from(await mediaBytes(server, "test", "p", false, cache)).toString(), "Hello");
  assert.equal(requests, 0);
  files.set("new", "invalid");
  const fetched = await mediaBytes(server, "test", "new", true, cache);
  await delay();
  assert.equal(requests, 1);
  assert.equal(files.get("new"), Buffer.from(fetched).toString("base64"));
  for (let n = 0; n < 12; n++) {
    const bytes = Uint8Array.from({ length: n }, (_, i) => 252 - i);
    assert.deepEqual(new Uint8Array(decodeBase64(encodeBase64(bytes.buffer))), bytes);
  }
});

test("native image cache passes binary data unchanged and fetches only missing bytes", async t => {
  const sample = Uint8Array.from([0, 254, 128, 101, 3, 255]);
  let requests = 0;
  t.mock.method(globalThis, "fetch", async (_url, init) => {
    assert.equal(init.headers.Authorization, "Bearer test");
    requests++;
    return new Response(sample);
  });
  const files = new Map();
  const cache = {
    readCacheBytes: async key => files.get(key) ?? new ArrayBuffer(0),
    writeCacheBytes: async (key, bytes) => { files.set(key, bytes); return true; },
    readCacheFile: () => assert.fail("unexpected text read"),
    writeCacheFile: () => assert.fail("unexpected text write"),
  };
  const fetched = await mediaBytes(server, "test", "thumbnail", true, cache);
  assert.deepEqual(new Uint8Array(fetched), sample);
  assert.strictEqual(files.get("thumbnail"), fetched);
  assert.strictEqual(await mediaBytes(server, "test", "thumbnail", true, cache), fetched);
  assert.equal(requests, 1);
  await mediaBytes(server, "test", "original", false, cache);
  assert.equal(files.has("original"), false);
  assert.equal(requests, 2);
});

test("live client conforms to daemon chat, apply, undo, upload and delta contracts", async t => {
  const replies = [
    ["POST", "/api/assistant/chat", { message: "tag these", itemIds: ["a"] }, { reply: "Preview", itemIds: ["a"], proposal: { id: "p", summary: "Tag one item", itemIds: ["a"] } }],
    ["POST", "/api/changeset/apply", { proposalId: "p" }, { changeSetId: 42, appliedOps: 1 }],
    ["POST", "/api/changeset/undo", { changeSetId: "42" }, { undoneOps: 1 }],
    ["POST", "/api/item/update", { id: "a", favourite: true, seen: true, folders: ["f"], trash: false, name: "A" }, { id: "a", seen: true }],
    ["POST", "/api/item/upload", { filename: "a", mimeType: "image/png", dataBase64: "YQ==" }, { id: "u" }],
    ["GET", "/api/sync/delta?since=11&limit=250&afterId=3", undefined, { items: [], serverEpoch: 1, hasMore: false, nextSince: 11, nextAfterId: 3 }],
  ];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    const [method, path, body, data] = replies.shift();
    assert.equal(url, server + path);
    assert.equal(init.method, method);
    assert.equal(init.headers.Authorization, "Bearer test");
    assert.deepEqual(init.body ? JSON.parse(init.body) : undefined, body);
    return envelope(data);
  });
  const c = new PhoenixClient(server, "test");
  assert.equal((await c.assistantChat("tag these", ["a"])).proposal.status, "proposed");
  assert.equal(await c.applyChangeSet("p"), "42");
  await c.undoChangeSet("42");
  assert.equal((await c.updateItem("a", { favourite: true, seen: true, folders: ["f"], trash: false, name: "A" })).seen, true);
  assert.equal((await c.uploadItem({ filename: "a", mimeType: "image/png", dataBase64: "YQ==" })).id, "u");
  assert.equal((await c.syncDelta(11, 250, 3)).nextAfterId, 3);
  assert.equal(replies.length, 0);
});

test("recent thumbnail eviction preserves pinned originals and retains recently reused thumbnails", async () => {
  const kv = memory(), deleted = [];
  const path = id => mediaPath(server, id, "thumbnail");
  const files = { hasCacheFile: async value => value === mediaPath(server, "0", "original"),
    deleteCacheFile: async value => { deleted.push(value); return true; } };
  for (let i = 0; i < RECENT_THUMBNAIL_LIMIT; i++) await touchThumbnail(path(String(i)), kv, files);
  await touchThumbnail(path("1"), kv, files);
  await touchThumbnail(path("extra"), kv, files);
  await touchThumbnail(path("another"), kv, files);
  assert.deepEqual(deleted, [path("2")]);
  assert.equal(isRecentThumbnail(path("1"), kv), true);
  assert.equal(isRecentThumbnail(path("0"), kv), false);
});

test("transport reports connection loss separately from a server refusal or invalid response", async t => {
  const client = new PhoenixClient(server, "");
  const mock = t.mock.method(globalThis, "fetch", async () => new Response("", { status: 401 }));
  await assert.rejects(client.health(), e => e instanceof SuzakuApiError && !(e instanceof NetworkError) && e.status === 401);
  mock.mock.mockImplementation(async () => new Response("broken"));
  await assert.rejects(client.health(), e => e instanceof SuzakuApiError && !(e instanceof NetworkError));
  mock.mock.mockImplementation(async () => { throw new TypeError("network down"); });
  await assert.rejects(client.health(), NetworkError);
  mock.mock.mockImplementation(async () => ({ ok: true, json: async () => { throw new TypeError("connection lost while reading body"); } }));
  await assert.rejects(client.health(), NetworkError);
});

test("JS-only clients can request optional image loaders and subscribe to pairing links", async () => {
  const c = new PhoenixClient(server, "");
  assert.equal(c.thumbnailLoader("a"), undefined);
  assert.equal(c.originalLoader("a"), undefined);
  const { subscribeToOpenURL } = await import("../src/ui/linking.ts");
  const remove = subscribeToOpenURL(() => assert.fail("No native link source"));
  assert.doesNotThrow(remove);
});

test("malformed sync items cannot advance a checkpoint", async () => {
  assert.throws(() => normalizeDelta({ items: [{}], serverEpoch: 2, nextSince: 8, nextAfterId: 3, hasMore: false }), /Invalid item/);
  assert.throws(() => normalizeDelta({ items: [], serverEpoch: 2, nextSince: 8, hasMore: true }), /Invalid sync page/);
});

test("daemon refusal messages keep their HTTP status and upload diagnostics", async t => {
  const client = new PhoenixClient(server, "");
  const mock = t.mock.method(globalThis, "fetch");
  for (const [status, error, request] of [
    [404, "Unknown or expired proposal", () => client.applyChangeSet("old")],
    [409, "Nothing would change", () => client.applyChangeSet("noop")],
    [400, "Folder not found", () => client.assistantChat("Move these to folder missing")],
    [503, "No data directory", () => client.uploadItem({ filename: "a", dataBase64: "YQ==" })],
    [403, "Upload directory is inside the source library", () => client.uploadItem({ filename: "a", dataBase64: "YQ==" })],
  ]) {
    mock.mock.mockImplementation(async () => Response.json({status: "error", error}, { status }));
    await assert.rejects(request(), e => e instanceof SuzakuApiError && e.status === status && e.message === error);
  }
});

test("assistant preserves duplicate groups and reports match totals beyond the preview", async t => {
  t.mock.method(globalThis, "fetch", async () => envelope({
    reply: "Two duplicate groups", intent: "duplicates", total: 5, items: [{ id: "a" }], itemIds: ["a","b","c","d","e"],
    stats: { groups: [["a", "b"], ["c", "d", "e"]], groupCount: 2 },
  }));
  const reply = await new PhoenixClient(server, "").assistantChat("Find duplicates");
  assert.equal(reply.intent, "duplicates");
  assert.equal(reply.total, 5);
  assert.deepEqual(reply.stats.groups, [["a", "b"], ["c", "d", "e"]]);
  assert.equal(reply.proposal, undefined);
});

test("additional server filters preserve explicit false and a raw pairing URL parses its first equals sign", () => {
  const url = new URL(itemListUrl(server, { untagged: true, unrated: false, includeTrashed: true }));
  assert.equal(url.searchParams.get("untagged"), "true");
  assert.equal(url.searchParams.get("unrated"), "false");
  assert.equal(url.searchParams.get("includeTrashed"), "true");
  assert.deepEqual(parsePairingUri("suzaku://pair?url=http://studio:47120&token=t=a&name=Main%20Studio"),
    { url: "http://studio:47120", token: "t=a", name: "Main Studio" });
  assert.equal("name" in parsePairingUri("suzaku://pair?url=http://studio:47120&name=%20%20"), false);
});

// ---- review fixes -------------------------------------------------------------------------

const rawDelta = items => ({ items, deletedIds: [], serverEpoch: 1, nextSince: 5, nextAfterId: 1, hasMore: false });

test("a delta that omits url keeps the stored source URL; an explicit url (even empty) replaces it", () => {
  const l = lib();
  l.upsert([item("a", { url: "https://src.example/a", annotation: "note", modificationTime: 1 })]);
  const partial = normalizeDelta(rawDelta([{ id: "a", name: "renamed", modificationTime: 2, annotation: "note 2" }]));
  assert.equal("url" in partial.items[0], false);
  l.upsert(partial.items);
  assert.equal(l.getItem("a").url, "https://src.example/a");
  assert.equal(l.getItem("a").annotation, "note 2");
  assert.equal(l.getItem("a").name, "renamed");
  const omitted = normalizeDelta(rawDelta([{ id: "a", name: "renamed", modificationTime: 3 }]));
  l.upsert(omitted.items);
  assert.equal(l.getItem("a").annotation, "note 2");
  const explicit = normalizeDelta(rawDelta([{ id: "a", name: "renamed", modificationTime: 4, url: "", annotation: "" }]));
  l.upsert(explicit.items);
  assert.equal(l.getItem("a").url, "");
  assert.equal(l.getItem("a").annotation, "");
  const full = normalizeDelta(rawDelta([{ id: "b", name: "b", url: "https://b.example" }]));
  l.upsert(full.items);
  assert.equal(l.getItem("b").url, "https://b.example");
  assert.equal(l.getItem("c"), null);
  l.upsert(normalizeDelta(rawDelta([{ id: "c", name: "c" }])).items);
  assert.equal(l.getItem("c").url, "");
});

test("Info edits submit only the fields the user touched", () => {
  const current = item("a", { name: "old", annotation: "n", url: "https://u" });
  const draft = { name: "old", note: "stale note", url: "stale url" };
  assert.deepEqual(editedFields(draft, { name: false, note: false, url: false }, current), {});
  assert.deepEqual(editedFields({ ...draft, name: " new " }, { name: true, note: false, url: false }, current), { name: "new" });
  assert.deepEqual(editedFields({ ...draft, url: "" }, { name: false, note: false, url: true }, current), { url: "" });
});

test("uploads use a long dedicated timeout", async () => {
  assert.ok(UPLOAD_TIMEOUT_MS >= 180_000);
  const timers = [];
  const realSet = globalThis.setTimeout, realFetch = globalThis.fetch;
  globalThis.setTimeout = (fn, ms, ...rest) => { timers.push(ms); return realSet(fn, ms, ...rest); };
  globalThis.fetch = async () => envelope(item("up"));
  try {
    const client = new PhoenixClient(server, "t");
    await client.uploadItem({ filename: "a.png", mimeType: "image/png", dataBase64: "QUFB" });
    await client.health().catch(() => {});
  } finally { globalThis.setTimeout = realSet; globalThis.fetch = realFetch; }
  assert.equal(timers[0], UPLOAD_TIMEOUT_MS);
  assert.equal(timers[1], 20_000);
});

test("a timing-out upload is retried a bounded number of times, then parked with a clear message", async () => {
  const l = lib();
  const key = await l.enqueueUpload({ filename: "big.mov", mimeType: "video/quicktime", dataBase64: "QUFB" });
  let calls = 0;
  const client = { uploadItem: async () => { calls++; throw new NetworkError("timed out"); } };
  for (let attempt = 1; attempt < MAX_UPLOAD_ATTEMPTS; attempt++) {
    await assert.rejects(l.flush(client), /timed out/);
    assert.equal(l.queue[0].attempts, attempt);
    assert.equal(l.queue[0].error, undefined);
  }
  await l.flush(client);
  assert.equal(calls, MAX_UPLOAD_ATTEMPTS);
  assert.equal(l.queue[0].error, tr(UPLOAD_TIMED_OUT));
  assert.deepEqual(l.queue[0].errorText, { key: UPLOAD_TIMED_OUT }, "the failure can be shown in another language later");
  assert.deepEqual(l.uploadStatus(key), { status: "failed", error: tr(UPLOAD_TIMED_OUT) });
  await l.flush(client);
  assert.equal(calls, MAX_UPLOAD_ATTEMPTS);
  l.retry(key);
  assert.equal(l.queue[0].attempts, 0);
  assert.deepEqual(l.uploadStatus(key), { status: "queued" });
  await l.flush({ uploadItem: async () => item("big") });
  assert.deepEqual(l.uploadStatus(key), { status: "uploaded" });
});

test("401/423/503 stop the flush and leave entries pending; a failed edit holds later edits of the same item", async () => {
  for (const status of [401, 403, 408, 423, 429, 503]) {
    const l = lib();
    l.setFrontPage([item("a")]);
    l.enqueueEdit("a", { name: "one" });
    l.enqueueEdit("b", { name: "two" });
    let calls = 0;
    await assert.rejects(l.flush({ updateItem: async () => { calls++; throw new SuzakuApiError("nope", status); } }), e => e.status === status);
    assert.equal(calls, 1);
    assert.equal(l.queue.length, 2);
    assert.ok(l.queue.every(e => e.error === undefined));
  }
  const l = lib();
  l.setFrontPage([item("a"), item("b")]);
  l.enqueueEdit("a", { name: "bad" });
  l.enqueueEdit("a", { name: "later" });
  l.enqueueEdit("b", { name: "other" });
  const sent = [];
  await l.flush({ updateItem: async (id, update) => {
    sent.push([id, update.name]);
    if (update.name === "bad") throw new SuzakuApiError("HTTP 400", 400);
    return null;
  } });
  assert.deepEqual(sent, [["a", "bad"], ["b", "other"]]);
  assert.deepEqual(l.queue.map(e => [e.update.name, e.error]), [["bad", "HTTP 400"], ["later", undefined]]);
  const key = l.queue[0].key;
  l.retry(key);
  sent.length = 0;
  await l.flush({ updateItem: async (id, update) => { sent.push([id, update.name]); return null; } });
  assert.deepEqual(sent, [["a", "bad"], ["a", "later"]]);
  assert.equal(l.getItem("a").name, "later");
});

test("queued upload payloads live in the disk cache, not MMKV, and are removed afterwards", async () => {
  const kv = memory(), files = new Map();
  const payloads = { writeCacheFile: async (path, data) => { files.set(path, data); return true; },
    readCacheFile: async path => files.get(path) ?? "", deleteCacheFile: async path => files.delete(path) };
  const l = new OfflineLibrary(server, kv, payloads);
  const data = "QUFB".repeat(100_000);
  const key = await l.enqueueUpload({ filename: "a.jpg", mimeType: "image/jpeg", dataBase64: data });
  assert.equal(files.size, 1);
  assert.ok(![...kv.map.values()].some(v => v.includes("QUFBQUFB")));
  assert.match(l.queue[0].payloadPath, /^uploads\/.*\.b64$/);
  let sentData;
  await new OfflineLibrary(server, kv, payloads).flush({ uploadItem: async upload => { sentData = upload.dataBase64; return item("a"); } });
  assert.equal(sentData, data);
  assert.equal(files.size, 0);
  assert.equal(l.uploadStatus(key).status, "uploaded");
  // A payload that vanished (cache cleared) fails visibly instead of uploading nothing.
  const k2 = await l.enqueueUpload({ filename: "b.jpg", mimeType: "image/jpeg", dataBase64: "QUFB" });
  files.clear();
  await l.flush({ uploadItem: async () => assert.fail("must not upload") });
  assert.match(l.uploadStatus(k2).error, /no longer available/);
  // Discarding removes the payload too.
  const k3 = await l.enqueueUpload({ filename: "c.jpg", mimeType: "image/jpeg", dataBase64: "QUFB" });
  assert.equal(files.size, 1);
  l.discard(k3);
  await delay();
  assert.equal(files.size, 0);
  await assert.rejects(l.enqueueUpload({ filename: "x", mimeType: "x", dataBase64: "A".repeat(MAX_UPLOAD_ENCODED_CHARS + 1) }), /too large/);
});

test("migrateToken keeps the legacy plaintext token unless the secure store accepted it", async () => {
  const kv = memory();
  kv.set("bearerToken", "legacy-value");
  const failing = { getSecret: async () => "", setSecret: async () => false, deleteSecret: async () => false };
  assert.equal(await migrateToken(kv, failing), "legacy-value");
  assert.equal(kv.getString("bearerToken"), "legacy-value");
  const throwing = { ...failing, setSecret: async () => { throw new Error("keychain locked"); } };
  assert.equal(await migrateToken(kv, throwing), "legacy-value");
  assert.equal(kv.getString("bearerToken"), "legacy-value");
  let secret = "";
  const working = { getSecret: async () => secret, setSecret: async (k, v) => { secret = v; return true; }, deleteSecret: async () => true };
  assert.equal(await migrateToken(kv, working), "legacy-value");
  assert.equal(kv.getString("bearerToken"), undefined);
  assert.equal(secret, "legacy-value");
});

test("honest upload status: queued while pending, failed with the reason, uploaded once acknowledged", async () => {
  const l = lib();
  const key = await l.enqueueUpload({ filename: "a.png", mimeType: "image/png", dataBase64: "QUFB" });
  assert.deepEqual(l.uploadStatus(key), { status: "queued" });
  await assert.rejects(l.flush({ uploadItem: async () => { throw new NetworkError("offline"); } }));
  assert.deepEqual(l.uploadStatus(key), { status: "queued" });
  await l.flush({ uploadItem: async () => { throw new SuzakuApiError("File type not allowed", 415); } });
  assert.deepEqual(l.uploadStatus(key), { status: "failed", error: "File type not allowed" });
  l.discard(key);
  assert.deepEqual(l.uploadStatus(key), { status: "uploaded" });
});

test("the capped window keeps the newest items and drops the oldest", () => {
  const items = Array.from({ length: 10 }, (_, i) => item("i" + i, { btime: i }));
  const kept = retainNewest(items, 4);
  assert.deepEqual(kept.map(i => i.id), ["i9", "i8", "i7", "i6"]);
  assert.equal(retainNewest(items, 20).length, 10);
  assert.ok(MAX_RESULT_ITEMS > 0);
});

test("the error class is named SuzakuApiError", () => {
  const e = new SuzakuApiError("x", 500);
  assert.equal(e.name, "SuzakuApiError");
  assert.ok(e instanceof SuzakuApiError);
  assert.equal(new NetworkError("n").message, "n");
});

test("requeuePins re-checks pinned folders after the cache is cleared and re-downloads only what is missing", async () => {
  const l = lib();
  const files = new Set();
  const cache = { hasCacheFile: async p => files.has(p), deleteCacheFile: async p => files.delete(p),
    downloadToCache: async (url, token, path) => { files.add(path); return 5; } };
  const client = { baseUrl: server, token: "t", items: async () => [item("p1"), item("p2")] };
  await l.pinFolderOffline("f1", client, undefined, cache);
  assert.deepEqual(l.pendingPins, []);
  files.clear();
  l.requeuePins();
  assert.deepEqual(l.pendingPins, ["f1"]);
  assert.deepEqual(l.pinnedFolderIds, ["f1"]);
  await l.pinFolderOffline("f1", client, undefined, cache);
  assert.equal(files.size, 4);
  assert.deepEqual(l.pendingPins, []);
});

const source = path => readFileSync(new URL(path, import.meta.url), "utf8");

test("picker failures stay visible until dismissed; only an empty result or a missing module is a cancel", async t => {
  t.after(() => bridge.setNativeModuleForTests(undefined));
  const file = { filename: "a.jpg", mimeType: "image/jpeg", sizeBytes: 1, base64Data: "YQ==" };
  const native = result => ({ pickPhotoOrVideo: async () => { if (result instanceof Error) throw result; return result; }, pickDocumentFile: async () => result });
  bridge.setNativeModuleForTests(null);
  assert.equal(await bridge.pickPhotoOrVideo(), null);
  bridge.setNativeModuleForTests(native(""));
  assert.equal(await bridge.pickPhotoOrVideo(), null);
  assert.equal(await bridge.pickDocumentFile(), null);
  bridge.setNativeModuleForTests(native(JSON.stringify(file)));
  assert.deepEqual(await bridge.pickPhotoOrVideo(), file);
  bridge.setNativeModuleForTests(native(new Error("File is larger than 32 MiB")));
  await assert.rejects(bridge.pickPhotoOrVideo(), /larger than 32 MiB/);
  bridge.setNativeModuleForTests(native("not json"));
  await assert.rejects(bridge.pickDocumentFile(), /Could not read the selected file/);
  // kit.tsx shows the real message for a thrown picker error and the reason-aware queued text.
  const kit = source("../src/ui/kit.tsx");
  assert.match(kit, /catch \(error\) \{\s*setError\(error instanceof Error \? error\.message : String\(error\)\)/);
  assert.doesNotMatch(kit, /for upload \(offline\)/);
  assert.match(kit, /result\.reason === "offline" \? "chrome\.queued_file_offline" : "chrome\.queued_file_waiting"/);
  assert.match(CATALOGS.en["chrome.queued_file_waiting"], /waiting to sync/);
});

test("scanQrCode treats empty or missing native module as cancel and propagates camera errors", async t => {
  t.after(() => bridge.setNativeModuleForTests(undefined));
  const native = result => ({
    scanQrCode: async () => {
      if (result instanceof Error) throw result;
      return result;
    },
  });
  bridge.setNativeModuleForTests(null);
  assert.equal(await bridge.scanQrCode(), null);
  bridge.setNativeModuleForTests(native(""));
  assert.equal(await bridge.scanQrCode(), null);
  bridge.setNativeModuleForTests(native("   "));
  assert.equal(await bridge.scanQrCode(), null);
  bridge.setNativeModuleForTests(native("  suzaku://pair?url=http://100.64.0.12:47120&token=abc&name=Desktop  "));
  const scanned = await bridge.scanQrCode();
  assert.equal(scanned, "suzaku://pair?url=http://100.64.0.12:47120&token=abc&name=Desktop");
  assert.deepEqual(parsePairingUri(scanned), {
    url: "http://100.64.0.12:47120",
    token: "abc",
    name: "Desktop",
  });
  bridge.setNativeModuleForTests(native(new Error("Camera permission is required to scan QR codes.")));
  await assert.rejects(bridge.scanQrCode(), /Camera permission is required/);
  // Older native binaries without scanQrCode throw a friendly update message instead of TypeError.
  bridge.setNativeModuleForTests({});
  await assert.rejects(bridge.scanQrCode(), /Update the Suzaku mobile app/);
});

test("base64 picker payloads retain their legacy upload limit", async () => {
  const native = source("../Modules/SuzakuNative/src/index.ts");
  assert.equal(Number(/MAX_IMPORT_BYTES = (\d+) \* 1024 \* 1024/.exec(native)[1]) * 1024 * 1024, MAX_IMPORT_BYTES);
  assert.equal(MAX_UPLOAD_ENCODED_CHARS, Math.ceil(MAX_IMPORT_BYTES / 3) * 4);
  const l = lib();
  // The largest legacy payload is accepted by the queue.
  const ok = new OfflineLibrary(server, memory(), { writeCacheFile: async () => true, readCacheFile: async () => "", deleteCacheFile: async () => true });
  await ok.enqueueUpload({ filename: "max", mimeType: "x", dataBase64: "A".repeat(MAX_UPLOAD_ENCODED_CHARS) });
  await assert.rejects(l.enqueueUpload({ filename: "x", mimeType: "x", dataBase64: "A".repeat(MAX_UPLOAD_ENCODED_CHARS + 1) }), /32 MiB/);
});

test("a failed native payload write rejects the upload instead of stuffing MMKV; without native storage it stays inline", async () => {
  const kv = memory();
  const failing = { writeCacheFile: async () => false, readCacheFile: async () => "", deleteCacheFile: async () => true, nativeAvailable: () => true };
  const l = new OfflineLibrary(server, kv, failing);
  await assert.rejects(l.enqueueUpload({ filename: "a", mimeType: "x", dataBase64: "QUFB" }), /Could not store the file/);
  assert.deepEqual(l.queue, []);
  assert.ok(![...kv.map.keys()].some(k => k.includes("/upload/")));
  const jsOnly = new OfflineLibrary(server, memory(), { ...failing, nativeAvailable: () => false });
  await jsOnly.enqueueUpload({ filename: "a", mimeType: "x", dataBase64: "QUFB" });
  assert.equal(jsOnly.queue.length, 1);
});

test("Clear Disk Cache keeps queued upload payloads of every server", async () => {
  // Native contract: clear() deletes everything under the cache root except `uploads/`.
  const files = new Map();
  const clear = () => { for (const path of [...files.keys()]) if (!path.startsWith("uploads/")) files.delete(path); };
  const payloads = { writeCacheFile: async (p, d) => { files.set(p, d); return true; }, readCacheFile: async p => files.get(p) ?? "", deleteCacheFile: async p => files.delete(p) };
  const here = new OfflineLibrary(server, memory(), payloads);
  const other = new OfflineLibrary("https://other.test", memory(), payloads);
  const k1 = await here.enqueueUpload({ filename: "a.jpg", mimeType: "image/jpeg", dataBase64: "QUFB" });
  await other.enqueueUpload({ filename: "b.jpg", mimeType: "image/jpeg", dataBase64: "QkJC" });
  files.set("media/x/original", "m"); files.set("media/x/thumbnail", "t");
  clear();
  assert.deepEqual([...files.keys()].every(p => p.startsWith("uploads/")), true);
  assert.equal(files.size, 2);
  let sent;
  await here.flush({ uploadItem: async upload => { sent = upload.dataBase64; return item("a"); } });
  assert.equal(sent, "QUFB");
  assert.equal(here.uploadStatus(k1).status, "uploaded");
  assert.equal(files.size, 1);
  // The real implementations and the store agree on that contract.
  assert.match(source("../Modules/SuzakuNative/ios/OfflineCache.swift"), /where entry\.lastPathComponent != uploadsDirectory/);
  assert.match(source("../Modules/SuzakuNative/ios/OfflineCache.swift"), /uploadsDirectory = "uploads"/);
  assert.match(source("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/OfflineCache.kt"), /filter \{ it\.name != UPLOADS_DIRECTORY \}\?\.forEach/);
  assert.match(source("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/OfflineCache.kt"), /UPLOADS_DIRECTORY = "uploads"/);
  const store = source("../src/ui/store.tsx");
  assert.doesNotMatch(store, /Queued uploads are stored in the cache/);
  assert.match(store, /await clearCache\(\)/);
});

test("a folder pages its own items past the 400 search cap and beyond the newest 4096 library items", async () => {
  const l = lib();
  // 5000 newer items elsewhere, then an OLD 2000-item folder and an old 3-item folder.
  const make = (prefix, n, folder, base) => Array.from({ length: n }, (_, i) => item(prefix + i, { folders: [folder], btime: base + i }));
  for (let start = 0; start < 5000; start += 500) l.upsert(make("new" + start + "-", 500, "recent", 1_000_000 + start));
  const big = make("big", 2000, "big", 1_000);
  for (let start = 0; start < big.length; start += 500) l.upsert(big.slice(start, start + 500));
  l.upsert(make("tiny", 3, "tiny", 10));
  const newestWindow = new Set(l.search({}, MAX_RESULT_ITEMS).map(i => i.id));
  assert.ok(![...newestWindow].some(id => id.startsWith("big") || id.startsWith("tiny")));

  const pageAll = async (folderId, client = null) => {
    const seen = []; let offset = 0, pages = 0;
    for (;;) {
      const page = await loadFolderPage(l, client, folderId, { includeSubfolders: false, offset });
      assert.equal(page.fromIndex, client === null);
      seen.push(...page.items); offset += page.items.length; pages++;
      if (!page.hasMore) return { seen, pages };
    }
  };
  const bigPages = await pageAll("big");
  assert.equal(bigPages.seen.length, 2000);
  assert.equal(new Set(bigPages.seen.map(i => i.id)).size, 2000);
  assert.equal(bigPages.pages, 10);
  assert.equal((await pageAll("tiny")).seen.length, 3);
  assert.equal((await pageAll("recent")).seen.length, 5000);

  // Online: the server is asked for the folder page (limit 200, offset), cached, and pending edits overlay.
  const calls = [];
  const rows = make("srv", 450, "f9", 1);
  const client = { items: async q => { calls.push(q); return rows.slice(q.offset, q.offset + q.limit); } };
  l.enqueueEdit("srv3", { star: 4 }); l.enqueueEdit("srv4", { trash: true });
  const first = await loadFolderPage(l, client, "f9", { includeSubfolders: true, offset: 0 });
  assert.deepEqual([calls[0].folderId, calls[0].includeSubfolders, calls[0].limit, calls[0].offset, calls[0].orderBy], ["f9", true, 200, 0, "-CREATED"]);
  assert.equal(first.items.length, 200); assert.equal(first.hasMore, true);
  assert.equal(first.items.find(i => i.id === "srv3").star, 4);
  assert.equal(first.items.find(i => i.id === "srv4").trashed, true);
  const second = await loadFolderPage(l, client, "f9", { includeSubfolders: true, offset: 200 });
  const third = await loadFolderPage(l, client, "f9", { includeSubfolders: true, offset: 400 });
  assert.equal(second.hasMore, true); assert.equal(third.items.length, 50); assert.equal(third.hasMore, false);
  assert.ok(l.getItem("srv449"));

  // Demo mode pages the in-memory list the same way.
  const demo = Array.from({ length: 450 }, (_, i) => item("d" + i, { folders: ["df"], btime: i }));
  const p1 = folderPageFromItems(demo, [], "df", { includeSubfolders: false, offset: 0 });
  const p3 = folderPageFromItems(demo, [], "df", { includeSubfolders: false, offset: 400 });
  assert.equal(p1.items.length, 200); assert.equal(p1.hasMore, true);
  assert.equal(p3.items.length, 50); assert.equal(p3.hasMore, false);

  // The screen renders from its own folder state and the grid has its own pager.
  const screen = source("../src/ui/screens/FoldersScreen.tsx");
  assert.match(screen, /createFolderPager\(seed, offset => storeRef\.current\.loadFolderPage\(folderId!, \{\s*includeSubfolders: recursive, offset,/);
  assert.match(screen, /useSyncExternalStore\(pager\.subscribe, pager\.snapshot/);
  assert.doesNotMatch(screen, /itemsInFolder\(items, folders/);
  assert.match(source("../src/ui/screens/Grid.tsx"), /onLoadMore\?: \(\) => void/);
});

test("a blocked queue keeps its 401/5xx message across the reconnect poll", () => {
  const store = source("../src/ui/store.tsx");
  assert.match(store, /if \(!s\.online\) \{ s\.online = true; setStatus\("connected"\)/);
  assert.match(store, /if \(s\.online && s\.failed\) \{ s\.failed = false; setStatus\("connected"\)/);
  assert.match(store, /s\.connecting \|\| s\.needsAccessCode \|\| polling/);
  assert.match(store, /s\.online = false;\s+s\.needsAccessCode = true;/);
});

test("a staged movie never crosses the bridge as bytes and survives queue reload until acknowledgement",async t=>{
  const kv=memory(),deleted=[];
  const files={writeCacheFile:async()=>assert.fail("write base64"),readCacheFile:async()=>assert.fail("read base64"),deleteCacheFile:async p=>deleted.push(p)};
  const transferPath="uploads/12345678-1234-1234-abcd-123456789abc.transfer";
  const upload={filename:"Spring & sea.mp4",mimeType:"video/mp4",dataBase64:"",transferPath};
  const initial = new OfflineLibrary(server,kv,files);
  await assert.rejects(initial.enqueueUpload({...upload,transferPath:"uploads/../escape.transfer"}));
  await initial.enqueueUpload(upload);
  const resumed=new OfflineLibrary(server,kv,files);
  t.after(()=>bridge.setNativeModuleForTests(undefined));
  let attempts=0;
  bridge.setNativeModuleForTests({uploadFile:async(url,token,path)=>{
    attempts++;
    assert.match(url,/upload\/stream\?filename=Spring%20%26%20sea.mp4/);
    assert.equal(path,transferPath);
    if(attempts<=4)throw new Error("Transfer interrupted (-1009).");
    return JSON.stringify({status:200,body:JSON.stringify({status:"success",data:{id:"movie",name:"Spring"}})});
  }});
  const client=new PhoenixClient(server,"");
  for(let i=0;i<4;i++) await assert.rejects(resumed.flush(client),NetworkError);
  assert.equal(resumed.queue[0].attempts,undefined);
  assert.deepEqual(deleted,[]);
  await resumed.flush(client);
  assert.equal(attempts,5);
  assert.deepEqual(deleted,[transferPath]);
  assert.equal(resumed.queue.length,0);
});

test("a missing staged file is actionable and does not force unrelated edits offline", async t => {
  t.after(() => bridge.setNativeModuleForTests(undefined));
  const lib = reopen(memory());
  const transferPath = "uploads/12345678-1234-1234-abcd-123456789abc.transfer";
  await lib.enqueueUpload({filename:"missing.mp4",mimeType:"video/mp4",dataBase64:"",transferPath});
  lib.enqueueEdit("still", {star:4});
  bridge.setNativeModuleForTests({uploadFile:async () => { throw new Error("Queued file unavailable."); }});
  const client = new PhoenixClient(server,"");
  const updates = [];
  await lib.flush({
    uploadItem: upload => client.uploadItem(upload),
    updateItem: async id => { updates.push(id); return null; },
  });
  assert.deepEqual(updates, ["still"]);
  assert.equal(lib.queue.length, 1);
  assert.match(lib.queue[0].error, /Import the file again/);
});

test("a full desktop or oversized upload requires an explicit retry", async t => {
  t.after(()=>bridge.setNativeModuleForTests(undefined));
  for (const status of [507,413]) {
    const lib=reopen(memory());
    const transferPath="uploads/12345678-1234-1234-abcd-123456789abc.transfer";
    await lib.enqueueUpload({filename:"original.mp4",mimeType:"video/mp4",dataBase64:"",transferPath});
    let calls=0;
    bridge.setNativeModuleForTests({uploadFile:async()=>{calls++;return JSON.stringify({status,body:""});}});
    const client=new PhoenixClient(server,"");
    await lib.flush(client);
    await lib.flush(client);
    assert.equal(calls,1);
    assert.match(lib.queue[0].error,status===507?/disk is full/:/exceeds/);
  }
});
