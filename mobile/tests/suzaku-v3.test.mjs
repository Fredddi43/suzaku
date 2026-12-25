// Suzaku Mobile v3: persisted display options, wall row math, multi-tag filtering and the
// source-wiring invariants of the single-stack, no-tab-bar Liquid Glass redesign.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import test from "node:test";

import { DEMO_ITEMS } from "../src/ui/demo.ts";
import {
  DEFAULT_DISPLAY_PREFS, EMPTY_TAG_FILTER, browseItems, cycleTag, displayModeFromLegacy, formatCounts, matchesTagFilter,
  parseDisplayPrefs, serializeDisplayPrefs, sortPillLabel, tagCounts, folderCovers,
} from "../src/ui/logic.ts";
import {
  GAP, LIST_ROW_HEIGHT, UNIFORM_GAP, aspectOf, UNIFORM_PAD, UNIFORM_ROW_GAP, buildWallRows, captionHeight, cellWidth, itemMetaText, justifiedRowHeight, resolutionLabel, responsiveColumns, rowsHaveExplicitHeights,
  uniformCellWidth, uniformThumbHeight,
} from "../src/ui/gridLayout.ts";
import { loadDisplayPrefs, savePreferences } from "../src/ui/storage.ts";

const file = path => readFileSync(new URL(path, import.meta.url), "utf8");
const kv = (initial = {}) => {
  const map = new Map(Object.entries(initial));
  return { map, getString: key => map.get(key), set: (key, value) => { map.set(key, value); } };
};
const item = (i, overrides = {}) => ({
  id: `i${i}`, name: `file ${i}`, ext: "jpg", kind: "image", size: 1_000_000 * (i + 1), width: 4000, height: 3000, star: 0, tags: [], folders: ["f1"],
  url: "", annotation: "", palettes: [], favourite: false, seen: true, modifiedAt: i, createdAt: i, ...overrides,
});
const many = (count, make = i => ({})) => Array.from({ length: count }, (_, i) => item(i, make(i)));

/* ---------------------------------------------------------------------------------------
 * Display options persistence
 * ------------------------------------------------------------------------------------- */

test("display options default to a dense 4-column uniform wall of 2:3 frames with captions off", () => {
  assert.deepEqual(parseDisplayPrefs(() => undefined), DEFAULT_DISPLAY_PREFS);
  assert.equal(DEFAULT_DISPLAY_PREFS.displayMode, "uniform");
  assert.equal(DEFAULT_DISPLAY_PREFS.columns, 4);
  assert.equal(DEFAULT_DISPLAY_PREFS.thumbnailAspect, "tall");
  assert.equal(DEFAULT_DISPLAY_PREFS.showFilenames, false);
  assert.equal(DEFAULT_DISPLAY_PREFS.showMetadata, false);
  assert.equal(DEFAULT_DISPLAY_PREFS.showBadges, true);
});

test("legacy gridLayout migrates: natural → justified, square → uniform; displayMode wins when both exist", () => {
  assert.equal(displayModeFromLegacy("natural"), "justified");
  assert.equal(displayModeFromLegacy("square"), "uniform");
  assert.equal(displayModeFromLegacy(undefined), "uniform");
  assert.equal(loadDisplayPrefs(kv({ gridLayout: "natural", columns: "4", sort: "name" })).displayMode, "justified");
  assert.equal(loadDisplayPrefs(kv({ gridLayout: "square" })).displayMode, "uniform");
  const old = loadDisplayPrefs(kv({ gridLayout: "natural", columns: "4", sort: "name" }));
  assert.equal(old.columns, 4);
  assert.equal(old.sort, "name");
  assert.equal(loadDisplayPrefs(kv({ gridLayout: "natural", displayMode: "masonry" })).displayMode, "masonry");
  assert.equal(loadDisplayPrefs(kv({ displayMode: "bogus", gridLayout: "natural" })).displayMode, "justified");
});

test("every display mode, thumbnail aspect and caption toggle survives a save/load round trip", () => {
  for (const displayMode of ["justified", "uniform", "masonry", "list"]) {
    for (const thumbnailAspect of ["square", "portrait", "fit"]) {
      const prefs = { displayMode, columns: 4, thumbnailAspect, showFilenames: false, showMetadata: true, showBadges: false, showSubfoldersStrip: false, sort: "rating" };
      const store = kv();
      savePreferences("all", prefs, store);
      assert.deepEqual(loadDisplayPrefs(store), prefs);
    }
  }
});

test("saving also writes the legacy gridLayout key so an older build still reads the layout", () => {
  const store = kv();
  savePreferences("all", { ...DEFAULT_DISPLAY_PREFS, displayMode: "justified" }, store);
  assert.equal(store.map.get("gridLayout"), "natural");
  savePreferences("all", { ...DEFAULT_DISPLAY_PREFS, displayMode: "list" }, store);
  assert.equal(store.map.get("gridLayout"), "square");
  assert.equal(serializeDisplayPrefs(DEFAULT_DISPLAY_PREFS).displayMode, "uniform");
});

test("columns clamp to 2..5 and junk falls back to 3; unknown aspect / bool values fall back to the defaults", () => {
  assert.equal(parseDisplayPrefs(key => (key === "columns" ? "9" : undefined)).columns, 5);
  assert.equal(parseDisplayPrefs(key => (key === "columns" ? "0" : undefined)).columns, 2);
  assert.equal(parseDisplayPrefs(key => (key === "columns" ? "abc" : undefined)).columns, 4);
  assert.equal(parseDisplayPrefs(key => (key === "thumbnailAspect" ? "wide" : undefined)).thumbnailAspect, "tall");
  assert.equal(parseDisplayPrefs(key => (key === "thumbnailAspect" ? "square" : undefined)).thumbnailAspect, "square");
  assert.equal(parseDisplayPrefs(key => (key === "showBadges" ? "maybe" : undefined)).showBadges, true);
  assert.equal(parseDisplayPrefs(key => (key === "showMetadata" ? "false" : undefined)).showMetadata, false);
  assert.equal(parseDisplayPrefs(key => (key === "sort" ? "oldest" : undefined)).sort, "oldest");
  assert.equal(sortPillLabel("newest"), "Date ↓");
  assert.equal(sortPillLabel("oldest"), "Date ↑");
});

/* ---------------------------------------------------------------------------------------
 * Wall row math: every row has an explicit positive pixel height
 * ------------------------------------------------------------------------------------- */

const base = { columns: 3, width: 390, thumbnailAspect: "square", showFilenames: true, showMetadata: true };
const MIXED = many(23, i => ({ width: [4000, 3000, 2400, 6000, 1080][i % 5], height: [3000, 4000, 2400, 2000, 1920][i % 5], kind: i % 7 === 0 ? "video" : "image" }));

test("every mode builds rows with positive integer heights, for every column count and width", () => {
  for (const mode of ["justified", "uniform", "masonry", "list"]) {
    for (const columns of [2, 3, 4, 5]) {
      for (const width of [320, 390, 430, 744]) {
        const rows = buildWallRows(MIXED, { ...base, mode, columns, width });
        assert.ok(rows.length > 0, `${mode}/${columns}/${width} has rows`);
        assert.ok(rowsHaveExplicitHeights(rows), `${mode}/${columns}/${width} rows carry explicit heights`);
      }
    }
  }
  assert.deepEqual(buildWallRows([], { ...base, mode: "uniform" }), []);
});

test("justified rows: natural aspect, height between 88 and 260 pt, short last row keeps its proportions", () => {
  const rows = buildWallRows(MIXED, { ...base, mode: "justified" });
  assert.equal(rows.length, Math.ceil(MIXED.length / 3));
  for (const row of rows) {
    assert.equal(row.kind, "justified");
    assert.ok(row.cellHeight >= 88 && row.cellHeight <= 260);
    assert.equal(row.height, row.cellHeight + row.captionHeight + GAP);
    assert.equal(row.missing, 3 - row.items.length);
  }
  assert.equal(rows.at(-1).missing, 3 - (MIXED.length % 3 || 3));
  assert.equal(justifiedRowHeight([1, 1, 1], 3, 390), Math.round((390 - GAP * 4) / 3));
  assert.deepEqual(rows.flatMap(row => row.items.map(entry => entry.id)), MIXED.map(entry => entry.id));
});

test("uniform rows: dense 16pt margin / 4pt gutter grid, 2:3 / 1:1 / 4:5 / Fit frames, captions add exactly the caption block", () => {
  assert.deepEqual([UNIFORM_PAD, UNIFORM_GAP, UNIFORM_ROW_GAP], [16, 4, 4]);
  const cell = uniformCellWidth(3, 390);
  assert.equal(cell, Math.floor((390 - UNIFORM_PAD * 2 - UNIFORM_GAP * 2) / 3));
  assert.equal(cellWidth(3, 390), Math.floor((390 - GAP * 4) / 3));
  const bare = buildWallRows(MIXED, { ...base, mode: "uniform", showFilenames: false, showMetadata: false });
  const named = buildWallRows(MIXED, { ...base, mode: "uniform", showFilenames: true, showMetadata: false });
  const full = buildWallRows(MIXED, { ...base, mode: "uniform" });
  assert.equal(bare[0].height, cell + UNIFORM_ROW_GAP);
  assert.equal(bare[0].captionHeight, 0);
  assert.equal(named[0].height, cell + captionHeight(true, false) + UNIFORM_ROW_GAP);
  assert.ok(full[0].height > named[0].height);
  assert.equal(full[0].height, cell + captionHeight(true, true) + UNIFORM_ROW_GAP);
  const portrait = buildWallRows(MIXED, { ...base, mode: "uniform", thumbnailAspect: "portrait", showFilenames: false, showMetadata: false });
  assert.equal(portrait[0].cellHeight, Math.round(cell * 1.25));
  assert.equal(uniformThumbHeight(cell, "fit"), cell);
  assert.equal(uniformThumbHeight(cell, "tall"), Math.round(cell * 1.5), "2:3 frames");
  const tall = buildWallRows(MIXED, { ...base, mode: "uniform", thumbnailAspect: "tall", showFilenames: false, showMetadata: false });
  assert.equal(tall[0].cellHeight, Math.round(cell * 1.5));
  assert.equal(tall[0].height, Math.round(cell * 1.5) + UNIFORM_ROW_GAP);
  for (const row of full) assert.ok(row.items.length <= 3 && row.cellWidth === cell);
});

test("screens pass the CONTENT width to the column math (open landscape with the sidebar docked: 587pt gives 4 columns)", () => {
  assert.equal(responsiveColumns(3, 951 - 84 - 296), 4);
  assert.equal(responsiveColumns(3, 466 - 84), 3, "closed portrait: 382pt of content");
  assert.equal(responsiveColumns(3, 678 - 84), 4, "closed landscape: 594pt of content");
});

test("responsiveColumns scales gently for wide Duo panes while preserving phone column counts", () => {
  assert.equal(responsiveColumns(3, 390), 3);
  assert.equal(responsiveColumns(3, 466), 3);
  assert.equal(responsiveColumns(3, 450), 3);
  assert.equal(responsiveColumns(3, 683), 4);
  assert.equal(responsiveColumns(3, 951), 5);
  assert.equal(responsiveColumns(5, 951), 7);
});

test("masonry bands hold every item once; cells keep their aspect and no column exceeds the band", () => {
  const rows = buildWallRows(MIXED, { ...base, mode: "masonry", columns: 3 });
  const seen = rows.flatMap(row => row.columns.flatMap(column => column.map(cell => cell.index)));
  assert.deepEqual([...seen].sort((a, b) => a - b), MIXED.map((_, i) => i));
  for (const row of rows) {
    assert.equal(row.height, row.bandHeight);
    for (const column of row.columns) {
      if (column.length === 0) continue;
      assert.ok(column.reduce((sum, cell) => sum + cell.height + GAP, 0) <= row.bandHeight);
      for (const cell of column) {
        assert.ok(Number.isInteger(cell.height) && cell.height > 0);
        assert.equal(cell.height, Math.max(44, Math.round(row.cellWidth / aspectOf(cell.item))) + cell.captionHeight, "never stretched");
      }
    }
  }
  assert.ok(rows.some(row => new Set(row.columns.map(column => column[0]?.height)).size > 1), "columns stagger");
});

test("list rows are 68 pt tall, one per item, in order", () => {
  const rows = buildWallRows(MIXED, { ...base, mode: "list" });
  assert.equal(rows.length, MIXED.length);
  assert.ok(rows.every((row, i) => row.height === LIST_ROW_HEIGHT && row.height === 68 && row.item === MIXED[i] && row.start === i));
});

test("caption text: megapixels, small-image dimensions, video resolution and size", () => {
  assert.equal(resolutionLabel(item(0, { width: 7728, height: 5152 })), "40 MP");
  assert.equal(resolutionLabel(item(0, { width: 2400, height: 3000 })), "7 MP");
  assert.equal(resolutionLabel(item(0, { width: 1200, height: 900 })), "1200×900");
  assert.equal(resolutionLabel(item(0, { kind: "video", width: 3840, height: 2160 })), "4K");
  assert.equal(resolutionLabel(item(0, { kind: "video", width: 1920, height: 1080 })), "1080p");
  assert.equal(resolutionLabel(item(0, { width: 0, height: 0 })), "");
  assert.match(itemMetaText(item(0, { width: 7728, height: 5152, size: 48_200_000 })), /^40 MP · /);
});

test("the demo catalogue lays out in every mode with explicit heights", () => {
  for (const mode of ["justified", "uniform", "masonry", "list"]) {
    assert.ok(rowsHaveExplicitHeights(buildWallRows(DEMO_ITEMS, { ...base, mode })));
  }
});

/* ---------------------------------------------------------------------------------------
 * Multi-tag include / exclude, AND / OR
 * ------------------------------------------------------------------------------------- */

const tagged = [
  item(1, { tags: ["raw", "dusk"] }), item(2, { tags: ["raw"] }), item(3, { tags: ["dusk", "kyoto"] }), item(4, { tags: [] }), item(5, { tags: ["RAW", "kyoto"], ext: "RAF" }),
];
const ids = list => list.map(entry => entry.id).sort();

test("tag filter: AND needs every included tag, OR needs any, exclude removes matches", () => {
  const and = { include: ["raw", "dusk"], exclude: [], rule: "and" };
  const or = { ...and, rule: "or" };
  assert.deepEqual(ids(tagged.filter(entry => matchesTagFilter(entry, and))), ["i1"]);
  assert.deepEqual(ids(tagged.filter(entry => matchesTagFilter(entry, or))), ["i1", "i2", "i3", "i5"]);
  assert.deepEqual(ids(tagged.filter(entry => matchesTagFilter(entry, { include: ["raw"], exclude: ["dusk"], rule: "and" }))), ["i2", "i5"]);
  assert.deepEqual(ids(tagged.filter(entry => matchesTagFilter(entry, { include: [], exclude: ["kyoto"], rule: "and" }))), ["i1", "i2", "i4"]);
  assert.equal(tagged.every(entry => matchesTagFilter(entry, EMPTY_TAG_FILTER)), true);
});

test("tag filter is case-insensitive and plugs into browseItems (with formats)", () => {
  assert.deepEqual(ids(browseItems(tagged, { tagFilter: { include: ["raw"], exclude: [], rule: "and" } })), ["i1", "i2", "i5"]);
  assert.deepEqual(ids(browseItems(tagged, { tagFilter: { include: ["kyoto"], exclude: ["raw"], rule: "or" } })), ["i3"]);
  assert.deepEqual(ids(browseItems(tagged, { formats: ["raf"] })), ["i5"]);
  assert.deepEqual(ids(browseItems(tagged, { formats: [], tagFilter: { include: ["dusk"], exclude: [], rule: "or" } })), ["i1", "i3"]);
});

test("cycleTag toggles include / exclude without duplicates and moves a tag between the lists", () => {
  let filter = cycleTag(EMPTY_TAG_FILTER, "raw", "include");
  assert.deepEqual(filter.include, ["raw"]);
  filter = cycleTag(filter, "RAW", "include");
  assert.deepEqual(filter.include, []);
  filter = cycleTag(cycleTag(EMPTY_TAG_FILTER, "dusk", "include"), "dusk", "exclude");
  assert.deepEqual([filter.include, filter.exclude], [[], ["dusk"]]);
  assert.deepEqual(cycleTag(filter, "dusk", "exclude").exclude, []);
});

test("tag and format counts merge case variants and rank by use", () => {
  const counts = tagCounts(tagged);
  assert.equal(counts[0].count, 3);
  assert.equal(counts[0].tag.toLowerCase(), "raw");
  assert.equal(counts.length, 3);
  assert.deepEqual(formatCounts(tagged)[0], { ext: "jpg", count: 4 });
  assert.equal(formatCounts(tagged).find(entry => entry.ext === "raf").count, 1);
});

test("folder covers prefer a folder's own cover item", () => {
  const items = [item(1, { folders: ["a"] }), item(2, { folders: ["a", "b"] })];
  const folders = [{ id: "a", coverItemId: "i2" }, { id: "b" }, { id: "c" }];
  const covers = folderCovers(items, folders);
  assert.equal(covers.get("a").id, "i2");
  assert.equal(covers.get("b").id, "i2");
  assert.equal(covers.has("c"), false);
});

/* ---------------------------------------------------------------------------------------
 * Source wiring
 * ------------------------------------------------------------------------------------- */

const SCREENS = readdirSync(new URL("../src/ui/screens/", import.meta.url)).filter(name => /\.tsx?$/.test(name)).map(name => `../src/ui/screens/${name}`);
const CHROME = readdirSync(new URL("../src/ui/chrome/", import.meta.url)).filter(name => /\.tsx?$/.test(name)).map(name => `../src/ui/chrome/${name}`);
const UI_FILES = [...SCREENS, ...CHROME, "../src/ui/kit.tsx", "../src/ui/inputs.tsx", "../src/App.tsx"];

test("no colourful OS emoji anywhere in the UI source", () => {
  // biome-ignore lint/suspicious/noMisleadingCharacterClass: U+FE0F is listed on purpose, to catch emoji presentation.
  const forbidden = /[\u{1F000}-\u{1FAFF}\u{FE0F}\u{2B50}]|🏷|📁|🗑|▤/u;
  for (const path of UI_FILES) assert.doesNotMatch(file(path), forbidden, `${path} contains an emoji`);
});

test("the app is one root stack: no tab bar, no split navigator, every screen headerless", () => {
  const app = file("../src/App.tsx");
  assert.doesNotMatch(app, /createBottomTabNavigator|createSplitNavigator|Tab\.Navigator|Tab\.Screen|tabBarIcon|headerShown: true/);
  assert.equal((app.match(/createStackNavigator</g) ?? []).length, 1);
  assert.match(app, /initialRouteName="Home"/);
  for (const name of ["Home", "Wall", "FolderDetail", "Search", "Assistant", "Viewer", "LibraryHub"]) {
    assert.match(app, new RegExp(`name="${name}"[^>]*options=\\{FULL_BLEED\\}`), `${name} is full-bleed`);
  }
  assert.match(app, /FULL_BLEED = \{ headerShown: false \}/);
  assert.match(app, /name="Info"[\s\S]*?presentation: "modal", sheetAllowedDetents: \[0\.9\], sheetGrabberVisible: true/);
  assert.match(app, /name="DisplayOptions"[\s\S]*?headerShown: false, presentation: "modal", sheetAllowedDetents: \[0\.6, 0\.95\]/);
  assert.match(app, /name="Pair"[\s\S]*?presentation: "modal"/);
  assert.match(app, /pendingPairing !== null[\s\S]*?navigate\("Pair"\)/);
  const routes = file("../src/ui/routes.ts");
  for (const name of ["Home", "Wall", "FolderDetail", "Search", "Assistant", "Viewer", "Info", "LibraryHub", "Pair", "DisplayOptions"]) assert.match(routes, new RegExp(`\\b${name}:`));
  assert.doesNotMatch(routes, /TabRoutes/);
});

test("the viewer declares dark chrome through AppFrame; the folder screens have no tab assumptions", () => {
  const viewer = file("../src/ui/screens/ViewerScreen.tsx");
  assert.doesNotMatch(viewer, /setOptions|headerShown/);
  assert.match(viewer, /useScreenChrome\(\{[^}]*tone: "dark"/);
  assert.doesNotMatch(viewer, /insets\.top \+ 8/);
  const folders = file("../src/ui/screens/FoldersScreen.tsx");
  assert.doesNotMatch(folders, /FolderRoutes|TabRoutes|FoldersTab|LibraryTab/);
  for (const path of SCREENS) assert.doesNotMatch(file(path), /FoldersTab|LibraryTab|SearchTab|AssistantTab|ServerTab/, path);
});

test("real Liquid Glass: LiquidGlassView + LiquidGlassContainerView grouped by the chrome", () => {
  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /import \{[^}]*LiquidGlassContainerView[^}]*LiquidGlassView[^}]*\} from "nitro-ui-glass"/);
  assert.match(kit, /<LiquidGlassContainerView spacing=\{spacing\}/);
  assert.match(kit, /spacing = 10/);
  assert.match(kit, /isLiquidGlassSupported/);
  for (const name of ["GlassSheetCard", "GlassCluster"]) assert.match(kit, new RegExp(`export function ${name}`));
  // GlassCluster moved out of the screens: only the chrome groups its glass lenses.
  for (const path of ["Rail", "TopBar"]) assert.match(file(`../src/ui/chrome/${path}.tsx`), /GlassCluster/, `${path} groups its glass in a container`);
  for (const path of SCREENS) assert.doesNotMatch(file(path), /<GlassCluster/, `${path} must not float its own glass`);
  // Display Options, Tag Filter, and Info render inside ContentSheet (bounded to AppFrame's layout.rect,
  // never overlapping the docked Sidebar or Duo Rail): solid content, no glass-on-glass, with fallback safe insets.
  for (const sheet of ["DisplayOptionsSheet", "TagFilterSheet", "InfoScreen"]) {
    const src = file(`../src/ui/screens/${sheet}.tsx`);
    assert.doesNotMatch(src, /GlassSheetCard/);
    assert.match(src, /paddingLeft:.*insets\.left/);
    assert.match(src, /paddingRight:.*insets\.right/);
  }
  const appFrame = file("../src/ui/chrome/AppFrame.tsx");
  assert.match(appFrame, /<ContentSheet[\s\S]*?rect=\{layout\.rect\}/);
  assert.match(appFrame, /<ChromeMenu[\s\S]*?bounds=\{\{[\s\S]*?layout\.rect\.x[\s\S]*?layout\.rect\.w/);
  const contentSheet = file("../src/ui/chrome/ContentSheet.tsx");
  assert.match(contentSheet, /left: 0, top: 0, width: screenW, height: screenH/);
  assert.match(contentSheet, /left: rect\.x, width: rect\.w, bottom: 0/);
  assert.match(contentSheet, /maskedCorners: cornersForMask\(bottomChrome\.maskedCorners\)/);
  const chromeMenu = file("../src/ui/chrome/ChromeMenu.tsx");
  assert.match(chromeMenu, /left: 0, top: 0, width: screenW, height: screenH/);
  assert.match(chromeMenu, /bounds\.x \+ bounds\.w - MENU_MARGIN - width/);
});

test("iOS layout invariants: viewport width from the root frame, top inset reserved, no aspectRatio in List rows", () => {
  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /controller\.view\.getFrame\(\)\.width/);
  assert.match(kit, /FALLBACK_VIEWPORT_WIDTH = 390/);
  assert.match(kit, /addOnSafeAreaInsetsChangedListener/);
  assert.match(kit, /const top = Math\.max\(insets\.top, 8\)/, "useSafeFrame reserves the top inset");
  assert.match(file("../src/ui/chrome/AppFrame.tsx"), /top: insets\.top/, "AppFrame tracks the top inset");
  for (const path of ["Grid", "FoldersScreen"]) {
    const source = file(`../src/ui/screens/${path}.tsx`).replace(/\/\/.*$/gm, "");
    assert.doesNotMatch(source, /aspectRatio/, `${path}: List rows must not rely on aspectRatio`);
    for (const match of source.matchAll(/<Thumb\b[^>]*>/g)) assert.match(match[0], /height=\{/, `${path}: every Thumb needs an explicit height: ${match[0]}`);
  }
  const grid = file("../src/ui/screens/Grid.tsx");
  for (const view of ["JustifiedRowView", "UniformRowView", "MasonryRowView", "ListRowView"]) assert.match(grid, new RegExp(`function ${view}`));
  assert.match(grid, /layout=\{\{ flexDirection: "row", height: row\.height/);
  assert.match(grid, /height: LIST_ROW_HEIGHT/);
  assert.match(file("../src/ui/gridLayout.ts"), /LIST_ROW_HEIGHT = 68/);
});

test("Wall, FolderDetail, and Workspace declare display and more actions, open content-scoped sheets, and Assistant supports New Chat + keyboard clearance", () => {
  for (const path of ["LibraryScreen", "FoldersScreen", "WorkspaceScreen"]) {
    const source = file(`../src/ui/screens/${path}.tsx`);
    assert.match(source, /sheet\.openDisplay/);
    assert.match(source, /sheet\.openTags\(\)/);
    assert.doesNotMatch(source, /navigation\.navigate\("DisplayOptions"\)/, `${path} must open Display inside AppFrame rect`);
    assert.doesNotMatch(source, /navigation\.navigate\("TagFilter"\)/, `${path} must open TagFilter inside AppFrame rect`);
    assert.match(source, /id: "display"/);
    assert.match(source, path === "WorkspaceScreen" ? /id: "select"/ : /id: "more"/);
  }
  for (const path of ["LibraryScreen", "FoldersScreen"]) {
    const source = file(`../src/ui/screens/${path}.tsx`);
    assert.match(source, /FilterStrip/);
    assert.match(source, /FilterPickerPopover/);
  }
  assert.match(file("../src/ui/screens/ViewerScreen.tsx"), /sheet\.openInfo\(item\.id\)/);
  assert.doesNotMatch(file("../src/ui/screens/ViewerScreen.tsx"), /navigation\.navigate\("Info"/);
  const chrome = file("../src/ui/screens/WallChrome.tsx");
  for (const chip of ["filter.tags", "filter.rating", "filter.color", "wall.types"]) assert.ok(chrome.includes(`t("${chip}")`), chip);
  assert.match(file("../src/ui/screens/FoldersScreen.tsx"), /t\("settings\.include_subfolders"\)/);
  const home = file("../src/ui/screens/FoldersScreen.tsx");
  assert.match(home, /<AppFrame chrome=\{chrome\}>/);
  assert.match(home, /activeSection: "folders"/);
  assert.doesNotMatch(home, /GlassSegmentedDock|SplitHomeWorkspace|label: "Browse"|Videos & Reels|All Tags/);
  for (const key of ["nav.videos", "nav.favorites", "filter.tags", "nav.trash"]) assert.ok(home.includes(`labelKey: "${key}"`), key);
  const sections = file("../src/ui/chrome/sections.ts");
  assert.match(sections, /label: "Folders"[\s\S]*?label: "All Items"[\s\S]*?label: "Assistant"/);
  assert.match(file("../src/ui/screens/DisplayOptionsSheet.tsx"), /show_names[\s\S]*show_meta[\s\S]*show_extension[\s\S]*show_badges[\s\S]*include_subfolders[\s\S]*show_subfolder_strip/);
  const assistant = file("../src/ui/screens/AssistantScreen.tsx");
  assert.match(assistant, /newAssistantChat/);
  assert.match(assistant, /dismissAssistantProposal/);
  assert.match(assistant, /keyboard \+ insets\.bottom/);
  assert.match(assistant, /dismissKeyboard/);
  assert.match(assistant, /ThinkingDots/);
});
