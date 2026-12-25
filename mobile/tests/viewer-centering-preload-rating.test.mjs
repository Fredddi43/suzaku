import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  ORIGINAL_PREFETCH_MAX_BYTES,
  ORIGINAL_PREFETCH_MAX_PIXELS,
  RATING_POPOVER_HEIGHT,
  RATING_POPOVER_WIDTH,
  createPrefetchDeduper,
  darkTopBarLayout,
  filmstripLayout,
  filmstripPrefetchWindow,
  neighbourOriginalOrder,
  railRatingPopoverLayout,
  shouldPrefetchOriginal,
} from "../src/ui/screens/viewerLayout.ts";
import { foldedMenuEntries } from "../src/ui/chrome/geometry.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/${rel}`, import.meta.url), "utf8");

test("darkTopBarLayout centers ViewerTitle symmetrically across phones, Duo poses, and iPad docked widths", () => {
  const cases = [
    { name: "iPhone SE portrait", width: 320, actions: 5 },
    { name: "iPhone 15 portrait", width: 393, actions: 5 },
    { name: "iPhone Pro Max portrait", width: 430, actions: 5 },
    { name: "iPad docked inspector", width: 500, actions: 5 },
    { name: "Duo wide docked inspector", width: 546, actions: 5 },
    { name: "Duo open portrait", width: 669, actions: 5 },
    { name: "iPhone landscape", width: 726, actions: 5 },
    { name: "iPad full width", width: 1024, actions: 5 },
  ];

  for (const c of cases) {
    const leading = 44;
    const layout = darkTopBarLayout({
      width: c.width,
      leading,
      actionCount: c.actions,
      maxActions: 4,
      hasBack: true,
    });
    const leftEdge = 16 + leading + Math.max(0, layout.balance);
    const rightEdge = c.width - 16 - layout.trailing - Math.max(0, -layout.balance);
    const center = (leftEdge + rightEdge) / 2;
    assert.equal(
      center,
      c.width / 2,
      `${c.name} (${c.width}pt): title container center (${center}) must equal viewport center (${c.width / 2})`,
    );
    assert.ok(layout.titleWidth >= 144, `${c.name}: centered title width (${layout.titleWidth}) must fit without clipping`);
    assert.ok(leftEdge >= 16 + leading, `${c.name}: title must not collide with Back button`);
    assert.ok(rightEdge <= c.width - 16 - layout.trailing, `${c.name}: title must not collide with action capsule`);
  }

  // Ultra-narrow split fallback clamps balance gracefully without negative widths.
  const narrow = darkTopBarLayout({ width: 260, leading: 44, actionCount: 4, maxActions: 4, hasBack: true });
  assert.ok(narrow.titleWidth >= 100);
  assert.ok(narrow.budget >= 1);
});

test("filmstripLayout centers active thumbnail on odd overflowing slots and tight-fits shorter strips", () => {
  // Even capacity (10 slots for 560pt) with overflow drops to 9 (odd) so active thumb is dead-center.
  const wideOverflow = filmstripLayout(560, 81, 52);
  assert.equal(wideOverflow.visibleCount, 9);
  assert.equal(wideOverflow.width, 9 * 52);
  assert.equal(wideOverflow.anchorAlignment, 0.5);
  assert.equal((wideOverflow.width - 52) * wideOverflow.anchorAlignment, 4 * 52);

  // Odd capacity (7 slots) keeps all 7 slots with exact 0.5 center alignment.
  const oddOverflow = filmstripLayout(390, 40, 52);
  assert.equal(oddOverflow.visibleCount, 7);
  assert.equal(oddOverflow.width, 7 * 52);
  assert.equal(oddOverflow.anchorAlignment, 0.5);
  assert.equal((oddOverflow.width - 52) * oddOverflow.anchorAlignment, 3 * 52);

  // Fewer items than capacity (even or odd) keep their exact item count and 0.5 alignment.
  for (const count of [2, 3, 4, 6, 8, 10]) {
    const shortStrip = filmstripLayout(560, count, 52);
    assert.equal(shortStrip.visibleCount, count);
    assert.equal(shortStrip.width, count * 52);
    assert.equal(shortStrip.anchorAlignment, 0.5);
  }
});

test("filmstripPrefetchWindow prioritizes visible items then directional lookahead and clamps edges", () => {
  // Idle / open around middle (offset 20 * 52 = 1040, viewport 5 * 52 = 260).
  const idle = filmstripPrefetchWindow({
    itemCount: 81,
    scrollX: 20 * 52,
    viewportWidth: 5 * 52,
    stride: 52,
    direction: 0,
    trailBuffer: 6,
  });
  assert.equal(idle.visibleStart, 20);
  assert.equal(idle.visibleEnd, 24);
  assert.equal(idle.indices[0], 22, "idle warms center thumbnail first");
  assert.equal(Math.min(...idle.indices), 14, "includes -6 behind visibleStart");
  assert.equal(Math.max(...idle.indices), 30, "includes +6 ahead of visibleEnd");
  assert.equal(new Set(idle.indices).size, idle.indices.length, "no duplicate indices");

  // Scrolling right (forward): visible [10..14] first, then +14 lookahead [15..28], then small trail [6..9].
  const forward = filmstripPrefetchWindow({
    itemCount: 81,
    scrollX: 10 * 52,
    viewportWidth: 5 * 52,
    stride: 52,
    direction: 1,
    leadBuffer: 14,
    trailBuffer: 6,
  });
  assert.equal(forward.visibleStart, 10);
  assert.equal(forward.visibleEnd, 14);
  assert.deepEqual(forward.indices.slice(0, 5), [10, 11, 12, 13, 14]);
  assert.deepEqual(forward.indices.slice(5, 19), [15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28]);
  assert.deepEqual(forward.indices.slice(19), [9, 8, 7, 6]);

  // Scrolling left (backward): visible [34..30], then -14 lookahead [29..16], then small trail [35..38].
  const backward = filmstripPrefetchWindow({
    itemCount: 81,
    scrollX: 30 * 52,
    viewportWidth: 5 * 52,
    stride: 52,
    direction: -1,
    leadBuffer: 14,
    trailBuffer: 6,
  });
  assert.equal(backward.visibleStart, 30);
  assert.equal(backward.visibleEnd, 34);
  assert.deepEqual(backward.indices.slice(0, 5), [34, 33, 32, 31, 30]);
  assert.deepEqual(backward.indices.slice(5, 19), [29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16]);
  assert.deepEqual(backward.indices.slice(19), [35, 36, 37, 38]);

  // Fast scroll lookahead clamps cleanly at start (overscroll negative x) and end of list.
  const atStart = filmstripPrefetchWindow({
    itemCount: 12,
    scrollX: -48,
    viewportWidth: 5 * 52,
    stride: 52,
    direction: -1,
    leadBuffer: 20,
  });
  assert.equal(atStart.visibleStart, 0);
  assert.ok(atStart.indices.every((i) => i >= 0 && i < 12));

  const atEnd = filmstripPrefetchWindow({
    itemCount: 12,
    scrollX: 9999,
    viewportWidth: 5 * 52,
    stride: 52,
    direction: 1,
    leadBuffer: 20,
  });
  assert.equal(atEnd.visibleEnd, 11);
  assert.ok(atEnd.indices.every((i) => i >= 0 && i < 12));

  // Empty strip returns empty plan safely.
  const empty = filmstripPrefetchWindow({ itemCount: 0, scrollX: 0, viewportWidth: 260, stride: 52 });
  assert.deepEqual(empty.indices, []);
});

test("shouldPrefetchOriginal allows normal images and skips videos, PDFs, SVGs, PSDs, RAWs, animated, and huge files", () => {
  const base = { kind: "image", ext: "jpg", size: 2_500_000, width: 2400, height: 1600 };
  assert.equal(shouldPrefetchOriginal(base), true);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "PNG" }), true);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "webp" }), true);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "heic" }), true);
  assert.equal(shouldPrefetchOriginal(undefined), false);
  assert.equal(shouldPrefetchOriginal({ ...base, kind: "video", ext: "mp4" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, kind: "animated_image", ext: "gif" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, kind: "other", ext: "pdf" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "pdf" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "svg" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "svgz" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "psd" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "dng" }), false);
  assert.equal(shouldPrefetchOriginal({ ...base, ext: "tiff" }), false);
  assert.equal(ORIGINAL_PREFETCH_MAX_PIXELS, 16_000_000);
  assert.equal(shouldPrefetchOriginal({ ...base, size: ORIGINAL_PREFETCH_MAX_BYTES + 1 }), false);
  assert.equal(
    shouldPrefetchOriginal({ ...base, width: 4000, height: 4001 }),
    false,
    "images over 16 MP are skipped for original prefetch",
  );
  assert.equal(
    shouldPrefetchOriginal({ ...base, width: 4000, height: 4000 }),
    true,
    "images at 16 MP are eligible for original prefetch",
  );
});

test("neighbourOriginalOrder avoids 3-slot originals LRU thrash across forward, backward, and reversed swipes", () => {
  // Simulate api.ts's 3-slot originals LRU Map (touch promotes to MRU; miss inserts and evicts oldest).
  const createOriginalsLru = () => {
    const map = new Map();
    const fetches = [];
    const touch = (id) => {
      if (map.has(id)) {
        map.delete(id);
        map.set(id, true);
        return false; // cache hit
      }
      fetches.push(id);
      map.set(id, true);
      if (map.size > 3) {
        const oldest = map.keys().next();
        if (!oldest.done) map.delete(oldest.value);
      }
      return true; // cache miss (network fetch)
    };
    return { map, fetches, touch };
  };

  const lru = createOriginalsLru();
  const ids = Array.from({ length: 20 }, (_, i) => `item-${i}`);
  let prevIndex = null;

  const visit = (index) => {
    // 1. Mounted Slide touches current item.
    lru.touch(ids[index]);
    // 2. Effect warms adjacent originals in neighbourOriginalOrder.
    for (const distance of neighbourOriginalOrder(index, prevIndex)) {
      const target = ids[index + distance];
      if (target) lru.touch(target);
    }
    prevIndex = index;
  };

  // Initial open at index 5 fetches {5, 4, 6} -> 3 fetches total.
  visit(5);
  assert.deepEqual(lru.fetches, ["item-5", "item-4", "item-6"]);

  // 5 consecutive forward swipes (5 -> 6 -> 7 -> 8 -> 9 -> 10):
  // Each swipe must trigger strictly ONE new fetch (the newly adjacent item ahead), never re-fetching prev!
  for (const next of [6, 7, 8, 9, 10]) {
    const before = lru.fetches.length;
    visit(next);
    assert.deepEqual(
      lru.fetches.slice(before),
      [`item-${next + 1}`],
      `forward swipe to ${next} must only fetch item-${next + 1}`,
    );
    assert.deepEqual(
      [...lru.map.keys()].sort(),
      [`item-${next - 1}`, `item-${next}`, `item-${next + 1}`].sort(),
    );
  }

  // Immediate direction reversal + 4 consecutive backward swipes (10 -> 9 -> 8 -> 7 -> 6):
  // Each backward swipe must trigger strictly ONE new fetch (the newly adjacent item behind)!
  for (const next of [9, 8, 7, 6]) {
    const before = lru.fetches.length;
    visit(next);
    assert.deepEqual(
      lru.fetches.slice(before),
      [`item-${next - 1}`],
      `backward swipe to ${next} must only fetch item-${next - 1}`,
    );
    assert.deepEqual(
      [...lru.map.keys()].sort(),
      [`item-${next - 1}`, `item-${next}`, `item-${next + 1}`].sort(),
    );
  }
});

test("foldedMenuEntries passes anchor to folded actions defining onPressWithAnchor and falls back to onPress", () => {
  const calls = [];
  const anchor = { side: "right", inset: 92, y: 244, align: "top" };
  const actions = [
    {
      label: "Rate",
      icon: "star",
      onPress: () => calls.push({ kind: "plain" }),
      onPressWithAnchor: (a) => calls.push({ kind: "anchored", anchor: a }),
    },
    {
      label: "Favorite",
      icon: "heart",
      onPress: () => calls.push({ kind: "fav" }),
    },
    {
      label: "More",
      icon: "ellipsis",
      menu: [{ label: "Share", icon: "share", onPress: () => calls.push({ kind: "share" }) }],
    },
  ];

  const withAnchor = foldedMenuEntries(actions, anchor);
  assert.equal(withAnchor.length, 3);
  withAnchor[0].onPress();
  withAnchor[1].onPress();
  withAnchor[2].onPress();
  assert.deepEqual(calls, [
    { kind: "anchored", anchor },
    { kind: "fav" },
    { kind: "share" },
  ]);

  calls.length = 0;
  const withoutAnchor = foldedMenuEntries(actions);
  withoutAnchor[0].onPress();
  assert.deepEqual(calls, [{ kind: "plain" }]);
});

test("createPrefetchDeduper deduplicates repeated ids and evicts oldest entries past capacity", () => {
  const deduper = createPrefetchDeduper(3);
  assert.equal(deduper.claim("a"), true);
  assert.equal(deduper.claim("b"), true);
  assert.equal(deduper.claim("a"), false, "already warm id is skipped and refreshed");
  assert.equal(deduper.claim("c"), true);
  assert.equal(deduper.size, 3);
  // Adding "d" evicts "b" (least recently touched, since "a" was refreshed).
  assert.equal(deduper.claim("d"), true);
  assert.equal(deduper.has("b"), false);
  assert.equal(deduper.has("a"), true);
  assert.equal(deduper.claim("b"), true, "evicted id can be re-warmed when scrolled back into view");
  deduper.clear();
  assert.equal(deduper.size, 0);
  assert.equal(deduper.claim("a"), true);
});

test("railRatingPopoverLayout anchors beside left/right rail buttons and clamps within safe bounds", () => {
  // Right rail (Duo portrait 466x678, right strip 84, inset 92).
  const rightRail = railRatingPopoverLayout({
    anchor: { side: "right", inset: 92, y: 310, align: "top" },
    windowWidth: 466,
    windowHeight: 678,
    safeLeft: 0,
    safeRight: 84,
    safeTop: 0,
    safeBottom: 34,
  });
  assert.equal(rightRail.width, RATING_POPOVER_WIDTH);
  assert.equal(rightRail.height, RATING_POPOVER_HEIGHT);
  assert.equal(rightRail.left, 466 - 92 - RATING_POPOVER_WIDTH);
  assert.equal(rightRail.top, 308, "48pt pill centers vertically on 44pt rail button (y - 2)");
  assert.equal(rightRail.from, "scaleFromRight");

  // Left rail (Duo closed landscape-left 678x466, left strip 84, inset 92).
  const leftRail = railRatingPopoverLayout({
    anchor: { side: "left", inset: 92, y: 200, align: "top" },
    windowWidth: 678,
    windowHeight: 466,
    safeLeft: 84,
    safeRight: 0,
    safeTop: 0,
    safeBottom: 34,
  });
  assert.equal(leftRail.left, 92);
  assert.equal(leftRail.top, 198);
  assert.equal(leftRail.from, "scaleFromLeft");

  // Clamps cleanly near top safe inset.
  const clampedTop = railRatingPopoverLayout({
    anchor: { side: "right", inset: 92, y: 4, align: "top" },
    windowWidth: 951,
    windowHeight: 669,
    safeLeft: 0,
    safeRight: 84,
    safeTop: 20,
    safeBottom: 34,
  });
  assert.equal(clampedTop.top, 32, "safeTop (20) + margin (12)");

  // Clamps cleanly near bottom safe inset.
  const clampedBottom = railRatingPopoverLayout({
    anchor: { side: "right", inset: 92, y: 640, align: "top" },
    windowWidth: 951,
    windowHeight: 669,
    safeLeft: 0,
    safeRight: 84,
    safeTop: 0,
    safeBottom: 34,
  });
  assert.equal(clampedBottom.top, 669 - 34 - RATING_POPOVER_HEIGHT - 12);

  // Clamps horizontally on an ultra-narrow window so popover never clips past left margin.
  const narrow = railRatingPopoverLayout({
    anchor: { side: "right", inset: 92, y: 200, align: "top" },
    windowWidth: 340,
    windowHeight: 600,
    safeLeft: 0,
    safeRight: 84,
    safeTop: 0,
    safeBottom: 20,
  });
  assert.equal(narrow.left, 12);
});

test("ViewerScreen, ViewerTitle, TopBar, Rail, and ChromeContext wire centering, scroll preload, and rail rating popover", () => {
  const viewerSrc = readSrc("ui/screens/ViewerScreen.tsx");
  const titleSrc = readSrc("ui/screens/ViewerTitle.tsx");
  const topBarSrc = readSrc("ui/chrome/TopBar.tsx");
  const railSrc = readSrc("ui/chrome/Rail.tsx");
  const chromeCtxSrc = readSrc("ui/chrome/ChromeContext.tsx");

  // 1. Rail-mode ViewerTitle is centered on chromeCenterX and bounded to titleMaxWidth so side stage gestures pass through.
  assert.match(
    viewerSrc,
    /const titleMaxWidth = Math\.min\(280, chromeWidth - 32\);/,
    "rail ViewerTitle bounds its hit-test wrapper to titleMaxWidth",
  );
  assert.match(
    viewerSrc,
    /isUserInteractionEnabled=\{accessoriesVisible && canShowStrip\}/,
    "rail ViewerTitle wrapper disables hit testing when filmstrip toggle is unavailable",
  );
  assert.match(
    viewerSrc,
    /left: Math\.round\(chromeCenterX - titleMaxWidth \/ 2\),\s*width: titleMaxWidth,\s*alignItems: "center"/,
    "rail ViewerTitle centers horizontally on chromeCenterX without spanning full chromeWidth",
  );
  assert.doesNotMatch(
    viewerSrc,
    /top: topBarY, left: chromeLeft \+ 16, alignItems: "flex-start"/,
    "ViewerTitle must no longer be left-aligned in rail mode",
  );
  assert.match(titleSrc, /alignItems: "center"/);
  assert.match(topBarSrc, /darkTopBarLayout\(/);

  // 2. Filmstrip uses memoized entries, scroll-triggered preloading with scope-aware deduplication, and LRU-safe original warming.
  assert.match(viewerSrc, /const filmstripEntries = useMemo\([\s\S]*?store\.items, store\.folderLockRevision/);
  assert.match(viewerSrc, /else \{\s*prevIndexRef\.current = index;\s*\}/);
  assert.match(viewerSrc, /onScroll=\{handleScroll\}/);
  assert.match(viewerSrc, /filmstripPrefetchWindow\(/);
  assert.match(viewerSrc, /createPrefetchDeduper\(/);
  assert.match(viewerSrc, /shouldPrefetchOriginal\(/);
  assert.match(viewerSrc, /neighbourOriginalOrder\(/);
  assert.match(viewerSrc, /store\.folderLockRevision/);
  assert.match(viewerSrc, /store\.libraryStats\.libraryFingerprint/);
  assert.match(viewerSrc, /store\.libraryStats\.lockGeneration/);
  assert.match(viewerSrc, /storeRef\.current\.connectionStatus !== "connected"/);

  // 3. Rail rating pops out beside the rail button via onPressWithAnchor + FrameOverlayPortal, pins video chrome, and preserves anchor when folded.
  assert.match(chromeCtxSrc, /onPressWithAnchor\?: \(anchor: MenuAnchor\) => void/);
  assert.match(railSrc, /action\.onPressWithAnchor\(anchorAt\(y, "top"\)\)/);
  assert.match(railSrc, /foldedEntries\(item\.folded, anchorAt\(y, "top"\)\)/);
  assert.match(viewerSrc, /onPressWithAnchor: toggleRatingAt/);
  assert.match(viewerSrc, /pinChrome\(inspector > 0 \|\| chromeMenuOpen \|\| showRating\)/);
  assert.match(viewerSrc, /\{!isRailMode && showRating \? \(/);
  assert.match(viewerSrc, /<RailRatingPopover/);
  assert.match(viewerSrc, /<FrameOverlayPortal active=\{show \|\| portalMounted\}>/);
  assert.match(viewerSrc, /label=\{t\("viewerui\.dismiss_rating"\)\}/);
  assert.match(viewerSrc, /useDismissOnNavigate\(closeRating\)/);
});
