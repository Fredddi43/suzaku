import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  BLACK,
  WHITE,
  DARKROOM,
  resolveTheme,
  compositeOver,
  contrastRatio,
  parseHex,
  assertThemeContrast,
} from "../src/theme.ts";
import { panelMetrics, resolveChrome, contentRect } from "../src/ui/chrome/geometry.ts";
import { COLLECTIONS, TOOLS, destinationIntent } from "../src/ui/chrome/sections.ts";
import { backTarget, drawerProgress, horizontalDrag, settleDrawer, EDGE_WIDTH } from "../src/ui/workspace/drawer.ts";
import { directoryTree, flattenTree, matchingBranches } from "../src/ui/workspace/tree.ts";
import { countText, readShortcuts, sampleCounts } from "../src/ui/workspace/library.ts";

const frame = (width, height = 800, left = 0, right = 0) => ({
  width,
  height,
  insets: { top: 47, bottom: 34, left, right },
});
const pose = (f, sidebarOpen = true, info = false) =>
  contentRect(f, resolveChrome(f, { sidebarOpen, info }), { topBar: true, info });

test("both resolved studio palettes and actual fallback composites meet AA", () => {
  for (const [scheme, hex, softAlpha] of [
    ["dark", ["#171719", "#171719", "#1C1C1F", "#242426", "#F7F7F8", "#FF896C", "#B6371A"], 0.13],
    ["light", ["#FAFAFA", "#FAFAFA", "#F4F4F6", "#FFFFFF", "#1C1C1E", "#AC3217", "#B6371A"], 0.1],
  ]) {
    const theme = resolveTheme("system", scheme);
    assert.equal(theme, resolveTheme(scheme, scheme === "dark" ? "light" : "dark"));
    const { palette: p, glass } = theme;
    assert.deepEqual([p.stageBg, p.bg, p.sidebar, p.panel, p.text, p.accent, p.accentFill], hex.map(parseHex));
    assertThemeContrast(theme);
    assert.equal(p.accentSoft.a, softAlpha);
    assert.equal(glass.fill.a, 0.94);
    for (const photo of [BLACK, WHITE, parseHex("#007AFF"), parseHex("#FF9900")]) {
      for (const ink of [p.text, p.text2, p.accent]) assert.ok(contrastRatio(ink, compositeOver(glass.fill, photo)) >= 4.5);
      assert.ok(contrastRatio(DARKROOM.secondary, compositeOver(DARKROOM.controls, photo)) >= 4.5);
    }
  }
  assert.deepEqual(DARKROOM.canvas, BLACK);
});

test("drawer fills compact canvases cleanly without peeking controls and never shrinks the canvas", () => {
  for (const [f, d] of [
    [frame(320), 304],
    [frame(360), 344],
    [frame(390, 844), 374],
    [frame(430), 414],
    [frame(844, 390), 360],
    [frame(743), 360],
    [frame(900, 599), 360],
    [frame(466, 678, 0, 84), 366],
  ]) {
    const panel = panelMetrics(f, true, false);
    assert.equal(panel.canOpenDrawer, true);
    assert.equal(panel.drawer, d);
    const { scrollInsets, rect } = pose(f);
    assert.equal(rect.w, panel.usable);
    assert.deepEqual(scrollInsets, { top: 111, bottom: 42 });
    assert.deepEqual(pose(f, false), pose(f));
  }
});

test("docked panels tuck and return at the actual usable width and never steal the last 360pt", () => {
  for (const [w, d, c, i] of [
    [744, 264, 479, 423],
    [745, 264, 480, 424],
    [834, 280, 553, 513],
    [1024, 280, 743, 422],
    [1366, 300, 1065, 704],
  ]) {
    const f = frame(w, 600);
    assert.equal(pose(f).sidebar.w, d);
    assert.equal(pose(f).rect.w, c);
    assert.equal(pose(f, true, true).rect.w, i);
    assert.equal(!!pose(f, true, true).sidebar, w >= 1024);
    assert.equal(pose(f, false).rect.w, w);
    assert.equal(pose(f, true, true).inspector.w, w < 1200 ? 320 : 360);
  }
  for (let w = 744; w < 1550; w++) {
    const f = frame(w + 84, 669, 84, 0);
    const { rect, inspector } = pose(f, true, true);
    assert.ok(rect.w >= 360);
    assert.equal(rect.x + rect.w + 1, inspector.x);
    assert.equal(inspector.x + inspector.w, w + 84);
  }
  assert.equal(resolveChrome(frame(951, 669, 0, 84), { allowRail: false, sidebarOpen: true }).kind, "horizontal");
  assert.equal(pose(frame(951, 669, 0, 84)).rect.w, 586);
});

test("drawer follows the finger, locks horizontally and settles or cancels exactly once", () => {
  assert.equal(EDGE_WIDTH, 36);
  assert.equal(horizontalDrag(5, 0), false);
  assert.equal(horizontalDrag(13, 10), false);
  assert.equal(horizontalDrag(-14, 10), true);
  assert.equal(drawerProgress(0, 171, 342), 0.5);
  assert.equal(drawerProgress(1, -90, 360), 0.75);
  assert.equal(drawerProgress(0.1, -200, 320), 0);
  assert.equal(drawerProgress(0.7, 200, 320), 1);
  assert.equal(settleDrawer(false, 0.5, 171, 0, false), true);
  assert.equal(settleDrawer(false, 0.49, 160, 520, false), false);
  assert.equal(settleDrawer(false, 0.04, 12, 521, false), true);
  assert.equal(settleDrawer(true, 0.9, -14, -700, false), false);
  assert.equal(settleDrawer(false, 0.02, 7, 1000, false), false);
  assert.equal(settleDrawer(true, 0.2, -290, -900, true), true);
  assert.equal(settleDrawer(false, 0.8, 280, 900, true), false);
});

test("back dismisses just the highest available layer before yielding to the stack", () => {
  const order = ["keyboard", "menu", "drawer", "sheet", "selecting", "history"];
  const open = Object.fromEntries(order.map((key) => [key, true]));
  for (const key of order) {
    assert.equal(backTarget(open), key);
    open[key] = false;
  }
  assert.equal(backTarget(open), null);
});

const folder = (id, parentId = null, name = id) => ({ id, parentId, name });
const ids = (rows) => rows.map((row) => row.folder.id);
function matches(tree, term) {
  const steps = matchingBranches(tree, term);
  let result = steps.next();
  while (!result.done) result = steps.next();
  return result.value;
}
test("filtered paths temporarily reveal ancestors and preserve manual disclosures", () => {
  const tree = directoryTree([
    folder("R"),
    folder("A", "R", "Set 10"),
    folder("B", "R", "Set 2"),
    folder("x", "B", "Sea"),
    folder("y", "A", "Sea"),
    folder("z", "B", "Wind"),
  ]);
  const expanded = new Set(["R"]),
    closed = new Set(["B"]);
  const flatten = (filter) => flattenTree(tree, expanded, closed, "x", filter, 4);
  assert.deepEqual(ids(flatten(null)), ["R", "B", "A"]);
  const filtered = flatten(matches(tree, "SET 2 / SeA"));
  assert.deepEqual(ids(filtered), ["R", "B", "x"]);
  assert.deepEqual(filtered.at(-1).guides, ["gap", "end"]);
  assert.deepEqual(ids(flatten(matches(tree, "SEA"))), ["R", "B", "x", "A", "y"]);
  assert.deepEqual(ids(flatten(null)), ["R", "B", "A"]);
  const active = flattenTree(tree, new Set(), new Set(), "x", null, 4);
  assert.deepEqual(ids(active), ["R", "B", "x", "z", "A"]);
  assert.deepEqual(active[2].guides, ["full", "full"]);
  assert.deepEqual(active[3].guides, ["full", "end"]);
});

test("54k deep graph, rootless cycles, orphans, repeated IDs and bounded guide memory", () => {
  const input = Array.from({ length: 54000 }, (_, i) => folder(String(i), i ? String(i - 1) : null));
  input.push(
    folder("loop", "loop"),
    folder("a", "b"),
    folder("b", "a"),
    folder("outside", "missing"),
    folder("outside", "missing"),
  );
  const tree = directoryTree(input);
  const rows = flattenTree(tree, new Set(tree.byId.keys()), new Set(), null, null, 3);
  assert.equal(rows.length, 54004);
  assert.equal(new Set(ids(rows)).size, rows.length);
  assert.ok(rows.every((row) => row.guides.length <= 3));
  assert.equal(rows.find((row) => row.folder.id === "53999").depth, 53999);
  assert.equal(matches(tree, "53998/53999").size, 54000);
  assert.equal(matchingBranches(tree, "x").next().done, false);
});

test("sidebar commands, counts and bookmark parsing stay distinct", () => {
  assert.deepEqual(
    [...COLLECTIONS, ...TOOLS].map((d) => d.label),
    [
      "All Items",
      "Recent",
      "Unsorted",
      "Favorites",
      "All Tags",
      "Untagged",
      "Duplicates",
      "Random Folder",
      "Random Image",
      "Trash",
      "Assistant",
    ],
  );
  assert.equal(destinationIntent(COLLECTIONS[1]).query.sort.key, "modified");
  assert.equal(destinationIntent(TOOLS[3]).kind, "randomFolder");
  assert.equal(destinationIntent(TOOLS[4]).kind, "randomImage");
  assert.equal(destinationIntent(TOOLS[6]).destination, "assistant");
  assert.equal(countText(null, false), "—");
  assert.equal(countText(1234567, false), "1,234,567");
  assert.equal(countText(1234567, true), "1.2M");
  assert.deepEqual(readShortcuts('["x",1,"y"]'), ["x", "y"]);
  assert.deepEqual(readShortcuts("broken"), []);
  const sample = { tags: [], folders: [], favourite: true };
  assert.equal(sampleCounts([sample, { ...sample, trashed: true }], 1).unsorted, 1);
});

test("one virtual list, one retained frame, one solid sidebar, no permanent phone chrome", () => {
  const source = (path) => readFileSync(new URL("../src/ui/" + path, import.meta.url), "utf8");
  const sidebar = source("chrome/Sidebar.tsx"),
    frame = source("chrome/AppFrame.tsx");
  assert.equal(sidebar.match(/<List\s/g)?.length, 1);
  assert.match(sidebar, /setTimeout\(advance,\s*120\)/);
  assert.doesNotMatch(sidebar, /recentOnly|GlassSurface/);
  assert.doesNotMatch(frame, /TabDock|topTabs|DOCK\./);
  assert.match(frame, /isUserInteractionEnabled=\{drawer.presented\}/);
  assert.match(source("chrome/ChromeContext.tsx"), /kind: "section",\s*section: "files"/);
  assert.doesNotMatch(source("screens/WorkspaceScreen.tsx"), /filesIn|handlesRightSwipe/);
  assert.doesNotMatch(source("kit.tsx"), /sizePx:\s*11/);
});
