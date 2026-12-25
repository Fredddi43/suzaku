import assert from "node:assert/strict";
import test from "node:test";

import { MAX_PERSISTED_ETAG_BYTES, NetworkError, PhoenixClient } from "../src/ui/api.ts";
import { HealthReachabilityGate, runStagedConnect } from "../src/ui/connectionHealth.ts";
import { SuzakuApiError, normalizeFolders } from "../src/ui/protocol.ts";

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

test("runStagedConnect transitions online on /health + listPage while library/info is still slow", async () => {
  const dir = Promise.withResolvers();
  const events = [];

  const outcomePromise = runStagedConnect({
    loadHealth: async () => ({ ok: true, service: "suzakud", version: "0.4.0", epoch: 1 }),
    loadFirstPage: async () => [
      {
        id: "ITEM_1",
        name: "alpha",
        ext: "jpg",
        kind: "image",
        size: 1,
        width: 100,
        height: 100,
        star: 0,
        tags: [],
        folders: [],
        url: "",
        annotation: "",
        palettes: [],
        favourite: false,
        seen: false,
      },
    ],
    loadDirectory: () => dir.promise,
    onFastOnline: ({ health, items }) => {
      events.push({ kind: "fast-online", version: health.version, count: items.length });
    },
    onDirectory: ({ folders, stats }) => {
      events.push({ kind: "directory", folders: folders.length, total: stats.totalItems });
    },
  });

  await tick();
  // Online immediately after /health + first page, BEFORE library/info resolves.
  assert.deepEqual(events, [{ kind: "fast-online", version: "0.4.0", count: 1 }]);

  dir.resolve({
    stats: { name: "Main", totalItems: 1_510_496, folderCount: 1, tagGroupCount: 0 },
    folders: [
      {
        id: "F1",
        name: "Root",
        parent: null,
        parentId: null,
        itemCount: 1,
        recursiveItemCount: 1,
        childCount: 0,
        modifiedAt: 0,
      },
    ],
  });

  const outcome = await outcomePromise;
  assert.equal(outcome.kind, "complete");
  assert.deepEqual(events, [
    { kind: "fast-online", version: "0.4.0", count: 1 },
    { kind: "directory", folders: 1, total: 1_510_496 },
  ]);
});

test("slow or timed-out library/info while /health succeeds NEVER commits offline", async () => {
  let status = "connecting";
  let deferredCalls = 0;
  let healthChecks = 0;

  const outcome = await runStagedConnect({
    loadHealth: async () => {
      healthChecks += 1;
      return { ok: true, service: "suzakud", version: "0.4.0", epoch: 1 };
    },
    loadFirstPage: async () => [
      {
        id: "ITEM_FAST",
        name: "fast",
        ext: "png",
        kind: "image",
        size: 1,
        width: 100,
        height: 100,
        star: 0,
        tags: [],
        folders: [],
        url: "",
        annotation: "",
        palettes: [],
        favourite: false,
        seen: false,
      },
    ],
    loadDirectory: async () => {
      throw new NetworkError("Could not reach the server: the server did not answer in time");
    },
    onFastOnline: () => {
      status = "connected";
    },
    onDirectory: () => {
      throw new Error("should not call onDirectory on timeout");
    },
    onDirectoryDeferred: () => {
      deferredCalls += 1;
    },
  });

  assert.equal(outcome.kind, "deferred_directory");
  assert.equal(status, "connected");
  assert.equal(deferredCalls, 1);
  assert.equal(healthChecks, 2);
});

test("directory timeout when /health ALSO fails rejects so caller commits offline", async () => {
  let healthCalls = 0;
  let status = "connecting";

  await assert.rejects(
    () =>
      runStagedConnect({
        loadHealth: async () => {
          healthCalls += 1;
          if (healthCalls === 1) return { ok: true, service: "suzakud", version: "0.4.0", epoch: 1 };
          throw new NetworkError("Could not reach the server: this phone is offline");
        },
        loadFirstPage: async () => [],
        loadDirectory: async () => {
          await tick();
          throw new NetworkError("Could not reach the server: the server did not answer in time");
        },
        onFastOnline: () => {
          status = "connected";
        },
        onDirectory: () => {},
      }),
    (error) => error instanceof NetworkError,
  );
  assert.equal(status, "connected");
  assert.equal(healthCalls, 2);
});

test("directory 401 unauthorized propagates immediately instead of staying silently deferred", async () => {
  await assert.rejects(
    () =>
      runStagedConnect({
        loadHealth: async () => ({ ok: true, service: "suzakud", version: "0.4.0", epoch: 1 }),
        loadFirstPage: async () => [],
        loadDirectory: async () => {
          throw new SuzakuApiError("unauthorized: check the bearer token", 401);
        },
        onFastOnline: () => {},
        onDirectory: () => {},
      }),
    (error) => error instanceof SuzakuApiError && error.status === 401,
  );
});

test("HealthReachabilityGate coalesces probes AND delivers outcomes to every coalesced caller", async () => {
  const gate = new HealthReachabilityGate();
  let probes = 0;
  const reachableCallers = [];
  const offlineCallers = [];
  const probe1 = Promise.withResolvers();

  const err1 = new NetworkError("timeout 1");
  const err2 = new NetworkError("timeout 2");
  const probeHealth = () => {
    probes += 1;
    return probe1.promise;
  };

  const p1 = gate.reportNetworkError(err1, probeHealth, {
    onOffline: () => offlineCallers.push("c1"),
    onReachable: () => reachableCallers.push("c1"),
  });
  const p2 = gate.reportNetworkError(err2, probeHealth, {
    onOffline: () => offlineCallers.push("c2"),
    onReachable: () => reachableCallers.push("c2"),
  });

  probe1.resolve({ ok: true, service: "suzakud", version: "0.4.0", epoch: 1 });
  const [r1, r2] = await Promise.all([p1, p2]);
  assert.equal(r1, false);
  assert.equal(r2, false);
  assert.equal(probes, 1, "concurrent errors must share one /health probe");
  assert.deepEqual(reachableCallers, ["c1", "c2"], "EVERY coalesced caller must receive onReachable");
  assert.deepEqual(offlineCallers, [], "must NEVER commit offline when /health answers ok:true");

  // Coalesced offline delivery: both callers receive their own onOffline callback.
  const probe2 = Promise.withResolvers();
  const o1 = gate.reportNetworkError(err1, () => probe2.promise, {
    onOffline: (e) => offlineCallers.push(`o1:${e.message}`),
  });
  const o2 = gate.reportNetworkError(err2, () => probe2.promise, {
    onOffline: (e) => offlineCallers.push(`o2:${e.message}`),
  });
  probe2.reject(new NetworkError("offline"));
  const [or1, or2] = await Promise.all([o1, o2]);
  assert.equal(or1, true);
  assert.equal(or2, true);
  assert.deepEqual(offlineCallers, ["o1:timeout 1", "o2:timeout 2"]);

  // Stale probe cancelled by markOnline() must NOT invoke either callback.
  const staleGate = Promise.withResolvers();
  const stalePromise = gate.reportNetworkError(err1, () => staleGate.promise, {
    onOffline: () => offlineCallers.push("stale"),
    onReachable: () => reachableCallers.push("stale"),
  });
  gate.markOnline();
  staleGate.reject(new NetworkError("stale timeout"));
  assert.equal(await stalePromise, false);
  assert.equal(offlineCallers.includes("stale"), false);
  assert.equal(reachableCallers.includes("stale"), false);
});

test("normalizeFolders handles compact mobile=1 entries (with icon) without children/parent/imageCount bloat", () => {
  const compact = [
    {
      id: "ROOT",
      name: "Illustrations",
      numericId: 1,
      childCount: 2,
      itemCount: 3,
      recursiveItemCount: 15,
      unseenCount: 2,
      pinned: true,
      icon: "star",
      coverItemId: "ITM001",
      modificationTime: 1700000000000,
    },
    {
      id: "LEAF",
      name: "Sketches",
      numericId: 2,
      parentId: "ROOT",
      itemCount: 12,
      coverItemId: "ITM002",
    },
    {
      id: "EMPTY",
      name: "Empty",
      numericId: 3,
      parentId: "ROOT",
    },
    {
      id: "VAULT",
      name: "Private",
      numericId: 4,
      isLocked: true,
      isPasswordProtected: true,
      passwordTips: "hint",
    },
  ];

  const folders = normalizeFolders(compact);
  assert.equal(folders.length, 4);

  assert.equal(folders[0].id, "ROOT");
  assert.equal(folders[0].name, "Illustrations");
  assert.equal(folders[0].numericId, 1);
  assert.equal(folders[0].parent, null);
  assert.equal(folders[0].parentId, null);
  assert.equal(folders[0].itemCount, 3);
  assert.equal(folders[0].recursiveItemCount, 15);
  assert.equal(folders[0].unseenCount, 2);
  assert.equal(folders[0].childCount, 2);
  assert.equal(folders[0].coverItemId, "ITM001");
  assert.equal(folders[0].pinned, true);
  assert.equal(folders[0].modifiedAt, 1700000000000);

  // Leaf folder inherits recursiveItemCount = itemCount, childCount = 0, pinned = false, parent = parentId.
  assert.equal(folders[1].parent, "ROOT");
  assert.equal(folders[1].parentId, "ROOT");
  assert.equal(folders[1].itemCount, 12);
  assert.equal(folders[1].recursiveItemCount, 12);
  assert.equal(folders[1].childCount, 0);
  assert.equal(folders[1].pinned, false);
  assert.equal(folders[1].coverItemId, "ITM002");

  // Empty folder defaults counts to 0 and coverItemId to undefined.
  assert.equal(folders[2].itemCount, 0);
  assert.equal(folders[2].recursiveItemCount, 0);
  assert.equal(folders[2].childCount, 0);
  assert.equal(folders[2].coverItemId, undefined);
  assert.equal(folders[2].pinned, false);

  // Locked folder preserves protection flags and tips while zeroing counts.
  assert.equal(folders[3].isLocked, true);
  assert.equal(folders[3].isPasswordProtected, true);
  assert.equal(folders[3].passwordTips, "hint");
  assert.equal(folders[3].itemCount, 0);
  assert.equal(folders[3].coverItemId, undefined);
});

test("PhoenixClient purges legacy oversized KV ETag entries on load and on 304 without stalling JSON.parse", async (t) => {
  const kv = new Map();
  let setCalls = 0;
  const removedKeys = [];
  const etagStore = {
    getString: (k) => kv.get(k),
    set: (k, v) => {
      setCalls += 1;
      kv.set(k, v);
    },
    remove: (k) => {
      removedKeys.push(k);
      kv.delete(k);
    },
  };
  const originalFetch = globalThis.fetch;
  t.after(() => {
    globalThis.fetch = originalFetch;
  });

  const base = "http://127.0.0.1:47120";
  const storageKey = `etag/${encodeURIComponent(base)}/${encodeURIComponent("library:mobile")}`;
  // 1. Seed a legacy >2 MiB KV blob (intentionally invalid JSON to prove JSON.parse is never called!).
  kv.set(storageKey, "X".repeat(MAX_PERSISTED_ETAG_BYTES + 128));

  const hugeFolders = Array.from({ length: 4_500 }, (_, i) => ({
    id: `F${i}`,
    name: `Folder ${i}`,
    numericId: i + 1,
    itemCount: 1,
  }));
  const etag = 'W/"huge-1"';
  const inmSeen = [];

  globalThis.fetch = async (url, init = {}) => {
    const parsed = new URL(String(url));
    if (parsed.pathname === "/api/library/info") {
      const inm = init.headers?.["If-None-Match"] ?? null;
      inmSeen.push(inm);
      if (inm === etag) {
        return { ok: false, status: 304, headers: new Headers({ ETag: etag }) };
      }
      return new Response(
        JSON.stringify({
          status: "success",
          data: { name: "Huge", totalItems: 1_500_000, mobileDirectory: true, folders: hugeFolders },
        }),
        { status: 200, headers: { "Content-Type": "application/json", ETag: etag } },
      );
    }
    throw new Error(`unexpected ${parsed.pathname}`);
  };

  const client = new PhoenixClient(base, "tok", etagStore);
  const first = await client.fetchDirectory();
  assert.equal(first.folders.length, 4_500);
  assert.equal(setCalls, 0, "oversized directory must NOT write to synchronous KV storage");
  assert.equal(kv.has(storageKey), false, "pre-existing oversized KV entry must be purged immediately");
  assert.ok(removedKeys.includes(storageKey));

  // 2. Re-inject a stale KV entry and trigger a 304 from the in-memory ETag cache:
  //    `!allowPersist` must STILL purge the KV entry even on 304 Not Modified!
  kv.set(storageKey, '{"etag":"W/\\"stale\\"","value":{}}');
  const second = await client.fetchDirectory();
  assert.equal(second.folders.length, 4_500);
  assert.deepEqual(inmSeen, [null, etag]);
  assert.equal(kv.has(storageKey), false, "non-persistable entry must be purged from KV even on 304");
});
