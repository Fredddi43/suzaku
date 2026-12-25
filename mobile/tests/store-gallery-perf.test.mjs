// Unit tests for Batch-2 mobile store & gallery performance optimizations:
// - O(N) revalidateWindow chunk merging & cursor progression parity on 4,800 items
// - Structural sameImageEdit / sameGridItem / sameRow / selectedRowIds / dateMapSignature
// - 0-change sync skipping redundant 4,096-item re-projection & merge
// - Memoized Gallery headerRows / query key / skipped legacy options / lazy selectAllVisible / sub-context isolation

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  dateMapSignature,
  EMPTY_IDS,
  sameGridItem,
  sameImageEdit,
  sameRow,
  selectedRowIds,
} from "../src/ui/gridDiff.ts";
import { MAX_RESULT_ITEMS, OfflineLibrary, reconcileSyncWindow } from "../src/ui/offline.ts";
import {
  MAX_ACCUMULATED_ITEMS,
  mergeAppendedItems,
  REVALIDATE_CHUNK_SIZE,
  revalidateWindow,
} from "../src/ui/workspace/pageWindow.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");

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
    tags: ["nature"],
    folders: ["f1"],
    palettes: [],
    url: "",
    annotation: "",
    createdAt: 1_700_000_000_000 + n * 1000,
    modifiedAt: 1_700_000_000_000 + n * 1000,
    ...overrides,
  };
}

function memoryKv() {
  const backing = new Map();
  return {
    getString: (k) => backing.get(k),
    set: (k, v) => {
      backing.set(k, v);
    },
    remove: (k) => {
      backing.delete(k);
    },
    delete: (k) => {
      backing.delete(k);
    },
  };
}

const ALL_QUERY = { base: { kind: "all" }, sort: { key: "created", direction: "desc" } };

/* ---------------------------------------------------------------------------------------
 * 1. O(N) revalidateWindow parity & dedup across 4,800 synthetic items (8 chunks)
 * ------------------------------------------------------------------------------------- */

test("revalidateWindow deduplicates and preserves cursor progression across 4,800 items (8 chunks)", async () => {
  const totalPool = 5_000;
  const backing = Array.from({ length: totalPool }, (_, i) => makeItem(i));

  // Inject overlapping boundary items between chunks and an intra-chunk duplicate to verify dedup parity.
  const chunksSeen = [];
  const read = async (_query, cursor = null, limit = REVALIDATE_CHUNK_SIZE) => {
    const offset = cursor ? Number(cursor) : 0;
    const rawSlice = backing.slice(offset, offset + limit);
    const items = offset > 0 ? [backing[offset - 1], ...rawSlice] : [...rawSlice, rawSlice[0]];
    chunksSeen.push(items);
    const nextOffset = offset + rawSlice.length;
    return {
      key: "all",
      items,
      previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
      nextCursor: nextOffset < backing.length ? String(nextOffset) : null,
      total: backing.length,
      source: "index",
      loading: false,
      error: null,
    };
  };

  const result = await revalidateWindow(read, ALL_QUERY, null, MAX_ACCUMULATED_ITEMS, () => true);
  assert.ok(result);
  assert.equal(chunksSeen.length, 8, "4,800 items fetched in exactly 8 chunks of 600");
  assert.equal(result.items.length, MAX_ACCUMULATED_ITEMS);
  assert.equal(new Set(result.items.map((item) => item.id)).size, MAX_ACCUMULATED_ITEMS);
  assert.equal(result.previousCursor, null);
  assert.equal(result.nextCursor, String(MAX_ACCUMULATED_ITEMS));
  assert.equal(result.total, totalPool);

  // Exact parity against the reference mergeAppendedItems fold.
  let reference = [];
  for (const chunk of chunksSeen) reference = mergeAppendedItems(reference, chunk);
  assert.deepEqual(
    result.items.map((item) => item.id),
    reference.map((item) => item.id),
  );
});

test("revalidateWindow stops and clears nextCursor when a later chunk adds 0 unique items", async () => {
  const firstChunk = Array.from({ length: 600 }, (_, i) => makeItem(i));
  let calls = 0;
  const read = async (_query, cursor = null) => {
    calls++;
    if (cursor === null) {
      return {
        key: "all",
        items: firstChunk,
        previousCursor: null,
        nextCursor: "600",
        total: 1200,
        source: "index",
        loading: false,
        error: null,
      };
    }
    return {
      key: "all",
      items: firstChunk.slice(0, 10), // All duplicates -> no progress!
      previousCursor: "0",
      nextCursor: "1200",
      total: 1200,
      source: "index",
      loading: false,
      error: null,
    };
  };

  const result = await revalidateWindow(read, ALL_QUERY, null, 1200, () => true);
  assert.ok(result);
  assert.equal(calls, 2);
  assert.equal(result.items.length, 600);
  assert.equal(result.nextCursor, null);
});

/* ---------------------------------------------------------------------------------------
 * 2. sameImageEdit, sameGridItem, sameRow, selectedRowIds, dateMapSignature
 * ------------------------------------------------------------------------------------- */

test("sameImageEdit compares undefined, null crops, turns, flip_h, and all crop coordinates", () => {
  assert.equal(sameImageEdit(undefined, undefined), true);
  assert.equal(sameImageEdit(undefined, { turns: 0, flip_h: false, crop: null }), false);
  assert.equal(sameImageEdit({ turns: 0, flip_h: false, crop: null }, undefined), false);

  const base = { turns: 1, flip_h: true, crop: { x: 100, y: 200, w: 3000, h: 4000 } };
  assert.equal(sameImageEdit(base, base), true);
  assert.equal(
    sameImageEdit(base, { turns: 1, flip_h: true, crop: { x: 100, y: 200, w: 3000, h: 4000 } }),
    true,
  );
  assert.equal(sameImageEdit({ turns: 2, flip_h: false, crop: null }, { turns: 2, flip_h: false, crop: null }), true);

  assert.equal(sameImageEdit(base, { ...base, turns: 2 }), false);
  assert.equal(sameImageEdit(base, { ...base, flip_h: false }), false);
  assert.equal(sameImageEdit(base, { ...base, crop: null }), false);
  assert.equal(sameImageEdit({ ...base, crop: null }, base), false);
  assert.equal(sameImageEdit(base, { ...base, crop: { ...base.crop, x: 101 } }), false);
  assert.equal(sameImageEdit(base, { ...base, crop: { ...base.crop, y: 201 } }), false);
  assert.equal(sameImageEdit(base, { ...base, crop: { ...base.crop, w: 3001 } }), false);
  assert.equal(sameImageEdit(base, { ...base, crop: { ...base.crop, h: 4001 } }), false);
});

test("sameGridItem and sameRow detect item, edit, selection, flag, and geometry differences", () => {
  const editA = { turns: 1, flip_h: false, crop: { x: 0, y: 0, w: 32768, h: 32768 } };
  const itemA = makeItem(1, { imageEdit: editA, tags: ["a", "b"], folders: ["f1"] });
  const itemACopy = makeItem(1, {
    imageEdit: { turns: 1, flip_h: false, crop: { x: 0, y: 0, w: 32768, h: 32768 } },
    tags: ["a", "b"],
    folders: ["f1"],
  });
  assert.equal(sameGridItem(itemA, itemACopy), true);
  assert.equal(
    sameGridItem(itemA, { ...itemACopy, imageEdit: { ...editA, crop: { x: 1, y: 0, w: 32768, h: 32768 } } }),
    false,
  );
  assert.equal(sameGridItem(itemA, { ...itemACopy, imageEdit: undefined }), false);
  assert.equal(sameGridItem(itemA, { ...itemACopy, tags: ["a", "c"] }), false);
  assert.equal(sameGridItem(itemA, { ...itemACopy, folders: ["f2"] }), false);
  assert.equal(sameGridItem(itemA, { ...itemACopy, createdAt: itemA.createdAt + 1 }), false);

  const flags = {
    showFilenames: true,
    showMetadata: false,
    showExtension: true,
    showBadges: true,
    fit: false,
    paneWidth: 390,
  };
  const uniformRowA = {
    row: { kind: "uniform", key: "u-0", start: 0, height: 140, cellWidth: 120, items: [itemA] },
    selecting: false,
    selected: EMPTY_IDS,
    flags,
    offline: false,
  };
  const uniformRowB = {
    row: { kind: "uniform", key: "u-0", start: 0, height: 140, cellWidth: 120, items: [itemACopy] },
    selecting: false,
    selected: EMPTY_IDS,
    flags: { ...flags },
    offline: false,
  };
  assert.equal(sameRow(uniformRowA, uniformRowB), true);
  assert.equal(sameRow(uniformRowA, { ...uniformRowB, selected: ["item-1"] }), false);
  assert.equal(sameRow(uniformRowA, { ...uniformRowB, flags: { ...flags, paneWidth: 400 } }), false);
  assert.equal(
    sameRow(uniformRowA, { ...uniformRowB, row: { ...uniformRowB.row, cellWidth: 124 } }),
    false,
  );

  const justifiedA = {
    row: { kind: "justified", key: "j-0", start: 0, height: 180, cellHeight: 176, aspects: [1.5], items: [itemA] },
    selecting: false,
    selected: EMPTY_IDS,
    flags,
    offline: false,
  };
  assert.equal(
    sameRow(justifiedA, { ...justifiedA, row: { ...justifiedA.row, cellHeight: 172 } }),
    false,
  );
});

test("selectedRowIds returns shared EMPTY_IDS when selection is empty or disjoint, and extracts matches across row kinds", () => {
  const a = makeItem(1);
  const b = makeItem(2);
  const c = makeItem(3);
  const emptySet = new Set();
  const pickB = new Set(["item-2"]);
  const pickZ = new Set(["item-999"]);

  const uniform = { kind: "uniform", key: "u", start: 0, height: 100, cellWidth: 100, items: [a, b] };
  const masonry = {
    kind: "masonry",
    key: "m",
    start: 0,
    height: 200,
    cellWidth: 100,
    columns: [
      [{ item: a, index: 0, thumbHeight: 100, height: 100 }],
      [{ item: b, index: 1, thumbHeight: 100, height: 100 }, { item: c, index: 2, thumbHeight: 100, height: 100 }],
    ],
  };
  const list = { kind: "list", key: "l", start: 0, height: 68, item: b };

  assert.equal(selectedRowIds(uniform, emptySet), EMPTY_IDS);
  assert.equal(selectedRowIds(masonry, emptySet), EMPTY_IDS);
  assert.equal(selectedRowIds(list, emptySet), EMPTY_IDS);

  assert.equal(selectedRowIds(uniform, pickZ), EMPTY_IDS);
  assert.equal(selectedRowIds(masonry, pickZ), EMPTY_IDS);
  assert.equal(selectedRowIds(list, pickZ), EMPTY_IDS);

  assert.deepEqual(selectedRowIds(uniform, pickB), ["item-2"]);
  assert.deepEqual(selectedRowIds(masonry, pickB), ["item-2"]);
  assert.deepEqual(selectedRowIds(list, pickB), ["item-2"]);
});

test("dateMapSignature matches legacy slice-based signature across map sizes", () => {
  const legacySig = (m) =>
    `${m.size}:${[...m.keys()].slice(0, 3).join(",")}:${[...m.values()].slice(-2).join(",")}`;

  for (const entries of [
    [],
    [["r0", "January 2026"]],
    [["r0", "January 2026"], ["r5", "February 2026"]],
    [["r0", "Jan"], ["r5", "Feb"], ["r9", "Mar"]],
    Array.from({ length: 12 }, (_, i) => [`r${i}`, `Month ${i}`]),
  ]) {
    const map = new Map(entries);
    assert.equal(dateMapSignature(map), legacySig(map));
  }
});

/* ---------------------------------------------------------------------------------------
 * 3. Store refresh() 0-change sync skip & targeted delta reconciliation
 * ------------------------------------------------------------------------------------- */

test("OfflineLibrary.sync reports applied count and reconcileSyncWindow skips 4,096-item rebuild on 0-change sync", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const seed = Array.from({ length: 10 }, (_, i) => makeItem(i));
  lib.setFrontPage(seed);

  // First sync: 0 changes from desktop
  const delta0 = await lib.sync({
    syncDelta: async () => ({
      items: [],
      deletedIds: [],
      nextSince: 100,
      nextAfterId: 0,
      serverEpoch: 1,
      hasMore: false,
    }),
  });
  assert.equal(delta0.applied, 0);
  assert.equal(delta0.changedIds.size, 0);
  assert.ok(lib.lastSyncedAt > 0, "checkpoint lastSyncedAt updated even on 0-change sync");

  // With a 4,096-item populated window, reconcileSyncWindow must NOT project any item or read snapshot().
  const bigWindow = Array.from({ length: 4096 }, (_, i) => makeItem(i));
  const bigIds = new Set(bigWindow.map((item) => item.id));
  let snapshotCalls = 0;
  let projectCalls = 0;
  const skipped = reconcileSyncWindow(
    bigWindow,
    bigIds,
    delta0,
    () => {
      snapshotCalls++;
      return lib.snapshot().items;
    },
    (id) => {
      projectCalls++;
      return lib.projectedItem(id);
    },
  );
  assert.equal(skipped, null);
  assert.equal(snapshotCalls, 0);
  assert.equal(projectCalls, 0);

  // Empty base window with populated front page still hydrates on 0-change sync.
  const hydrated = reconcileSyncWindow([], new Set(), delta0, () => lib.snapshot().items, (id) => lib.projectedItem(id));
  assert.ok(hydrated);
  assert.equal(hydrated.front.length, 10);

  // Incremental delta changing 1 item and deleting 1 item: only those 2 IDs are projected!
  const updatedItem2 = makeItem(2, { star: 5, modifiedAt: 2_000_000_000_000 });
  const delta2 = await lib.sync({
    syncDelta: async () => ({
      items: [updatedItem2],
      deletedIds: ["item-3"],
      nextSince: 200,
      nextAfterId: 3,
      serverEpoch: 1,
      hasMore: false,
    }),
  });
  assert.equal(delta2.applied, 2);
  assert.deepEqual([...delta2.changedIds].sort(), ["item-2", "item-3"]);

  const projectedIds = [];
  const partial = reconcileSyncWindow(
    bigWindow,
    bigIds,
    delta2,
    () => lib.snapshot().items,
    (id) => {
      projectedIds.push(id);
      return lib.projectedItem(id);
    },
  );
  assert.ok(partial);
  assert.deepEqual(projectedIds, ["item-2", "item-3"], "only changed IDs in the window are re-projected");
  assert.equal(partial.window.length, 4095, "deleted item-3 removed from window");
  assert.equal(partial.window.find((i) => i.id === "item-2")?.star, 5);
  assert.equal(partial.window.find((i) => i.id === "item-3"), undefined);

  // Delta touching an unrelated item outside both the window and front page skips merge.
  const unrelatedDelta = { applied: 1, changedIds: new Set(["item-999999"]) };
  let unrelatedProjects = 0;
  const untouched = reconcileSyncWindow(
    bigWindow,
    bigIds,
    unrelatedDelta,
    () => seed,
    () => {
      unrelatedProjects++;
      return undefined;
    },
  );
  assert.equal(unrelatedProjects, 0);
  assert.equal(untouched, null);
});

test("loadTrash-style sync discarding SyncResult still reconciles edited, trashed, and deleted items on next 0-change refresh", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const initial = Array.from({ length: 6 }, (_, i) => makeItem(i));
  lib.setFrontPage(initial);
  lib.consumePendingWindowChanges(); // Simulate initial connectWith merge already applied.

  let windowItems = initial.slice();
  const runRefreshReconcile = () => {
    const pending = lib.peekPendingWindowChanges();
    const res = reconcileSyncWindow(
      windowItems,
      new Set(windowItems.map((i) => i.id)),
      pending,
      () => lib.snapshot().items,
      (id) => lib.projectedItem(id),
    );
    if (res) {
      const merged = new Map(res.window.map((i) => [i.id, i]));
      for (const item of res.front) merged.set(item.id, item);
      windowItems = [...merged.values()].filter((i) => !i.trashed);
    }
    lib.ackPendingWindowChanges(pending.revision);
    return res;
  };

  // loadTrash() syncs a delta (1 edited, 1 trashed, 1 deleted) and discards the returned SyncResult.
  await lib.sync({
    syncDelta: async () => ({
      items: [
        makeItem(1, { star: 4, modifiedAt: 2_000_000_000_001 }),
        makeItem(2, { trashed: true, modifiedAt: 2_000_000_000_002 }),
      ],
      deletedIds: ["item-3"],
      nextSince: 500,
      nextAfterId: 3,
      serverEpoch: 1,
      hasMore: false,
    }),
  });

  // Subsequent refresh() sees 0 new deltas from the desktop because checkpoint already advanced.
  const delta0 = await lib.sync({
    syncDelta: async () => ({
      items: [],
      deletedIds: [],
      nextSince: 500,
      nextAfterId: 3,
      serverEpoch: 1,
      hasMore: false,
    }),
  });
  assert.equal(delta0.applied, 0);

  const reconciled = runRefreshReconcile();
  assert.ok(reconciled, "pending committed changes from loadTrash sync must be reconciled");
  assert.equal(windowItems.find((i) => i.id === "item-1")?.star, 4);
  assert.equal(windowItems.find((i) => i.id === "item-2"), undefined, "trashed item dropped from window");
  assert.equal(windowItems.find((i) => i.id === "item-3"), undefined, "deleted item dropped from window");

  // Next 0-change refresh stays O(1) and returns null.
  await lib.sync({
    syncDelta: async () => ({
      items: [],
      deletedIds: [],
      nextSince: 500,
      nextAfterId: 3,
      serverEpoch: 1,
      hasMore: false,
    }),
  });
  assert.equal(runRefreshReconcile(), null);
});

test("multi-page sync failing or cancelling after page 1 still reconciles page 1 on retry refresh", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const initial = Array.from({ length: 8 }, (_, i) => makeItem(i));
  lib.setFrontPage(initial);
  lib.consumePendingWindowChanges();

  // Page 1 commits item-0 edit and advances checkpoint; page 2 throws.
  let call = 0;
  await assert.rejects(
    lib.sync({
      syncDelta: async () => {
        call++;
        if (call === 1) {
          return {
            items: [makeItem(0, { star: 5, modifiedAt: 2_100_000_000_000 })],
            deletedIds: [],
            nextSince: 100,
            nextAfterId: 1,
            serverEpoch: 1,
            hasMore: true,
          };
        }
        throw new Error("Transient page 2 failure");
      },
    }),
    /Transient page 2 failure/,
  );

  // Retry refresh resumes after page 1's checkpoint and gets page 2 (item-1 edit).
  const retryDelta = await lib.sync({
    syncDelta: async (since, _limit, afterId) => {
      assert.equal(since, 100);
      assert.equal(afterId, 1);
      return {
        items: [makeItem(1, { favourite: true, modifiedAt: 2_100_000_000_001 })],
        deletedIds: [],
        nextSince: 200,
        nextAfterId: 2,
        serverEpoch: 1,
        hasMore: false,
      };
    },
  });
  assert.deepEqual([...retryDelta.changedIds], ["item-1"], "retry sync itself only saw page 2");

  const pending = lib.consumePendingWindowChanges();
  assert.equal(pending.fullReconcile, false);
  assert.deepEqual([...pending.changedIds].sort(), ["item-0", "item-1"], "pending tracker retains page 1 + page 2");

  const reconciled = reconcileSyncWindow(
    initial,
    new Set(initial.map((i) => i.id)),
    pending,
    () => lib.snapshot().items,
    (id) => lib.projectedItem(id),
  );
  assert.ok(reconciled);
  assert.equal(reconciled.window.find((i) => i.id === "item-0")?.star, 5);
  assert.equal(reconciled.window.find((i) => i.id === "item-1")?.favourite, true);

  // Cancellation case: current() flips false after page 1 commits (no ack occurs), next 0-change refresh still reconciles page 1.
  let alive = true;
  let cancelCalls = 0;
  await lib.sync(
    {
      syncDelta: async () => {
        cancelCalls++;
        if (cancelCalls === 1) {
          return {
            items: [makeItem(4, { star: 3, modifiedAt: 2_200_000_000_000 })],
            deletedIds: ["item-5"],
            nextSince: 300,
            nextAfterId: 5,
            serverEpoch: 1,
            hasMore: true,
          };
        }
        alive = false;
        return { items: [], deletedIds: [], nextSince: 300, nextAfterId: 5, serverEpoch: 1, hasMore: false };
      },
    },
    () => alive,
  );
  await lib.sync({
    syncDelta: async () => ({ items: [], deletedIds: [], nextSince: 300, nextAfterId: 5, serverEpoch: 1, hasMore: false }),
  });
  const afterCancel = lib.consumePendingWindowChanges();
  assert.deepEqual([...afterCancel.changedIds].sort(), ["item-4", "item-5"]);
});

test("direct upsert without merge reconciles on the next 0-change refresh and stale revision ack preserves newer writes", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const initial = Array.from({ length: 5 }, (_, i) => makeItem(i));
  lib.setFrontPage(initial);
  lib.consumePendingWindowChanges();

  // Direct background upsert (e.g., loadFolderPage / readPage / pinFolderOffline) without calling merge().
  lib.upsert([makeItem(2, { name: "Updated via upsert", modifiedAt: 2_300_000_000_000 })]);

  // 0-change sync afterwards.
  const delta0 = await lib.sync({
    syncDelta: async () => ({
      items: [],
      deletedIds: [],
      nextSince: 100,
      nextAfterId: 0,
      serverEpoch: 1,
      hasMore: false,
    }),
  });
  assert.equal(delta0.applied, 0);

  const pending = lib.peekPendingWindowChanges();
  assert.deepEqual([...pending.changedIds], ["item-2"]);
  const reconciled = reconcileSyncWindow(
    initial,
    new Set(initial.map((i) => i.id)),
    pending,
    () => lib.snapshot().items,
    (id) => lib.projectedItem(id),
  );
  assert.ok(reconciled);
  assert.equal(reconciled.window.find((i) => i.id === "item-2")?.name, "Updated via upsert");

  // If a newer write arrives before ack with an older revision, ack must NOT drop the newer write.
  lib.upsert([makeItem(3, { star: 2, modifiedAt: 2_400_000_000_000 })]);
  lib.ackPendingWindowChanges(pending.revision);
  const afterStaleAck = lib.peekPendingWindowChanges();
  assert.ok(afterStaleAck.changedIds.has("item-3"), "stale revision ack preserves newer committed IDs");

  lib.ackPendingWindowChanges(afterStaleAck.revision);
  assert.equal(lib.peekPendingWindowChanges().applied, 0);
});

test("exceeding MAX_RESULT_ITEMS pending cap or catalog rebuild triggers full-window reconciliation safely", async () => {
  const kv = memoryKv();
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const baseWindow = Array.from({ length: 4 }, (_, i) => makeItem(i));
  lib.setFrontPage(baseWindow);
  lib.consumePendingWindowChanges();

  // Upsert MAX_RESULT_ITEMS + 10 distinct items (updating item-0 in the process).
  const batch = Array.from({ length: MAX_RESULT_ITEMS + 10 }, (_, i) =>
    makeItem(i, i === 0 ? { star: 5, modifiedAt: 2_500_000_000_000 } : { modifiedAt: 2_500_000_000_000 }),
  );
  lib.upsert(batch);

  const overflow = lib.peekPendingWindowChanges();
  assert.equal(overflow.fullReconcile, true, "exceeding MAX_RESULT_ITEMS flips fullReconcile");
  assert.equal(overflow.changedIds.size, 0, "changedIds set is cleared to keep memory bounded");
  assert.ok(overflow.applied > MAX_RESULT_ITEMS);

  const projected = [];
  const reconciled = reconcileSyncWindow(
    baseWindow,
    new Set(baseWindow.map((i) => i.id)),
    overflow,
    () => lib.snapshot().items,
    (id) => {
      projected.push(id);
      return lib.projectedItem(id);
    },
  );
  assert.ok(reconciled);
  assert.deepEqual(projected, ["item-0", "item-1", "item-2", "item-3"], "fullReconcile re-projects entire base window");
  assert.equal(reconciled.window.find((i) => i.id === "item-0")?.star, 5);

  lib.ackPendingWindowChanges(overflow.revision);
  const clean = lib.peekPendingWindowChanges();
  assert.equal(clean.fullReconcile, false);
  assert.equal(clean.applied, 0);
  assert.equal(
    reconcileSyncWindow(baseWindow, new Set(baseWindow.map((i) => i.id)), clean, () => lib.snapshot().items, (id) => lib.projectedItem(id)),
    null,
    "returns to O(1) skip after full reconcile is acknowledged",
  );

  // Catalog rebuild also marks fullReconcile.
  await lib.rebuild();
  const afterRebuild = lib.consumePendingWindowChanges();
  assert.equal(afterRebuild.fullReconcile, true);
  assert.equal(lib.peekPendingWindowChanges().fullReconcile, false);
});

/* ---------------------------------------------------------------------------------------
 * 4. Structural contract checks for memoization, lazy visibleItems, and context isolation
 * ------------------------------------------------------------------------------------- */

test("gallery.tsx, Grid.tsx, and store.tsx wire memoization, lazy selectAllVisible, and sub-context isolation", () => {
  const gallerySrc = readSrc("workspace/gallery.tsx");
  assert.match(gallerySrc, /const key = useMemo\(\s*\(\) => JSON\.stringify\(\[store\.serverUrl, store\.demoMode, query\]\)/);
  assert.match(gallerySrc, /if \(!legacy\) return EMPTY_BROWSE_OPTIONS;/);
  assert.match(gallerySrc, /const headerRows = useMemo<readonly HeaderRow\[\]>\(\(\) => \{/);
  assert.match(gallerySrc, /if \(!archivePrevious && !showSubfolders\) return EMPTY_HEADER_ROWS;/);
  assert.match(gallerySrc, /usePhoenixCore\(\)/);
  assert.doesNotMatch(gallerySrc, /\busePhoenix\(\)/);

  const gridSrc = readSrc("screens/Grid.tsx");
  assert.match(gridSrc, /const dateSig = starts\.size > 0 \? dateMapSignature\(dateMap\) : "";/);
  assert.match(gridSrc, /selected: selectedRowIds\(row, selectedSet\)/);
  assert.doesNotMatch(gridSrc, /JSON\.stringify\(a\.imageEdit\)/);
  assert.match(gridSrc, /usePhoenixCore\(\)/);
  assert.doesNotMatch(gridSrc, /\busePhoenix\(\)/);

  const storeSrc = readSrc("store.tsx");
  assert.doesNotMatch(storeSrc, /const visibleItems = useMemo/);
  assert.match(storeSrc, /browseItems\(currentItems\.current, browseRef\.current\)/);
  assert.match(storeSrc, /reconcileSyncWindow\(/);
  assert.match(storeSrc, /peekPendingWindowChanges\(\)/);
  assert.match(storeSrc, /ackPendingWindowChanges\(delta\.revision\)/);
  assert.match(storeSrc, /loadTrash:\s*async \(\) => \{[\s\S]*?reconcilePendingWindow\(s\);/);
  assert.match(storeSrc, /const coreStore = useMemo<PhoenixCoreStore>/);
  assert.match(storeSrc, /const backgroundState = useMemo<PhoenixBackgroundState>/);
  assert.match(storeSrc, /const assistantState = useMemo<PhoenixAssistantState>/);
  assert.match(storeSrc, /const store = useMemo<Store>/);
  assert.match(storeSrc, /export function usePhoenixCore\(\): PhoenixCoreStore/);
  assert.match(storeSrc, /export function usePhoenixBackground\(\): PhoenixBackgroundState/);
  assert.match(storeSrc, /export function usePhoenixAssistant\(\): PhoenixAssistantState/);

  const wallChromeSrc = readSrc("screens/WallChrome.tsx");
  assert.match(wallChromeSrc, /usePhoenixCore\(\)/);
  assert.doesNotMatch(wallChromeSrc, /\busePhoenix\(\)/);

  const workspaceSrc = readSrc("screens/WorkspaceScreen.tsx");
  assert.match(workspaceSrc, /function AssistantChromeActionsBridge/);
  assert.match(workspaceSrc, /\{isAssistant \? <AssistantChromeActionsBridge onChange=\{setAssistantActions\} \/> : null\}/);
  const workspaceBody = workspaceSrc.slice(workspaceSrc.indexOf("export function WorkspaceScreen()"));
  assert.doesNotMatch(workspaceBody, /\buseAssistantChromeActions\(\)/);
});
