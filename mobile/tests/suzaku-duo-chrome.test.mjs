// Suzaku Duo chrome: the pure geometry resolver (rail vs horizontal, rail slot budget and overflow,
// content rect) plus the source-wiring invariants of the chrome architecture. The first four poses
// use the insets MEASURED on the iPhone Duo simulator (see the table at the top of
// src/ui/chrome/geometry.ts); poses marked "synthetic" could not be reproduced on the simulator and
// are covered with the same insets-only rules.

import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import test from "node:test";

import {
  CAMERA_ZONE, FILTER_FACET_ORDER, RAIL_AXIS_INSET, RAIL_BUTTON, RAIL_DROPLET, RAIL_GAP_CLUSTER, RAIL_GAP_GROUPS_MIN, RAIL_GAP_SEARCH, RAIL_MIN_STRIP, SIDEBAR_W, STATUS_ZONE_OPEN,
  STATUS_ZONE_PORTRAIT, TOP_BAR_H, capsuleHeight, compactGlyphFontSize, contentRect, estimateFilterPillWidth, filterPickerBodyHeight, filterStripLayout, foldedMenuEntries, measureLabelWidth, planRail, railAxisInset, railBounds, railWhileTyping, resolveChrome, panelMetrics, searchControlLayout,
} from "../src/ui/chrome/geometry.ts";
import { SECTIONS, goToSection } from "../src/ui/chrome/sections.ts";
import { WCAG_AA_NORMAL_TEXT, compositeOver, contrastRatio, themeFor } from "../src/theme.ts";
import { reconcileSidebarCounts } from "../src/ui/collections/aggregates.ts";
import { mergeQuickJumpSmartPresets } from "../src/ui/collections/presets.ts";
import { serverOrderBy } from "../src/ui/collections/query.ts";
import { searchActiveFiltersSig } from "../src/ui/refine.ts";
import { createSearchPager } from "../src/ui/searchPager.ts";
import { compileSearch } from "../src/ui/search.ts";
import { browseItems } from "../src/ui/logic.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { GUTTER, METADATA_LINE } from "../src/ui/gridLayout.ts";

const file = path => readFileSync(new URL(path, import.meta.url), "utf8");
const ins = (top, right, bottom, left) => ({ top, right, bottom, left });
const frame = (width, height, insets) => ({ width, height, insets });
const OPEN = { sidebarOpen: true };
const SHUT = { sidebarOpen: false };

// Measured on the iPhone Duo simulator, iOS 27.1, 2026-12-09.
const CLOSED_PORTRAIT = frame(466, 678, ins(0, 84, 34, 0));
const CLOSED_LANDSCAPE_LEFT = frame(678, 466, ins(0, 0, 34, 84));
const CLOSED_LANDSCAPE_RIGHT = frame(678, 466, ins(0, 84, 34, 0));
const OPEN_LANDSCAPE = frame(951, 669, ins(0, 84, 34, 0));
// Synthetic (not reproducible on the simulator): the mirrored open pose, open portrait, standard iPhones, Split View halves.
const OPEN_LANDSCAPE_MIRRORED = frame(951, 669, ins(0, 0, 34, 84));
const OPEN_PORTRAIT = frame(669, 951, ins(59, 0, 34, 0));
const PHONE_PORTRAIT = frame(390, 844, ins(47, 0, 34, 0));
const PHONE_LANDSCAPE = frame(844, 390, ins(0, 47, 21, 47));
const SPLIT_LEFT = frame(475, 669, ins(0, 0, 34, 84));
const SPLIT_RIGHT = frame(475, 669, ins(0, 84, 34, 0));

test("short landscape uses the full safe canvas with no resting tabs", () => {
  for (const width of [600, 644, 744, 900]) {
    const f = frame(width+94,390,PHONE_LANDSCAPE.insets);
    const panels = panelMetrics(f,true,false);
    assert.equal(panels.canOpenDrawer,true);
    assert.equal(panels.drawer,360);
    assert.equal(contentRect(f,resolveChrome(f,OPEN)).rect.w,width);
  }
});

const action = (id, prominent = false) => ({ id, label: id, icon: id, prominent });
const planFor = (f, mode, options = {}) => {
  const bounds = railBounds(f, mode);
  return planRail({
    ...bounds,
    hasBack: false,
    actions: [],
    sections: mode.sidebar === "docked" ? [] : SECTIONS,
    showSidebarToggle: false,
    showSearch: true,
    ...options,
  });
};

/* ---------------------------------------------------------------------------------------
 * resolveChrome: one row per pose
 * ------------------------------------------------------------------------------------- */

test("closed portrait (measured 0/84/34/0): rail on the right strip, no sidebar, Live Activity status zone reserved and axis aligned to 48pt", () => {
  const mode = resolveChrome(CLOSED_PORTRAIT, OPEN);
  assert.deepEqual({ kind: mode.kind, edge: mode.edge, stripWidth: mode.stripWidth, sidebar: mode.sidebar }, { kind: "rail", edge: "right", stripWidth: 84, sidebar: "none" });
  assert.equal(mode.statusTop, STATUS_ZONE_PORTRAIT);
  assert.equal(mode.statusBottom, 0);
  assert.ok(STATUS_ZONE_PORTRAIT >= 228, "clears measured Wi-Fi ring bottom even with an expanded Live Activity (~222..228pt)");
  assert.equal(railAxisInset(84), RAIL_AXIS_INSET);
  assert.equal(railAxisInset(56), 28, "clamps cleanly on narrow strips");
});

test("closed landscape-left (measured 0/0/34/84): rail on the LEFT strip; the camera zone is reserved at both ends", () => {
  const mode = resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN);
  assert.equal(mode.kind, "rail");
  assert.equal(mode.edge, "left");
  assert.equal(mode.stripWidth, 84);
  assert.equal(mode.sidebar, "none", "678 - 84 - 296 leaves 298: too narrow to dock");
  assert.equal(mode.statusTop, CAMERA_ZONE);
  assert.equal(mode.statusBottom, CAMERA_ZONE);
});

test("closed landscape-right (measured 0/84/34/0): rail on the RIGHT strip, mirror of landscape-left", () => {
  const mode = resolveChrome(CLOSED_LANDSCAPE_RIGHT, OPEN);
  assert.deepEqual({ kind: mode.kind, edge: mode.edge, sidebar: mode.sidebar }, { kind: "rail", edge: "right", sidebar: "none" });
  assert.equal(mode.statusTop, CAMERA_ZONE);
  assert.equal(mode.statusBottom, CAMERA_ZONE);
});

test("open inner display (measured 951x669, 0/84/34/0): rail right, sidebar docked, status zone is the shorter inner-display cluster", () => {
  const docked = resolveChrome(OPEN_LANDSCAPE, OPEN);
  assert.deepEqual({ kind: docked.kind, edge: docked.edge, sidebar: docked.sidebar }, { kind: "rail", edge: "right", sidebar: "docked" });
  assert.equal(docked.statusTop, STATUS_ZONE_OPEN);
  assert.ok(STATUS_ZONE_OPEN >= 99 && STATUS_ZONE_OPEN < STATUS_ZONE_PORTRAIT);
  assert.equal(resolveChrome(OPEN_LANDSCAPE, SHUT).sidebar, "none", "the sidebar can be hidden");
});

test("synthetic open landscape with the strip on the left mirrors the edge", () => {
  const mode = resolveChrome(OPEN_LANDSCAPE_MIRRORED, OPEN);
  assert.deepEqual({ kind: mode.kind, edge: mode.edge, sidebar: mode.sidebar }, { kind: "rail", edge: "left", sidebar: "docked" });
});

test("synthetic open portrait (669x951, top cutout only): horizontal compact with a transient drawer", () => {
  assert.deepEqual(resolveChrome(OPEN_PORTRAIT, OPEN), { kind: "horizontal", width: "compact", sidebar: "none" });
  assert.deepEqual(resolveChrome(OPEN_PORTRAIT, SHUT), { kind: "horizontal", width: "compact", sidebar: "none" });
});

test("standard iPhone portrait and landscape never produce a rail (symmetric or zero side insets)", () => {
  assert.deepEqual(resolveChrome(PHONE_PORTRAIT, OPEN), { kind: "horizontal", width: "compact", sidebar: "none" });
  assert.deepEqual(resolveChrome(PHONE_LANDSCAPE, OPEN), { kind: "horizontal", width: "compact", sidebar: "none" });
});

test("Split View halves put the rail on the outer edge and never dock a sidebar", () => {
  const left = resolveChrome(SPLIT_LEFT, OPEN);
  const right = resolveChrome(SPLIT_RIGHT, OPEN);
  assert.equal(left.kind, "rail");
  assert.equal(left.edge, "left");
  assert.equal(left.sidebar, "none");
  assert.equal(right.edge, "right");
  assert.equal(right.sidebar, "none");
});

test("a 48pt strip (between 40 and the 56pt minimum) gives horizontal compact, not a rail", () => {
  assert.ok(48 < RAIL_MIN_STRIP);
  assert.deepEqual(resolveChrome(frame(466, 678, ins(0, 48, 34, 0)), OPEN), { kind: "horizontal", width: "compact", sidebar: "none" });
});

test("the resolver keys on insets only: a Duo-sized window without a side strip is not a rail", () => {
  assert.equal(resolveChrome(frame(466, 678, ins(0, 0, 34, 0)), OPEN).kind, "horizontal");
  assert.equal(resolveChrome(frame(678, 466, ins(0, 0, 21, 0)), OPEN).kind, "horizontal");
});

/* ---------------------------------------------------------------------------------------
 * planRail: slot budget and overflow
 * ------------------------------------------------------------------------------------- */

const ACTIONS = [action("display", true), action("filter"), action("more")];

test("planRail: closed portrait fits level 0 with Back + two wall actions (and cleanly folds Back + 3 into level 1 below Live Activity)", () => {
  const mode = resolveChrome(CLOSED_PORTRAIT, OPEN);
  const twoActions = [action("display", true), action("more")];
  const wallPlan = planFor(CLOSED_PORTRAIT, mode, { hasBack: true, actions: twoActions });
  assert.equal(wallPlan.level, 0);
  assert.equal(wallPlan.top.length, 1 + 2);
  assert.equal(wallPlan.bottom.length, 3 + 1);
  assert.equal(wallPlan.topHeight, RAIL_DROPLET + RAIL_GAP_CLUSTER + capsuleHeight(2));
  assert.equal(wallPlan.bottomHeight, capsuleHeight(3) + RAIL_GAP_SEARCH + RAIL_DROPLET);

  const threePlan = planFor(CLOSED_PORTRAIT, mode, { hasBack: true, actions: ACTIONS });
  assert.equal(threePlan.level, 1, "Back + 3 actions folds into More cleanly below Live Activity zone instead of overlapping");
  assert.ok(threePlan.top.some(item => item.kind === "back"));
  assert.ok(threePlan.bottom.some(item => item.kind === "search"));
});

test("planRail: closed landscape folds into More and the section menu, never clips, never hides", () => {
  const mode = resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN);
  const bounds = railBounds(CLOSED_LANDSCAPE_LEFT, mode);
  const plan = planFor(CLOSED_LANDSCAPE_LEFT, mode, { hasBack: true, actions: ACTIONS });
  assert.ok(plan.level >= 1, "level 0 does not fit 466pt tall");
  assert.ok(plan.topHeight + RAIL_GAP_GROUPS_MIN + plan.bottomHeight <= bounds.bottomEnd - bounds.topStart, "the plan fits the strip");
  assert.ok(plan.top.some(item => item.kind === "back"), "Back never folds");
  assert.ok(plan.bottom.some(item => item.kind === "search"), "Search never folds");
  // Every action is either shown in the capsule or reachable through More.
  const shown = plan.top.filter(item => item.kind === "action").map(item => item.action.id);
  const folded = plan.top.filter(item => item.kind === "more").flatMap(item => item.folded.map(entry => entry.id));
  assert.deepEqual([...shown, ...folded].sort(), ACTIONS.map(entry => entry.id).sort());
});

test("planRail: levels 0 to 3 are chosen by height and Back/Search are present at every level", () => {
  const input = height => ({
    topStart: 0, bottomEnd: height, hasBack: true, actions: ACTIONS, sections: SECTIONS, showSidebarToggle: false, showSearch: true,
  });
  const levels = [500, 380, 310, 250, 215].map(height => planRail(input(height)));
  assert.deepEqual(levels.map(plan => plan?.level), [0, 1, 2, 3, undefined]);
  for (const plan of levels.filter(Boolean)) {
    assert.ok(plan.top.some(item => item.kind === "back"));
    assert.ok(plan.bottom.some(item => item.kind === "search"));
    const shown = plan.top.filter(item => item.kind === "action").length;
    const folded = plan.top.filter(item => item.kind === "more").flatMap(item => item.folded).length;
    assert.ok(shown + folded >= ACTIONS.length - (plan.level === 0 ? 0 : 0), "no action disappears");
  }
  assert.equal(planRail(input(214)), null, "below the level-3 minimum there is no rail (the resolver falls back to horizontal compact)");
});

test("planRail: the Viewer (no sections, no Search, five actions) is level 0 in closed portrait and folds in closed landscape", () => {
  const five = ["info", "favourite", "rate", "share", "more"].map((id, i) => action(id, i === 0));
  const viewer = { hasBack: true, actions: five, sections: [], showSidebarToggle: false, showSearch: false };
  const portrait = planRail({ ...railBounds(CLOSED_PORTRAIT, resolveChrome(CLOSED_PORTRAIT, OPEN)), ...viewer });
  const landscape = planRail({ ...railBounds(CLOSED_LANDSCAPE_LEFT, resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN)), ...viewer });
  assert.equal(portrait.level, 0);
  assert.equal(portrait.bottom.length, 0, "no section nav and no Search on the Viewer");
  assert.ok(landscape !== null, "the Viewer rail fits closed landscape (Back + 5 buttons = 284pt of the 286pt corridor)");
  // On a shorter corridor (a smaller outer display) the five actions fold into More, never disappear.
  const tight = planRail({ topStart: 0, bottomEnd: 250, ...viewer });
  assert.ok(tight.level >= 1 && tight.top.some(item => item.kind === "more"));
  const shown = tight.top.filter(item => item.kind === "action").length + tight.top.filter(item => item.kind === "more").flatMap(item => item.folded).length;
  assert.equal(shown, 5);
});

test("video rail folds supported controls exactly once, even with Devices and PiP", () => {
  const actions = [action("favourite"), action("info", true), action("rate"), action("more")];
  const portraitBounds = railBounds(CLOSED_PORTRAIT, resolveChrome(CLOSED_PORTRAIT, OPEN));
  const openBounds = railBounds(OPEN_LANDSCAPE, resolveChrome(OPEN_LANDSCAPE, OPEN));
  const landscapeBounds = railBounds(CLOSED_LANDSCAPE_LEFT, resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN));
  const base = { hasBack: true, actions, sections: [], showSidebarToggle: false, showSearch: false };
  const utilities = (devices, pip) => [
    action("mute", true), action("loop"), action("speed"), ...(devices ? [action("devices")] : []),
    ...(pip ? [action("pip")] : []), action("fullscreen"),
  ];
  const portrait = planRail({ ...base, ...portraitBounds, secondaryActions: utilities(false, true) });
  assert.equal(portrait.level, 1);
  assert.deepEqual(portrait.secondaryTop.map(row => row.action.id), ["mute", "loop", "speed", "pip", "fullscreen"]);
  assert.equal(portrait.topHeight, RAIL_DROPLET + RAIL_GAP_CLUSTER + capsuleHeight(5) + RAIL_GAP_CLUSTER + capsuleHeight(2));
  for (const devices of [true, false]) for (const pip of [true, false]) {
    const secondaryActions = utilities(devices, pip);
    for (const bounds of [portraitBounds, openBounds, landscapeBounds, { topStart: 0, bottomEnd: 120 }]) {
      const plan = planRail({ ...bounds, ...base, secondaryActions });
      assert.ok(plan.topHeight <= bounds.bottomEnd - bounds.topStart);
      const shown = [...plan.secondaryTop, ...plan.top].flatMap(row => row.folded ?? row.action ?? []);
      assert.deepEqual(shown.map(a => a.id).sort(), [...actions, ...secondaryActions].map(a => a.id).sort());
      if (bounds === openBounds) assert.deepEqual(plan.secondaryTop.map(row => row.action), secondaryActions);
      if (bounds === landscapeBounds) assert.equal(plan.level, 2);
      if (bounds.bottomEnd === 120) assert.equal(plan.level, 3);
    }
  }

  // Typing clears secondaryTop cleanly alongside primary actions.
  const typing = railWhileTyping(portrait, CLOSED_PORTRAIT, portraitBounds.topStart, 260);
  assert.ok(typing !== null);
  assert.deepEqual(typing.secondaryTop, []);

  // Folded named pickers (like Playback speed with both `menu` and `onPress`) fold as one labeled row,
  // while pure container menus (like `More` with `menu` and no `onPress`) flatten inline.
  const speedPickCalled = [];
  const rateMenu = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2].map(r => ({ label: `${r}×`, onPress: () => {} }));
  const foldedLevel2 = foldedMenuEntries([
    { label: "Playback speed · 1×", icon: "clock", onPress: () => speedPickCalled.push("pick"), menu: rateMenu },
    { label: "Fullscreen", icon: "fullscreen", onPress: () => {} },
  ]);
  assert.deepEqual(foldedLevel2.map(e => e.label), ["Playback speed · 1×", "Fullscreen"]);
  assert.equal(foldedLevel2[0].icon, "clock");
  foldedLevel2[0].onPress();
  assert.deepEqual(speedPickCalled, ["pick"]);

  const foldedLevel3 = foldedMenuEntries([
    { label: "Mute", icon: "volume", onPress: () => {} },
    { label: "Playback speed · 1.25×", icon: "clock", onPress: () => {}, menu: rateMenu },
    { label: "Fullscreen", icon: "fullscreen", onPress: () => {} },
    { label: "More", icon: "ellipsis", menu: [{ label: "Save video to Photos", icon: "plus", onPress: () => {} }, { label: "Move to Trash", icon: "trash", onPress: () => {} }] },
  ]);
  assert.deepEqual(foldedLevel3.map(e => e.label), ["Mute", "Playback speed · 1.25×", "Fullscreen", "Save video to Photos", "Move to Trash"]);

  // Compact rail button text glyphs step down cleanly so every rate fits inside a 44pt button at all Dynamic Type scales.
  assert.equal(compactGlyphFontSize("1×"), 13);
  assert.equal(compactGlyphFontSize("2×"), 13);
  assert.equal(compactGlyphFontSize("0.5×"), 12);
  assert.equal(compactGlyphFontSize("1.5×"), 12);
  assert.equal(compactGlyphFontSize("0.25×"), 11);
  assert.equal(compactGlyphFontSize("1.25×"), 11);
  assert.equal(compactGlyphFontSize("1.75×"), 11);
});

test("planRail: with the sidebar docked the rail carries the toggle and Search, no section buttons", () => {
  const mode = resolveChrome(OPEN_LANDSCAPE, OPEN);
  const plan = planFor(OPEN_LANDSCAPE, mode, { hasBack: true, actions: ACTIONS, showSidebarToggle: true });
  assert.equal(plan.level, 0);
  assert.deepEqual(plan.bottom.map(item => item.kind), ["sidebarToggle", "search"]);
});

test("rail bounds start below the status zone and end above the bottom inset", () => {
  const portrait = railBounds(CLOSED_PORTRAIT, resolveChrome(CLOSED_PORTRAIT, OPEN));
  assert.equal(portrait.topStart, STATUS_ZONE_PORTRAIT + RAIL_GAP_CLUSTER);
  assert.equal(portrait.bottomEnd, 678 - 34 - 8);
  const landscape = railBounds(CLOSED_LANDSCAPE_LEFT, resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN));
  assert.equal(landscape.topStart, CAMERA_ZONE + RAIL_GAP_CLUSTER);
  assert.equal(landscape.bottomEnd, 466 - CAMERA_ZONE - 8, "closed landscape keeps the camera zone clear at the bottom end too (the larger of the inset and the zone)");
});

/* ---------------------------------------------------------------------------------------
 * contentRect
 * ------------------------------------------------------------------------------------- */

const intersects = (a, b) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
const POSES = {
  "closed portrait": CLOSED_PORTRAIT,
  "closed landscape-left": CLOSED_LANDSCAPE_LEFT,
  "closed landscape-right": CLOSED_LANDSCAPE_RIGHT,
  "open landscape": OPEN_LANDSCAPE,
  "open landscape mirrored": OPEN_LANDSCAPE_MIRRORED,
  "open portrait": OPEN_PORTRAIT,
  "phone portrait": PHONE_PORTRAIT,
  "phone landscape": PHONE_LANDSCAPE,
  "split left": SPLIT_LEFT,
  "split right": SPLIT_RIGHT,
};

test("the content rect never intersects the rail strip or the docked sidebar, in any pose or sidebar state", () => {
  for (const [name, f] of Object.entries(POSES)) {
    for (const prefs of [OPEN, SHUT]) {
      const mode = resolveChrome(f, prefs);
      const layout = contentRect(f, mode);
      if (layout.strip !== null) assert.ok(!intersects(layout.rect, layout.strip), `${name}: content overlaps the strip`);
      if (layout.sidebar !== null) assert.ok(!intersects(layout.rect, layout.sidebar), `${name}: content overlaps the sidebar`);
      if (layout.strip !== null && layout.sidebar !== null) assert.ok(!intersects(layout.sidebar, layout.strip), `${name}: sidebar overlaps the strip`);
      assert.ok(layout.rect.x >= f.insets.left, `${name}: content starts inside the left inset`);
      assert.ok(layout.rect.x + layout.rect.w <= f.width - f.insets.right + (mode.kind === "rail" && mode.edge === "right" ? 0 : 0), `${name}: content ends inside the right inset`);
      assert.ok(layout.rect.w > 0 && layout.rect.h > 0);
    }
  }
});

test("rail mode gives content the full height and draws no top bar or bottom dock", () => {
  for (const f of [CLOSED_PORTRAIT, CLOSED_LANDSCAPE_LEFT, CLOSED_LANDSCAPE_RIGHT, OPEN_LANDSCAPE]) {
    const layout = contentRect(f, resolveChrome(f, OPEN));
    assert.equal(layout.rect.y, 0);
    assert.equal(layout.rect.h, f.height);
    assert.ok(layout.scrollInsets.top <= 16 + f.insets.top && layout.scrollInsets.bottom <= 16 + f.insets.bottom + 16);
  }
  const closed = contentRect(CLOSED_PORTRAIT, resolveChrome(CLOSED_PORTRAIT, OPEN));
  assert.equal(closed.rect.w, 466 - 84, "382pt of content beside the 84pt strip");
  const landscape = contentRect(CLOSED_LANDSCAPE_LEFT, resolveChrome(CLOSED_LANDSCAPE_LEFT, OPEN));
  assert.equal(landscape.rect.x, 84);
  assert.equal(landscape.rect.w, 678 - 84);
});

test("open landscape docks a 280pt sidebar beside the content, inside the strip", () => {
  const right = contentRect(OPEN_LANDSCAPE, resolveChrome(OPEN_LANDSCAPE, OPEN));
  assert.equal(right.sidebar.w, SIDEBAR_W);
  assert.equal(right.strip.x, 951 - 84);
  assert.ok(right.rect.x >= right.sidebar.x + right.sidebar.w);
  assert.equal(right.rect.w, 951 - 84 - (SIDEBAR_W + 1), "only the divider separates dock and canvas");
  const left = contentRect(OPEN_LANDSCAPE_MIRRORED, resolveChrome(OPEN_LANDSCAPE_MIRRORED, OPEN));
  assert.ok(left.sidebar.x >= 84, "the sidebar sits immediately inside a left strip");
});

test("horizontal compact reserves the top bar and safe bottom only in scrollInsets", () => {
  const f = PHONE_PORTRAIT;
  const layout = contentRect(f, resolveChrome(f, OPEN), { dock: true, topBar: true });
  assert.ok(layout.scrollInsets.top >= f.insets.top + TOP_BAR_H, "first row clears the top bar");
  assert.equal(layout.scrollInsets.bottom, f.insets.bottom + 8);
  const bare = contentRect(f, resolveChrome(f, OPEN), { dock: false, topBar: false });
  assert.ok(bare.scrollInsets.top < layout.scrollInsets.top && bare.scrollInsets.bottom === layout.scrollInsets.bottom);
});

test("open portrait retains the whole 669pt canvas", () => {
  const layout = contentRect(OPEN_PORTRAIT, resolveChrome(OPEN_PORTRAIT, OPEN), { dock: false, topBar: true });
  assert.equal(layout.rect.w, 669);
  assert.equal(layout.sidebar, null);
});

/* ---------------------------------------------------------------------------------------
 * Sections
 * ------------------------------------------------------------------------------------- */

test("three sections switch in place at root with zero 800ms pop-then-push glitch", () => {
  assert.deepEqual(SECTIONS.map(section => section.label), ["Folders", "All Items", "Assistant"]);
  const make = routes => {
    const calls = [];
    const nav = { getState: () => ({ routes }), popToTop: () => calls.push("popToTop"), push: name => calls.push(`push:${name}`) };
    return { calls, nav };
  };
  // At root: switching to any section updates workspace state in place with zero stack operations.
  for (const id of ["folders", "files", "assistant"]) {
    const run = make([{ name: "Home" }]);
    let current = "folders";
    goToSection(run.nav, id, next => { current = next; });
    assert.equal(current, id);
    assert.deepEqual(run.calls, [], `${id} switches in place without pushing or popping`);
  }
  // From any deeper pushed screen: updates workspace state immediately and pops once to root.
  for (const id of ["folders", "files", "assistant"]) {
    const deep = make([{ name: "Home" }, { name: "FolderDetail" }, { name: "Viewer" }]);
    let current = "folders";
    goToSection(deep.nav, id, next => { current = next; });
    assert.equal(current, id);
    assert.deepEqual(deep.calls, ["popToTop"], "single popToTop, never a delayed push");
  }
  const source = file("../src/ui/chrome/sections.ts").replace(/\/\/.*$/gm, "");
  assert.doesNotMatch(source, /\.reset\(|setTimeout|SECTION_SETTLE_MS/, "no reset and no delayed push hack");
});

/* ---------------------------------------------------------------------------------------
 * Source wiring
 * ------------------------------------------------------------------------------------- */

const SCREEN_FILES = readdirSync(new URL("../src/ui/screens/", import.meta.url)).filter(name => /\.tsx?$/.test(name)).map(name => `../src/ui/screens/${name}`);
const CHROME_FILES = readdirSync(new URL("../src/ui/chrome/", import.meta.url)).filter(name => /\.tsx?$/.test(name)).map(name => `../src/ui/chrome/${name}`);

test("the chrome directory is complete and geometry/sections import nothing from Nitro", () => {
  for (const name of ["geometry.ts", "sections.ts", "ChromeContext.tsx", "AppFrame.tsx", "Rail.tsx", "TopBar.tsx", "Sidebar.tsx", "DebugInsets.tsx"]) {
    assert.ok(CHROME_FILES.includes(`../src/ui/chrome/${name}`), `${name} exists`);
  }
  assert.doesNotMatch(file("../src/ui/chrome/geometry.ts"), /^import\b/m);
  assert.doesNotMatch(file("../src/ui/chrome/sections.ts"), /from "nitro-/);
});

test("real Liquid Glass lives in chrome only: floating control groups (and TagFilter is a native modal sheet)", () => {
  const glass = file("../src/ui/chrome/ChromeGlass.tsx");
  assert.match(glass, /import \{[^}]*isLiquidGlassSupported[^}]*LiquidGlassView[^}]*\} from "nitro-ui-glass"/);
  assert.match(glass, /effect=\{material\.effect\}/);
  assert.match(glass, /colorScheme=\{material\.colorScheme\}/);
  assert.match(glass, /glassStyle\(theme, dark, radius/, "the solid fallback path is shared");
  for (const name of ["Rail", "TopBar"]) assert.match(file(`../src/ui/chrome/${name}.tsx`), /GlassCluster|GlassSurface/, `${name} draws glass`);
  assert.match(file("../src/ui/chrome/Rail.tsx"), /GlassCluster/);
  assert.ok(!CHROME_FILES.includes("../src/ui/chrome/TabDock.tsx"));
  assert.doesNotMatch(file("../src/ui/chrome/Sidebar.tsx"), /GlassSurface/);
  assert.match(file("../src/App.tsx"), /name="TagFilter"[\s\S]*presentation: "modal"/);
  assert.doesNotMatch(file("../src/ui/screens/TagFilterSheet.tsx"), /GlassSheetCard|GlassPill|GlassDroplet/);
});

test("no glass inside glass: the Display Options sheet and the Tag Filter content are solid", () => {
  const display = file("../src/ui/screens/DisplayOptionsSheet.tsx");
  assert.doesNotMatch(display, /GlassSheetCard|GlassPill|GlassDroplet|LiquidGlass/);
  const tags = file("../src/ui/screens/TagFilterSheet.tsx");
  assert.doesNotMatch(tags, /GlassPill|GlassDroplet/);
  const sidebar = file("../src/ui/chrome/Sidebar.tsx");
  assert.equal((sidebar.match(/<GlassSurface/g) ?? []).length, 0, "sidebar and rows are flat");
  const menu = file("../src/ui/chrome/ChromeMenu.tsx");
  assert.equal((menu.match(/GlassSheetCard/g) ?? []).length >= 1, true);
  assert.doesNotMatch(menu, /GlassSurface|GlassPill|GlassDroplet/);
});

test("Search is always the magnifier icon, never the word, in every chrome surface", () => {
  assert.match(file("../src/ui/chrome/Rail.tsx"), /<GlassIconDroplet icon="search"/);
  assert.match(file("../src/ui/chrome/TopBar.tsx"), /icon="search"/);
  assert.match(file("../src/ui/chrome/Sidebar.tsx"), /name="search"/);
  assert.match(file("../src/ui/inputs.tsx"), /SvgIcon name="search"/);
  assert.doesNotMatch(file("../src/ui/inputs.tsx"), /⌕/);
  // The search field owns the header in rail mode. Navigation controls remain icon-only.
  for (const path of CHROME_FILES) assert.doesNotMatch(file(path), /label="Search"|>\s*Search\s*<\/Label>|⌕/);
  for (const path of SCREEN_FILES) assert.doesNotMatch(file(path), /label="Search"|⌕/);
  assert.match(file("../src/ui/screens/SearchScreen.tsx"), /placeholder=(?:"Search files, folders, tags…"|\{t\("toolbar\.search_full_placeholder"\)\})/);
  assert.match(file("../src/ui/chrome/AppFrame.tsx"), /searchOwnsHeader/);
});

test("every screen draws inside AppFrame and declares chrome; no screen floats its own bars", () => {
  const expect = {
    FoldersScreen: ["AppFrame", "useScreenChrome"],
    LibraryScreen: ["AppFrame", "useScreenChrome"],
    SearchScreen: ["AppFrame", "useScreenChrome"],
    AssistantScreen: ["AppFrame", "useScreenChrome"],
    ServerScreen: ["AppFrame", "useScreenChrome"],
    ViewerScreen: ["AppFrame", "useScreenChrome"],
  };
  for (const [name, needles] of Object.entries(expect)) {
    const source = file(`../src/ui/screens/${name}.tsx`);
    for (const needle of needles) assert.match(source, new RegExp(needle), `${name} uses ${needle}`);
  }
  for (const path of SCREEN_FILES) {
    assert.doesNotMatch(file(path), /FloatingTopChrome|WallTopBar|WallBottomBar|GlassSegmentedDock|SplitHomeWorkspace|LiquidGlassSidebar|TopFadeScrim|BottomFadeScrim|PlusMenu/, `${path} still has floating chrome`);
  }
  assert.doesNotMatch(file("../src/ui/screens/FoldersScreen.tsx"), /overlaySidebar|SPLIT_BREAKPOINT|safeWidth >= /);
});

test("the Viewer declares dark full-bleed chrome, hides OS system bars in fullscreen, and fades HUD smoothly", () => {
  const viewer = file("../src/ui/screens/ViewerScreen.tsx");
  assert.match(viewer, /tone: "dark"/);
  assert.match(viewer, /sections: false/);
  assert.match(viewer, /search: false/);
  assert.match(viewer, /sidebar: false/);
  assert.match(viewer, /fullBleed: true/);
  assert.match(viewer, /hidden: !viewerChromeVisible/);
  assert.match(viewer, /setSystemBarsHidden\(videoFullscreen \|\| !chromeVisible\)/);
  assert.match(viewer, /setSystemBarsHidden\(false\)/);
  assert.doesNotMatch(viewer, /chrome \? 108 : 0|insets\.top \+ 8/);
  assert.match(viewer, /AnimatedVisibility/);
  assert.match(file("../src/ui/chrome/ChromeGlass.tsx"), /animated=\{animated\}/);
  assert.match(file("../src/ui/motion.tsx"), /animateSpring/);
  assert.match(file("../src/ui/screens/wallFilters.tsx"), /TagFilterSetterContext/);
  assert.match(file("../src/ui/screens/wallFilters.tsx"), /return useMemo<WallFilters>/);
  assert.doesNotMatch(file("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/HybridSuzakuNative.kt"), /SuzakuNativeModule\.context\(\)/);
});

test("persistent workspace shell keeps the docked sidebar steady across all browsable views while Viewer remains full-bleed", () => {
  const frame = file("../src/ui/chrome/AppFrame.tsx");
  assert.match(frame, /const canDock = chrome\.sidebar &&/);
  assert.match(frame, /keyboard > 0/, "edge opening stops while the keyboard is up");
  assert.match(file("../src/ui/chrome/ChromeContext.tsx"), /sidebar: input\.sidebar \?\? false/);
  assert.match(file("../src/ui/screens/ViewerScreen.tsx"), /sidebar: false/, "Viewer disables the docked sidebar");
  const workspace = file("../src/ui/screens/WorkspaceScreen.tsx");
  assert.match(workspace, /sidebar:\s*true/);
  assert.match(workspace, /<ContentStage\s+transitionKey=\{viewKey\}\s+kind=\{transitionKind\}/);
  assert.match(workspace, /filters.clear\(\);[\s\S]*store.clearSelection\(\);/);
  assert.match(workspace, /<Gallery\s+key=\{viewKey\}/);
  assert.match(workspace, /folderStack\[folderStack.length\s*-\s*1\]/);
  assert.match(file("../src/ui/chrome/Sidebar.tsx"), /flattenTree\(/);
  assert.match(file("../src/ui/screens/LibraryScreen.tsx"), /useState\(\(\) => colorFamily !== null\)/, "color-jump Back button survives clearing the color chip");
  assert.match(file("../src/ui/screens/ServerScreen.tsx"), /contentInsetAdjustmentBehavior="never"/, "no double top safe-area inset on ServerScreen");
  assert.match(file("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/HybridSuzakuNative.kt"), /isAppearanceLightStatusBars = !light/, "Android status bar follows explicit resolved theme mode");
  assert.match(file("../src/ui/chrome/AppFrame.tsx"), /setStatusBarLight\(Boolean\(chrome\.fullBleed\) \|\| themeMode === "dark"\)/, "AppFrame syncs status bar to darkroom and explicit theme");
});

test("navigation: one stack, no tab or split navigator, no visible system header, DisplayOptions is a headerless modal", () => {
  const app = file("../src/App.tsx");
  assert.doesNotMatch(app, /createBottomTabNavigator|createSplitNavigator|headerShown: true/);
  assert.equal((app.match(/createStackNavigator</g) ?? []).length, 1);
  assert.match(app, /name="DisplayOptions"[\s\S]*?headerShown: false, presentation: "modal", sheetAllowedDetents: \[0\.6, 0\.95\]/);
  assert.match(app, /<ChromeProvider>/);
  assert.match(file("../src/ui/routes.ts"), /DisplayOptions: undefined/);
});

test("DebugInsets ships OFF", () => {
  assert.match(file("../src/ui/chrome/DebugInsets.tsx"), /export const DEBUG_INSETS = false/);
});

test("rail buttons are 44pt targets and rail icons are bundled SVGs, never emoji or text glyphs", () => {
  assert.equal(RAIL_BUTTON, 44);
  const icons = file("../src/ui/icons.tsx");
  for (const name of ["chevron-left", "chevron-right", "share", "ellipsis", "info", "star", "sort", "xmark", "library", "server", "search", "sidebar", "assistant", "grid", "video", "heart", "tag", "trash", "folder", "sliders", "plus"]) {
    assert.match(icons, new RegExp(`"${name}"`), `${name} is wired`);
  }
  // biome-ignore lint/suspicious/noMisleadingCharacterClass: U+FE0F is listed on purpose, to catch emoji presentation.
  const forbidden = /[\u{1F000}-\u{1FAFF}\u{FE0F}\u{2B50}]/u;
  for (const path of [...CHROME_FILES, ...SCREEN_FILES, "../src/ui/kit.tsx", "../src/ui/inputs.tsx", "../src/App.tsx"]) assert.doesNotMatch(file(path), forbidden, `${path} contains an emoji`);
});

test("explicit pixel heights on every List row and Thumb in the new chrome and screens", () => {
  for (const path of [...CHROME_FILES, ...SCREEN_FILES]) {
    const source = file(path).replace(/\/\/.*$/gm, "");
    assert.doesNotMatch(source, /aspectRatio/, `${path}: List rows must not rely on aspectRatio`);
    for (const match of source.matchAll(/<Thumb\b[^>]*>/g)) assert.match(match[0], /height=\{/, `${path}: every Thumb needs an explicit height: ${match[0]}`);
  }
  const sidebar = file("../src/ui/chrome/Sidebar.tsx");
  assert.match(sidebar, /height:\s*ROW/);
  assert.match(sidebar, /height:\s*LABEL_ROW/);
});

test("all four display modes are still wired and read the content width, not the window", () => {
  const display = file("../src/ui/screens/DisplayOptionsSheet.tsx");
  assert.match(display, /DISPLAY_MODES\.map/);
  const grid = file("../src/ui/screens/Grid.tsx");
  for (const view of ["JustifiedRowView", "UniformRowView", "MasonryRowView", "ListRowView"]) assert.match(grid, new RegExp(`function ${view}`));
  for (const path of ["LibraryScreen", "FoldersScreen", "SearchScreen"]) assert.match(file(`../src/ui/screens/${path}.tsx`), /paneWidth=\{frame\.width\}/, `${path} passes the content width`);
});

test("keyboard leaves a complete back control or an empty side strip without resizing content", () => {
  const full = planRail({ topStart: 160, bottomEnd: 635, hasBack: true, sections: SECTIONS, showSearch: true, actions: [] });
  assert.ok(full);
  assert.equal(railWhileTyping(full, CLOSED_PORTRAIT, 160, 0), full);
  const typing = railWhileTyping(full, CLOSED_PORTRAIT, 160, 278);
  assert.deepEqual(typing.top, [{ kind: "back" }]);
  assert.deepEqual(typing.bottom, []);
  assert.equal(typing.topHeight, RAIL_DROPLET);
  assert.equal(railWhileTyping(full, CLOSED_PORTRAIT, 160, 510), null);
  assert.equal(railWhileTyping({ ...full, top: [] }, CLOSED_PORTRAIT, 160, 278), null);
});

test("Search action strip compacts on narrow phones (320-375pt), intermediate 125% text scale, or large text, and uses WCAG AA accentSoft fallback tint", () => {
  // Active filters (Clear visible) at 320pt and 375pt must switch to compact icon pills so controls never overflow.
  assert.equal(searchControlLayout(320, true, false, false, 1).compactControls, true);
  assert.equal(searchControlLayout(375, true, false, false, 1).compactControls, true);
  // Wide enough header with Clear visible keeps full labels and fits within headerWidth.
  const wideWithClear = searchControlLayout(420, true, false, false, 1);
  assert.equal(wideWithClear.compactControls, false);
  assert.ok(wideWithClear.requiredLabeledWidth <= 420);
  // Without Clear at 100% scale, 375pt iPhone fits all 3 labeled pills, while 320pt SE compacts.
  const phone375 = searchControlLayout(375, false, false, false, 1);
  assert.equal(phone375.compactControls, false);
  assert.ok(phone375.requiredLabeledWidth <= 375);
  assert.equal(searchControlLayout(320, false, false, false, 1).compactControls, true);
  // At intermediate 125% text scale (16pt meta, largeText still false), 330pt header must compact instead of overflowing.
  const scale125 = 16 / 13;
  const narrow125 = searchControlLayout(330, false, false, false, scale125);
  assert.equal(narrow125.compactControls, true);
  assert.ok(narrow125.requiredLabeledWidth > 330);
  // Large text always compacts even when showTitle is false (workspace configuration).
  assert.equal(searchControlLayout(466, false, true, false, 1.4).compactControls, true);
  assert.equal(searchControlLayout(466, true, true, false, 1.4).compactControls, true);

  // Selected Search pills use palette.accentSoft (not a raw 0.22 alpha tint) so Light Mode solid fallback clears WCAG AA.
  const searchSrc = file("../src/ui/screens/SearchScreen.tsx");
  assert.doesNotMatch(searchSrc, /withAlpha\(palette\.accent,\s*0\.22\)/);
  assert.match(searchSrc, /tint=\{[^}]*palette\.accentSoft/);
  const light = themeFor("light").palette;
  const fallbackBg = compositeOver(light.accentSoft, light.bg);
  assert.ok(contrastRatio(light.accent, fallbackBg) >= WCAG_AA_NORMAL_TEXT, "light fallback selected pill meets WCAG AA");
});

test("1.5M library counts reconcile cleanly, sheets/menus toggle closed on re-press, Sidebar never snaps on re-render, and Gallery uses seamless infinite scroll + inset scrollbars", () => {
  // 1. 1.5M library partial/rebuilding sidebar counts never collapse to 4,096
  const partialLocal = { all: 4096, recent: 4096, unsorted: 0, favorites: 0, tags: 12076, untagged: 98, duplicates: 0, trash: 0 };
  const reconciled = reconcileSidebarCounts(partialLocal, { totalItems: 1_510_328, totalTags: 12_376 }, true);
  assert.equal(reconciled.all, 1_510_328);
  assert.equal(reconciled.recent, 5_000);
  assert.equal(reconciled.tags, 12_376);
  // Complete healthy index respects small local trash deltas
  const completeLocal = { all: 1_510_318, recent: 5_000, unsorted: 10, favorites: 5, tags: 12_376, untagged: 100, duplicates: 2, trash: 10 };
  const reconciledComplete = reconcileSidebarCounts(completeLocal, { totalItems: 1_510_328, totalTags: 12_376 }, false);
  assert.equal(reconciledComplete.all, 1_510_318);

  // 2. Toggle-to-close on Display / Tags / Info sheets, menus, and FilterStrip pickers
  const sheetSrc = file("../src/ui/chrome/ContentSheet.tsx");
  assert.match(sheetSrc, /prev\?\.kind === "display" && prev\.routeKey === routeKey \? null/);
  assert.match(sheetSrc, /prev\?\.kind === "tags" && prev\.routeKey === routeKey \? null/);
  assert.match(sheetSrc, /prev\?\.kind === "info" && prev\.routeKey === routeKey && prev\.itemId === itemId \? null/);
  assert.match(file("../src/ui/screens/WorkspaceScreen.tsx"), /active: activeSheet\?\.kind === "display"/);
  assert.match(file("../src/ui/chrome/AppFrame.tsx"), /prev\.id === id/);

  // 3. Sidebar stability: one-shot anchor, memoized renderers, no indexStatus polling loop
  const sidebarSrc = file("../src/ui/chrome/Sidebar.tsx");
  assert.match(sidebarSrc, /anchorItem=\{pendingAnchor\}/);
  assert.match(sidebarSrc, /const renderers = useMemo<ListRenderers<Rows>>/);
  assert.doesNotMatch(sidebarSrc, /store\.indexStatus,\s*profile/);

  // 4. Gallery seamless infinite scroll, pinned FilterStrip, value-based row diffing, and native scroll indicator insets
  const gallerySrc = file("../src/ui/workspace/gallery.tsx");
  assert.doesNotMatch(gallerySrc, /key=\{archive\?\.key/);
  assert.doesNotMatch(gallerySrc, /store\.indexStatus\]/);
  assert.match(gallerySrc, /revalidateWindow/);
  assert.match(gallerySrc, /applyAppendResult/);
  assert.match(gallerySrc, /desktopOnline/);
  assert.match(gallerySrc, /prev\?\.kind === next\.kind \? null : next/);
  const gridSrc = file("../src/ui/screens/Grid.tsx");
  const gridDiffSrc = file("../src/ui/gridDiff.ts");
  assert.match(gridSrc, /sameRow\(before\.data, after\.data\)/);
  assert.match(gridDiffSrc, /function sameGridItem/);
  assert.match(gridDiffSrc, /a\.createdAt === b\.createdAt/);
  const patchSrc = file("../patches/nitro-ui-renderer@0.7.0.patch");
  assert.match(patchSrc, /verticalScrollIndicatorInsets/);
  assert.match(patchSrc, /automaticallyAdjustsScrollIndicatorInsets = false/);
});

test("filterStripLayout never slices a pill at any width or Dynamic Type scale and preserves all 7 desktop facets", () => {
  const facets = [
    { id: "color", label: "Color", hasLeading: false, hasChevron: true },
    { id: "tags", label: "Tags", hasLeading: true, hasChevron: false },
    { id: "shape", label: "Shape", hasLeading: true, hasChevron: true },
    { id: "rating", label: "Rating", hasLeading: true, hasChevron: true },
    { id: "type", label: "Types", hasLeading: true, hasChevron: true },
    { id: "unseen", label: "Unseen", hasLeading: true, hasChevron: false },
    { id: "favorites", label: "Favorites", hasLeading: true, hasChevron: false },
  ];
  for (const textScale of [1, 1.25, 1.5]) {
    for (const paneWidth of [320, 375, 382, 430, 586, 669, 867]) {
      const budget = Math.max(120, Math.floor(paneWidth) - GUTTER * 2);
      const layout = filterStripLayout(paneWidth, facets, textScale, 0, GUTTER);
      assert.deepEqual(
        [...layout.visible, ...layout.overflow],
        [...FILTER_FACET_ORDER],
        `all 7 facets accounted for in order at ${paneWidth}pt (${textScale}x)`,
      );
      assert.ok(
        layout.usedWidth <= budget + 0.01,
        `usedWidth (${layout.usedWidth}) stays strictly within ${budget}pt at ${paneWidth}pt (${textScale}x)`,
      );
      if (paneWidth >= 382 && textScale === 1) {
        assert.ok(layout.visible.length >= 3, `at least 3 whole pills visible on 382pt folded Duo`);
      }
      assert.ok(estimateFilterPillWidth("Color", false, true, textScale) >= 60);
    }
  }
  assert.equal(GUTTER, 16);
  assert.ok(METADATA_LINE >= 18, "caption metadata line clears full line height without vertical clipping");
});

test("Build 28 functional fixes: shape:panoramic, kind:other, Trash > 500 projection, and gutter/radius hygiene", () => {
  // 1. shape:panoramic and kind:other parse cleanly without leaking as literal text
  const wideImg = { id: "w", name: "vista.jpg", ext: "jpg", kind: "image", width: 3200, height: 1000, size: 1, tags: [], folders: [], palettes: [], star: 0, seen: false, favourite: false, trashed: false, createdAt: 1, modifiedAt: 1 };
  const normalImg = { ...wideImg, id: "n", width: 1600, height: 1000 };
  const docItem = { ...wideImg, id: "d", name: "spec.pdf", ext: "pdf", kind: "other", width: 0, height: 0 };

  const pano = compileSearch("shape:panoramic", []);
  assert.equal(pano.keyword, "");
  assert.deepEqual(browseItems([wideImg, normalImg, docItem], pano.options).map((i) => i.id), ["w"]);

  const other = compileSearch("kind:other", []);
  assert.equal(other.keyword, "");
  assert.deepEqual(browseItems([wideImg, normalImg, docItem], other.options).map((i) => i.id), ["d"]);

  // 2. OfflineLibrary.projectedItemIncludingTrashed resolves trashed records outside the non-trashed cache
  const backing = new Map();
  const lib = new OfflineLibrary({
    getString: (k) => backing.get(k),
    set: (k, v) => { backing.set(k, v); },
    delete: (k) => { backing.delete(k); },
  });
  const trashedItem = { ...wideImg, id: "t-501", trashed: true };
  lib.upsert([wideImg, trashedItem]);
  assert.equal(lib.projectedItem("t-501"), undefined);
  assert.equal(lib.projectedItemIncludingTrashed("t-501")?.id, "t-501");

  // 3. Key Build 28 hygiene checks: unified 16pt gutters, flat RatingScrubber in ActionDrawer, global Viewer counter
  const topBarSrc = file("../src/ui/chrome/TopBar.tsx");
  assert.match(topBarSrc, /marginHorizontal:\s*16/);
  const actionDrawerSrc = file("../src/ui/screens/ActionDrawer.tsx");
  assert.match(actionDrawerSrc, /<RatingScrubber[\s\S]*flat/);
  const viewerSrc = file("../src/ui/screens/ViewerScreen.tsx");
  assert.match(viewerSrc, /globalOrdinal/);
  assert.match(viewerSrc, /ensureInfoOpen/);
});

test("Build 28 review fixes: interleaved paged re-sort, prepended/duplicate Saved preservation, filter sig invalidation, picker height bounds & CJK widths", async () => {
  // 1. P1 #2: serverOrderBy maps oldest-first to CREATED and searchPager re-sorts interleaved pages monotonically
  assert.equal(serverOrderBy({ key: "created", direction: "asc" }), "CREATED");
  assert.equal(serverOrderBy({ key: "created", direction: "desc" }), "-CREATED");
  assert.equal(serverOrderBy({ key: "size", direction: "desc" }), "-FILESIZE");
  const makeItem = (n) => ({
    id: `it-${n}`,
    name: `img-${n}.jpg`,
    ext: "jpg",
    kind: "image",
    width: 1000,
    height: 1000,
    size: 1024,
    tags: [],
    folders: [],
    palettes: [],
    star: 0,
    seen: false,
    favourite: false,
    trashed: false,
    createdAt: n,
    modifiedAt: n,
  });
  // Intentionally return interleaved timestamps across page 0 (evens 2..1200) and page 1 (odds 1..1199)
  // so removing the merged-union re-sort in searchPager would immediately fail monotonic ordering!
  const page0 = Array.from({ length: 600 }, (_, i) => makeItem((i + 1) * 2));
  const page1 = Array.from({ length: 600 }, (_, i) => makeItem(i * 2 + 1));
  const pager = createSearchPager([]);
  const options = { sort: "oldest", sortSpec: { key: "created", direction: "asc" } };
  const stop = pager.start({
    options,
    immediate: () => [],
    local: async () => [],
    remote: async (offset) => (offset === 0 ? page0 : offset === 600 ? page1 : []),
    remotePaging: true,
  });
  await new Promise((resolve) => {
    const unsub = pager.subscribe(() => {
      if (!pager.snapshot().loading && pager.snapshot().items.length === 600) {
        unsub();
        resolve(undefined);
      }
    });
  });
  assert.equal(pager.snapshot().items[0].createdAt, 2);
  await pager.more();
  const merged = pager.snapshot().items;
  assert.equal(merged.length, 1200);
  assert.equal(merged[0].createdAt, 1);
  assert.equal(merged[1].createdAt, 2);
  assert.equal(merged[599].createdAt, 600);
  assert.equal(merged[600].createdAt, 601);
  assert.equal(merged[1199].createdAt, 1200);
  stop();

  // 2. P1 #1: mergeQuickJumpSmartPresets preserves exact Saved records after prepending a new saved search & with duplicate names
  const staleMigrated = {
    id: "local:migrated-0-panoramas",
    name: "Panoramas",
    origin: "local",
    supported: true,
    query: { base: { kind: "all" }, sort: { key: "created", direction: "desc" } },
  };
  const builtin = {
    id: "builtin:top-rated",
    name: "Top Rated",
    origin: "builtin",
    supported: true,
    query: { base: { kind: "all" }, sort: { key: "rating", direction: "desc" } },
  };
  const savedAfterPrepend = [
    { name: "New Prepended", query: "shape:panoramic", color: "blue", any: true, extra: { has_note: true } },
    { name: "Panoramas", query: "shape:panoramic", color: null, any: true, extra: { scope: { tags: true } } },
    { name: "Panoramas", query: "kind:other", color: "red", any: false, extra: { has_url: true } },
  ];
  const mergedPresets = mergeQuickJumpSmartPresets([builtin, staleMigrated], savedAfterPrepend);
  // Stale lossy migrated preset is dropped so nothing opens the lossy collection conversion
  assert.ok(!mergedPresets.combined.some((p) => p.id.startsWith("local:migrated-")));
  assert.ok(mergedPresets.combined.some((p) => p.id === "builtin:top-rated"));
  const dupEntries = mergedPresets.combined.filter((p) => p.name === "Panoramas");
  assert.equal(dupEntries.length, 2);
  assert.notEqual(dupEntries[0].id, dupEntries[1].id);
  assert.deepEqual(mergedPresets.savedById.get(dupEntries[0].id), savedAfterPrepend[1]);
  assert.deepEqual(mergedPresets.savedById.get(dupEntries[1].id), savedAfterPrepend[2]);

  // 3. P1 #5: searchActiveFiltersSig detects tag replacement (same active count) and extra refinement changes
  const baseFilters = {
    tagFilter: { include: ["cat"], exclude: [], rule: "and" },
    shape: null,
    rating: { mode: "any" },
    kinds: [],
    formats: [],
    unseenOnly: false,
    favoritesOnly: false,
  };
  const sigCat = searchActiveFiltersSig(baseFilters, null, 382, {});
  const sigDog = searchActiveFiltersSig({ ...baseFilters, tagFilter: { include: ["dog"], exclude: [], rule: "and" } }, null, 382, {});
  const sigExtra = searchActiveFiltersSig(baseFilters, null, 382, { has_note: true });
  assert.notEqual(sigCat, sigDog, "replacing one tag with another must invalidate cached active-filter row");
  assert.notEqual(sigCat, sigExtra, "changing Refine fields must invalidate cached row");

  // 4. P2 #2: filterPickerBodyHeight accounts for narrow width, Dynamic Type scale, and custom extensions
  const compactTypeH = filterPickerBodyHeight({
    kind: "type",
    cardWidth: 288,
    textScale: 1.5,
    overflowCount: 0,
    activeCount: 0,
    ratingChoiceCount: 5,
    kindCount: 4,
    extOptions: ["jpg", "png", "webp", "gif", "mp4", "mov", "webm", "heic", "raw", "pdf", "avif", "tiff"],
    colorCount: 9,
  });
  assert.ok(compactTypeH > 400, "scaled narrow type picker with custom extensions exceeds landscape budget and forces ScrollView");

  // 5. P2 #3: CJK/wide glyphs measure wider than Latin so Japanese tags never underestimate pill width
  assert.ok(measureLabelWidth("衣装制作", 1) > measureLabelWidth("abcd", 1) * 1.5);
  const cjkFacets = [
    { id: "color", label: "Color", hasLeading: false, hasChevron: true },
    { id: "tags", label: "衣装制作 (3)", hasLeading: true, hasChevron: false },
    { id: "shape", label: "Panoramic", hasLeading: true, hasChevron: true },
    { id: "rating", label: "≥4 ★", hasLeading: true, hasChevron: true },
    { id: "type", label: "Types (3)", hasLeading: true, hasChevron: true },
    { id: "unseen", label: "Unseen", hasLeading: true, hasChevron: false },
    { id: "favorites", label: "Favorites", hasLeading: true, hasChevron: false },
  ];
  for (const scale of [1, 1.35]) {
    const plan = filterStripLayout(320, cjkFacets, scale, 1, GUTTER);
    assert.ok(plan.usedWidth <= 320 - GUTTER * 2);
  }
});
