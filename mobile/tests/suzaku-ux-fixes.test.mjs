// Suzaku Mobile UX fixes: masonry keeps true aspect ratios, the Trash shows real trashed items and
// restores them, tag taps join the include filter, the pairing hub is "Desktop Sync", the viewer's
// zoom presets and the sidebar folder tree.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { GAP, MASONRY_BAND_DEPTH, aspectOf, buildWallRows, cellWidth } from "../src/ui/gridLayout.ts";
import { EMPTY_TAG_FILTER, ZOOM_STEPS, DOUBLE_TAP_ZOOM, includeTag, matchesTagFilter, nextZoomStep } from "../src/ui/logic.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { normalizeItem } from "../src/ui/protocol.ts";
import { DESKTOP_SYNC_LABEL } from "../src/ui/chrome/sections.ts";

const file = path => readFileSync(new URL(path, import.meta.url), "utf8");
const item = (i, overrides = {}) => ({
  id: `i${i}`, name: `file ${i}`, ext: "jpg", kind: "image", size: 1, width: 4000, height: 3000, star: 0, tags: [], folders: [],
  url: "", annotation: "", palettes: [], favourite: false, seen: true, modifiedAt: i, createdAt: i, ...overrides,
});
const folder = (id, name, parentId = null) => ({ id, name, parentId, itemCount: 0, recursiveItemCount: 0, childCount: 0, sortOrder: 0, coverItemId: null, pinned: false });

/* ---------------------------------------------------------------------------------------
 * Masonry
 * ------------------------------------------------------------------------------------- */

test("masonry never warps a 16:9 photo into a tower: every cell is exactly width / aspect", () => {
  // One very tall portrait and many landscapes: the old layout stretched the landscapes' last cells.
  const items = Array.from({ length: 40 }, (_, i) => item(i, i % 9 === 0 ? { width: 1080, height: 1920 } : { width: 1920, height: 1080 }));
  for (const columns of [2, 3, 4]) {
    const rows = buildWallRows(items, { mode: "masonry", columns, width: 390, thumbnailAspect: "square", showFilenames: false, showMetadata: false });
    const cell = cellWidth(columns, 390);
    for (const row of rows) {
      for (const column of row.columns) {
        for (const entry of column) {
          assert.equal(entry.height, Math.max(24, Math.round(cell / aspectOf(entry.item))));
          const shown = cell / entry.height;
          assert.ok(Math.abs(shown - aspectOf(entry.item)) / aspectOf(entry.item) < 0.05, `cell keeps its aspect (${shown} vs ${aspectOf(entry.item)})`);
        }
        const used = column.reduce((sum, entry) => sum + entry.height + GAP, 0);
        assert.ok(used <= row.bandHeight, "shorter columns leave empty slack instead of stretching");
      }
      assert.equal(row.bandHeight, Math.max(...row.columns.map(column => column.reduce((sum, entry) => sum + entry.height + GAP, 0))));
    }
  }
});

test("masonry bands are deep, so ragged column ends appear rarely", () => {
  assert.ok(MASONRY_BAND_DEPTH >= 12);
  const items = Array.from({ length: 72 }, (_, i) => item(i));
  const rows = buildWallRows(items, { mode: "masonry", columns: 3, width: 390, thumbnailAspect: "square", showFilenames: false, showMetadata: false });
  assert.equal(rows.length, Math.ceil(72 / (3 * MASONRY_BAND_DEPTH)));
});

/* ---------------------------------------------------------------------------------------
 * Trash
 * ------------------------------------------------------------------------------------- */


test("the offline index lists trashed records (which getItem hides) and applies queued trash / restore edits", () => {
  const map = new Map();
  const kv = { getString: key => map.get(key), set: (key, value) => { map.set(key, value); }, remove: key => { map.delete(key); }, delete: key => { map.delete(key); } };
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  lib.upsert([
    normalizeItem({ id: "a", name: "a", trashed: true, modifiedAt: 1 }),
    normalizeItem({ id: "b", name: "b", modifiedAt: 2 }),
    normalizeItem({ id: "c", name: "c", isDeleted: true, modifiedAt: 3 }),
  ]);
  assert.equal(lib.getItem("a"), null);
  assert.deepEqual(lib.trashedItems().map(entry => entry.id).sort(), ["a", "c"]);
  lib.enqueueEdit("a", { trash: false });
  lib.enqueueEdit("b", { trash: true });
  assert.deepEqual(lib.trashedItems().map(entry => entry.id).sort(), ["b", "c"]);
});

test("Trash view renders the store's trashed items with Restore and hides filter / import chrome", () => {
  const workspace = file("../src/ui/screens/WorkspaceScreen.tsx");
  const wall = file("../src/ui/screens/LibraryScreen.tsx");
  for (const source of [workspace, wall]) {
    assert.match(source, /\{ trashedItems, loadTrash \} = store/);
    assert.match(source, /if \(trash\w*\) void loadTrash\(\)/);
    assert.doesNotMatch(source, /Restore items from Suzaku on your desktop|restored from Suzaku on your desktop/);
  }
  assert.match(wall, /trash \?/);
  assert.match(wall, /trash \? \[\{ key: "trash-gap"[^\n]*\] : \[\{\s*key: "chips"/);
  assert.match(file("../src/ui/screens/Grid.tsx"), /restoreItems|batchRestore/);
  assert.match(file("../src/ui/screens/FoldersScreen.tsx"), /trashedItems\.length/);
  assert.match(file("../src/ui/store.tsx"), /trashedItemsAsync\(500, isFresh\)/);
});

/* ---------------------------------------------------------------------------------------
 * Unified tag filter
 * ------------------------------------------------------------------------------------- */

test("includeTag adds a tag to the include list once (case-insensitive) and lifts an exclusion", () => {
  let filter = includeTag(EMPTY_TAG_FILTER, "Beach");
  assert.deepEqual(filter.include, ["Beach"]);
  assert.equal(includeTag(filter, "beach"), filter, "no duplicate");
  filter = includeTag({ ...filter, exclude: ["sunset"] }, "Sunset");
  assert.deepEqual(filter.include, ["Beach", "Sunset"]);
  assert.deepEqual(filter.exclude, []);
  assert.equal(includeTag(filter, "  "), filter);
  assert.ok(matchesTagFilter(item(0, { tags: ["beach", "sunset"] }), filter));
  assert.ok(!matchesTagFilter(item(0, { tags: ["beach"] }), filter));
});

test("Info and Popular Tags taps add to the tag filter instead of overwriting the search text", () => {
  const search = file("../src/ui/screens/SearchScreen.tsx");
  assert.match(search, /includeTag\(filters\.tagFilter, entry\.tag\)/);
  assert.doesNotMatch(search, /onQuery\(entry\.tag\)/);
  const info = file("../src/ui/screens/InfoScreen.tsx");
  assert.match(info, /jump\.tag\(tag\)/);
  assert.doesNotMatch(info, /jump\.search\(tag\)/);
  assert.match(file("../src/ui/kit.tsx"), /tag: \(tag: string\)/);
});

/* ---------------------------------------------------------------------------------------
 * Desktop Sync naming
 * ------------------------------------------------------------------------------------- */

test("the pairing hub is consistently called Desktop Sync, never Library", () => {
  assert.equal(DESKTOP_SYNC_LABEL, "Desktop Sync");
  const paths = ["../src/ui/chrome/Sidebar.tsx", "../src/ui/screens/WorkspaceScreen.tsx", "../src/ui/screens/ServerScreen.tsx", "../src/ui/screens/FoldersScreen.tsx"];
  for (const path of paths) {
    const source = file(path);
    assert.match(source, /DESKTOP_SYNC_LABEL|desktopSyncLabel/, path);
    assert.doesNotMatch(source, /title = "Library"|title: "Library",|title="Library"|label: "Library"|>\s*Library\s*</, path);
  }
  const home = file("../src/ui/screens/FoldersScreen.tsx");
  for (const preset of ["videos", "favourites", "tags", "trash"]) assert.ok(home.includes(`id: "${preset}"`));
  assert.match(file("../src/ui/chrome/sections.ts"), /id: "files", label: "All Items"/);
});

test("demo mode surfaces a Pair Desktop / Scan QR banner and the pairing buttons are 44 pt", () => {
  const folders = file("../src/ui/screens/FoldersScreen.tsx");
  assert.match(folders, /demoMode/);
  assert.match(folders, /onTap=\{onPair\}[\s\S]*(?:Pair desktop|settings\.pair_desktop)/);
  assert.match(folders, /label=(?:"Scan QR code"|\{t\("settings\.scan_qr_code"\)\})[\s\S]*onScan\(\)[\s\S]*height:\s*44/);
  const server = file("../src/ui/screens/ServerScreen.tsx");
  assert.match(server, /Pair another desktop|sync\.pair_another_desktop/);
  assert.match(server, /demoMode \|\| open === "pair"[\s\S]*(?:Scan QR code|settings\.scan_qr_code)/);
  assert.doesNotMatch(server, /<GlassPill/);
});

/* ---------------------------------------------------------------------------------------
 * Viewer zoom & sidebar tree
 * ------------------------------------------------------------------------------------- */

test("zoom presets include the 2.5x double-tap level, so stepping never lands on an unknown index", () => {
  assert.ok(ZOOM_STEPS.includes(DOUBLE_TAP_ZOOM));
  assert.equal(nextZoomStep(1), 2.5);
  assert.equal(nextZoomStep(2.5), 4);
  assert.equal(nextZoomStep(4), 1);
  assert.equal(nextZoomStep(1.7), 2.5, "between presets goes to the next one up");
  assert.doesNotMatch(file("../src/ui/screens/ViewerScreen.tsx"), /indexOf\(zoom/);
});


/* ---------------------------------------------------------------------------------------
 * Header slots & popover anchor
 * ------------------------------------------------------------------------------------- */

test("headers retain the same position in List and grid modes", async () => {
  const { headerSlotHeight, headerContentBottom, headerPopoverTop, LIST_ROW_HEIGHT } = await import("../src/ui/gridLayout.ts");
  const slots = [{ height: 68, align: "start" }, { height: 30 }, { height: 46 }];
  assert.equal(headerSlotHeight(46, "uniform"), 46);
  assert.equal(headerSlotHeight(46, "list"), 46);
  assert.equal(headerContentBottom(slots, 2, "uniform"), 68 + 30 + 46);
  assert.equal(headerContentBottom(slots, 2, "list"), 68 + 30 + 46);
  // The popover follows the chips up as the list scrolls, but never above the top bar.
  assert.equal(headerPopoverTop(slots, 2, "uniform", 100, 0), 100 + 144 + 4);
  assert.equal(headerPopoverTop(slots, 2, "uniform", 100, 60), 100 + 144 - 60 + 4);
  assert.equal(headerPopoverTop(slots, 2, "uniform", 100, 1000), 104);
  for (const screen of ["LibraryScreen", "FoldersScreen"]) {
    const source = file(`../src/ui/screens/${screen}.tsx`);
    assert.match(source, /headerPopoverTop\(/, screen);
    assert.doesNotMatch(source, /titleInContent \? 134 : 68/, screen);
  }
});

/* ---------------------------------------------------------------------------------------
 * Selection bar, viewer, inspector and assistant wiring
 * ------------------------------------------------------------------------------------- */

test("the selection bar has an explicit loaded scope / Deselect all toggle, Add to Folder and Trash with Undo", () => {
  const grid = file("../src/ui/screens/Grid.tsx");
  assert.match(grid, /allSelected \? t\("grid\.deselect_all"\) : store\.demoMode \? t\("grid\.select_all"\)/);
  assert.match(file("../src/ui/screens/QuickJump.tsx"), /store\.batchAddToFolder\(f.id\)/);
  assert.match(grid, /await choose\(tr\("grid\.confirm_trash_title", \{ count: formatCount\(count\) \}\)[\s\S]*?\) moveToTrash\(\)/, "Trash asks first");
  assert.match(grid, /store\.batchTrash\(\)/);
  assert.match(grid, /undo\.show\([\s\S]*?restoreItems\(moved\)/, "Undo restores what was trashed");
  const store = file("../src/ui/store.tsx");
  for (const action of ["batchAddToFolder", "batchTrash", "batchRestore", "trashItems", "restoreItems", "loadTrash"]) assert.match(store, new RegExp(`${action}: `), action);
});

test("viewer: Trash with Undo, a 1-5 star + Clear picker, and a scrolling filmstrip anchored on the current item", () => {
  const viewer = file("../src/ui/screens/ViewerScreen.tsx");
  assert.match(viewer, /label: t\("viewer\.move_to_trash"\), icon: "trash", destructive: true, onPress: moveToTrash/);
  assert.match(viewer, /undo\.show\(tr\("viewerui\.moved_to_trash"\)/);
  assert.match(viewer, /store\.restoreItems\(\[trashedId\]\)/);
  assert.doesNotMatch(viewer, /item\.star >= 5 \? 0 : item\.star \+ 1/, "no blind 0-5 cycling");
  assert.match(file("../src/ui/screens/RatingScrubber.tsx"), /onRate.*rating === star.*0 : star/);
  assert.match(viewer, /<List\s+horizontal/);
  assert.match(viewer, /anchorItem=\{active === undefined \? undefined : \{ type: "thumb", key: active\.item\.id, alignment: anchorAlignment \}\}/);
  assert.match(viewer, /FILMSTRIP_REACH = 40/);
  assert.match(viewer, /DOUBLE_TAP_ZOOM/);
});

test("inspector: folders can be removed, editors close each other, and the summary shrinks instead of vanishing", () => {
  const info = file("../src/ui/screens/InfoScreen.tsx");
  assert.match(info, /onRemove=\{\(\) => removeFolder\(entry\.id\)\}/);
  assert.match(info, /folders: draftFolders\.filter\(existing => existing !== folderId\)/);
  assert.match(info, /onFocus=\{focusDetails\}[\s\S]*onFocus=\{focusDetails\}[\s\S]*onFocus=\{focusDetails\}/);
  assert.match(info, /const toggleAddingTag = \(\) => \{\s*setAddingFolder\(false\);/);
  assert.match(info, /key="summary-line"/);
});

test("assistant: per-message actions live behind one menu, destructive ones confirm, and the edit highlight repaints", () => {
  const assistant = file("../src/ui/screens/AssistantScreen.tsx");
  assert.doesNotMatch(assistant, /actionChip\(/);
  assert.match(assistant, /<MenuTrigger/);
  assert.match(assistant, /label: t\("assistant\.revert_to_here"\), danger: true, confirm:/);
  assert.match(assistant, /label: t\("assistant\.delete_message"\), danger: true, confirm:/);
  // Chats are deleted with an Undo toast (restoreAssistantThread) instead of a blocking confirm.
  assert.match(assistant, /showUndo\(t\("assistant\.deleted_chat", \{ title: threadTitle\(thread\) \}\), \(\) => store\.restoreAssistantThread\(thread, wasActive\)\)/);
  assert.match(assistant, /selectedIds\.length, editingMessageId\]\);/);
  assert.match(assistant, /a\.data\.editing === b\.data\.editing/);
});


test("trash scan yields between index pages and matches the synchronous scan", async () => {
  const map = new Map();
  const kv = { getString: key => map.get(key), set: (key, value) => { map.set(key, value); }, remove: key => { map.delete(key); }, delete: key => { map.delete(key); } };
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  lib.upsert(Array.from({ length: 700 }, (_, i) => normalizeItem({ id: `t${i}`, name: `t${i}`, trashed: i % 3 === 0, modifiedAt: i })));
  const sync = lib.trashedItems(1000);
  assert.equal(sync.length, Math.ceil(700 / 3));
  assert.deepEqual((await lib.trashedItemsAsync(1000)).map(entry => entry.id), sync.map(entry => entry.id));
  assert.deepEqual(await lib.trashedItemsAsync(1000, () => false), []);
  assert.doesNotMatch(file("../src/ui/store.tsx"), /includeTrashed: true/, "a capped includeTrashed page is not the Trash; the synced index is");
});

test("offline restore surfaces in search and snapshot immediately instead of vanishing", () => {
  const map = new Map();
  const kv = { getString: key => map.get(key), set: (key, value) => { map.set(key, value); }, remove: key => { map.delete(key); }, delete: key => { map.delete(key); } };
  const lib = new OfflineLibrary("https://suzaku.test", kv);
  const trashed = normalizeItem({ id: "r1", name: "restored_shot", trashed: true, modifiedAt: 10 });
  const live = normalizeItem({ id: "l1", name: "live_shot", trashed: false, modifiedAt: 20 });
  lib.setFrontPage([live]);
  lib.upsert([trashed]);
  assert.deepEqual(lib.trashedItems().map(i => i.id), ["r1"]);
  assert.deepEqual(lib.search().map(i => i.id), ["l1"]);

  lib.enqueueEdit("r1", { trash: false });
  assert.deepEqual(lib.trashedItems().map(i => i.id), [], "restored item leaves Trash");
  assert.deepEqual(lib.search().map(i => i.id).sort(), ["l1", "r1"], "restored item appears in offline search");
  assert.deepEqual(lib.snapshot().items.map(i => i.id).sort(), ["l1", "r1"], "restored item survives offline cold-restart snapshot");
});
