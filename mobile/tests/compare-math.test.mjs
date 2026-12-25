import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  COMPARE_DEFAULT_GAP,
  COMPARE_FULL_RES_ZOOM_THRESHOLD,
  COMPARE_PREFETCH_LOOKAHEAD,
  CompareCandidatePrefetcher,
  IDENTITY_TRANSFORM,
  advanceComparePane,
  applyCompareDoubleTap,
  applyComparePan,
  applyComparePinch,
  compareItemAspect,
  comparePaneFullResolution,
  comparePanesFullResolution,
  computeCompareLayout,
  createCompareState,
  createCompareZoomState,
  cycleCompareLayoutMode,
  keepComparePane,
  pruneCompareIds,
  removeCompareId,
  reprojectCompareZoom,
  resetCompareZoom,
  resolveCompareLayoutMode,
  setCompareLinked,
  swapComparePanes,
  swapCompareZoom,
  upcomingCompareCandidateIds,
} from "../src/ui/compareMath.ts";
import { shouldPrefetchOriginal } from "../src/ui/screens/viewerLayout.ts";

test("auto layout chooses side-by-side in landscape/wide viewports and stacked in narrow portrait", () => {
  // Narrow portrait phone -> stacked top/bottom.
  assert.equal(resolveCompareLayoutMode(390, 844, "auto"), "stacked");
  const portrait = computeCompareLayout({ viewportWidth: 390, viewportHeight: 800, mode: "auto" });
  assert.equal(portrait.resolved, "stacked");
  assert.equal(portrait.paneWidth, 390);
  assert.equal(portrait.paneHeight, (800 - COMPARE_DEFAULT_GAP) / 2);
  assert.deepEqual(portrait.left, { x: 0, y: 0, width: 390, height: portrait.paneHeight });
  assert.deepEqual(portrait.right, {
    x: 0,
    y: portrait.paneHeight + COMPARE_DEFAULT_GAP,
    width: 390,
    height: portrait.paneHeight,
  });

  // Landscape phone -> side-by-side.
  assert.equal(resolveCompareLayoutMode(844, 390, "auto"), "side-by-side");
  const landscape = computeCompareLayout({ viewportWidth: 844, viewportHeight: 390, mode: "auto", gap: 8 });
  assert.equal(landscape.resolved, "side-by-side");
  assert.equal(landscape.paneWidth, 418);
  assert.equal(landscape.paneHeight, 390);
  assert.deepEqual(landscape.left, { x: 0, y: 0, width: 418, height: 390 });
  assert.deepEqual(landscape.right, { x: 426, y: 0, width: 418, height: 390 });

  // Wide portrait tablet (>= 700pt) -> side-by-side.
  assert.equal(resolveCompareLayoutMode(768, 1024, "auto"), "side-by-side");

  // Explicit toggles override auto geometry.
  assert.equal(computeCompareLayout({ viewportWidth: 390, viewportHeight: 800, mode: "side-by-side" }).resolved, "side-by-side");
  assert.equal(computeCompareLayout({ viewportWidth: 1024, viewportHeight: 768, mode: "stacked" }).resolved, "stacked");

  // Layout cycle wraps cleanly.
  assert.equal(cycleCompareLayoutMode("auto"), "side-by-side");
  assert.equal(cycleCompareLayoutMode("side-by-side"), "stacked");
  assert.equal(cycleCompareLayoutMode("stacked"), "auto");
});

test("linked zoom and pan mirror focal zoom and constrained pan across both panes", () => {
  const sizes = {
    left: { width: 400, height: 400, aspect: 1 },
    right: { width: 400, height: 400, aspect: 1 },
  };
  let zoom = createCompareZoomState(true);

  // Double-tap on left mirrors to right.
  zoom = applyCompareDoubleTap({ state: zoom, side: "left", stagePoint: { x: 40, y: -20 }, sizes });
  assert.equal(zoom.left.zoom, 2.5);
  assert.equal(zoom.right.zoom, 2.5);
  assert.deepEqual(zoom.right.offset, zoom.left.offset);

  // Panning right mirrors back to left within constraints.
  zoom = applyComparePan({
    state: zoom,
    side: "right",
    startOffset: zoom.right.offset,
    delta: { x: 120, y: -80 },
    sizes,
  });
  assert.deepEqual(zoom.left.offset, zoom.right.offset);

  // Pinching left mirrors to right, and clamping holds on both panes.
  zoom = applyComparePinch({
    state: zoom,
    side: "left",
    start: zoom.left,
    scale: 2,
    focus: { x: 0, y: 0 },
    ended: true,
    sizes,
  });
  assert.equal(zoom.left.zoom, 5);
  assert.equal(zoom.right.zoom, 5);

  // Aspect-mismatched panes reproject linked pan without exceeding peer bounds.
  const mixedSizes = {
    left: { width: 400, height: 400, aspect: 1 },
    right: { width: 400, height: 400, aspect: 2 },
  };
  const mixed = applyCompareDoubleTap({
    state: createCompareZoomState(true),
    side: "left",
    stagePoint: { x: 50, y: 120 },
    sizes: mixedSizes,
    targetZoom: 2,
  });
  assert.equal(mixed.left.zoom, 2);
  assert.equal(mixed.right.zoom, 2);
  // Right image is 400x200 fitted -> at 2x zoom max vertical pan is (400 - 400)/2 = 0.
  assert.equal(mixed.right.offset.y, 0);
  assert.equal(mixed.right.offset.x, mixed.left.offset.x);
});

test("unlinked zoom and pan keep panes independent until re-linked", () => {
  const sizes = {
    left: { width: 400, height: 400, aspect: 1 },
    right: { width: 400, height: 400, aspect: 1 },
  };
  let zoom = createCompareZoomState(false);

  zoom = applyCompareDoubleTap({ state: zoom, side: "left", stagePoint: { x: 50, y: 0 }, sizes });
  assert.equal(zoom.left.zoom, 2.5);
  assert.deepEqual(zoom.right, IDENTITY_TRANSFORM);

  zoom = applyComparePan({
    state: zoom,
    side: "left",
    startOffset: zoom.left.offset,
    delta: { x: 40, y: 30 },
    sizes,
  });
  assert.deepEqual(zoom.right, IDENTITY_TRANSFORM);

  // Swap preserves each pane's independent transform with its swapped image.
  const swapped = swapCompareZoom(zoom);
  assert.equal(swapped.right.zoom, 2.5);
  assert.deepEqual(swapped.left, IDENTITY_TRANSFORM);

  // Re-linking aligns the peer to the master side.
  const relinked = setCompareLinked(swapped, true, "right", sizes);
  assert.equal(relinked.linked, true);
  assert.equal(relinked.left.zoom, 2.5);
  assert.deepEqual(relinked.left.offset, relinked.right.offset);

  // Reset restores both panes to 1x while keeping linked preference.
  const reset = resetCompareZoom(relinked);
  assert.equal(reset.linked, true);
  assert.deepEqual(reset.left, IDENTITY_TRANSFORM);
  assert.deepEqual(reset.right, IDENTITY_TRANSFORM);

  // Reprojecting on viewport resize scales pan proportionally.
  const resized = reprojectCompareZoom(
    relinked,
    sizes,
    {
      left: { width: 800, height: 800, aspect: 1 },
      right: { width: 800, height: 800, aspect: 1 },
    },
  );
  assert.equal(resized.left.offset.x, relinked.left.offset.x * 2);
});

test("candidate selection deduplicates, swaps, advances without duplicates, keeps, and removes cleanly", () => {
  const state = createCompareState(["a", "b", "a", "c", "d"], 0, 0);
  assert.deepEqual(state.ids, ["a", "b", "c", "d"]);
  assert.equal(state.leftIndex, 0);
  assert.equal(state.rightIndex, 1);

  // Swap exchanges left and right indices.
  const swapped = swapComparePanes(state);
  assert.equal(swapped.leftIndex, 1);
  assert.equal(swapped.rightIndex, 0);

  // Advance right skips left's current index and wraps cleanly across candidates.
  const adv1 = advanceComparePane(state, "right", 1);
  assert.equal(adv1.leftIndex, 0);
  assert.equal(adv1.rightIndex, 2); // c
  const adv2 = advanceComparePane(adv1, "right", 1);
  assert.equal(adv2.rightIndex, 3); // d
  const adv3 = advanceComparePane(adv2, "right", 1);
  assert.equal(adv3.rightIndex, 1); // wraps past 0 (left) -> 1 (b)

  // Backward advance also skips the opposite pane.
  const back = advanceComparePane(state, "right", -1);
  assert.equal(back.rightIndex, 3); // skips 0 -> 3 (d)

  // Keep left advances right; keep right advances left.
  const keptLeft = keepComparePane(state, "left");
  assert.equal(keptLeft.leftIndex, 0);
  assert.equal(keptLeft.rightIndex, 2);
  const keptRight = keepComparePane(state, "right");
  assert.equal(keptRight.rightIndex, 1);
  assert.equal(keptRight.leftIndex, 2);

  // Two-item compare cannot advance without duplicating.
  const pair = createCompareState(["x", "y"]);
  assert.deepEqual(advanceComparePane(pair, "left", 1), pair);

  // Removing the left candidate keeps the right item pinned and loads the next candidate into left.
  const afterRemoveLeft = removeCompareId(adv1, "a"); // was left=a(0), right=c(2) -> remaining [b, c, d]
  assert.deepEqual(afterRemoveLeft.ids, ["b", "c", "d"]);
  assert.equal(afterRemoveLeft.ids[afterRemoveLeft.rightIndex], "c");
  assert.notEqual(afterRemoveLeft.leftIndex, afterRemoveLeft.rightIndex);

  // Removing down to 1 item leaves a valid single-item state.
  const downToOne = removeCompareId(pair, "x");
  assert.deepEqual(downToOne, { ids: ["y"], leftIndex: 0, rightIndex: 0 });
  const downToZero = removeCompareId(downToOne, "y");
  assert.deepEqual(downToZero, { ids: [], leftIndex: 0, rightIndex: 0 });

  // Pruning vanished/re-locked items is a no-op reference when all remain available and drops locked ones cleanly.
  assert.equal(pruneCompareIds(state, () => true), state);
  const pruned = pruneCompareIds(state, (id) => id !== "a" && id !== "c");
  assert.deepEqual(pruned.ids, ["b", "d"]);
  assert.notEqual(pruned.leftIndex, pruned.rightIndex);
  assert.deepEqual(pruneCompareIds(state, () => false), { ids: [], leftIndex: 0, rightIndex: 0 });
});

test("compareItemAspect preserves true un-clamped aspect with crop and rotation", () => {
  assert.equal(compareItemAspect(undefined), 0);
  assert.equal(compareItemAspect({ width: 0, height: 100 }), 0);
  // Wide panorama is not clamped to grid limits.
  assert.equal(compareItemAspect({ width: 4000, height: 800 }), 5);
  // Tall screenshot is not clamped to grid limits.
  assert.equal(compareItemAspect({ width: 400, height: 2000 }), 0.2);
  // Crop adjusts aspect ratio; odd quarter-turns invert it.
  assert.equal(
    compareItemAspect({ width: 1600, height: 800, imageEdit: { turns: 0, crop: { w: 0.5, h: 1 } } }),
    1,
  );
  assert.equal(
    compareItemAspect({ width: 1600, height: 800, imageEdit: { turns: 1, crop: null } }),
    0.5,
  );
  assert.equal(
    compareItemAspect({ width: 1600, height: 800, imageEdit: { turns: 2, crop: null } }),
    2,
  );
});

test("compare panes decode view-sized bitmaps at 1x zoom and upgrade to full resolution only when zoomed", () => {
  const sizes = {
    left: { width: 400, height: 400, aspect: 1 },
    right: { width: 400, height: 400, aspect: 1 },
  };

  assert.equal(comparePaneFullResolution(1), false);
  assert.equal(comparePaneFullResolution(COMPARE_FULL_RES_ZOOM_THRESHOLD), false);
  assert.equal(comparePaneFullResolution(COMPARE_FULL_RES_ZOOM_THRESHOLD + 0.01), true);
  assert.equal(comparePaneFullResolution(Number.NaN), false);

  // At initial 1x zoom, both panes stay in view-sized decode mode.
  const initial = createCompareZoomState(true);
  assert.deepEqual(comparePanesFullResolution(initial), { left: false, right: false });

  // Linked double-tap upgrades both panes to full resolution; resetting drops both back to view-sized.
  const linkedZoomed = applyCompareDoubleTap({
    state: initial,
    side: "left",
    stagePoint: { x: 0, y: 0 },
    sizes,
  });
  assert.deepEqual(comparePanesFullResolution(linkedZoomed), { left: true, right: true });
  assert.deepEqual(comparePanesFullResolution(resetCompareZoom(linkedZoomed)), { left: false, right: false });

  // Unlinked zoom upgrades only the zoomed pane while keeping the 1x peer view-sized.
  const unlinkedZoomed = applyCompareDoubleTap({
    state: createCompareZoomState(false),
    side: "left",
    stagePoint: { x: 0, y: 0 },
    sizes,
  });
  assert.deepEqual(comparePanesFullResolution(unlinkedZoomed), { left: true, right: false });
  assert.deepEqual(comparePanesFullResolution(swapCompareZoom(unlinkedZoomed)), { left: false, right: true });

  // CompareScreen passes explicit per-pane fullResolution prop to Thumb and wires CompareCandidatePrefetcher.
  const compareSrc = readFileSync(new URL("../src/ui/screens/CompareScreen.tsx", import.meta.url), "utf8");
  assert.match(compareSrc, /<Thumb[\s\S]*?useOriginal[\s\S]*?fullResolution=\{fullResolution\}/);
  assert.match(compareSrc, /comparePanesFullResolution\(/);
  assert.match(compareSrc, /fullResolution=\{paneZoomed\.left\}/);
  assert.match(compareSrc, /fullResolution=\{paneZoomed\.right\}/);
  assert.match(compareSrc, /new CompareCandidatePrefetcher\(/);
  assert.match(compareSrc, /isProtected:\s*\(id\)\s*=>\s*Boolean\(storeRef\.current\.isItemProtected\?\.\(id\)\)/);
  assert.match(compareSrc, /store\.libraryStats\.libraryFingerprint/);
  assert.match(compareSrc, /store\.libraryStats\.lockGeneration/);
  assert.match(compareSrc, /focused && !store\.demoMode && store\.connectionStatus === "connected"/);
  assert.match(compareSrc, /pruneCompareIds[\s\S]*?store\.libraryStats\.lockGeneration/);
  assert.match(compareSrc, /prefetcherRef\.current\?\.cancel\(\)/);
});

test("upcomingCompareCandidateIds prioritizes next Keep/Next candidates without duplicating visible panes", () => {
  // Two-item compare has no upcoming candidates.
  assert.deepEqual(upcomingCompareCandidateIds(createCompareState(["a", "b"])), []);
  assert.deepEqual(upcomingCompareCandidateIds(createCompareState(["a"])), []);
  assert.deepEqual(upcomingCompareCandidateIds(createCompareState(["a", "b", "c"]), 0), []);

  // Standard 5-item queue at (left=0, right=1): next 2 candidates are c and d.
  const s0 = createCompareState(["a", "b", "c", "d", "e"], 0, 1);
  assert.deepEqual(upcomingCompareCandidateIds(s0, COMPARE_PREFETCH_LOOKAHEAD), ["c", "d"]);
  assert.deepEqual(upcomingCompareCandidateIds(s0, 1), ["c"]);

  // After Keep A (right advances to c), upcoming candidates are d (Keep A / Next B) and b (Keep B / Next A).
  const s1 = keepComparePane(s0, "left");
  assert.equal(s1.ids[s1.leftIndex], "a");
  assert.equal(s1.ids[s1.rightIndex], "c");
  assert.deepEqual(upcomingCompareCandidateIds(s1, 2), ["d", "b"]);

  // When panes sit far apart (left=0, right=3), step 1 covers both immediate next actions: right->e and left->b.
  const apart = createCompareState(["a", "b", "c", "d", "e"], 0, 3);
  assert.deepEqual(upcomingCompareCandidateIds(apart, 2), ["e", "b"]);
  assert.deepEqual(upcomingCompareCandidateIds(apart, 3), ["e", "b", "c"]);

  // 3-item queue has only 1 upcoming candidate regardless of lookahead.
  assert.deepEqual(upcomingCompareCandidateIds(createCompareState(["a", "b", "c"], 0, 1), 2), ["c"]);
});

test("CompareCandidatePrefetcher warms upcoming candidates, respects original eligibility, and cancels on queue change or unmount", async () => {
  const flush = () => new Promise((resolve) => setImmediate(resolve));
  const items = new Map([
    ["a", { id: "a", kind: "image", ext: "jpg", size: 500_000, width: 1600, height: 1200 }],
    ["b", { id: "b", kind: "image", ext: "jpg", size: 500_000, width: 1600, height: 1200 }],
    ["c", { id: "c", kind: "image", ext: "jpg", size: 500_000, width: 1600, height: 1200 }],
    ["d", { id: "d", kind: "image", ext: "dng", size: 5_000_000, width: 4000, height: 3000 }], // RAW: thumb only
    ["e", { id: "e", kind: "other", ext: "zip", size: 100_000, width: 0, height: 0 }], // non-media: skipped
    ["f", { id: "f", kind: "image", ext: "png", size: 800_000, width: 1920, height: 1080 }],
  ]);

  const calls = [];
  const aborted = [];
  const pending = new Map();

  const prefetcher = new CompareCandidatePrefetcher({
    getItem: (id) => items.get(id),
    shouldPrefetchOriginal,
    maxConcurrent: 2,
    lookahead: 2,
    prefetchMedia: (id, kind, signal) => {
      calls.push({ id, kind });
      if (kind === "thumbnail") {
        return new Promise((resolve, reject) => {
          const entry = { resolve, reject, signal };
          pending.set(id, entry);
          signal.addEventListener(
            "abort",
            () => {
              if (pending.get(id) === entry) {
                pending.delete(id);
                aborted.push(id);
                reject(new Error("aborted"));
              }
            },
            { once: true },
          );
        });
      }
      return undefined;
    },
  });

  // Initial compare (a, b): warms upcoming c and d thumbnails in parallel (maxConcurrent=2).
  const s0 = createCompareState(["a", "b", "c", "d", "e", "f"], 0, 1);
  assert.deepEqual(prefetcher.update(s0, true), ["c", "d"]);
  assert.equal(prefetcher.inFlightCount, 2);
  assert.deepEqual(calls, [
    { id: "c", kind: "thumbnail" },
    { id: "d", kind: "thumbnail" },
  ]);

  // Complete c and d thumbnails: c warms original (standard jpg), d skips original (RAW dng).
  pending.get("c").resolve();
  pending.delete("c");
  pending.get("d").resolve();
  pending.delete("d");
  await flush();
  await flush();
  assert.equal(prefetcher.inFlightCount, 0);
  assert.deepEqual(calls, [
    { id: "c", kind: "thumbnail" },
    { id: "d", kind: "thumbnail" },
    { id: "c", kind: "original" },
  ]);

  // Queue changes so upcoming candidates are e (skipped kind="other") and f: only f starts warming.
  const s1 = createCompareState(["a", "b", "c", "d", "e", "f"], 0, 3); // visible: a, d; next right=e, next left=b
  assert.deepEqual(prefetcher.update(s1, true), ["b"]);
  assert.equal(pending.has("b"), true);

  // Immediately changing queue to (c, d) -> upcoming is f (e skipped) aborts stale in-flight b before b warms original!
  const s2 = createCompareState(["c", "d", "f"], 0, 1);
  assert.deepEqual(prefetcher.update(s2, true), ["f"]);
  assert.deepEqual(aborted, ["b"]);
  assert.equal(calls.some((c) => c.id === "b" && c.kind === "original"), false);
  assert.equal(pending.has("f"), true);

  // Unmount / cancel aborts in-flight f immediately and skips f's original prefetch.
  prefetcher.cancel();
  await flush();
  assert.deepEqual(aborted, ["b", "f"]);
  assert.equal(prefetcher.inFlightCount, 0);
  assert.equal(calls.some((c) => c.id === "f" && c.kind === "original"), false);

  // Offline / unfocused update cancels without starting new fetches.
  assert.deepEqual(prefetcher.update(s2, false), []);
  assert.equal(prefetcher.inFlightCount, 0);

  // Reset clears dedup cache so previously warmed candidate c can be warmed again after server switch.
  prefetcher.reset();
  const callsBeforeReset = calls.length;
  assert.deepEqual(prefetcher.update(s0, true), ["c", "d"]);
  assert.equal(calls.length, callsBeforeReset + 2);
  prefetcher.cancel();
});

test("CompareCandidatePrefetcher never prefetches protected items (thumbnail or original) and clears pending work on lock transitions", async () => {
  const flush = () => new Promise((resolve) => setImmediate(resolve));
  const items = new Map([
    ["a", { id: "a", kind: "image", ext: "jpg", size: 400_000, width: 1200, height: 800 }],
    ["b", { id: "b", kind: "image", ext: "jpg", size: 400_000, width: 1200, height: 800 }],
    ["secret", { id: "secret", kind: "image", ext: "jpg", size: 400_000, width: 1200, height: 800 }],
    ["public", { id: "public", kind: "image", ext: "jpg", size: 400_000, width: 1200, height: 800 }],
  ]);

  const protectedIds = new Set(["secret"]);
  const calls = [];
  const aborted = [];
  const pending = new Map();

  const prefetcher = new CompareCandidatePrefetcher({
    getItem: (id) => items.get(id),
    isProtected: (id) => protectedIds.has(id),
    shouldPrefetchOriginal,
    maxConcurrent: 2,
    lookahead: 2,
    prefetchMedia: (id, kind, signal) => {
      calls.push({ id, kind });
      if (kind === "thumbnail") {
        return new Promise((resolve, reject) => {
          const entry = { resolve, reject };
          pending.set(id, entry);
          signal.addEventListener(
            "abort",
            () => {
              if (pending.get(id) === entry) {
                pending.delete(id);
                aborted.push(id);
                reject(new Error("aborted"));
              }
            },
            { once: true },
          );
        });
      }
      return undefined;
    },
  });

  const s0 = createCompareState(["a", "b", "secret", "public"], 0, 1);

  // Protected candidate "secret" is excluded from update(), never fetched (thumbnail or original), and never marked seen.
  assert.deepEqual(prefetcher.update(s0, true), ["public"]);
  assert.deepEqual(calls, [{ id: "public", kind: "thumbnail" }]);
  assert.equal(calls.some((c) => c.id === "secret"), false);

  // If "public" becomes protected mid-thumbnail (e.g. Desktop locks its folder before thumbnail resolves),
  // it must NOT fetch original and must NOT be marked seen.
  protectedIds.add("public");
  pending.get("public").resolve();
  pending.delete("public");
  await flush();
  await flush();
  assert.equal(calls.some((c) => c.id === "public" && c.kind === "original"), false);
  assert.equal(prefetcher.inFlightCount, 0);

  // Once "public" is no longer protected, it was never marked seen, so a subsequent update warms both thumb and original.
  protectedIds.delete("public");
  assert.deepEqual(prefetcher.update(s0, true), ["public"]);
  assert.equal(pending.has("public"), true);

  // Lock-state reset (e.g. lockGeneration / folderLockRevision bump) immediately aborts in-flight work.
  prefetcher.reset();
  await flush();
  assert.deepEqual(aborted, ["public"]);
  assert.equal(prefetcher.inFlightCount, 0);

  // If "secret" is later unprotected (e.g. moved out of protected folder), it warms normally because it was never marked seen.
  protectedIds.delete("secret");
  assert.deepEqual(prefetcher.update(s0, true), ["secret", "public"]);
  assert.equal(pending.has("secret"), true);
  assert.equal(pending.has("public"), true);
  prefetcher.cancel();
});
