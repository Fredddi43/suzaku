// `/api/item/list` keyset paging: pagers count in offsets, the client sends phoenixd's cursor for
// an offset it continues, and an older phoenixd (a bare array) pages by offset.
import assert from "node:assert/strict";
import test from "node:test";
import { listPage } from "../src/ui/listPaging.ts";
import { OfflineLibrary, loadFolderPage } from "../src/ui/offline.ts";
import { SuzakuApiError, itemListUrl, normalizeItem, normalizeItemListPage } from "../src/ui/protocol.ts";

const server = "https://cursor.test";
const item = (id) => normalizeItem({ id, name: id, modificationTime: 1 });
const rows = Array.from({ length: 5 }, (_, n) => item("i" + n));
function memory() {
  const map = new Map();
  return { getString: (k) => map.get(k), set: (k, v) => map.set(k, v), remove: (k) => map.delete(k) };
}

/** A phoenixd with keyset paging over `all`; cursors are "k<index>". `calls` records each request. */
function keysetServer(all = rows) {
  const calls = [];
  return {
    calls, baseUrl: server, token: "",
    items: async (q) => { calls.push({ offset: q.offset }); return all.slice(q.offset, q.offset + q.limit); },
    itemsPage: async (q) => {
      calls.push({ cursor: q.cursor, offset: q.offset, orderBy: q.orderBy });
      const start = q.cursor ? Number(q.cursor.slice(1)) : 0;
      const end = Math.min(all.length, start + q.limit);
      return { items: all.slice(start, end), nextCursor: end < all.length ? "k" + end : null, keyset: true };
    },
  };
}

test("the first keyset page sends an empty cursor and no offset", () => {
  const first = new URL(itemListUrl(server, { limit: 2, cursor: "" }));
  assert.equal(first.searchParams.get("cursor"), "");
  assert.equal(first.searchParams.has("offset"), false);
  const next = new URL(itemListUrl(server, { limit: 2, offset: 7, cursor: "a+b/c" }));
  assert.equal(next.searchParams.get("cursor"), "a+b/c");
  assert.equal(next.searchParams.has("offset"), false, "phoenixd refuses a cursor with an offset");
  const legacy = new URL(itemListUrl(server, { limit: 2, offset: 7 }));
  assert.equal(legacy.searchParams.get("offset"), "7");
  assert.equal(legacy.searchParams.has("cursor"), false);
});

test("an item page is either a keyset object or an older daemon's bare array", () => {
  assert.deepEqual(normalizeItemListPage([{ id: "a", name: "a" }]).keyset, false);
  const page = normalizeItemListPage({ items: [{ id: "a", name: "a" }], nextCursor: "x" });
  assert.equal(page.keyset, true);
  assert.equal(page.nextCursor, "x");
  assert.equal(normalizeItemListPage({ items: [], nextCursor: null }).nextCursor, null);
  assert.throws(() => normalizeItemListPage({ nextCursor: "x" }), /Invalid item page/);
  assert.throws(() => normalizeItemListPage({ items: [], nextCursor: 4 }), /cursor/);
});

test("offset pagers continue with the server's cursor and stop when it runs out", async () => {
  const client = keysetServer();
  const query = { folderId: "f", orderBy: "-CREATED", limit: 2 };
  const seen = [];
  for (let offset = 0, more = true; more;) {
    const page = await listPage(client, { ...query, offset });
    seen.push(...page.items.map((i) => i.id));
    offset += page.items.length;
    more = page.hasMore;
  }
  assert.deepEqual(seen, ["i0", "i1", "i2", "i3", "i4"]);
  assert.deepEqual(client.calls.map((c) => c.cursor), ["", "k2", "k4"]);
  assert.ok(client.calls.every((c) => c.offset === undefined));

  // A page that ends exactly at the end has no next page.
  const even = keysetServer(rows.slice(0, 4));
  assert.equal((await listPage(even, { limit: 2, offset: 0 })).hasMore, true);
  assert.equal((await listPage(even, { limit: 2, offset: 2 })).hasMore, false);
  assert.equal(even.calls.length, 2);
});

test("a cursor is only reused for the same filter and order at the same offset", async () => {
  const client = keysetServer();
  await listPage(client, { folderId: "f", orderBy: "-CREATED", limit: 2, offset: 0 });
  await listPage(client, { folderId: "f", orderBy: "NAME", limit: 2, offset: 2 });
  await listPage(client, { folderId: "g", orderBy: "-CREATED", limit: 2, offset: 2 });
  await listPage(client, { folderId: "f", orderBy: "-CREATED", limit: 2, offset: 3 });
  assert.deepEqual(client.calls.slice(1), [{ offset: 2 }, { offset: 2 }, { offset: 3 }], "no cursor: offset paging");
  // The same page asked again reuses its cursor.
  await listPage(client, { folderId: "f", orderBy: "-CREATED", limit: 2, offset: 2 });
  await listPage(client, { orderBy: "-CREATED", folderId: "f", limit: 2, offset: 2 });
  assert.deepEqual(client.calls.slice(4).map((c) => c.cursor), ["k2", "k2"]);
});

test("a refused cursor pages by offset; an older phoenixd pages by offset until a first page finds keyset paging", async () => {
  const refusing = keysetServer();
  const page = refusing.itemsPage;
  refusing.itemsPage = async (q) => {
    if (q.cursor) throw new SuzakuApiError("cursor was made for a different sort order", 400);
    return page(q);
  };
  await listPage(refusing, { limit: 2, offset: 0 });
  const second = await listPage(refusing, { limit: 2, offset: 2 });
  assert.deepEqual(second.items.map((i) => i.id), ["i2", "i3"]);
  assert.deepEqual(refusing.calls.at(-1), { offset: 2 });

  const failing = keysetServer();
  failing.itemsPage = async () => { throw new SuzakuApiError("down", 503); };
  await assert.rejects(listPage(failing, { limit: 2, offset: 0 }), /down/);

  const legacy = keysetServer();
  legacy.itemsPage = async (q) => {
    legacy.calls.push({ cursor: q.cursor });
    return { items: rows.slice(0, q.limit), nextCursor: null, keyset: false };
  };
  const first = await listPage(legacy, { limit: 2, offset: 0 });
  assert.deepEqual(first, { items: rows.slice(0, 2), hasMore: true });
  await listPage(legacy, { limit: 2, offset: 2 });
  assert.deepEqual(legacy.calls, [{ cursor: "" }, { offset: 2 }]);
  // An upgraded phoenixd is picked up again at the next first page.
  legacy.itemsPage = keysetServer().itemsPage;
  await listPage(legacy, { limit: 2, offset: 0 });
  assert.equal((await listPage(legacy, { limit: 2, offset: 2 })).items[0].id, "i2");

  // A daemon downgraded mid-walk answers a cursor with a bare array: that page is asked again by offset.
  const downgraded = keysetServer();
  await listPage(downgraded, { limit: 2, offset: 0 });
  downgraded.itemsPage = async () => ({ items: rows.slice(0, 2), nextCursor: null, keyset: false });
  const page2 = await listPage(downgraded, { limit: 2, offset: 2 });
  assert.deepEqual(page2.items.map((i) => i.id), ["i2", "i3"]);
  assert.deepEqual(downgraded.calls.at(-1), { offset: 2 });
});

test("the real client sends the wire format phoenixd expects and reads its envelope", async (t) => {
  const { PhoenixClient } = await import("../src/ui/api.ts");
  const urls = [];
  const realFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = realFetch; });
  globalThis.fetch = async (url) => {
    urls.push(new URL(url));
    const u = new URL(url);
    const cursor = u.searchParams.get("cursor");
    if (cursor && u.searchParams.get("offset")) return new Response(JSON.stringify({ error: "use either cursor or offset" }), { status: 400 });
    const start = cursor ? Number(cursor.slice(1)) : 0;
    const data = cursor === null ? rows.slice(0, 2).map((r) => ({ id: r.id, name: r.name }))
      : { items: rows.slice(start, start + 2).map((r) => ({ id: r.id, name: r.name })), nextCursor: start + 2 < rows.length ? "k" + (start + 2) : null };
    return new Response(JSON.stringify({ status: "success", data }), { status: 200, headers: { "content-type": "application/json" } });
  };
  const client = new PhoenixClient(server, "");
  const seen = [];
  for (let offset = 0, more = true; more;) {
    const page = await listPage(client, { limit: 2, offset });
    seen.push(...page.items.map((i) => i.id));
    offset += page.items.length;
    more = page.hasMore;
  }
  assert.deepEqual(seen, rows.map((r) => r.id));
  assert.deepEqual(urls.map((u) => [u.searchParams.get("cursor"), u.searchParams.has("offset")]), [["", false], ["k2", false], ["k4", false]]);
});

test("a client without keyset paging (tests, older builds) pages by offset", async () => {
  const calls = [];
  const client = { items: async (q) => { calls.push(q); return rows.slice(q.offset, q.offset + q.limit); } };
  const page = await listPage(client, { limit: 2, offset: 4 });
  assert.deepEqual(page, { items: [rows[4]], hasMore: false });
  assert.equal(calls[0].cursor, undefined);
});

test("folder pages take hasMore from the cursor", async () => {
  const lib = new OfflineLibrary(server, memory());
  const client = keysetServer(rows.slice(0, 4));
  const first = await loadFolderPage(lib, client, "f", { limit: 2, offset: 0 });
  const second = await loadFolderPage(lib, client, "f", { limit: 2, offset: 2 });
  assert.equal(first.hasMore, true);
  assert.equal(second.hasMore, false, "a full last page is the end");
  assert.deepEqual(client.calls.map((c) => c.cursor), ["", "k2"]);
});

test("pinning pages a folder by cursor, or by offset on an older phoenixd", async () => {
  const many = Array.from({ length: 250 }, (_, n) => item("p" + n));
  const cache = () => {
    const files = new Set();
    return { files, hasCacheFile: async (p) => files.has(p), deleteCacheFile: async (p) => files.delete(p),
      downloadToCache: async (_url, _token, p) => { files.add(p); return 1; } };
  };
  const keyset = keysetServer(many);
  const a = cache();
  await new OfflineLibrary(server, memory()).pinFolderOffline("f", keyset, undefined, a);
  assert.deepEqual(keyset.calls.map((c) => c.cursor), ["", "k120", "k240"]);
  assert.equal(a.files.size, 500);

  const legacy = keysetServer(many);
  delete legacy.itemsPage;
  const b = cache();
  await new OfflineLibrary(server, memory()).pinFolderOffline("f", legacy, undefined, b);
  assert.deepEqual(legacy.calls, [{ offset: 0 }, { offset: 120 }, { offset: 240 }]);
  assert.equal(b.files.size, 500);
});
