import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createSearchPager, matchFolders } from "../src/ui/searchPager.ts";
import { normalizeItem } from "../src/ui/protocol.ts";
import {
  clearQueryFilters,
  compileSearch,
  humanQuery,
  readSearches,
  refineRatingState,
  replaceKindTokens,
  replaceShapeToken,
  resolveRefineRatingMask,
  setStatusToken,
  toggleRefineRating,
} from "../src/ui/search.ts";
import { queryFromSaved } from "../src/ui/collections/presets.ts";
import { compileCollectionQuery } from "../src/ui/collections/query.ts";
import { descendantFolderIds } from "../src/ui/logic.ts";

const make = (id, props = {}) => normalizeItem({ id, name: id, ...props });
const snapshot = pager => pager.snapshot().items.map(item => item.id);
const tick = () => new Promise(resolve => setImmediate(resolve));
const clock = t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  return async ms => { t.mock.timers.tick(ms); await tick(); };
};
const opts = { immediate: () => [], options: {} };

test("a cancelled search cannot replace a new empty query with old results or append a late page", async t => {
  const advance = clock(t);
  const a = createSearchPager();
  let finish, live;
  const cancel = a.start({ ...opts, immediate: () => [make("local")], local: async () => [],
    remote: (_offset, _limit, current) => { live = current; return new Promise(resolve => { finish = resolve; }); } });
  await advance(400);
  assert.deepEqual(snapshot(a), ["local"]);
  assert.equal(live(), true);
  cancel();
  const b = createSearchPager();
  b.start({ ...opts, local: async () => [] });
  finish([make("outdated")]);
  await advance(45);
  assert.equal(live(), false);
  assert.deepEqual(snapshot(a), ["local"]);
  assert.deepEqual(snapshot(b), []);
  assert.equal(b.snapshot().loading, false);
});

test("mixing full desktop and local pages does not skip displaced files at the cursor", async t => {
  const advance = clock(t);
  const pager = createSearchPager();
  const rows = Array.from({ length: 601 }, (_, i) => make("remote-" + i));
  const offsets = [];
  pager.start({ ...opts, local: async () => [make("local", { createdAt: 2000 }), rows[0]],
    remotePaging: true, remote: async (offset, limit) => {
      offsets.push(offset);
      return rows.slice(offset, offset + limit);
    } });
  await advance(400);
  assert.equal(pager.snapshot().more, true);
  assert.equal(snapshot(pager).length, 601);
  await pager.more();
  assert.deepEqual(new Set(snapshot(pager)), new Set(["local", ...rows.map(row => row.id)]));
  assert.deepEqual(offsets, [0, 600]);
  assert.equal(pager.snapshot().more, false);
});

test("a slow local index cannot overwrite newer metadata or empty a successful remote page", async t => {
  const advance = clock(t);
  const pager = createSearchPager();
  let resolveIndex;
  pager.start({ ...opts, local: () => new Promise(resolve => { resolveIndex = resolve; }),
    remote: async () => [make("a", { star: 5 })] });
  await advance(400);
  assert.deepEqual(snapshot(pager), ["a"]);
  resolveIndex([make("a", { star: 1 }), make("b")]);
  await tick();
  assert.deepEqual(snapshot(pager), ["a", "b"]);
  assert.equal(pager.snapshot().items[0].star, 5);
  assert.equal(pager.snapshot().loading, false);
});

test("a failed search page retains all rows and retries the same offset only once", async t => {
  const advance = clock(t);
  const pager = createSearchPager();
  const calls = [];
  const page = Array.from({ length: 600 }, (_, i) => make(String(i)));
  pager.start({ ...opts, local: async offset => {
    calls.push(offset);
    if (!offset) return page;
    if (calls.length === 2) throw new Error("index busy");
    return [make("599"), make("600")];
  } });
  await advance(45);
  await Promise.all([pager.more(), pager.more()]);
  assert.equal(pager.snapshot().failed, true);
  assert.equal(snapshot(pager).length, 600);
  await pager.more();
  assert.deepEqual(calls, [0, 600, 600]);
  assert.equal(snapshot(pager).length, 601);
  assert.equal(pager.snapshot().more, false);
  const byId = new Map(page.map(i => [i.id, i]));
  byId.set("600", make("600", { seen: true }));
  pager.reconcile(id => byId.get(id), { filter: "unseen" });
  assert.equal(snapshot(pager).length, 600);
});

test("desktop search failures retain phone results and a retry recovers the first page", async t => {
  const advance = clock(t);
  const pager = createSearchPager();
  const phone = [make("on phone")];
  const query = { ...opts, remotePaging: true, local: async () => phone };
  const cancel = pager.start({ ...query, remote: async () => { throw new Error("busy"); } });
  await advance(400);
  assert.deepEqual(snapshot(pager), ["on phone"]);
  assert.equal(pager.snapshot().failed, true);
  assert.equal(pager.snapshot().more, false);
  cancel();
  pager.start({ ...query, remote: async () => [make("on desktop")] });
  assert.deepEqual(snapshot(pager), ["on phone"]);
  await advance(400);
  assert.equal(pager.snapshot().failed, false);
  assert.deepEqual(snapshot(pager).sort(), ["on desktop", "on phone"]);
});

test("a refresh supersedes late results and cancels the previous desktop timer", async t => {
  const advance = clock(t);
  const pager = createSearchPager();
  let finish;
  const stop = pager.start({ ...opts, local: () => new Promise(resolve => { finish = resolve; }),
    remote: () => assert.fail("obsolete query") });
  await advance(45);
  stop();
  pager.start({ ...opts, local: async () => [make("new")] });
  await advance(400);
  finish([make("stale")]);
  await tick();
  assert.deepEqual(snapshot(pager), ["new"]);
});

test("matching folder names are bounded, ordered naturally and handle cancellation", async () => {
  const rows = Array.from({ length: 4500 }, (_, i) => ({ id: String(i), name: "Studio " + (4500 - i) + " Autumn" }));
  const found = await matchFolders(rows, "AUTUMN studio", () => true);
  assert.equal(found.length, 30);
  assert.equal(found[0].name, "Studio 1 Autumn");
  assert.equal(found.at(-1).name, "Studio 30 Autumn");
  assert.deepEqual(await matchFolders(rows, "", () => true), []);
  assert.deepEqual(await matchFolders(rows, "studio", () => false), []);
});

test("search filter helpers recognize aliases, preserve malformed text, keep multi-status flags, and unify Clear", () => {
  // Aliases kind:animated_image and is:fav are recognized by compileSearch and editable without loss.
  const c1 = compileSearch("kind:animated_image is:fav", []).options.constraints;
  assert.deepEqual(c1.kinds, ["animated_image"]);
  assert.equal(c1.fav, true);

  // Adding is:unseen preserves existing is:favorite; removing is:unseen keeps is:favorite.
  const both = setStatusToken("is:favorite", "unseen", true);
  assert.equal(compileSearch(both, []).options.constraints.fav, true);
  assert.equal(compileSearch(both, []).options.constraints.unseen, true);
  const onlyFav = setStatusToken(both, "unseen", false);
  assert.equal(compileSearch(onlyFav, []).options.constraints.fav, true);
  assert.equal(compileSearch(onlyFav, []).options.constraints.unseen, false);

  // Malformed tokens like kind:draft are preserved as text when changing media type or clearing filters.
  assert.equal(replaceKindTokens("kind:draft kind:video", ["image"]), "kind:draft kind:image");
  assert.equal(replaceShapeToken("shape:bogus shape:portrait", "panoramic"), "shape:bogus shape:panoramic");

  // Unified clear strips all recognized filter operators (including is:untagged / is:unsorted) while keeping free text & sort:.
  assert.equal(
    clearQueryFilters("sunset kind:draft kind:video #abc rating:3 is:unsorted is:untagged sort:rating"),
    "sunset kind:draft sort:rating",
  );

  // Scoped saved searches persist and round-trip folderId + folderName.
  const roundTripped = readSearches(
    JSON.stringify([{ name: "Clips · In Studio", query: "kind:video", color: null, any: false, folderId: "f-root", folderName: "Studio" }]),
  );
  assert.equal(roundTripped.length, 1);
  assert.equal(roundTripped[0].folderId, "f-root");
  assert.equal(roundTripped[0].folderName, "Studio");

  // humanQuery preserves malformed tokens as raw text instead of mislabeling them as filters.
  assert.equal(humanQuery("kind:draft"), "kind:draft");
  assert.equal(humanQuery("kind:image kind:video kind:gif kind:other"), "Photos · Videos · GIFs · Other");
  assert.equal(humanQuery("rating:bogus shape:hex is:nope last:0d"), "rating:bogus · shape:hex · is:nope · last:0d");

  // Refine rating mask reflects rating: tokens from the query and toggles without creating contradictions.
  const c3 = compileSearch("rating:3", []).options.constraints;
  const mask3 = resolveRefineRatingMask(undefined, c3.min, c3.max);
  assert.equal(mask3, (1 << 3) | (1 << 4) | (1 << 5));
  const afterOneStar = toggleRefineRating("rating:3 sunset", {}, 1);
  assert.equal(afterOneStar.query, "sunset");
  assert.equal(afterOneStar.refine.rating_set, (1 << 1) | (1 << 3) | (1 << 4) | (1 << 5));
  const oneStarMatch = compileSearch(afterOneStar.query, [], Date.now(), afterOneStar.refine).options.matches;
  assert.equal(oneStarMatch(make("one", { name: "sunset", star: 1 })), true);
  assert.equal(oneStarMatch(make("two", { name: "sunset", star: 2 })), false);
  assert.equal(oneStarMatch(make("three", { name: "sunset", star: 3 })), true);
  const clearedRating = toggleRefineRating(afterOneStar.query, afterOneStar.refine, null);
  assert.equal(clearedRating.query, "sunset");
  assert.equal(clearedRating.refine.rating_set, undefined);

  // Disjoint rating constraints report "None (no match)" instead of "Any".
  const disjointRefine = refineRatingState(1 << 1, c3.min, c3.max);
  assert.equal(disjointRefine.constrained, true);
  assert.deepEqual(disjointRefine.stars, []);
  assert.equal(disjointRefine.summary, "None (no match)");
  const cDisjoint = compileSearch("rating:>=4 rating:<=2", []).options.constraints;
  const disjointQuery = refineRatingState(undefined, cDisjoint.min, cDisjoint.max);
  assert.equal(disjointQuery.constrained, true);
  assert.deepEqual(disjointQuery.stars, []);
  assert.equal(disjointQuery.summary, "None (no match)");
  const unconstrained = refineRatingState(undefined, 0, 5);
  assert.equal(unconstrained.constrained, false);
  assert.equal(unconstrained.summary, "Any");

  // queryFromSaved preserves folderId recursively so migrated smart presets never match unrelated folders.
  const migratedFolders = [
    { id: "f-root", name: "Studio", parentId: null, itemCount: 0, recursiveItemCount: 1 },
    { id: "f-child", name: "Clips", parentId: "f-root", itemCount: 1, recursiveItemCount: 1 },
    { id: "f-other", name: "Other", parentId: null, itemCount: 1, recursiveItemCount: 1 },
  ];
  const migratedQuery = queryFromSaved(roundTripped[0]);
  assert.deepEqual(migratedQuery.base, { kind: "folder", folderId: "f-root", recursive: true });
  const compiledMigrated = compileCollectionQuery(migratedQuery, migratedFolders);
  assert.equal(compiledMigrated.matches(make("v-in", { kind: "video", ext: "mp4", folders: ["f-child"] })), true);
  assert.equal(compiledMigrated.matches(make("v-out", { kind: "video", ext: "mp4", folders: ["f-other"] })), false);

  // Refine Clear, SearchField Clear, Quick Jump, Sidebar, and WorkspaceScreen all propagate and clear shared searchFolderScope.
  const refineSrc = readFileSync(new URL("../src/ui/screens/RefinePanel.tsx", import.meta.url), "utf8");
  const searchSrc = readFileSync(new URL("../src/ui/screens/SearchScreen.tsx", import.meta.url), "utf8");
  const jumpSrc = readFileSync(new URL("../src/ui/screens/QuickJump.tsx", import.meta.url), "utf8");
  const sidebarSrc = readFileSync(new URL("../src/ui/chrome/Sidebar.tsx", import.meta.url), "utf8");
  const workspaceSrc = readFileSync(new URL("../src/ui/screens/WorkspaceScreen.tsx", import.meta.url), "utf8");
  assert.match(refineSrc, /store\.setSearchFolderScope\(null\)/);
  assert.match(refineSrc, /refineRatingState\(/);
  assert.match(refineSrc, /toggleRefineRating\(/);
  assert.doesNotMatch(searchSrc, /if \(!q\) \{[\s\S]*?filters\.clear\(\)/);
  assert.match(searchSrc, /<SearchField[\s\S]*?onChange=\{onQuery\}/);
  assert.match(jumpSrc, /searchFolderScope:\s*s\.folderId\s*\?/);
  assert.match(sidebarSrc, /!p\.id\.startsWith\("local:migrated-"\)/);
  assert.match(sidebarSrc, /setSearchFolderScope\(scope\)/);
  assert.match(sidebarSrc, /initialFolderScope:\s*scope/);
  assert.match(workspaceSrc, /searchFolderScope:\s*intent\.initialFolderScope/);
});

test("recursive folder search preserves descendant folder items across initial load, append, and reconcile", async t => {
  const advance = clock(t);
  const folders = [
    { id: "root", name: "Root", parentId: null, itemCount: 0, recursiveItemCount: 2 },
    { id: "child", name: "Child", parentId: "root", itemCount: 2, recursiveItemCount: 2 },
  ];
  const folderIds = descendantFolderIds(folders, "root", true);
  assert.deepEqual([...folderIds].sort(), ["child", "root"]);
  const childItem = make("desc-1", { folders: ["child"] });
  const unrelatedItem = make("other-1", { folders: ["elsewhere"] });
  const pager = createSearchPager();
  const options = { folderId: "root", folderIds, includeSubfolders: true };
  pager.start({
    options,
    immediate: () => [childItem, unrelatedItem],
    local: async () => [childItem, unrelatedItem],
  });
  await advance(45);
  assert.deepEqual(snapshot(pager), ["desc-1"]);
  pager.reconcile(id => (id === "desc-1" ? childItem : undefined), options);
  assert.deepEqual(snapshot(pager), ["desc-1"]);
});
