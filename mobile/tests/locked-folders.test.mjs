import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  clearImageLoaders,
  deleteCachedThumbnails,
  evictImageLoaders,
  imageLoaderFor,
  isRecentThumbnail,
  mediaBytes,
  mediaPath,
  pdfPageMediaPath,
  touchThumbnail,
} from "../src/ui/api.ts";
import { pickRandomFolder } from "../src/ui/collections/aggregates.ts";
import { OfflineLibrary, pinHooks, protectedFolderSubtreeIds } from "../src/ui/offline.ts";
import {
  blockingLockedFolder,
  drainRelockedTrackedItems,
  isFolderPasswordProtectedInTree,
  lockedFolderSubtreeIds,
  normalizeDelta,
  normalizeFolders,
  normalizeItem,
  normalizeLibraryInfo,
  syncDeltaUrl,
  thumbnailUrl,
} from "../src/ui/protocol.ts";

const SERVER = ["ht", "tps:", "/", "/locks.test"].join("");

function memoryKv() {
  const map = new Map();
  return {
    map,
    getString: (k) => map.get(k),
    set: (k, v) => {
      map.set(k, v);
    },
    remove: (k) => map.delete(k),
  };
}

test("normalizeFolders preserves lock state, hints, and scrubs locked counts/covers", () => {
  const folders = normalizeFolders([
    {
      id: "vault",
      name: "Vault",
      itemCount: 42,
      recursiveItemCount: 99,
      unseenCount: 7,
      coverItemId: "secret-cover",
      isLocked: true,
      isPasswordProtected: true,
      passwordTips: "  first pet  ",
    },
    {
      id: "child",
      name: "Child",
      parent: "vault",
      itemCount: 10,
      isLocked: false,
      isPasswordProtected: true,
    },
    {
      id: "open",
      name: "Open",
      itemCount: 5,
      coverItemId: "open-cover",
    },
  ]);

  assert.equal(folders.length, 3);
  const vault = folders[0];
  assert.equal(vault.isLocked, true);
  assert.equal(vault.isPasswordProtected, true);
  assert.equal(vault.passwordTips, "first pet");
  assert.equal(vault.itemCount, 0);
  assert.equal(vault.recursiveItemCount, 0);
  assert.equal(vault.unseenCount, 0);
  assert.equal(vault.coverItemId, undefined);

  const child = folders[1];
  assert.equal(child.isLocked, undefined);
  assert.equal(child.isPasswordProtected, true);

  assert.equal(blockingLockedFolder(folders, "vault")?.id, "vault");
  assert.equal(blockingLockedFolder(folders, "child")?.id, "vault");
  assert.equal(blockingLockedFolder(folders, "open"), null);
  assert.equal(isFolderPasswordProtectedInTree(folders, "child"), true);
  assert.equal(isFolderPasswordProtectedInTree(folders, "open"), false);
});

test("blockingLockedFolder returns outermost locked ancestor and resists parent cycles", () => {
  const folders = normalizeFolders([
    { id: "outer", name: "Outer", isLocked: true, isPasswordProtected: true },
    { id: "inner", name: "Inner", parent: "outer", isLocked: true, isPasswordProtected: true },
    { id: "leaf", name: "Leaf", parent: "inner" },
    { id: "cycA", name: "A", parent: "cycB" },
    { id: "cycB", name: "B", parent: "cycA" },
  ]);

  assert.equal(blockingLockedFolder(folders, "leaf")?.id, "outer");
  assert.equal(blockingLockedFolder(folders, "cycA"), null);
});

test("OfflineLibrary never persists unlocked protected metadata or protected items and blocks pinning", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary(SERVER, kv);
  const folders = normalizeFolders([
    {
      id: "vault",
      name: "Vault",
      itemCount: 12,
      recursiveItemCount: 12,
      coverItemId: "secret-1",
      isLocked: false,
      isPasswordProtected: true,
    },
    {
      id: "sub",
      name: "Sub",
      parent: "vault",
      itemCount: 4,
    },
    {
      id: "public",
      name: "Public",
      itemCount: 3,
      coverItemId: "pub-1",
    },
  ]);

  assert.deepEqual([...protectedFolderSubtreeIds(folders)].sort(), ["sub", "vault"]);
  lib.setFolders(folders);

  const persistedFoldersKey = [...kv.map.keys()].find((k) => k.endsWith("/folders"));
  assert.ok(persistedFoldersKey);
  const onDisk = JSON.parse(kv.map.get(persistedFoldersKey));
  const diskVault = onDisk.find((f) => f.id === "vault");
  assert.equal(diskVault.isLocked, true);
  assert.equal(diskVault.itemCount, 0);
  assert.equal(diskVault.coverItemId, undefined);

  const secretItem = normalizeItem({
    id: "secret-1",
    name: "Secret",
    ext: "png",
    folders: ["sub"],
    modificationTime: 10,
  });
  const publicItem = normalizeItem({
    id: "pub-1",
    name: "Public",
    ext: "png",
    folders: ["public"],
    modificationTime: 10,
  });
  lib.upsert([secretItem, publicItem]);
  lib.setFrontPage([secretItem, publicItem]);

  assert.equal(lib.projectedItem("secret-1"), undefined);
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");

  const fakeClient = {
    baseUrl: SERVER,
    token: "tok",
    items: async () => [secretItem],
  };
  await assert.rejects(
    () => lib.pinFolderOffline("sub", fakeClient),
    /password-locked/i,
  );
});

test("pickRandomFolder skips locked folders and descendants of locked folders", () => {
  const folders = normalizeFolders([
    { id: "vault", name: "Vault", isLocked: true, isPasswordProtected: true },
    { id: "vault-child", name: "Vault Child", parent: "vault", itemCount: 8 },
    { id: "open", name: "Open", itemCount: 3 },
  ]);
  for (let i = 0; i < 10; i++) {
    const picked = pickRandomFolder(folders, null, () => i / 10);
    assert.equal(picked?.id, "open");
  }
});

test("lockedFolderSubtreeIds computes locked subtrees in O(F) and guards cycles", () => {
  const folders = normalizeFolders([
    { id: "root", name: "Root", isLocked: true, isPasswordProtected: true },
    { id: "child", name: "Child", parent: "root" },
    { id: "grand", name: "Grand", parent: "child" },
    { id: "unlocked-vault", name: "Unlocked", isLocked: false, isPasswordProtected: true },
    { id: "unlocked-child", name: "Unlocked Child", parent: "unlocked-vault" },
    { id: "cyc1", name: "C1", parent: "cyc2" },
    { id: "cyc2", name: "C2", parent: "cyc1" },
  ]);
  assert.deepEqual([...lockedFolderSubtreeIds(folders)].sort(), ["child", "grand", "root"]);
  assert.deepEqual(
    [...protectedFolderSubtreeIds(folders)].sort(),
    ["child", "grand", "root", "unlocked-child", "unlocked-vault"],
  );
});

test("OfflineLibrary purges already-synced items and auto-unpins folders when they become protected", async () => {
  const kv = memoryKv();
  const cachedFiles = new Map();
  const fakeFiles = {
    hasCacheFile: async (path) => cachedFiles.has(path),
    downloadToCache: async (_url, _token, path) => {
      cachedFiles.set(path, new Uint8Array([1, 2, 3]).buffer);
      return 3;
    },
    deleteCacheFile: async (path) => cachedFiles.delete(path),
  };

  const lib = new OfflineLibrary(SERVER, kv);
  const openFolders = normalizeFolders([
    { id: "work", name: "Work", itemCount: 1 },
    { id: "sub", name: "Sub", parent: "work", itemCount: 1 },
    { id: "public", name: "Public", itemCount: 1 },
  ]);
  lib.setFolders(openFolders);

  const workItem = normalizeItem({
    id: "work-1",
    name: "Secret later",
    ext: "png",
    folders: ["sub"],
    modificationTime: 20,
    size: 100,
  });
  const pubItem = normalizeItem({
    id: "pub-1",
    name: "Public",
    ext: "png",
    folders: ["public"],
    modificationTime: 20,
    size: 50,
  });

  // Sync & pin `sub` BEFORE `work` becomes password-protected.
  lib.upsert([workItem, pubItem]);
  lib.setFrontPage([workItem, pubItem]);
  assert.equal(lib.projectedItem("work-1")?.id, "work-1");
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");

  const pinClient = {
    baseUrl: SERVER,
    token: "tok",
    items: async () => [workItem],
  };
  await lib.pinFolderOffline("sub", pinClient, undefined, fakeFiles);
  assert.deepEqual(lib.pinnedFolderIds, ["sub"]);
  assert.equal(cachedFiles.has(mediaPath(SERVER, "work-1", "original")), true);
  assert.equal(cachedFiles.has(mediaPath(SERVER, "work-1", "thumbnail")), true);

  // Now desktop adds a password to `work` (parent of `sub`).
  const protectedFolders = normalizeFolders([
    { id: "work", name: "Work", isLocked: true, isPasswordProtected: true },
    { id: "sub", name: "Sub", parent: "work" },
    { id: "public", name: "Public", itemCount: 1 },
  ]);
  lib.setFolders(protectedFolders, fakeFiles);
  await lib.purgeProtectedItems(undefined, fakeFiles);
  await lib.pruneProtectedPins(undefined, fakeFiles);

  // Already-synced protected items are purged from bodies, count, and cold-start front.
  assert.equal(lib.projectedItem("work-1"), undefined);
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");
  assert.equal(lib.count, 1);

  // Previously pinned folder is auto-unpinned, its cached files are deleted, and requeuePins skips it.
  assert.deepEqual(lib.pinnedFolderIds, []);
  assert.deepEqual(lib.pendingPins, []);
  assert.equal(cachedFiles.has(mediaPath(SERVER, "work-1", "original")), false);
  assert.equal(cachedFiles.has(mediaPath(SERVER, "work-1", "thumbnail")), false);
  lib.requeuePins();
  assert.deepEqual(lib.pendingPins, []);
});

test("lockGeneration change triggers full resync so newly unprotected items return", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary(SERVER, kv);

  const info = normalizeLibraryInfo({
    name: "Lib",
    totalItems: 2,
    folders: [],
    lockGeneration: "v1:aaaaaaaaaaaaaaaa",
  });
  assert.equal(info.lockGeneration, "v1:aaaaaaaaaaaaaaaa");

  const delta1 = normalizeDelta({
    items: [{ id: "pub-1", name: "Pub", ext: "png", folders: ["public"], modificationTime: 100 }],
    deletedIds: [],
    serverEpoch: 1,
    lockGeneration: "v1:aaaaaaaaaaaaaaaa",
    nextSince: 100,
    nextAfterId: 1,
    hasMore: false,
  });
  const delta2 = normalizeDelta({
    items: [
      { id: "pub-1", name: "Pub", ext: "png", folders: ["public"], modificationTime: 100 },
      { id: "was-locked", name: "Unprotected", ext: "png", folders: ["vault"], modificationTime: 50 },
    ],
    deletedIds: [],
    serverEpoch: 2,
    lockGeneration: "v1:bbbbbbbbbbbbbbbb",
    nextSince: 100,
    nextAfterId: 2,
    hasMore: false,
  });

  const calls = [];
  let genPhase = 1;
  const syncClient = {
    syncDelta: async (since, _limit, afterId) => {
      calls.push({ since, afterId });
      if (genPhase === 1) return delta1;
      // On phase 2, an incremental call receives the new lockGeneration, triggering restart with since === undefined.
      if (since !== undefined) {
        return { ...delta1, items: [], lockGeneration: "v1:bbbbbbbbbbbbbbbb", hasMore: false };
      }
      return delta2;
    },
  };

  await lib.sync(syncClient);
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");
  assert.equal(lib.projectedItem("was-locked"), undefined);
  assert.equal(lib.lockGeneration, "v1:aaaaaaaaaaaaaaaa");

  // Lock generation changes on server (folder unprotected): next sync restarts full resync and restores `was-locked`.
  genPhase = 2;
  await lib.sync(syncClient);
  assert.equal(lib.lockGeneration, "v1:bbbbbbbbbbbbbbbb");
  assert.equal(lib.projectedItem("was-locked")?.id, "was-locked");
  assert.ok(calls.some((c, idx) => idx > 0 && c.since === undefined));

  // Direct noteLockGeneration change also signals resync needed.
  assert.equal(await lib.noteLockGeneration("v1:bbbbbbbbbbbbbbbb"), false);
  assert.equal(await lib.noteLockGeneration("v1:cccccccccccccccc"), true);
});

test("mediaBytes with cache=false skips disk cache and deleteCachedThumbnails scrubs disk + recent list", async () => {
  const kv = memoryKv();
  const written = new Map();
  const files = {
    readCacheBytes: async (path) => written.get(path) ?? null,
    writeCacheBytes: async (path, bytes) => {
      written.set(path, bytes);
      return true;
    },
    deleteCacheFile: async (path) => written.delete(path),
  };

  const origFetch = globalThis.fetch;
  globalThis.fetch = async () => new Response(new Uint8Array([9, 8, 7, 6]), { status: 200 });
  try {
    // Uncached fetch (protected folder thumbnail): must not write to disk cache.
    const bytes = await mediaBytes(`${SERVER}/api/item/thumbnail?id=sec-1`, "tok", undefined, false, files);
    assert.equal(bytes.byteLength, 4);
    assert.equal(written.size, 0);

    // Cached fetch (public item) writes to disk; deleteCachedThumbnails removes it + strips recent index.
    const thumbPath = mediaPath(SERVER, "sec-2", "thumbnail");
    await mediaBytes(`${SERVER}/api/item/thumbnail?id=sec-2`, "tok", thumbPath, true, files);
    // Allow fire-and-forget writeThumbnail microtask to settle.
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(written.has(thumbPath), true);
    await touchThumbnail(thumbPath, kv, { hasCacheFile: async () => false, deleteCacheFile: async () => true });
    assert.equal(isRecentThumbnail(thumbPath, kv), true);
    await deleteCachedThumbnails(SERVER, ["sec-2"], kv, files);
    assert.equal(written.has(thumbPath), false);
    assert.equal(isRecentThumbnail(thumbPath, kv), false);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("drainRelockedTrackedItems scrubs relocked and unknown items while retaining still-unlocked folders", () => {
  const tracked = new Map([
    ["item-a", new Set(["vault-a"])],
    ["item-b", new Set(["vault-b"])],
    ["item-both", new Set(["vault-a", "vault-b"])],
    ["item-unknown", new Set()],
  ]);
  // Relock only vault-a: item-a, item-both, and unresolved item-unknown are scrubbed; item-b stays tracked.
  const firstScrubbed = drainRelockedTrackedItems(tracked, new Set(["vault-a"])).sort();
  assert.deepEqual(firstScrubbed, ["item-a", "item-both", "item-unknown"]);
  assert.deepEqual([...tracked.keys()], ["item-b"]);

  // Later relocking vault-b scrubs item-b too.
  const secondScrubbed = drainRelockedTrackedItems(tracked, new Set(["vault-a", "vault-b"]));
  assert.deepEqual(secondScrubbed, ["item-b"]);
  assert.equal(tracked.size, 0);
});

test("OfflineLibrary.sync purges immediately on lockGeneration change and scrubs ghost thumbnails on resync end", async () => {
  const kv = memoryKv();
  const cachedFiles = new Map();
  const fakeFiles = {
    hasCacheFile: async (path) => cachedFiles.has(path),
    downloadToCache: async () => 0,
    deleteCacheFile: async (path) => cachedFiles.delete(path),
  };

  const lib = new OfflineLibrary(SERVER, kv);
  lib.setFolders(
    normalizeFolders([
      { id: "vault", name: "Vault", itemCount: 1 },
      { id: "public", name: "Public", itemCount: 1 },
    ]),
    fakeFiles,
  );
  const vaultItem = normalizeItem({
    id: "v-1",
    name: "Vault Item",
    ext: "png",
    folders: ["vault"],
    modificationTime: 10,
  });
  const ghostItem = normalizeItem({
    id: "g-1",
    name: "Ghost Item",
    ext: "png",
    folders: ["public"],
    modificationTime: 10,
  });
  const keepItem = normalizeItem({
    id: "p-1",
    name: "Keep Item",
    ext: "png",
    folders: ["public"],
    modificationTime: 10,
  });
  lib.upsert([vaultItem, ghostItem, keepItem]);
  const vaultThumb = mediaPath(SERVER, "v-1", "thumbnail");
  const ghostThumb = mediaPath(SERVER, "g-1", "thumbnail");
  const keepThumb = mediaPath(SERVER, "p-1", "thumbnail");
  cachedFiles.set(vaultThumb, new Uint8Array([1]).buffer);
  cachedFiles.set(ghostThumb, new Uint8Array([2]).buffer);
  cachedFiles.set(keepThumb, new Uint8Array([3]).buffer);

  // First sync establishes lockGeneration `gen-1` (no password yet).
  await lib.sync(
    {
      syncDelta: async () =>
        normalizeDelta({
          items: [vaultItem, ghostItem, keepItem],
          deletedIds: [],
          serverEpoch: 1,
          lockGeneration: "v1:1111111111111111",
          nextSince: 10,
          nextAfterId: 3,
          hasMore: false,
        }),
    },
    () => true,
    fakeFiles,
  );
  assert.equal(lib.lockGeneration, "v1:1111111111111111");

  // Vault becomes protected; sync sees changed `lockGeneration` and returns only `keepItem`
  // (dropping `ghostItem` as a ghost at resync:end).
  lib.setFolders(
    normalizeFolders([
      { id: "vault", name: "Vault", isLocked: true, isPasswordProtected: true },
      { id: "public", name: "Public", itemCount: 1 },
    ]),
    fakeFiles,
  );
  await lib.sync(
    {
      syncDelta: async (since) => {
        if (since !== undefined) {
          return normalizeDelta({
            items: [],
            deletedIds: [],
            serverEpoch: 2,
            lockGeneration: "v1:2222222222222222",
            nextSince: 10,
            nextAfterId: 3,
            hasMore: false,
          });
        }
        return normalizeDelta({
          items: [keepItem],
          deletedIds: [],
          serverEpoch: 2,
          lockGeneration: "v1:2222222222222222",
          nextSince: 10,
          nextAfterId: 1,
          hasMore: false,
        });
      },
    },
    () => true,
    fakeFiles,
  );

  assert.equal(lib.projectedItem("v-1"), undefined);
  assert.equal(lib.projectedItem("g-1"), undefined);
  assert.equal(lib.projectedItem("p-1")?.id, "p-1");
  assert.equal(cachedFiles.has(vaultThumb), false);
  assert.equal(cachedFiles.has(ghostThumb), false);
  assert.equal(cachedFiles.has(keepThumb), true);
});

test("locking a folder or rotating a password does NOT reset sync cursor to 0, while unprotecting DOES resync", async () => {
  clearImageLoaders();
  const kv = memoryKv();
  const cachedFiles = new Map();
  const fakeFiles = {
    hasCacheFile: async (p) => cachedFiles.has(p),
    downloadToCache: async () => 0,
    deleteCacheFile: async (p) => cachedFiles.delete(p),
  };

  const lib = new OfflineLibrary(SERVER, kv);
  const pubItem = normalizeItem({ id: "pub-1", name: "Public", ext: "png", folders: ["public"], modificationTime: 100 });
  const vaultItem = normalizeItem({ id: "vlt-1", name: "Vault", ext: "png", folders: ["vault"], modificationTime: 100 });

  lib.setFolders(
    normalizeFolders([
      { id: "public", name: "Public", itemCount: 1 },
      { id: "vault", name: "Vault", itemCount: 1 },
    ]),
    fakeFiles,
  );
  cachedFiles.set(mediaPath(SERVER, "pub-1", "thumbnail"), new Uint8Array([1]).buffer);
  cachedFiles.set(mediaPath(SERVER, "vlt-1", "thumbnail"), new Uint8Array([2]).buffer);

  let loaderCount = 0;
  const fakeFactory = () => ({ id: ++loaderCount });
  const pubLoader = imageLoaderFor(thumbnailUrl(SERVER, "pub-1", 100), "tok", undefined, true, "thumbnail", "pub-1", fakeFactory);
  const vltLoader = imageLoaderFor(thumbnailUrl(SERVER, "vlt-1", 100), "tok", undefined, true, "thumbnail", "vlt-1", fakeFactory);

  const calls = [];
  let phase = 1;
  const client = {
    syncDelta: async (since, _limit, afterId) => {
      calls.push({ phase, since, afterId });
      if (phase === 1) {
        return normalizeDelta({
          items: [pubItem, vaultItem],
          deletedIds: [],
          serverEpoch: 1,
          lockGeneration: "v2:0000000000000000",
          protectedFolderIds: [],
          nextSince: 100,
          nextAfterId: 2,
          hasMore: false,
        });
      }
      if (phase === 2) {
        // Vault becomes newly protected: `lockGeneration` changes and `protectedFolderIds` expands to ["vault"].
        return normalizeDelta({
          items: [],
          deletedIds: [],
          serverEpoch: 2,
          lockGeneration: "v2:1111111111111111",
          protectedFolderIds: ["vault"],
          nextSince: 100,
          nextAfterId: 2,
          hasMore: false,
        });
      }
      if (phase === 3) {
        // Password rotation on `vault`: topology `lockGeneration` and `protectedFolderIds` are unchanged.
        return normalizeDelta({
          items: [],
          deletedIds: [],
          serverEpoch: 3,
          lockGeneration: "v2:1111111111111111",
          protectedFolderIds: ["vault"],
          nextSince: 100,
          nextAfterId: 2,
          hasMore: false,
        });
      }
      // Phase 4: `vault` transitions protected -> unprotected.
      if (since !== undefined) {
        return normalizeDelta({
          items: [],
          deletedIds: [],
          serverEpoch: 4,
          lockGeneration: "v2:0000000000000000",
          protectedFolderIds: [],
          nextSince: 100,
          nextAfterId: 2,
          hasMore: false,
        });
      }
      return normalizeDelta({
        items: [pubItem, vaultItem],
        deletedIds: [],
        serverEpoch: 4,
        lockGeneration: "v2:0000000000000000",
        protectedFolderIds: [],
        nextSince: 100,
        nextAfterId: 2,
        hasMore: false,
      });
    },
  };

  // Phase 1: initial sync.
  await lib.sync(client, () => true, fakeFiles);
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");
  assert.equal(lib.projectedItem("vlt-1")?.id, "vlt-1");

  // Phase 2: folder becomes newly locked -> local scoped purge, NO cursor reset to 0!
  phase = 2;
  const resetAfterLock = await lib.noteLockGeneration("v2:1111111111111111", new Set(["vault"]), fakeFiles);
  assert.equal(resetAfterLock, false, "newly locking a folder must not reset sync cursor");
  await lib.sync(client, () => true, fakeFiles);
  assert.equal(lib.projectedItem("vlt-1"), undefined, "locked folder item purged locally");
  assert.equal(lib.projectedItem("pub-1")?.id, "pub-1");
  assert.equal(cachedFiles.has(mediaPath(SERVER, "vlt-1", "thumbnail")), false, "locked item disk thumbnail deleted");
  assert.equal(cachedFiles.has(mediaPath(SERVER, "pub-1", "thumbnail")), true, "public item disk thumbnail kept");
  // Public loader stays cached; vault loader was evicted.
  assert.equal(
    imageLoaderFor(thumbnailUrl(SERVER, "pub-1", 100), "tok", undefined, true, "thumbnail", "pub-1", fakeFactory),
    pubLoader,
  );
  assert.notEqual(
    imageLoaderFor(thumbnailUrl(SERVER, "vlt-1", 100), "tok", undefined, true, "thumbnail", "vlt-1", fakeFactory),
    vltLoader,
  );
  assert.deepEqual(
    calls.filter((c) => c.phase === 2),
    [{ phase: 2, since: 100, afterId: 2 }],
    "phase 2 must remain incremental without resetting cursor to undefined/0",
  );

  // Phase 3: password rotation -> no cursor reset, stays incremental.
  phase = 3;
  const resetAfterRotate = await lib.noteLockGeneration("v2:1111111111111111", new Set(["vault"]), fakeFiles);
  assert.equal(resetAfterRotate, false, "password rotation must not reset sync cursor");
  await lib.sync(client, () => true, fakeFiles);
  assert.deepEqual(
    calls.filter((c) => c.phase === 3),
    [{ phase: 3, since: 100, afterId: 2 }],
  );

  // Phase 4: folder transitions protected -> unprotected -> triggers resync so items return!
  phase = 4;
  await lib.sync(client, () => true, fakeFiles);
  assert.equal(lib.projectedItem("vlt-1")?.id, "vlt-1");
  assert.ok(
    calls.some((c) => c.phase === 4 && c.since === undefined),
    "unprotecting a folder must resync to bring previously hidden items back",
  );
  clearImageLoaders();
});

test("incremental sync evicts disk thumbnail + in-memory ImageLoader on modifiedAt advance and on lock-move tombstone", async () => {
  clearImageLoaders();
  const kv = memoryKv();
  const cachedFiles = new Map();
  const fakeFiles = {
    hasCacheFile: async (p) => cachedFiles.has(p),
    downloadToCache: async () => 0,
    deleteCacheFile: async (p) => cachedFiles.delete(p),
  };

  const lib = new OfflineLibrary(SERVER, kv);
  const itemA = normalizeItem({ id: "item-a", name: "A", ext: "png", folders: ["pub"], modificationTime: 100 });
  const itemB = normalizeItem({ id: "item-b", name: "B", ext: "png", folders: ["pub"], modificationTime: 100 });
  const itemC = normalizeItem({ id: "item-c", name: "C", ext: "png", folders: ["pub"], modificationTime: 100 });

  const thumbA = mediaPath(SERVER, "item-a", "thumbnail");
  const thumbB = mediaPath(SERVER, "item-b", "thumbnail");
  const thumbC = mediaPath(SERVER, "item-c", "thumbnail");
  cachedFiles.set(thumbA, new Uint8Array([1]).buffer);
  cachedFiles.set(thumbB, new Uint8Array([2]).buffer);
  cachedFiles.set(thumbC, new Uint8Array([3]).buffer);

  let seq = 0;
  const factory = () => ({ seq: ++seq });
  const loaderA = imageLoaderFor(thumbnailUrl(SERVER, "item-a", 100), "tok", thumbA, true, "thumbnail", "item-a", factory);
  const loaderB = imageLoaderFor(thumbnailUrl(SERVER, "item-b", 100), "tok", thumbB, true, "thumbnail", "item-b", factory);
  const loaderBEphemeral = imageLoaderFor(thumbnailUrl(SERVER, "item-b", 100), "tok", undefined, false, "thumbnail", "item-b", factory);
  const loaderC = imageLoaderFor(thumbnailUrl(SERVER, "item-c", 100), "tok", thumbC, true, "thumbnail", "item-c", factory);

  let phase = 1;
  const syncClient = {
    syncDelta: async () => {
      if (phase === 1) {
        return normalizeDelta({
          items: [itemA, itemB, itemC],
          deletedIds: [],
          serverEpoch: 1,
          lockGeneration: "v2:1111111111111111",
          protectedFolderIds: ["vault"],
          nextSince: 100,
          nextAfterId: 3,
          hasMore: false,
        });
      }
      // Phase 2: item-b gets a refreshed custom thumbnail (modifiedAt 100 -> 250),
      // item-c is moved into an existing locked folder (emitted in deletedIds),
      // item-a is re-sent with unchanged modifiedAt 100.
      return normalizeDelta({
        items: [
          { ...itemA, modifiedAt: 100, modificationTime: 100 },
          { ...itemB, modifiedAt: 250, modificationTime: 250 },
        ],
        deletedIds: ["item-c"],
        serverEpoch: 2,
        lockGeneration: "v2:1111111111111111",
        protectedFolderIds: ["vault"],
        nextSince: 250,
        nextAfterId: 3,
        hasMore: false,
      });
    },
  };

  await lib.sync(syncClient, () => true, fakeFiles);
  assert.equal(cachedFiles.has(thumbA), true);
  assert.equal(cachedFiles.has(thumbB), true);
  assert.equal(cachedFiles.has(thumbC), true);

  phase = 2;
  await lib.sync(syncClient, () => true, fakeFiles);

  // item-a (unchanged modifiedAt) keeps BOTH disk thumbnail and in-memory ImageLoader.
  assert.equal(cachedFiles.has(thumbA), true, "unchanged item keeps disk thumbnail");
  assert.equal(
    imageLoaderFor(thumbnailUrl(SERVER, "item-a", 100), "tok", thumbA, true, "thumbnail", "item-a", factory),
    loaderA,
    "unchanged item keeps cached ImageLoader",
  );

  // item-b (modifiedAt 100 -> 250) evicted from disk cache AND both thumbnail pools!
  assert.equal(cachedFiles.has(thumbB), false, "updated item disk thumbnail evicted");
  assert.notEqual(
    imageLoaderFor(thumbnailUrl(SERVER, "item-b", 100), "tok", thumbB, true, "thumbnail", "item-b", factory),
    loaderB,
    "updated item cached thumbnail loader evicted",
  );
  assert.notEqual(
    imageLoaderFor(thumbnailUrl(SERVER, "item-b", 100), "tok", undefined, false, "thumbnail", "item-b", factory),
    loaderBEphemeral,
    "updated item ephemeral thumbnail loader evicted",
  );
  assert.equal(lib.projectedItem("item-b")?.modifiedAt, 250);

  // item-c (tombstoned on move into locked folder) removed from catalog, disk cache, and ImageLoader pool!
  assert.equal(lib.projectedItem("item-c"), undefined);
  assert.equal(cachedFiles.has(thumbC), false, "tombstoned item disk thumbnail evicted");
  assert.notEqual(
    imageLoaderFor(thumbnailUrl(SERVER, "item-c", 100), "tok", thumbC, true, "thumbnail", "item-c", factory),
    loaderC,
    "tombstoned item ImageLoader evicted",
  );

  // Targeted evictImageLoaders leaves unrelated items in the pool intact.
  const otherServer = "https://other.test";
  const loaderOtherA = imageLoaderFor(thumbnailUrl(otherServer, "item-a", 100), "tok", undefined, true, "thumbnail", "item-a", factory);
  const evicted = evictImageLoaders(["item-a"], SERVER);
  assert.equal(evicted, 1);
  assert.equal(
    imageLoaderFor(thumbnailUrl(otherServer, "item-a", 100), "tok", undefined, true, "thumbnail", "item-a", factory),
    loaderOtherA,
    "server-scoped eviction must not touch another server's loader",
  );
  assert.equal(thumbnailUrl(SERVER, "item-b", 250), `${SERVER}/api/item/thumbnail?id=item-b&v=250`);
  assert.equal(thumbnailUrl(SERVER, "item-b"), `${SERVER}/api/item/thumbnail?id=item-b`);
  clearImageLoaders();
});

test("dead legacy gridLayout/setGridLayout shim is removed from store.tsx while persistence remains intact", () => {
  const storeSrc = fs.readFileSync(path.resolve("src/ui/store.tsx"), "utf8");
  const storageSrc = fs.readFileSync(path.resolve("src/ui/storage.ts"), "utf8");
  const kitSrc = fs.readFileSync(path.resolve("src/ui/kit.tsx"), "utf8");
  assert.doesNotMatch(storeSrc, /\bgridLayout\b/);
  assert.doesNotMatch(storeSrc, /\bsetGridLayout\b/);
  assert.doesNotMatch(storeSrc, /\blegacyLayoutFor\b/);
  assert.match(storageSrc, /kv\.set\("gridLayout",\s*legacyLayoutFor\(prefs\.displayMode\)\)/);
  assert.match(kitSrc, /thumbRevision/);
});

test("multi-page full sync passes fullSync=1 on every page and incremental sync omits fullSync", async () => {
  assert.match(syncDeltaUrl(SERVER, undefined, 500, undefined, false, true), /[?&]fullSync=1(&|$)/);
  assert.match(syncDeltaUrl(SERVER, 100, 500, 1, false, true), /[?&]fullSync=1(&|$)/);
  assert.doesNotMatch(syncDeltaUrl(SERVER, 100, 500, 1, true, false), /fullSync/);

  const kv = memoryKv();
  const lib = new OfflineLibrary(SERVER, kv);
  const calls = [];
  let stage = "full";
  const client = {
    syncDelta: async (since, _limit, afterId, options) => {
      calls.push({ stage, since, afterId, fullSync: !!options?.fullSync, checkTombstones: !!options?.checkTombstones });
      if (stage === "full") {
        if (since === undefined) {
          return normalizeDelta({
            items: [{ id: "p-1", name: "P1", ext: "png", folders: ["pub"], modificationTime: 100 }],
            deletedIds: [],
            serverEpoch: 1,
            lockGeneration: "v2:1111111111111111",
            protectedFolderIds: ["vault"],
            nextSince: 100,
            nextAfterId: 1,
            hasMore: true,
          });
        }
        return normalizeDelta({
          items: [{ id: "p-2", name: "P2", ext: "png", folders: ["pub"], modificationTime: 200 }],
          deletedIds: [],
          serverEpoch: 1,
          lockGeneration: "v2:1111111111111111",
          protectedFolderIds: ["vault"],
          nextSince: 250,
          nextAfterId: 5,
          hasMore: false,
        });
      }
      return normalizeDelta({
        items: [],
        deletedIds: [],
        serverEpoch: 1,
        lockGeneration: "v2:1111111111111111",
        protectedFolderIds: ["vault"],
        nextSince: 250,
        nextAfterId: 5,
        hasMore: false,
      });
    },
  };

  await lib.sync(client);
  stage = "inc";
  await lib.sync(client);

  assert.deepEqual(calls, [
    { stage: "full", since: undefined, afterId: undefined, fullSync: true, checkTombstones: false },
    { stage: "full", since: 100, afterId: 1, fullSync: true, checkTombstones: false },
    { stage: "inc", since: 250, afterId: 5, fullSync: false, checkTombstones: true },
  ]);
});

test("deletedIds tombstones and purgeProtectedItems remove cached originals, invoke pinHooks.released, and scrub pin membership", async () => {
  clearImageLoaders();
  const kv = memoryKv();
  const cachedFiles = new Map();
  const fakeFiles = {
    hasCacheFile: async (p) => cachedFiles.has(p),
    downloadToCache: async (_url, _token, p) => {
      cachedFiles.set(p, new Uint8Array([7, 7]).buffer);
      return 2;
    },
    deleteCacheFile: async (p) => cachedFiles.delete(p),
  };

  const releasedHooks = [];
  const prevReleased = pinHooks.released;
  pinHooks.released = async (id) => {
    releasedHooks.push(id);
  };

  try {
    const lib = new OfflineLibrary(SERVER, kv);
    lib.setFolders(
      normalizeFolders([
        { id: "pub", name: "Public", itemCount: 2 },
        { id: "soon-locked", name: "Soon Locked", itemCount: 1 },
      ]),
      fakeFiles,
    );
    const keepItem = normalizeItem({ id: "keep-1", name: "Keep", ext: "png", folders: ["pub"], modificationTime: 100 });
    const movedItem = normalizeItem({ id: "moved-1", name: "Moved", ext: "png", folders: ["pub"], modificationTime: 100 });
    const lockedItem = normalizeItem({ id: "lock-1", name: "Locked", ext: "png", folders: ["soon-locked"], modificationTime: 100 });

    // Pin `pub` so `keep-1` and `moved-1` have cached originals + thumbnails and `pin/pub` membership.
    await lib.pinFolderOffline(
      "pub",
      {
        baseUrl: SERVER,
        token: "tok",
        items: async () => [keepItem, movedItem],
      },
      undefined,
      fakeFiles,
    );
    // Also cache original + thumbnail for `lock-1` in a folder that becomes newly protected.
    await lib.pinFolderOffline(
      "soon-locked",
      {
        baseUrl: SERVER,
        token: "tok",
        items: async () => [lockedItem],
      },
      undefined,
      fakeFiles,
    );

    const movedOrig = mediaPath(SERVER, "moved-1", "original");
    const movedThumb = mediaPath(SERVER, "moved-1", "thumbnail");
    const keepOrig = mediaPath(SERVER, "keep-1", "original");
    const lockOrig = mediaPath(SERVER, "lock-1", "original");
    const lockThumb = mediaPath(SERVER, "lock-1", "thumbnail");
    assert.equal(cachedFiles.has(movedOrig), true);
    assert.equal(cachedFiles.has(keepOrig), true);
    assert.equal(cachedFiles.has(lockOrig), true);

    let phase = 1;
    await lib.sync(
      {
        syncDelta: async () => {
          if (phase === 1) {
            return normalizeDelta({
              items: [keepItem, movedItem, lockedItem],
              deletedIds: [],
              serverEpoch: 1,
              lockGeneration: "v2:0000000000000000",
              protectedFolderIds: [],
              nextSince: 100,
              nextAfterId: 3,
              hasMore: false,
            });
          }
          // Phase 2: `moved-1` is moved into a locked folder (emitted in `deletedIds`).
          return normalizeDelta({
            items: [],
            deletedIds: ["moved-1"],
            serverEpoch: 2,
            lockGeneration: "v2:0000000000000000",
            protectedFolderIds: [],
            nextSince: 200,
            nextAfterId: 2,
            hasMore: false,
          });
        },
      },
      () => true,
      fakeFiles,
    );

    phase = 2;
    await lib.sync(
      {
        syncDelta: async () =>
          normalizeDelta({
            items: [],
            deletedIds: ["moved-1"],
            serverEpoch: 2,
            lockGeneration: "v2:0000000000000000",
            protectedFolderIds: [],
            nextSince: 200,
            nextAfterId: 2,
            hasMore: false,
          }),
      },
      () => true,
      fakeFiles,
    );

    assert.equal(cachedFiles.has(movedOrig), false, "tombstoned item cached original must be deleted");
    assert.equal(cachedFiles.has(movedThumb), false, "tombstoned item cached thumbnail must be deleted");
    assert.equal(cachedFiles.has(keepOrig), true, "unaffected pinned item keeps its cached original");
    assert.ok(releasedHooks.includes("moved-1"), "pinHooks.released must run for tombstoned item");
    const pubMembersKey = `suzaku/1/${encodeURIComponent(SERVER)}/pin/pub`;
    assert.deepEqual(JSON.parse(kv.getString(pubMembersKey) ?? "[]"), ["keep-1"]);

    // Now test `purgeProtectedItems` directly when `soon-locked` becomes protected (even without `unpinFolderOffline`).
    await lib.purgeProtectedItems(new Set(["soon-locked"]), fakeFiles);
    assert.equal(cachedFiles.has(lockOrig), false, "purgeProtectedItems must delete cached original");
    assert.equal(cachedFiles.has(lockThumb), false, "purgeProtectedItems must delete cached thumbnail");
    assert.ok(releasedHooks.includes("lock-1"), "pinHooks.released must run on purgeProtectedItems");
    const lockedMembersKey = `suzaku/1/${encodeURIComponent(SERVER)}/pin/soon-locked`;
    assert.deepEqual(JSON.parse(kv.getString(lockedMembersKey) ?? "[]"), []);
  } finally {
    pinHooks.released = prevReleased;
    clearImageLoaders();
  }
});

test("deleteCachedThumbnails barrier prevents stale disk reads and stale in-flight write-backs in mediaBytes", async () => {
  const kv = memoryKv();
  const diskMap = new Map();
  const thumbPath = mediaPath(SERVER, "race-1", "thumbnail");
  diskMap.set(thumbPath, new Uint8Array([1, 1, 1]).buffer);

  let releaseDelete;
  const deleteGate = new Promise((resolve) => {
    releaseDelete = resolve;
  });
  const files = {
    readCacheBytes: async (p) => diskMap.get(p) ?? null,
    writeCacheBytes: async (p, bytes) => {
      diskMap.set(p, bytes);
      return true;
    },
    deleteCacheFile: async (p) => {
      await deleteGate;
      return diskMap.delete(p);
    },
  };

  const origFetch = globalThis.fetch;
  let fetchCount = 0;
  let resolveOldFetch;
  globalThis.fetch = async (url) => {
    fetchCount++;
    if (String(url).includes("v=100")) {
      return new Promise((resolve) => {
        resolveOldFetch = () => resolve(new Response(new Uint8Array([2, 2, 2]), { status: 200 }));
      });
    }
    return new Response(new Uint8Array([9, 9, 9]), { status: 200 });
  };

  try {
    // 1. Start an unawaited slow delete of `race-1`, then immediately call `mediaBytes` with `?v=250`.
    const pendingDelete = deleteCachedThumbnails(SERVER, ["race-1"], kv, files);
    const reloadPromise = mediaBytes(thumbnailUrl(SERVER, "race-1", 250), "tok", thumbPath, true, files);

    // Release the pending disk delete after `mediaBytes` has already started.
    await new Promise((r) => setTimeout(r, 10));
    releaseDelete();
    const reloaded = new Uint8Array(await reloadPromise);
    await pendingDelete;
    assert.deepEqual([...reloaded], [9, 9, 9], "reload must wait for pending delete and never read stale [1,1,1] bytes");
    assert.equal(fetchCount, 1);

    // 2. Start an older HTTP fetch (`?v=100`, bypassing disk via checkDisk:false), then invalidate
    //    via `deleteCachedThumbnails` BEFORE the old fetch resolves; stale bytes must NOT overwrite disk!
    const fastFiles = {
      readCacheBytes: async (p) => diskMap.get(p) ?? null,
      writeCacheBytes: async (p, bytes) => {
        diskMap.set(p, bytes);
        return true;
      },
      deleteCacheFile: async (p) => diskMap.delete(p),
    };
    const oldFetchPromise = mediaBytes(
      thumbnailUrl(SERVER, "race-1", 100),
      "tok",
      thumbPath,
      true,
      fastFiles,
      { checkDisk: false },
    );
    await new Promise((r) => setTimeout(r, 10));
    await deleteCachedThumbnails(SERVER, ["race-1"], kv, fastFiles);
    assert.equal(diskMap.has(thumbPath), false);

    // Fresh fetch writes `[9, 9, 9]`; then the older in-flight `[2, 2, 2]` resolves later.
    const freshBytes = new Uint8Array(
      await mediaBytes(thumbnailUrl(SERVER, "race-1", 300), "tok", thumbPath, true, fastFiles),
    );
    assert.deepEqual([...freshBytes], [9, 9, 9]);
    await new Promise((r) => setTimeout(r, 10));
    resolveOldFetch();
    await oldFetchPromise;
    await new Promise((r) => setTimeout(r, 10));

    assert.deepEqual(
      [...new Uint8Array(diskMap.get(thumbPath))],
      [9, 9, 9],
      "stale in-flight fetch must not write old bytes back over disk cache",
    );
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("deleteCachedThumbnails purges per-page PDF cache files on lock, move, delete, and edit without touching unrelated items", async () => {
  const kv = memoryKv();
  const diskMap = new Map();
  const files = {
    readCacheBytes: async (p) => diskMap.get(p) ?? null,
    writeCacheBytes: async (p, bytes) => {
      diskMap.set(p, bytes);
      return true;
    },
    hasCacheFile: async (p) => diskMap.has(p),
    deleteCacheFile: async (p) => diskMap.delete(p),
  };

  const origFetch = globalThis.fetch;
  globalThis.fetch = async () => new Response(new Uint8Array([4, 2, 4, 2]), { status: 200 });
  try {
    // Cache primary thumbnail + rendered pages 0, 1, 2 for `pdf-1` AND unrelated `pdf-10` (prefix collision guard).
    const seedPdfCache = async (id, pages) => {
      const thumb = mediaPath(SERVER, id, "thumbnail");
      await mediaBytes(thumbnailUrl(SERVER, id), "tok", thumb, true, files);
      await touchThumbnail(thumb, kv, files);
      for (const page of pages) {
        const pagePath = pdfPageMediaPath(SERVER, id, page);
        await mediaBytes(`${SERVER}/api/item/pdf-page?id=${id}&page=${page}`, "tok", pagePath, true, files);
        await touchThumbnail(pagePath, kv, files);
      }
      await new Promise((r) => setTimeout(r, 10));
    };

    // 1. Direct purge (lock / relock): purges pdf-1 primary + pages 0, 1, 2; keeps pdf-10 intact.
    await seedPdfCache("pdf-1", [0, 1, 2]);
    await seedPdfCache("pdf-10", [1, 2]);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 0)), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 1)), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 2)), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-10", 1)), true);

    await deleteCachedThumbnails(SERVER, ["pdf-1"], kv, files);
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-1", "thumbnail")), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 0)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 1)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-1", 2)), false);
    assert.equal(isRecentThumbnail(pdfPageMediaPath(SERVER, "pdf-1", 1), kv), false);
    // Unrelated prefix-similar item `pdf-10` must remain untouched.
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-10", "thumbnail")), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-10", 1)), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-10", 2)), true);

    // 2. Folder becomes locked, PDF moved into locked folder, PDF deleted, PDF edited/refreshed via OfflineLibrary.
    const lib = new OfflineLibrary(SERVER, kv);
    const openFolder = normalizeFolders([
      { id: "public", name: "Public", itemCount: 4 },
      { id: "vault", name: "Vault", isLocked: true, isPasswordProtected: true, itemCount: 0 },
    ]);
    lib.setFolders(openFolder, files);

    const makePdf = (id, folders, modificationTime) =>
      normalizeItem({ id, name: `${id}.pdf`, ext: "pdf", folders, modificationTime });

    const lockPdf = makePdf("pdf-lock", ["public"], 10);
    const movePdf = makePdf("pdf-move", ["public"], 10);
    const delPdf = makePdf("pdf-del", ["public"], 10);
    const editPdf = makePdf("pdf-edit", ["public"], 10);
    const keepPdf = makePdf("pdf-keep", ["public"], 10);
    lib.upsert([lockPdf, movePdf, delPdf, editPdf, keepPdf]);
    await seedPdfCache("pdf-lock", [1, 2]);
    await seedPdfCache("pdf-move", [1, 2]);
    await seedPdfCache("pdf-del", [1, 2]);
    await seedPdfCache("pdf-edit", [1, 2]);
    await seedPdfCache("pdf-keep", [1, 2]);

    // 2a. Move `pdf-move` into locked folder `vault` via sync/upsert -> purges thumbnail + pages.
    await lib.sync(
      {
        syncDelta: async () => ({
          items: [makePdf("pdf-move", ["vault"], 20)],
          deletedIds: [],
          hasMore: false,
          nextSince: 20,
          nextAfterId: 0,
          serverEpoch: 1,
        }),
      },
      () => true,
      files,
    );
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-move", "thumbnail")), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-move", 1)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-move", 2)), false);

    // 2b. Delete `pdf-del` and refresh/edit `pdf-edit` (newer modificationTime) -> purges both items' pages.
    await lib.sync(
      {
        syncDelta: async () => ({
          items: [makePdf("pdf-edit", ["public"], 30)],
          deletedIds: ["pdf-del"],
          hasMore: false,
          nextSince: 30,
          nextAfterId: 0,
          serverEpoch: 1,
        }),
      },
      () => true,
      files,
    );
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-del", "thumbnail")), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-del", 1)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-del", 2)), false);
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-edit", "thumbnail")), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-edit", 1)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-edit", 2)), false);

    // 2c. Lock `public` folder -> purges `pdf-lock` pages while `pdf-10` (not in `public`) stays cached.
    lib.setFolders(
      normalizeFolders([
        { id: "public", name: "Public", isLocked: true, isPasswordProtected: true, itemCount: 0 },
        { id: "vault", name: "Vault", isLocked: true, isPasswordProtected: true, itemCount: 0 },
      ]),
      files,
    );
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-lock", "thumbnail")), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-lock", 1)), false);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-lock", 2)), false);
    assert.equal(diskMap.has(mediaPath(SERVER, "pdf-10", "thumbnail")), true);
    assert.equal(diskMap.has(pdfPageMediaPath(SERVER, "pdf-10", 1)), true);
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("deleteCachedThumbnails barrier prevents stale in-flight PDF page fetch from writing back to disk", async () => {
  const kv = memoryKv();
  const diskMap = new Map();
  const files = {
    readCacheBytes: async (p) => diskMap.get(p) ?? null,
    writeCacheBytes: async (p, bytes) => {
      diskMap.set(p, bytes);
      return true;
    },
    deleteCacheFile: async (p) => diskMap.delete(p),
  };

  let resolvePageFetch;
  const origFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Promise((resolve) => {
      resolvePageFetch = () => resolve(new Response(new Uint8Array([7, 7, 7]), { status: 200 }));
    });
  try {
    const pagePath = pdfPageMediaPath(SERVER, "pdf-race", 3);
    const inFlightPage = mediaBytes(`${SERVER}/api/item/pdf-page?id=pdf-race&page=3`, "tok", pagePath, true, files);
    await new Promise((r) => setTimeout(r, 10));

    // Purge while page 3 is still downloading.
    await deleteCachedThumbnails(SERVER, ["pdf-race"], kv, files);
    resolvePageFetch();
    await inFlightPage;
    await new Promise((r) => setTimeout(r, 10));

    assert.equal(diskMap.has(pagePath), false, "in-flight PDF page must not write back after lock/purge");
  } finally {
    globalThis.fetch = origFetch;
  }
});

test("mediaBytes deletes a PDF page file if deleteCachedThumbnails invalidates mid-write", async () => {
  const kv = memoryKv();
  const diskMap = new Map();
  let releaseWrite;
  const writeStarted = new Promise((resolveStart) => {
    releaseWrite = resolveStart;
  });
  let finishWrite;
  const writeGate = new Promise((resolveFinish) => {
    finishWrite = resolveFinish;
  });

  const files = {
    readCacheBytes: async (p) => diskMap.get(p) ?? null,
    writeCacheBytes: async (p, bytes) => {
      releaseWrite();
      await writeGate;
      diskMap.set(p, bytes);
      return true;
    },
    deleteCacheFile: async (p) => diskMap.delete(p),
  };

  const origFetch = globalThis.fetch;
  globalThis.fetch = async () => new Response(new Uint8Array([3, 1, 4, 1]), { status: 200 });
  try {
    const pagePath = pdfPageMediaPath(SERVER, "pdf-midwrite", 1);
    const bytes = await mediaBytes(`${SERVER}/api/item/pdf-page?id=pdf-midwrite&page=1`, "tok", pagePath, true, files);
    assert.equal(bytes.byteLength, 4);
    await writeStarted;

    // Invalidate while writeCacheBytes is still in flight.
    await deleteCachedThumbnails(SERVER, ["pdf-midwrite"], kv, files);
    finishWrite();
    await new Promise((r) => setTimeout(r, 20));

    assert.equal(diskMap.has(pagePath), false, "mid-write invalidated PDF page must be deleted after write finishes");
    assert.equal(isRecentThumbnail(pagePath, kv), false);
  } finally {
    globalThis.fetch = origFetch;
  }
});
