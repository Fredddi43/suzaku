import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  buildTagBrowserSections,
  canTrashDuplicateMember,
  compileCollectionQuery,
  createCollectionQuery,
  MAX_SEQUENCE_WINDOW,
  rankQuickJumpMatches,
  reconcileDuplicateClusters,
  SequenceRegistry,
} from "../src/ui/collections/index.ts";
import { gridScope } from "../src/ui/batch.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");

test("TagsBrowser groups entries preserving group order and appends Ungrouped", () => {
  const sections = buildTagBrowserSections([
    { name: "Travel", group: "Places", color: "#339079", count: 12 },
    { name: "Kyoto", group: "Places", color: "#339079", count: 4 },
    { name: "Autumn", group: "Season", color: "#c08c32", count: 7 },
    { name: "Draft", group: null, color: null, count: 2 },
    { name: "Misc", group: null, color: null, count: 1 },
  ]);
  assert.equal(sections.length, 3);
  assert.equal(sections[0].title, "Places");
  assert.equal(sections[0].color, "#339079");
  assert.deepEqual(sections[0].entries.map((e) => e.name), ["Travel", "Kyoto"]);
  assert.equal(sections[1].title, "Season");
  assert.equal(sections[2].title, "Ungrouped");
  assert.equal(sections[2].color, null);
  assert.deepEqual(sections[2].entries.map((e) => e.name), ["Draft", "Misc"]);
});

test("DuplicatesScreen enforces the final-keeper guard and reconciles clusters after Trash/Undo", () => {
  const cluster = {
    digest: "a".repeat(64),
    count: 3,
    items: [
      { id: "d1", name: "copy-1.jpg", trashed: false },
      { id: "d2", name: "copy-2.jpg", trashed: false },
      { id: "d3", name: "copy-3.jpg", trashed: false },
    ],
  };

  assert.equal(canTrashDuplicateMember(cluster, new Set()), true);
  assert.equal(canTrashDuplicateMember(cluster, new Set(["d1"])), true);
  // Final-keeper guard blocks trashing the last remaining copy!
  assert.equal(canTrashDuplicateMember(cluster, new Set(["d1", "d2"])), false);

  const afterOne = reconcileDuplicateClusters([cluster], new Set(["d1"]));
  assert.equal(afterOne.length, 1);
  assert.equal(afterOne[0].count, 2);
  assert.deepEqual(afterOne[0].items.map((i) => i.id), ["d2", "d3"]);

  // Once only 1 copy remains, the group is no longer a duplicate cluster.
  const afterTwo = reconcileDuplicateClusters([cluster], new Set(["d1", "d2"]));
  assert.equal(afterTwo.length, 0);

  // Undo restores the cluster immediately.
  const afterUndo = reconcileDuplicateClusters([cluster], new Set(["d1"]));
  assert.equal(afterUndo.length, 1);
  assert.equal(afterUndo[0].count, 2);
});

test("QuickJump ranks exact > prefix > contains > secondary matches deterministically", () => {
  const entries = [
    { name: "All Trips Archive", path: "Root" },
    { name: "Trips 2026", path: "Root" },
    { name: "Trips", path: "Root" },
    { name: "Photos", path: "Trips › Summer" },
    { name: "Unrelated", path: "Archive" },
  ];
  const ranked = rankQuickJumpMatches(entries, "trips", (e) => e.name, (e) => e.path);
  assert.deepEqual(
    ranked.map((e) => e.name),
    ["Trips", "Trips 2026", "All Trips Archive", "Photos"],
  );
});

test("SequenceRegistry bounds windows to 1,200 items and extends adjacent pages cleanly", async () => {
  const registry = new SequenceRegistry();
  const query = createCollectionQuery({ kind: "all" });
  const initialIds = Array.from({ length: 1_190 }, (_, i) => `item-${i}`);
  const seq = registry.register(
    { ids: initialIds, index: 10, windowStart: 0, total: 1_250 },
    { query, nextCursor: "1190", previousCursor: null },
  );
  assert.ok(seq.sessionKey);
  assert.equal(seq.ids.length, 1_190);

  const extended = await registry.extend(seq.sessionKey, "next", async (_q, cursor) => {
    const start = Number(cursor);
    const items = Array.from({ length: 30 }, (_, i) => ({ id: `item-${start + i}` }));
    return {
      key: "k",
      items,
      previousCursor: "0",
      nextCursor: null,
      total: 1_220,
      source: "index",
      loading: false,
      error: null,
    };
  });
  assert.ok(extended);
  assert.equal(extended.ids.length, MAX_SEQUENCE_WINDOW);
  assert.equal(extended.windowStart, 20);
  assert.equal(extended.ids[0], "item-20");
  assert.equal(extended.ids.at(-1), "item-1219");
});

test("batch eligibility never silently drops unencodable predicates", () => {
  const baseFilters = {
    tagFilter: { include: [], exclude: [], rule: "and" },
    formats: [],
    minRating: 0,
    rating: { mode: "any" },
    kind: undefined,
    kinds: [],
    shape: null,
    unseenOnly: false,
    favoritesOnly: false,
  };
  assert.ok(gridScope(baseFilters, { scope: "all" }, null));
  assert.equal(gridScope(baseFilters, { scope: "all" }, "red"), undefined, "color disables batch");
  assert.equal(gridScope({ ...baseFilters, shape: "panoramic" }, { scope: "all" }, null), undefined, "panoramic disables batch");
  assert.equal(
    gridScope({ ...baseFilters, tagFilter: { include: ["a", "b"], exclude: [], rule: "or" } }, { scope: "all" }, null),
    undefined,
    "OR tags disable batch",
  );

  const pano = compileCollectionQuery(createCollectionQuery({ kind: "all" }, { shape: "panoramic" }), []);
  assert.equal(pano.toBatchScope(), undefined);
  const scoped = compileCollectionQuery(createCollectionQuery({ kind: "all" }, { searchText: "foo", searchFields: ["notes"] }), []);
  assert.equal(scoped.toBatchScope(), undefined);
  const encodable = compileCollectionQuery(
    createCollectionQuery({ kind: "folder", folderId: "f1", recursive: true }, { rating: { mode: "min", stars: 4 }, unseenOnly: true }),
    [],
  );
  assert.deepEqual(encodable.toBatchScope(), { folderId: "f1", recursive: true, dsl: "is:unseen rating:4" });
});

test("new desktop-parity collection screens and upgraded Search/QuickJump wire required UI flows", () => {
  const tags = readSrc("screens/TagsBrowser.tsx");
  assert.match(tags, /readTagPage/);
  assert.match(tags, /label=\{t\("tagsui\.exclude_tag", \{ tag: entry\.name \}\)\}/);
  assert.match(tags, /buildTagBrowserSections/);

  const dupes = readSrc("screens/DuplicatesScreen.tsx");
  assert.match(dupes, /readDuplicatePage/);
  assert.match(dupes, /canTrashDuplicateMember/);
  assert.match(dupes, /useUndoToast/);
  assert.match(dupes, /usePagedBrowser/);
  assert.match(dupes, /duplicateGroupCountLabel/);

  const smart = readSrc("screens/SmartFoldersScreen.tsx");
  assert.match(smart, /savePreset/);
  assert.match(smart, /deletePreset/);
  assert.match(smart, /Save copy|smart\.save_a_copy/);
  assert.match(smart, /t\("smartui\.open_on_desktop"\)/);
  assert.match(smart, /useUndoToast/);

  const jump = readSrc("screens/QuickJump.tsx");
  assert.match(jump, /labelKey: "nav\.smart_folders"/);
  assert.match(jump, /labelKey: "library\.items"/);
  assert.match(jump, /120/);
  assert.match(jump, /rankQuickJumpMatches/);

  const search = readSrc("screens/SearchScreen.tsx");
  assert.match(search, /t\("searchui\.this_folder", \{ name: contextFolderName \}\)/);
  assert.match(search, /t\("viewer\.find_similar"\)/);
  assert.match(search, /t\("searchui\.refine_filters"\)/);
  assert.match(search, /t\("searchui\.choose_reference_image"\)/);
  const refine = readSrc("screens/RefinePanel.tsx");
  assert.match(refine, /t\("refine\.search_in"\)/);
  assert.match(refine, /t\("filter\.color"\)/);
  assert.match(refine, /t\("refine\.media_type"\)/);
  assert.match(refine, /t\("refine\.status"\)/);
});

test("SequenceRegistry reverse-pages cleanly after trimming beyond 1,200 items and updates both cursors", async () => {
  const PAGE = 240;
  const TOTAL = 1680;
  const allIds = Array.from({ length: TOTAL }, (_, i) => `item-${i}`);
  const query = createCollectionQuery({ kind: "all" });
  const registry = new SequenceRegistry();

  const fetchPage = async (_q, cursor) => {
    const start = Number(cursor);
    const slice = allIds.slice(start, start + PAGE);
    return {
      key: "k",
      items: slice.map((id) => ({ id })),
      previousCursor: start > 0 ? String(Math.max(0, start - PAGE)) : null,
      nextCursor: start + PAGE < TOTAL ? String(start + PAGE) : null,
      total: TOTAL,
      source: "index",
      loading: false,
      error: null,
    };
  };

  const initial = registry.register(
    { ids: allIds.slice(0, PAGE), index: 0, windowStart: 0, total: TOTAL },
    { query, previousCursor: null, nextCursor: String(PAGE) },
  );
  const key = initial.sessionKey;
  assert.ok(key);

  // Extend forward 6 pages (total 1,680 items -> trims 480 from left so windowStart becomes 480).
  let seq = initial;
  for (let step = 0; step < 6; step++) {
    const next = await registry.extend(key, "next", fetchPage);
    assert.ok(next, `forward extend step ${step} must succeed`);
    seq = next;
  }
  assert.equal(seq.ids.length, MAX_SEQUENCE_WINDOW);
  assert.equal(seq.windowStart, 480);
  assert.equal(seq.ids[0], "item-480");
  assert.equal(seq.ids[seq.ids.length - 1], "item-1679");

  // Previous cursor must point BEFORE windowStart (240, NOT 480).
  const sessionAfterFwd = registry.get(key);
  assert.equal(sessionAfterFwd.previousCursor, "240");
  assert.equal(sessionAfterFwd.nextCursor, null);

  // Extend backward: prepends items 240..479, trims tail 1440..1679, and restores nextCursor = "1440".
  const prev1 = await registry.extend(key, "previous", fetchPage);
  assert.ok(prev1, "reverse extend after trim must succeed");
  assert.equal(prev1.windowStart, 240);
  assert.equal(prev1.ids[0], "item-240");
  assert.equal(prev1.ids[prev1.ids.length - 1], "item-1439");
  assert.equal(registry.get(key).previousCursor, "0");
  assert.equal(registry.get(key).nextCursor, "1440");

  // Extend backward all the way to 0, then forward again using the refreshed nextCursor.
  const prev2 = await registry.extend(key, "previous", fetchPage);
  assert.ok(prev2);
  assert.equal(prev2.windowStart, 0);
  assert.equal(prev2.ids[0], "item-0");
  assert.equal(registry.get(key).previousCursor, null);
  assert.equal(registry.get(key).nextCursor, "1200");

  const fwdAgain = await registry.extend(key, "next", fetchPage);
  assert.ok(fwdAgain, "forward extend after reverse trim must succeed");
  assert.equal(fwdAgain.windowStart, 240);
  assert.equal(fwdAgain.ids[fwdAgain.ids.length - 1], "item-1439");
});

test("Grid badges use bright Darkroom palette, Sidebar divider is 1 physical pixel, and Back preserves viewer & filter context", () => {
  const grid = readSrc("screens/Grid.tsx");
  assert.match(grid, /darkroomPalette\.heart/);
  assert.match(grid, /darkroomPalette\.star/);

  const sidebar = readSrc("chrome/Sidebar.tsx");
  assert.match(sidebar, /setScale\(1,\s*1\s*\/\s*3,\s*1\)/);

  const chrome = readSrc("chrome/ChromeContext.tsx");
  assert.match(chrome, /returnViewer/);
  assert.match(chrome, /returnSearch/);
  assert.match(chrome, /takeReturnViewer/);
  assert.match(chrome, /navigation\.current\?\.push\("Viewer", restoreViewer\)/);

  const workspace = readSrc("screens/WorkspaceScreen.tsx");
  assert.match(workspace, /savedFilters/);
  assert.match(workspace, /transitionKind === "pop"/);
});
