// Unit tests for Track 4:
// - Transient offline retry & OfflineGraceController (no 1s offline flash; genuine offline & 401/5xx surface cleanly)
// - mediaBytes in-flight deduplication, cache-miss fast-path + NetworkError fallback, O(1) recent thumbnail LRU, pool limits
// - Scroll-direction-aware grid thumbnail prefetch range calculation & bounded throttled GridPrefetcher

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  EPHEMERAL_THUMBNAIL_LOADER_LIMIT,
  NetworkError,
  ORIGINAL_LOADER_LIMIT,
  RECENT_THUMBNAIL_LIMIT,
  SuzakuApiError,
  THUMBNAIL_LOADER_LIMIT,
  TransferFailure,
  deleteCachedThumbnails,
  flushRecentThumbnailCache,
  isRecentThumbnail,
  mediaBytes,
  mediaPath,
  pinnedFolderSubtreeIds,
  prefetchThumbnailBytes,
  resetRecentThumbnailCache,
  setMediaDiskHints,
  touchThumbnail,
} from "../src/ui/api.ts";
import { storage } from "../src/ui/storage.ts";
import {
  OFFLINE_GRACE_MS,
  OfflineGraceController,
  TRANSIENT_RETRY_DELAYS_MS,
  isTransientNetworkError,
  retryTransientNetwork,
} from "../src/ui/connectionHealth.ts";
import { monthSections } from "../src/ui/gridLayout.ts";
import {
  DEFAULT_PREFETCH_CONCURRENCY,
  GridPrefetcher,
  computePrefetchItemIds,
  indexWallRowOffsets,
} from "../src/ui/gridPrefetch.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");
const readNativeIos = (rel) => readFileSync(new URL(`../Modules/SuzakuNative/ios/${rel}`, import.meta.url), "utf8");

function makeItem(n, overrides = {}) {
  return {
    id: `item-${n}`,
    name: `Photo ${n}`,
    ext: "jpg",
    kind: "image",
    size: 2048,
    width: 1200,
    height: 800,
    star: 0,
    favourite: false,
    seen: false,
    trashed: false,
    tags: [],
    folders: ["f1"],
    palettes: [],
    url: "",
    annotation: "",
    createdAt: 1_700_000_000_000 + n * 1000,
    modifiedAt: 1_700_000_000_000 + n * 1000,
    ...overrides,
  };
}

function makeFakeClock() {
  let current = 1_000;
  let nextId = 1;
  const timers = new Map();
  return {
    now: () => current,
    setTimer: (fn, ms) => {
      const id = nextId++;
      timers.set(id, { at: current + ms, fn });
      return id;
    },
    clearTimer: (id) => {
      timers.delete(id);
    },
    pendingCount: () => timers.size,
    advance: (ms) => {
      current += ms;
      for (;;) {
        let earliest = null;
        for (const [id, entry] of timers) {
          if (entry.at <= current && (!earliest || entry.at < earliest.entry.at)) {
            earliest = { id, entry };
          }
        }
        if (!earliest) break;
        timers.delete(earliest.id);
        earliest.entry.fn();
      }
    },
  };
}

/* ---------------------------------------------------------------------------------------
 * 1. Transient network retry & offline grace period
 * ------------------------------------------------------------------------------------- */

test("isTransientNetworkError classifies NetworkError separately from TransferFailure and HTTP API errors", () => {
  assert.equal(isTransientNetworkError(new NetworkError("the connection dropped")), true);
  assert.equal(isTransientNetworkError(new TransferFailure("upload failed")), false);
  assert.equal(isTransientNetworkError(new SuzakuApiError("unauthorized", 401)), false);
  assert.equal(isTransientNetworkError(new SuzakuApiError("server error", 500)), false);
  assert.equal(isTransientNetworkError(new Error("generic")), false);
});

test("retryTransientNetwork recovers silently from transient 1s network hiccups with configured backoff", async () => {
  const slept = [];
  let attempts = 0;
  const result = await retryTransientNetwork(
    async () => {
      attempts++;
      if (attempts <= 2) {
        throw new NetworkError(attempts === 1 ? "Could not reach the server: the connection dropped" : "Could not reach the server: this phone is offline");
      }
      return "ok";
    },
    {
      sleep: async (ms) => { slept.push(ms); },
    },
  );
  assert.equal(result, "ok");
  assert.equal(attempts, 3);
  assert.deepEqual(slept, [...TRANSIENT_RETRY_DELAYS_MS]);
});

test("retryTransientNetwork caps total elapsed time so a slow timeout does not sleep or retry", async () => {
  let fakeNow = 10_000;
  let attempts = 0;
  let slept = 0;
  await assert.rejects(
    retryTransientNetwork(
      async () => {
        attempts++;
        // Simulate a 20s TCP blackhole timeout on attempt 0.
        fakeNow += 20_000;
        throw new NetworkError("Could not reach the server: the server did not answer in time");
      },
      {
        now: () => fakeNow,
        maxElapsedMs: OFFLINE_GRACE_MS,
        sleep: async (ms) => {
          slept += ms;
          fakeNow += ms;
        },
      },
    ),
    NetworkError,
  );
  assert.equal(attempts, 1, "a 20s timeout must not be retried");
  assert.equal(slept, 0, "must not sleep once elapsed + nextDelay >= maxElapsedMs");

  // Fast wake-up errors (50ms each) fit both [350, 900] retries within 2000ms budget.
  fakeNow = 10_000;
  let fastAttempts = 0;
  const fastDelays = [];
  const recovered = await retryTransientNetwork(
    async () => {
      fastAttempts++;
      fakeNow += 50;
      if (fastAttempts <= 2) throw new NetworkError("the connection dropped");
      return "recovered";
    },
    {
      now: () => fakeNow,
      maxElapsedMs: OFFLINE_GRACE_MS,
      sleep: async (ms) => {
        fastDelays.push(ms);
        fakeNow += ms;
      },
    },
  );
  assert.equal(recovered, "recovered");
  assert.equal(fastAttempts, 3);
  assert.deepEqual(fastDelays, [350, 900]);

  // Medium latency (1200ms on attempt 0): fits 350ms retry (1550 < 2000), skips 900ms retry (1550+50+900 >= 2000).
  fakeNow = 10_000;
  let medAttempts = 0;
  const medDelays = [];
  await assert.rejects(
    retryTransientNetwork(
      async () => {
        medAttempts++;
        fakeNow += medAttempts === 1 ? 1_200 : 50;
        throw new NetworkError("the connection dropped");
      },
      {
        now: () => fakeNow,
        maxElapsedMs: OFFLINE_GRACE_MS,
        sleep: async (ms) => {
          medDelays.push(ms);
          fakeNow += ms;
        },
      },
    ),
    NetworkError,
  );
  assert.equal(medAttempts, 2);
  assert.deepEqual(medDelays, [350]);
});

test("retryTransientNetwork never retries 401 auth errors, 5xx errors, or TransferFailure", async () => {
  for (const err of [
    new SuzakuApiError("unauthorized", 401),
    new SuzakuApiError("forbidden", 403),
    new SuzakuApiError("internal server error", 500),
    new TransferFailure("upload interrupted"),
  ]) {
    let attempts = 0;
    await assert.rejects(
      retryTransientNetwork(
        async () => {
          attempts++;
          throw err;
        },
        { sleep: async () => assert.fail("should not sleep on non-transient error") },
      ),
      (caught) => caught === err,
    );
    assert.equal(attempts, 1);
  }
});

test("retryTransientNetwork cancels cleanly when superseded by a newer generation or abort signal", async () => {
  let alive = true;
  let attempts = 0;
  await assert.rejects(
    retryTransientNetwork(
      async () => {
        attempts++;
        throw new NetworkError("the connection dropped");
      },
      {
        isCurrent: () => alive,
        sleep: async () => { alive = false; },
      },
    ),
    NetworkError,
  );
  assert.equal(attempts, 1, "must not fire a second network attempt after generation changed");

  const controller = new AbortController();
  let abortAttempts = 0;
  await assert.rejects(
    retryTransientNetwork(
      async () => {
        abortAttempts++;
        throw new NetworkError("the connection dropped");
      },
      {
        signal: controller.signal,
        sleep: async () => { controller.abort(); },
      },
    ),
    NetworkError,
  );
  assert.equal(abortAttempts, 1);
});

test("OfflineGraceController suppresses <2s transient drops when recovery succeeds, but surfaces genuine offline", () => {
  const clock = makeFakeClock();
  const committed = [];
  const grace = new OfflineGraceController({
    graceMs: OFFLINE_GRACE_MS,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    onCommitOffline: (session, error) => committed.push({ session, error }),
  });

  const sessionA = { id: "a" };
  const err1 = new NetworkError("Could not reach the server: the connection dropped");
  const first = grace.noteTransientFailure(sessionA, err1);
  assert.equal(first.committed, false);
  assert.equal(first.remainingMs, OFFLINE_GRACE_MS);
  assert.equal(grace.isPending(sessionA), true);

  // Another transient error at +800ms does not reset the grace deadline.
  clock.advance(800);
  const err2 = new NetworkError("Could not reach the server: this phone is offline");
  const second = grace.noteTransientFailure(sessionA, err2);
  assert.equal(second.committed, false);
  assert.equal(second.remainingMs, OFFLINE_GRACE_MS - 800);

  // Recovery at +1100ms cancels the timer cleanly: offline is NEVER committed.
  clock.advance(300);
  grace.recordSuccess(sessionA);
  assert.equal(grace.isPending(sessionA), false);
  assert.equal(clock.pendingCount(), 0);
  clock.advance(5_000);
  assert.equal(committed.length, 0);

  // Genuine sustained offline: commits at exactly OFFLINE_GRACE_MS with the latest error.
  grace.noteTransientFailure(sessionA, err1);
  clock.advance(OFFLINE_GRACE_MS - 1);
  assert.equal(committed.length, 0);
  clock.advance(1);
  assert.equal(committed.length, 1);
  assert.strictEqual(committed[0].session, sessionA);
  assert.strictEqual(committed[0].error, err1);
});

test("OfflineGraceController accounts for retry elapsedMs and cancels cleanly on session switch", () => {
  const clock = makeFakeClock();
  const committed = [];
  const grace = new OfflineGraceController({
    graceMs: 2_000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    onCommitOffline: (session, error) => committed.push({ session, error }),
  });

  const sessionA = { id: "a" };
  const sessionB = { id: "b" };
  const err = new NetworkError("this phone is offline");

  // 1250ms already spent in silent retries -> only 750ms of grace remains.
  const res = grace.noteTransientFailure(sessionA, err, 1_250);
  assert.equal(res.committed, false);
  assert.equal(res.remainingMs, 750);

  // Switching to sessionB before sessionA's timer fires cancels sessionA's timer.
  clock.advance(500);
  grace.noteTransientFailure(sessionB, err, 0);
  clock.advance(500);
  assert.equal(committed.length, 0, "stale sessionA timer must not fire");

  // Completing sessionB's full 2000ms commits sessionB only.
  clock.advance(1_500);
  assert.equal(committed.length, 1);
  assert.strictEqual(committed[0].session, sessionB);

  // If elapsedMs >= graceMs, commits synchronously with 0 timer leak.
  const immediate = grace.noteTransientFailure(sessionA, err, 2_500);
  assert.equal(immediate.committed, true);
  assert.equal(immediate.remainingMs, 0);
  assert.equal(committed.length, 2);
  assert.equal(clock.pendingCount(), 0);
});

test("store.tsx, gallery.tsx, Grid.tsx, and iOS native files uphold review invariants", () => {
  const storeSrc = readSrc("store.tsx");
  const gallerySrc = readSrc("workspace/gallery.tsx");
  const gridSrc = readSrc("screens/Grid.tsx");
  const downloaderSwift = readNativeIos("Downloader.swift");
  const offlineCacheSwift = readNativeIos("OfflineCache.swift");

  assert.match(storeSrc, /OfflineGraceController/);
  assert.match(storeSrc, /retryTransientNetwork/);
  assert.match(storeSrc, /setMediaDiskHints/);
  assert.match(storeSrc, /pinnedFolderSubtreeIds/);
  assert.match(storeSrc, /prefetchThumbnailBytes/);
  assert.match(storeSrc, /flushRecentThumbnailCache\(\)/);
  assert.match(storeSrc, /restoringSaved/);
  assert.match(
    gallerySrc,
    /page\.value\?\.source === "partial" && store\.connectionStatus !== "connecting" && !page\.upgradingFromPartial/,
    "Gallery must not flash 'Indexed items only' while connecting or upgrading from partial to live",
  );
  assert.doesNotMatch(
    gridSrc,
    /includeVisible:\s*true/,
    "Grid warm-up must not duplicate visible tile fetches",
  );
  assert.match(downloaderSwift, /URLSessionConfiguration\.ephemeral/);
  assert.match(downloaderSwift, /config\.urlCache = nil/);
  assert.match(downloaderSwift, /requestCachePolicy = \.reloadIgnoringLocalCacheData/);
  assert.doesNotMatch(
    offlineCacheSwift,
    /mappedIfSafe/,
    "OfflineCache.readBytes must avoid .mappedIfSafe mmap overhead and SIGBUS risk",
  );
});

test("pinnedFolderSubtreeIds expands pinned and pending folders recursively across descendants", () => {
  const folders = [
    { id: "root", parentId: null },
    { id: "child-a", parentId: "root" },
    { id: "grandchild", parentId: "child-a" },
    { id: "pending-root", parentId: null },
    { id: "pending-child", parentId: "pending-root" },
    { id: "unrelated", parentId: null },
  ];
  const empty = pinnedFolderSubtreeIds(folders, [], []);
  assert.equal(empty.size, 0);

  const subtree = pinnedFolderSubtreeIds(folders, ["root"], ["pending-root"]);
  assert.deepEqual(
    [...subtree].sort(),
    ["child-a", "grandchild", "pending-child", "pending-root", "root"],
  );
  assert.equal(subtree.has("unrelated"), false);
});

test("prefetchThumbnailBytes warms bytes via mediaBytes for unprotected items and skips protected items", async () => {
  const calls = [];
  const fakeBytes = new ArrayBuffer(4);
  const client = {
    baseUrl: "http://desktop.local:41595",
    token: "tok",
    thumbnailUrl: (id) => `http://desktop.local:41595/api/item/thumbnail?id=${id}`,
    thumbnailLoader: () => assert.fail("prefetchThumbnailBytes must never construct an ImageLoader or call loadImage()"),
  };

  // Protected item: skipped completely (never touches disk or network).
  const skipped = prefetchThumbnailBytes(client, "secret-1", true, async (...args) => {
    calls.push(args);
    return fakeBytes;
  });
  assert.equal(skipped, undefined);
  assert.equal(calls.length, 0);

  // Unprotected item: calls mediaBytes directly with cache=true.
  const warmed = await prefetchThumbnailBytes(client, "pub-1", false, async (...args) => {
    calls.push(args);
    return fakeBytes;
  });
  assert.strictEqual(warmed, fakeBytes);
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0], [
    "http://desktop.local:41595/api/item/thumbnail?id=pub-1",
    "tok",
    mediaPath("http://desktop.local:41595", "pub-1", "thumbnail"),
    true,
  ]);
});

test("flushRecentThumbnailCache persists debounced recent-thumbnail entries immediately", async () => {
  resetRecentThumbnailCache();
  const base = "http://desktop.local:41595";
  const pathA = mediaPath(base, "bg-1", "thumbnail");
  const files = {
    hasCacheFile: async () => false,
    deleteCacheFile: async () => true,
  };
  try {
    await touchThumbnail(pathA, undefined, files);
    // Debounce timer has not fired yet, so storage still holds "[]".
    assert.equal(storage.getString("media/recentThumbnails"), "[]");
    flushRecentThumbnailCache();
    assert.deepEqual(JSON.parse(storage.getString("media/recentThumbnails") ?? "[]"), [pathA]);
  } finally {
    resetRecentThumbnailCache();
  }
});

/* ---------------------------------------------------------------------------------------
 * 2. mediaBytes in-flight dedup, cache-miss fast path, O(1) LRU, and pool limits
 * ------------------------------------------------------------------------------------- */

test("mediaBytes deduplicates concurrent in-flight requests for the same URL and clears after settling", async (t) => {
  const payload = Uint8Array.from([1, 2, 3, 4, 5, 6]);
  let fetchCalls = 0;
  let diskReads = 0;
  let releaseFetch;
  const gate = new Promise((resolve) => { releaseFetch = resolve; });

  t.mock.method(globalThis, "fetch", async () => {
    fetchCalls++;
    await gate;
    return new Response(payload);
  });

  const files = {
    readCacheBytes: async () => {
      diskReads++;
      return new ArrayBuffer(0);
    },
    writeCacheBytes: async () => true,
  };

  const url = "http://desktop.local:41595/api/item/thumbnail?id=dedup-1";
  const path = mediaPath("http://desktop.local:41595", "dedup-1", "thumbnail");
  const p1 = mediaBytes(url, "tok", path, true, files);
  const p2 = mediaBytes(url, "tok", path, true, files);
  const p3 = mediaBytes(url, "tok", path, true, files);
  const p4 = mediaBytes(url, "tok", path, true, files);
  assert.strictEqual(p1, p2);
  assert.strictEqual(p2, p3);
  assert.strictEqual(p3, p4);

  releaseFetch();
  const [b1, b2, b3, b4] = await Promise.all([p1, p2, p3, p4]);
  assert.equal(fetchCalls, 1, "4 concurrent requests must produce exactly 1 HTTP fetch");
  assert.equal(diskReads, 1, "4 concurrent requests must produce exactly 1 disk read");
  assert.strictEqual(b1, b2);
  assert.strictEqual(b2, b3);
  assert.strictEqual(b3, b4);
  assert.deepEqual(new Uint8Array(b1), payload);

  // After settling, a new request executes fresh (not stuck in the in-flight map).
  await mediaBytes(url, "tok", path, true, files);
  assert.equal(fetchCalls, 2);
});

test("mediaBytes cache-miss fast path skips native readCacheBytes when online and uncached, falling back on NetworkError", async (t) => {
  const sample = Uint8Array.from([9, 8, 7, 6]);
  let fetchCalls = 0;
  let readCalls = 0;
  let writeCalls = 0;
  let failNetwork = false;
  const diskStore = new Map();

  t.mock.method(globalThis, "fetch", async () => {
    fetchCalls++;
    if (failNetwork) throw new TypeError("Error Domain=NSURLErrorDomain Code=-1009");
    return new Response(sample);
  });

  setNativeModuleForTests({
    readCacheBytes: async (p) => {
      readCalls++;
      return diskStore.get(p) ?? new ArrayBuffer(0);
    },
    writeCacheBytes: async (p, source) => {
      writeCalls++;
      diskStore.set(p, source());
      return true;
    },
    hasCacheFile: async (p) => diskStore.has(p),
    deleteCacheFile: async (p) => diskStore.delete(p),
  });
  resetRecentThumbnailCache();

  let online = true;
  let pinned = false;
  setMediaDiskHints({
    isOnline: () => online,
    mayExistOnDisk: () => pinned,
  });

  try {
    const base = "http://desktop.local:41595";
    const urlA = `${base}/api/item/thumbnail?id=fast-1`;
    const pathA = mediaPath(base, "fast-1", "thumbnail");

    // 1. Online + uncached + unpinned: skips native readCacheBytes completely!
    const bytesA = await mediaBytes(urlA, "tok", pathA, true);
    assert.deepEqual(new Uint8Array(bytesA), sample);
    assert.equal(readCalls, 0, "online cache miss must skip native readCacheBytes");
    assert.equal(fetchCalls, 1);

    // Wait a microtask for async writeThumbnail -> touchThumbnail to index pathA.
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(writeCalls, 1);
    assert.equal(isRecentThumbnail(pathA), true);

    // 2. Subsequent load of pathA hits the O(1) recent set -> reads disk and avoids HTTP!
    const cachedA = await mediaBytes(urlA, "tok", pathA, true);
    assert.deepEqual(new Uint8Array(cachedA), sample);
    assert.equal(readCalls, 1, "known recent thumbnail must read from disk");
    assert.equal(fetchCalls, 1, "disk cache hit must not issue HTTP fetch");

    // 3. Offline: ALWAYS checks disk even if not in recentThumbnails (e.g. pinned/older cache).
    const pathB = mediaPath(base, "pinned-1", "thumbnail");
    const pinnedBytes = Uint8Array.from([42, 43, 44]).buffer;
    diskStore.set(pathB, pinnedBytes);
    online = false;
    const loadedOffline = await mediaBytes(`${base}/api/item/thumbnail?id=pinned-1`, "tok", pathB, true);
    assert.deepEqual(new Uint8Array(loadedOffline), new Uint8Array(pinnedBytes));
    assert.equal(readCalls, 2);
    assert.equal(fetchCalls, 1);

    // 4. Online + pinned folder hint: checks disk first!
    online = true;
    pinned = true;
    const loadedPinned = await mediaBytes(`${base}/api/item/thumbnail?id=pinned-1`, "tok", pathB, true);
    assert.deepEqual(new Uint8Array(loadedPinned), new Uint8Array(pinnedBytes));
    assert.equal(readCalls, 3);
    assert.equal(fetchCalls, 1);

    // 5. Safety fallback: if fast-path skipped disk for an unindexed path and HTTP throws NetworkError, still checks disk!
    const pathC = mediaPath(base, "fallback-1", "thumbnail");
    const fallbackDiskBytes = Uint8Array.from([77, 78, 79]).buffer;
    diskStore.set(pathC, fallbackDiskBytes);
    pinned = false;
    failNetwork = true;
    const fallbackBytes = await mediaBytes(`${base}/api/item/thumbnail?id=fallback-1`, "tok", pathC, true);
    assert.deepEqual(new Uint8Array(fallbackBytes), new Uint8Array(fallbackDiskBytes));
    assert.equal(fetchCalls, 2);
    assert.equal(readCalls, 4, "NetworkError after fast-path skip must fall back to disk");
  } finally {
    setMediaDiskHints(null);
    resetRecentThumbnailCache();
    setNativeModuleForTests(undefined);
  }
});

test("O(1) default recent thumbnail LRU evicts oldest entries, deletes cleanly, and pool limits are tuned", async () => {
  assert.equal(THUMBNAIL_LOADER_LIMIT, 320);
  assert.equal(EPHEMERAL_THUMBNAIL_LOADER_LIMIT, 160);
  assert.equal(ORIGINAL_LOADER_LIMIT, 5);

  resetRecentThumbnailCache();
  const deleted = [];
  const files = {
    hasCacheFile: async () => false,
    deleteCacheFile: async (p) => { deleted.push(p); return true; },
  };
  const base = "http://desktop.local:41595";
  const path = (id) => mediaPath(base, id, "thumbnail");

  try {
    for (let i = 0; i < RECENT_THUMBNAIL_LIMIT; i++) {
      await touchThumbnail(path(`t-${i}`), undefined, files);
    }
    // Promote t-0 so t-1 becomes the oldest victim.
    await touchThumbnail(path("t-0"), undefined, files);
    await touchThumbnail(path("t-extra"), undefined, files);

    assert.deepEqual(deleted, [path("t-1")]);
    assert.equal(isRecentThumbnail(path("t-0")), true);
    assert.equal(isRecentThumbnail(path("t-1")), false);
    assert.equal(isRecentThumbnail(path("t-extra")), true);

    await deleteCachedThumbnails(base, ["t-0", "t-extra"], undefined, files);
    assert.equal(isRecentThumbnail(path("t-0")), false);
    assert.equal(isRecentThumbnail(path("t-extra")), false);
  } finally {
    resetRecentThumbnailCache();
  }
});

/* ---------------------------------------------------------------------------------------
 * 3. Scroll-direction-aware grid thumbnail prefetching & GridPrefetcher
 * ------------------------------------------------------------------------------------- */

test("computePrefetchItemIds prefetches next rows scrolling down, previous rows scrolling up, and skips non-thumb items", () => {
  const items = Array.from({ length: 30 }, (_, i) =>
    makeItem(i, i === 13 ? { kind: "other", ext: "zip" } : {}),
  );
  const { wall } = monthSections(
    items,
    {
      mode: "uniform",
      columns: 3,
      width: 390,
      thumbnailAspect: "square",
      showFilenames: false,
      showMetadata: false,
    },
    false,
    false,
  );
  // Add a 60pt header before the wall rows.
  const slots = [
    { height: 60 },
    ...wall.map((row) => ({ height: row.height, row })),
  ];
  const indexed = indexWallRowOffsets(slots, 10);
  assert.equal(indexed.length, 10);
  assert.equal(indexed[0].top, 70);

  // Viewport height covers roughly rows 0..3 when scrollY = 0 (each row ~120pt).
  const rowH = indexed[0].bottom - indexed[0].top;
  const viewportHeight = rowH * 3; // rows 0, 1, 2 visible at scrollY = 70

  // Initial warm-up includes visible rows 0..2 + ahead rows 3..5 (items 0..17, minus item-13 which is kind: "other").
  const warm = computePrefetchItemIds(indexed, {
    scrollY: 70,
    viewportHeight,
    direction: "down",
    aheadRows: 3,
    maxItems: 24,
    includeVisible: true,
  });
  assert.equal(warm.includes("item-0"), true);
  assert.equal(warm.includes("item-12"), true);
  assert.equal(warm.includes("item-13"), false, "kind: 'other' must not be prefetched");
  assert.equal(warm.includes("item-17"), true);
  assert.equal(warm.includes("item-18"), false);

  // Scrolling down at row 2 (rows 2, 3, 4 visible): prefetches rows 5, 6, 7 (items 15..23).
  const down = computePrefetchItemIds(indexed, {
    scrollY: indexed[2].top,
    viewportHeight,
    direction: "down",
    aheadRows: 3,
    maxItems: 24,
  });
  assert.deepEqual(
    down,
    ["item-15", "item-16", "item-17", "item-18", "item-19", "item-20", "item-21", "item-22", "item-23"],
  );

  // Scrolling up at row 5 (rows 5, 6, 7 visible): prefetches rows 4, 3, 2 closest-first (skipping item-13).
  const up = computePrefetchItemIds(indexed, {
    scrollY: indexed[5].top,
    viewportHeight,
    direction: "up",
    aheadRows: 3,
    maxItems: 24,
  });
  assert.deepEqual(
    up,
    ["item-12", "item-14", "item-9", "item-10", "item-11", "item-6", "item-7", "item-8"],
  );
});

test("computePrefetchItemIds bounds masonry band prefetching to maxItems from the viewport edge", () => {
  const items = Array.from({ length: 80 }, (_, i) => makeItem(i));
  const { wall } = monthSections(
    items,
    {
      mode: "masonry",
      columns: 3,
      width: 390,
      thumbnailAspect: "square",
      showFilenames: false,
      showMetadata: false,
    },
    false,
    false,
  );
  assert.ok(wall.length >= 2);
  const indexed = indexWallRowOffsets(wall.map((row) => ({ height: row.height, row })), 0);

  const down = computePrefetchItemIds(indexed, {
    scrollY: 0,
    viewportHeight: 400,
    direction: "down",
    aheadRows: 2,
    maxItems: 12,
  });
  assert.equal(down.length, 12, "masonry band prefetch must respect maxItems cap");
  assert.equal(new Set(down).size, 12);
});

test("GridPrefetcher deduplicates oscillation, throttles bursts, and resets on library change", async () => {
  let nowMs = 1_000;
  const prefetched = [];
  const prefetcher = new GridPrefetcher({
    onPrefetch: (id) => prefetched.push(id),
    dedupLimit: 16,
    throttleMs: 50,
    now: () => nowMs,
  });

  // Initial warm fires immediately.
  assert.equal(prefetcher.warm(["a", "b", "c"]), 3);
  assert.deepEqual(prefetched, ["a", "b", "c"]);

  // Duplicate IDs within dedup window are skipped.
  nowMs += 100;
  prefetcher.schedule(["b", "c", "d"]);
  assert.deepEqual(prefetched, ["a", "b", "c", "d"]);

  // Burst inside throttle window coalesces to latest IDs on trailing timer.
  nowMs += 10;
  prefetcher.schedule(["e", "f"]);
  nowMs += 10;
  prefetcher.schedule(["g", "h"]);
  assert.deepEqual(prefetched, ["a", "b", "c", "d"], "throttled calls wait for interval");

  await new Promise((r) => setTimeout(r, 70));
  assert.deepEqual(prefetched, ["a", "b", "c", "d", "g", "h"]);

  // Reset clears dedup state (e.g. switching servers).
  prefetcher.reset();
  assert.equal(prefetcher.warm(["a"]), 1);
  assert.deepEqual(prefetched, ["a", "b", "c", "d", "g", "h", "a"]);
  prefetcher.cancelPending();
});

test("GridPrefetcher enforces bounded concurrency cap, aborts on scroll reversal and unmount, and prioritizes newest window", async () => {
  let nowMs = 5_000;
  let peakInFlight = 0;
  let currentInFlight = 0;
  const started = [];
  const aborted = [];
  const deferred = new Map();

  const prefetcher = new GridPrefetcher({
    maxConcurrent: DEFAULT_PREFETCH_CONCURRENCY, // 3
    throttleMs: 100,
    now: () => nowMs,
    onPrefetch: (id, signal) => {
      started.push(id);
      currentInFlight++;
      if (currentInFlight > peakInFlight) peakInFlight = currentInFlight;
      return new Promise((resolve) => {
        const finish = (wasAborted) => {
          if (!deferred.has(id)) return;
          deferred.delete(id);
          currentInFlight--;
          if (wasAborted) aborted.push(id);
          resolve();
        };
        signal.addEventListener("abort", () => finish(true), { once: true });
        deferred.set(id, () => finish(false));
      });
    },
  });

  // 1. Burst of 8 IDs: strictly capped at 3 in-flight, 5 queued.
  prefetcher.warm(["d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8"], "down");
  assert.equal(DEFAULT_PREFETCH_CONCURRENCY, 3);
  assert.equal(prefetcher.inFlightCount, 3);
  assert.equal(prefetcher.queuedCount, 5);
  assert.equal(peakInFlight, 3);
  assert.deepEqual(started, ["d1", "d2", "d3"]);

  // Completing d1 immediately pumps d4 while staying within cap.
  deferred.get("d1")();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(prefetcher.inFlightCount, 3);
  assert.equal(peakInFlight, 3);
  assert.deepEqual(started, ["d1", "d2", "d3", "d4"]);

  // 2. Viewport shift keeping `d4` and replacing the rest with newest window `n1, n2, n3, n4`:
  //    stale in-flight `d2` and `d3` abort immediately; `d4` survives; `n1, n2` fill freed slots first.
  nowMs += 150;
  prefetcher.schedule(["n1", "n2", "d4", "n3", "n4"], "down");
  assert.deepEqual(aborted.sort(), ["d2", "d3"]);
  assert.equal(prefetcher.inFlightCount, 3);
  assert.equal(peakInFlight, 3);
  assert.deepEqual(started, ["d1", "d2", "d3", "d4", "n1", "n2"]);

  // 3. Scroll reversal (`down` -> `up`) inside throttle window immediately aborts stale `down` work
  //    and dispatches `up` window without waiting for throttleMs.
  nowMs += 10;
  prefetcher.schedule(["u1", "u2", "u3", "u4"], "up");
  assert.deepEqual(aborted.sort(), ["d2", "d3", "d4", "n1", "n2"]);
  assert.equal(prefetcher.inFlightCount, 3);
  assert.equal(prefetcher.queuedCount, 1);
  assert.deepEqual(started.slice(-3), ["u1", "u2", "u3"]);

  // 4. Screen unmount (`cancelPending`) aborts all active prefetches and empties the queue.
  prefetcher.cancelPending();
  assert.equal(prefetcher.inFlightCount, 0);
  assert.equal(prefetcher.queuedCount, 0);
  assert.equal(aborted.includes("u1") && aborted.includes("u2") && aborted.includes("u3"), true);

  // 5. Aborted IDs were NOT marked seen, so returning to `d2` later still prefetches it,
  //    while completed `d1` remains deduplicated.
  nowMs += 200;
  prefetcher.schedule(["d1", "d2"], "down");
  assert.deepEqual(started.slice(-1), ["d2"]);
  prefetcher.cancelPending();
});

test("mediaBytes aborts cancellable prefetch without aborting concurrent visible tile load", async () => {
  const base = "http://127.0.0.1:41595";
  const thumbPath = mediaPath(base, "vis-1", "thumbnail");
  const diskMap = new Map();
  const files = {
    readCacheBytes: async (p) => diskMap.get(p) ?? null,
    writeCacheBytes: async (p, bytes) => {
      diskMap.set(p, bytes);
      return true;
    },
  };

  let fetchCount = 0;
  let abortedSignals = 0;
  const pendingResolvers = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (_url, init) => {
    fetchCount++;
    return new Promise((resolve, reject) => {
      const onAbort = () => {
        abortedSignals++;
        reject(new Error("aborted"));
      };
      if (init?.signal?.aborted) {
        onAbort();
        return;
      }
      init?.signal?.addEventListener("abort", onAbort, { once: true });
      pendingResolvers.push(() => {
        init?.signal?.removeEventListener("abort", onAbort);
        resolve(new Response(new Uint8Array([5, 6, 7, 8]), { status: 200 }));
      });
    });
  };

  try {
    const controller = new AbortController();
    const prefetchPromise = mediaBytes(
      `${base}/api/item/thumbnail?id=vis-1`,
      "tok",
      thumbPath,
      true,
      files,
      { signal: controller.signal },
    );
    const visiblePromise = mediaBytes(
      `${base}/api/item/thumbnail?id=vis-1`,
      "tok",
      thumbPath,
      true,
      files,
    );
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(fetchCount, 2, "cancellable prefetch stays isolated from uncancellable visible load");

    // Abort prefetch -> only prefetch rejects; visible tile resolves cleanly.
    controller.abort();
    await assert.rejects(prefetchPromise);
    assert.equal(abortedSignals, 1);

    pendingResolvers.at(-1)();
    const visibleBytes = new Uint8Array(await visiblePromise);
    assert.deepEqual([...visibleBytes], [5, 6, 7, 8]);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("GridPrefetcher does not mark failed non-aborted prefetches as seen and allows retries", async () => {
  let nowMs = 1_000;
  let attempts = 0;
  const completed = [];
  const prefetcher = new GridPrefetcher({
    maxConcurrent: 2,
    throttleMs: 50,
    now: () => nowMs,
    onPrefetch: async (id) => {
      if (id === "flaky") {
        attempts++;
        if (attempts === 1) {
          throw new Error("HTTP 503");
        }
      }
      completed.push(id);
    },
  });

  prefetcher.warm(["flaky", "ok-1"], "down");
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(attempts, 1);
  assert.deepEqual(completed, ["ok-1"]);
  assert.equal(prefetcher.inFlightCount, 0);

  // Re-scheduling retries `flaky` (not latched as seen) while deduplicating `ok-1`.
  nowMs += 100;
  prefetcher.schedule(["flaky", "ok-1"], "down");
  await new Promise((r) => setTimeout(r, 15));
  assert.equal(attempts, 2);
  assert.deepEqual(completed, ["ok-1", "flaky"]);

  // Verify store.tsx returns the raw prefetch promise when signal is provided so rejections propagate.
  const storeSrc = readSrc("store.tsx");
  assert.match(storeSrc, /if \(signal\) return pending;/);
  prefetcher.cancelPending();
});
