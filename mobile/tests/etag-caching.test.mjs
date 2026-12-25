import assert from "node:assert/strict";
import test from "node:test";

import { PhoenixClient } from "../src/ui/api.ts";
import { SuzakuApiError } from "../src/ui/protocol.ts";

const BASE = "http://127.0.0.1:47120";

function folderRow(id, name, count = 1) {
  return {
    id,
    name,
    parent: null,
    parentId: null,
    childCount: 0,
    imageCount: count,
    itemCount: count,
    recursiveItemCount: count,
    modificationTime: 1000,
  };
}

function directoryPayload(overrides = {}) {
  return {
    status: "success",
    data: {
      name: "Studio",
      totalItems: 42,
      totalTags: 12,
      mobileDirectory: true,
      mobileSearchVersion: 2,
      listDeltaVersion: 1,
      batchStatusVersion: 1,
      imageCopyFormats: ["jpeg", "png"],
      removeLocation: true,
      folders: [folderRow("F1", "Characters", 42)],
      tagGroups: [{ id: "1", name: "Style", color: "#ff0000", tags: ["anime"] }],
      ...overrides,
    },
  };
}

test("snapshot caches ETag, sends If-None-Match on reconnect/poll, handles 304 and refreshes on new ETag", async (t) => {
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });

  const infoCalls = [];
  let currentEtag = 'W/"boot1-lib-m1-1-1-0"';
  let currentPayload = directoryPayload();
  let jsonCallsOn304 = 0;

  globalThis.fetch = async (url, init = {}) => {
    const parsed = new URL(String(url));
    if (parsed.pathname === "/health") {
      return Response.json({ ok: true, service: "suzakud", version: "0.1.0", epoch: 1 });
    }
    if (parsed.pathname === "/api/item/list") {
      return Response.json({ status: "success", data: [] });
    }
    if (parsed.pathname === "/api/library/info") {
      const inm = init.headers?.["If-None-Match"] ?? null;
      infoCalls.push({ query: parsed.search, ifNoneMatch: inm, auth: init.headers?.Authorization });
      if (inm === currentEtag) {
        return {
          ok: false,
          status: 304,
          headers: new Headers({ ETag: currentEtag, "Cache-Control": "private, no-cache" }),
          json: async () => {
            jsonCallsOn304++;
            throw new SyntaxError("Unexpected end of JSON input");
          },
        };
      }
      return new Response(JSON.stringify(currentPayload), {
        status: 200,
        headers: {
          "Content-Type": "application/json",
          ETag: currentEtag,
          "Cache-Control": "private, no-cache",
        },
      });
    }
    throw new Error(`unexpected fetch: ${url}`);
  };

  const client = new PhoenixClient(BASE, "tok-123");

  // 1. Initial connect: no If-None-Match sent; full payload normalized and cached.
  const first = await client.snapshot(20);
  assert.equal(infoCalls.length, 1);
  assert.equal(infoCalls[0].query, "?mobile=1");
  assert.equal(infoCalls[0].ifNoneMatch, null);
  assert.equal(infoCalls[0].auth, "Bearer tok-123");
  assert.equal(first.stats.name, "Studio");
  assert.equal(first.stats.totalItems, 42);
  assert.equal(first.folders.length, 1);
  assert.equal(first.folders[0].id, "F1");

  // 2. Unchanged reconnect/recovery poll: sends cached If-None-Match, gets 304 without parsing JSON.
  const second = await client.snapshot(20);
  assert.equal(infoCalls.length, 2);
  assert.equal(infoCalls[1].ifNoneMatch, 'W/"boot1-lib-m1-1-1-0"');
  assert.equal(jsonCallsOn304, 0);
  assert.deepEqual(second.stats, first.stats);
  assert.deepEqual(second.folders, first.folders);

  // 3. Server library changes (new epoch / new boot ETag): receives 200 OK and updates cache.
  currentEtag = 'W/"boot1-lib-m1-2-2-0"';
  currentPayload = directoryPayload({
    totalItems: 43,
    folders: [folderRow("F1", "Characters", 42), folderRow("F2", "Environments", 1)],
  });
  const third = await client.snapshot(20);
  assert.equal(infoCalls.length, 3);
  assert.equal(infoCalls[2].ifNoneMatch, 'W/"boot1-lib-m1-1-1-0"');
  assert.equal(third.stats.totalItems, 43);
  assert.equal(third.folders.length, 2);
  assert.equal(third.folders[1].name, "Environments");

  // 4. Subsequent poll sends the updated ETag and gets 304 with the refreshed data.
  const fourth = await client.snapshot(20);
  assert.equal(infoCalls.length, 4);
  assert.equal(infoCalls[3].ifNoneMatch, 'W/"boot1-lib-m1-2-2-0"');
  assert.equal(fourth.stats.totalItems, 43);
  assert.equal(fourth.folders.length, 2);
});

test("libraryInfo(), folders(), and snapshot() keep separate ETag caches and support legacy fallback", async (t) => {
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });

  const calls = [];
  const etags = {
    "/api/library/info?mobile=1": 'W/"boot1-lib-m1-1-1-0"',
    "/api/library/info": 'W/"boot1-lib-m0-1-1-0"',
    "/api/folder/list": 'W/"boot1-folders-1-1"',
  };

  globalThis.fetch = async (url, init = {}) => {
    const parsed = new URL(String(url));
    const key = parsed.pathname + parsed.search;
    const inm = init.headers?.["If-None-Match"] ?? null;
    calls.push({ key, inm });

    if (parsed.pathname === "/health") {
      return Response.json({ ok: true });
    }
    if (parsed.pathname === "/api/item/list") {
      return Response.json({ status: "success", data: [] });
    }
    if (inm && inm === etags[key]) {
      return { ok: false, status: 304, headers: { etag: etags[key] } };
    }
    if (key === "/api/library/info?mobile=1") {
      // Simulate legacy desktop where mobileDirectory is false -> snapshot falls back to /api/folder/list.
      return new Response(
        JSON.stringify(directoryPayload({ mobileDirectory: false, folders: undefined })),
        { status: 200, headers: { "Content-Type": "application/json", ETag: etags[key] } },
      );
    }
    if (key === "/api/library/info") {
      return new Response(
        JSON.stringify(directoryPayload({ name: "BasicView", totalItems: 99 })),
        { status: 200, headers: { "Content-Type": "application/json", ETag: etags[key] } },
      );
    }
    if (key === "/api/folder/list") {
      return new Response(
        JSON.stringify({ status: "success", data: [folderRow("LEGACY1", "Legacy Folder", 7)] }),
        { status: 200, headers: { "Content-Type": "application/json", ETag: etags[key] } },
      );
    }
    throw new Error(`unexpected fetch: ${url}`);
  };

  const client = new PhoenixClient(BASE, "");

  // Snapshot on legacy daemon populates both library:mobile and folders caches.
  const snap1 = await client.snapshot(10);
  assert.equal(snap1.folders.length, 1);
  assert.equal(snap1.folders[0].id, "LEGACY1");

  // Basic libraryInfo() does NOT send mobile=1's ETag.
  const info1 = await client.libraryInfo();
  assert.equal(info1.name, "BasicView");
  assert.equal(info1.totalItems, 99);
  const basicFirst = calls.find((c) => c.key === "/api/library/info");
  assert.equal(basicFirst.inm, null);

  // Second snapshot() sends matching ETags for BOTH /api/library/info?mobile=1 and /api/folder/list -> both 304.
  const snap2 = await client.snapshot(10);
  assert.equal(snap2.stats.name, "Studio");
  assert.equal(snap2.folders[0].id, "LEGACY1");

  // Second libraryInfo() sends its own ETag and gets 304.
  const info2 = await client.libraryInfo();
  assert.equal(info2.name, "BasicView");

  const mobileCalls = calls.filter((c) => c.key === "/api/library/info?mobile=1");
  const folderCalls = calls.filter((c) => c.key === "/api/folder/list");
  const basicCalls = calls.filter((c) => c.key === "/api/library/info");
  assert.equal(mobileCalls[1].inm, etags["/api/library/info?mobile=1"]);
  assert.equal(folderCalls[1].inm, etags["/api/folder/list"]);
  assert.equal(basicCalls[1].inm, etags["/api/library/info"]);
});

test("conditional GET handles servers without ETags, unexpected 304, and server errors without poisoning cache", async (t) => {
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });

  const client = new PhoenixClient(BASE, "");

  // 1. Unexpected 304 when nothing is cached throws SuzakuApiError(304).
  globalThis.fetch = async () => ({ ok: false, status: 304, headers: new Headers() });
  await assert.rejects(
    () => client.folders(),
    (error) => error instanceof SuzakuApiError && error.status === 304,
  );

  // 2. Populate cache with an ETag.
  const sentHeaders = [];
  let mode = "with-etag";
  globalThis.fetch = async (_url, init = {}) => {
    sentHeaders.push(init.headers?.["If-None-Match"] ?? null);
    if (mode === "with-etag") {
      return new Response(
        JSON.stringify({ status: "success", data: [folderRow("F1", "Alpha", 3)] }),
        { status: 200, headers: { "Content-Type": "application/json", ETag: 'W/"e1"' } },
      );
    }
    if (mode === "server-error") {
      return new Response(JSON.stringify({ status: "error", error: "busy" }), {
        status: 503,
        headers: { "Content-Type": "application/json" },
      });
    }
    if (mode === "304-no-etag") {
      // Proxy stripped ETag on 304: keep existing ETag and cached value.
      return { ok: false, status: 304, headers: new Headers() };
    }
    // Proxy / older daemon stopped sending ETag on 200: drop stale ETag from cache.
    return Response.json({ status: "success", data: [folderRow("F2", "Beta", 5)] });
  };

  const first = await client.folders();
  assert.equal(first[0].id, "F1");
  assert.equal(sentHeaders[0], null);

  // 3. Transient 503 does not poison the cached ETag.
  mode = "server-error";
  await assert.rejects(
    () => client.folders(),
    (error) => error instanceof SuzakuApiError && error.status === 503,
  );
  assert.equal(sentHeaders[1], 'W/"e1"');

  // 4. Subsequent 304 (even without ETag header on the 304) still returns cached F1.
  mode = "304-no-etag";
  const recovered = await client.folders();
  assert.equal(sentHeaders[2], 'W/"e1"');
  assert.equal(recovered[0].id, "F1");

  // 5. Response without ETag updates data and drops the stale ETag so the next call sends none.
  mode = "no-etag";
  const downgraded = await client.folders();
  assert.equal(sentHeaders[3], 'W/"e1"');
  assert.equal(downgraded[0].id, "F2");

  await client.folders();
  assert.equal(sentHeaders[4], null);
});

test("persisted ETag store serves 304 on cold restart and snapshot runs /health in parallel", async (t) => {
  const storeMap = new Map();
  const etagStore = {
    getString: (k) => storeMap.get(k),
    set: (k, v) => { storeMap.set(k, v); },
    remove: (k) => { storeMap.delete(k); },
  };
  const originalFetch = globalThis.fetch;
  t.after(() => { globalThis.fetch = originalFetch; });

  let resolveHealth;
  let sawLibraryBeforeHealth = false;
  let healthResolved = false;
  let infoCalls = 0;

  globalThis.fetch = async (url, init) => {
    const u = new URL(String(url));
    if (u.pathname === "/health") {
      return new Promise((resolve) => {
        resolveHealth = () => {
          healthResolved = true;
          resolve(Response.json({ ok: true, version: "0.1.0", library: "Demo" }));
        };
      });
    }
    if (u.pathname === "/api/library/info") {
      infoCalls++;
      if (!healthResolved) sawLibraryBeforeHealth = true;
      const inm = init?.headers?.["If-None-Match"] ?? null;
      if (inm === 'W/"cold-1"') {
        return { ok: false, status: 304, headers: new Headers({ ETag: 'W/"cold-1"' }) };
      }
      return new Response(
        JSON.stringify({
          status: "success",
          data: {
            totalItems: 1,
            mobileDirectory: true,
            folders: [folderRow("F1", "Alpha", 1)],
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json", ETag: 'W/"cold-1"' } },
      );
    }
    if (u.pathname === "/api/item/list") {
      return Response.json({ status: "success", data: { items: [], nextCursor: null } });
    }
    throw new Error(`unexpected ${u.pathname}`);
  };

  // Cold start 1: /health, /api/library/info, and /api/item/list start in parallel.
  const firstClient = new PhoenixClient(BASE, "tok", etagStore);
  const snapPromise = firstClient.snapshot(20);
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(sawLibraryBeforeHealth, true, "/api/library/info should launch concurrently with /health");
  resolveHealth();
  const snap1 = await snapPromise;
  assert.equal(snap1.folders[0].id, "F1");
  assert.equal(infoCalls, 1);

  // Cold restart with a brand new PhoenixClient backed by the same etagStore gets 304.
  healthResolved = false;
  const secondClient = new PhoenixClient(BASE, "tok", etagStore);
  const snap2Promise = secondClient.snapshot(20);
  await new Promise((r) => setTimeout(r, 10));
  resolveHealth();
  const snap2 = await snap2Promise;
  assert.equal(snap2.folders[0].id, "F1");
  assert.equal(infoCalls, 2);
});
