// Behavioral regression tests for bounded Viewer sequences, accumulated-window revalidation,
// concurrent append cancellation, and reconnect/total reconciliation on 1.5M-scale libraries.

import assert from "node:assert/strict";
import test from "node:test";

import { MAX_SEQUENCE_WINDOW, SequenceRegistry } from "../src/ui/collections/sequences.ts";
import { reconcileSidebarCounts } from "../src/ui/collections/aggregates.ts";
import { applyAppendResult, revalidateWindow } from "../src/ui/workspace/pageWindow.ts";

function makeItem(n, overrides = {}) {
  return {
    id: `item-${n}`,
    name: `Photo ${n}`,
    ext: "jpg",
    kind: "image",
    size: 1024,
    width: 800,
    height: 1200,
    star: 0,
    favourite: false,
    seen: false,
    trashed: false,
    tags: [],
    folders: [],
    palettes: [],
    url: "",
    annotation: "",
    createdAt: 1_700_000_000_000 + n * 1000,
    modifiedAt: 1_700_000_000_000 + n * 1000,
    ...overrides,
  };
}

const ALL_QUERY = { base: { kind: "all" }, sort: { key: "created", direction: "desc" } };

test("SequenceRegistry centers bounded 1,200-item window around selected index beyond 1,200 and adjusts cursors", () => {
  const registry = new SequenceRegistry();
  const ids = Array.from({ length: 2_000 }, (_, i) => `item-${i}`);
  // Tapping item 1,301 (0-based index 1301) must open item-1301, never clamp to item-1199.
  const registered = registry.register(
    { ids, index: 1301, windowStart: 0, total: 1_510_328 },
    { query: ALL_QUERY, previousCursor: null, nextCursor: "2000" },
  );

  assert.equal(registered.ids.length, MAX_SEQUENCE_WINDOW);
  assert.equal(registered.ids[registered.index], "item-1301");
  assert.equal(registered.windowStart + registered.index, 1301);

  const session = registry.get(registered.sessionKey);
  assert.ok(session);
  assert.ok(session.previousCursor !== null, "trimmed leading items expose a previousCursor");
  assert.equal(session.nextCursor, String(registered.windowStart + registered.ids.length));
  assert.equal(session.total, 1_510_328);

  // Tapping item 0 still starts at 0 with previousCursor null.
  const head = registry.register(
    { ids, index: 0, windowStart: 0, total: 1_510_328 },
    { query: ALL_QUERY, previousCursor: null, nextCursor: "2000" },
  );
  assert.equal(head.ids[head.index], "item-0");
  assert.equal(head.windowStart, 0);
  const headSession = registry.get(head.sessionKey);
  assert.equal(headSession.previousCursor, null);
  assert.equal(headSession.nextCursor, String(MAX_SEQUENCE_WINDOW));

  // Starting from a deep window (windowStart=4800) with a stale 600-item chunk previousCursor ("4200"),
  // Viewer must derive previousCursor using its own 120-item step ("4680") so backward paging never skips 480 items.
  const deepIds = Array.from({ length: 600 }, (_, i) => `item-${4800 + i}`);
  const deep = registry.register(
    { ids: deepIds, index: 0, windowStart: 4800, total: 1_510_328 },
    { query: ALL_QUERY, previousCursor: "4200", nextCursor: "5400" },
  );
  const deepSession = registry.get(deep.sessionKey);
  assert.equal(deepSession.previousCursor, "4680");
  assert.equal(deepSession.nextCursor, "5400");
});

test("revalidateWindow preserves boundary items on top insertion and removes deleted deep-page items", async () => {
  // Backing collection of 900 items; user previously loaded 750 items (across pages).
  const backing = Array.from({ length: 900 }, (_, i) => makeItem(i));
  // Mutate backing: insert new item at index 0, delete item-700.
  backing.unshift(makeItem("new-0"));
  const delIdx = backing.findIndex((item) => item.id === "item-700");
  backing.splice(delIdx, 1);

  const requests = [];
  const read = async (_query, cursor = null, limit = 120) => {
    const offset = cursor ? Number(cursor) : 0;
    requests.push({ offset, limit });
    const slice = backing.slice(offset, offset + limit);
    return {
      key: "test",
      items: slice,
      previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
      nextCursor: offset + slice.length < backing.length ? String(offset + slice.length) : null,
      total: backing.length,
      source: "live",
      loading: false,
      error: null,
    };
  };

  const result = await revalidateWindow(read, ALL_QUERY, null, 750, () => true, 300);
  assert.ok(result);
  // Bounded requests: 300 + 300 + 150 = 750
  assert.deepEqual(requests, [
    { offset: 0, limit: 300 },
    { offset: 300, limit: 300 },
    { offset: 600, limit: 150 },
  ]);
  assert.equal(result.items.length, 750);
  // New first item present, former boundary item-599 NOT dropped, deleted item-700 GONE.
  assert.equal(result.items[0].id, "item-new-0");
  assert.ok(result.items.some((item) => item.id === "item-599"), "boundary item-599 preserved");
  assert.ok(!result.items.some((item) => item.id === "item-700"), "deleted deep item-700 removed");
  assert.equal(result.nextCursor, "750");
  assert.equal(result.total, backing.length);
});

test("applyAppendResult ignores stale generation or mismatched cursor so concurrent pagination never terminates scrolling", () => {
  const page0 = Array.from({ length: 120 }, (_, i) => makeItem(i));
  const page1 = Array.from({ length: 120 }, (_, i) => makeItem(120 + i));
  const state = {
    key: "all",
    windowStartCursor: null,
    items: page0,
    previousCursor: null,
    nextCursor: "120",
    total: 1_510_328,
    source: "live",
    error: null,
  };

  // First append at gen=1, cursor="120" succeeds -> advances nextCursor to "240"
  const afterFirst = applyAppendResult(state, {
    key: "all",
    windowStartCursor: null,
    expectedCursor: "120",
    activeGeneration: 1,
    requestGeneration: 1,
    nextPage: {
      key: "all",
      items: page1,
      previousCursor: "0",
      nextCursor: "240",
      total: 1_510_328,
      source: "live",
      loading: false,
      error: null,
    },
  });
  assert.equal(afterFirst.items.length, 240);
  assert.equal(afterFirst.nextCursor, "240");

  // Duplicate in-flight response for cursor="120" arrives after cursor already moved to "240":
  // MUST be ignored instead of seeing 0 new items and nulling out nextCursor!
  const afterDuplicate = applyAppendResult(afterFirst, {
    key: "all",
    windowStartCursor: null,
    expectedCursor: "120",
    activeGeneration: 1,
    requestGeneration: 1,
    nextPage: {
      key: "all",
      items: page1,
      previousCursor: "0",
      nextCursor: "240",
      total: 1_510_328,
      source: "live",
      loading: false,
      error: null,
    },
  });
  assert.equal(afterDuplicate, afterFirst);
  assert.equal(afterDuplicate.nextCursor, "240");

  // Response from an older generation (before a refresh bumped activeGeneration to 2) MUST be ignored!
  const afterStaleGen = applyAppendResult(afterFirst, {
    key: "all",
    windowStartCursor: null,
    expectedCursor: "240",
    activeGeneration: 2,
    requestGeneration: 1,
    nextPage: {
      key: "all",
      items: [],
      previousCursor: "120",
      nextCursor: null,
      total: 240,
      source: "partial",
      loading: false,
      error: null,
    },
  });
  assert.equal(afterStaleGen, afterFirst);
  assert.equal(afterStaleGen.nextCursor, "240");
});

test("reconcileSidebarCounts preserves authoritative 1.5M desktop totals during partial/rebuilding sync", () => {
  const partialLocal = { all: 4096, recent: 4096, unsorted: 0, favorites: 0, tags: 12076, untagged: 98, duplicates: 0, trash: 0 };
  const reconciled = reconcileSidebarCounts(partialLocal, { totalItems: 1_510_328, totalTags: 12_376 }, true);
  assert.equal(reconciled.all, 1_510_328);
  assert.equal(reconciled.recent, 5_000);
  assert.equal(reconciled.tags, 12_376);
});
