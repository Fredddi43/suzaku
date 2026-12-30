// Behavioral tests for Stitch R2-E #14 (mobile hierarchical tags, subtree counts, exact_tag:,
// nested tag tree, mobile reparenting) and Mobile "Strip GPS on share" privacy toggle.

import { DatabaseSync } from "node:sqlite";
import assert from "node:assert/strict";
import test from "node:test";

import { PhoenixClient } from "../src/ui/api.ts";
import {
  assignedTagsSql,
  CATALOG_FORMAT,
  schema,
  selectCatalog,
  subtreeTagCountsSql,
  updateCatalog,
} from "../src/ui/catalog.ts";
import {
  mergeTagSummaries,
  sidebarCountsFromItems,
  tagSummariesFromItems,
} from "../src/ui/collections/aggregates.ts";
import {
  parseDesktopSmartFolder,
  queryFromSaved,
  serializeDesktopSmartFolder,
} from "../src/ui/collections/presets.ts";
import { compileCollectionQuery, createCollectionQuery } from "../src/ui/collections/query.ts";
import {
  browseItems,
  DEFAULT_STUDIO_PREFS,
  matchesTagFilter,
  parseStudioPrefs,
  serializeStudioPrefs,
  tagCounts,
} from "../src/ui/logic.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import {
  normalizeLibraryInfo,
  normalizeTagList,
  originalUrl,
} from "../src/ui/protocol.ts";
import { smartFolder } from "../src/ui/refine.ts";
import { compileSearch } from "../src/ui/search.ts";
import {
  resolveShareMediaSource,
  supportsRemoveLocationFormat,
} from "../src/ui/sharePrivacy.ts";
import {
  buildTagTreeRows,
  tagHierarchyIndex,
  tagParentsFromTagList,
  withUpdatedTagParent,
} from "../src/ui/tagHierarchy.ts";

function runSql(db, batch) {
  const result = [];
  db.exec("BEGIN");
  try {
    for (const [sql, rows = [[]]] of batch) {
      const stmt = db.prepare(sql);
      for (const values of rows) {
        for (const row of stmt.all(...values)) {
          result.push(String(Object.values(row)[0]));
        }
      }
    }
    db.exec("COMMIT");
    return result;
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }
}

function makeItem(id, tags, extra = {}) {
  return {
    id,
    name: `Item ${id}`,
    ext: "jpg",
    kind: "image",
    size: 1000,
    width: 1200,
    height: 800,
    star: 3,
    tags,
    folders: [],
    url: "",
    annotation: "",
    palettes: [],
    favourite: false,
    seen: false,
    trashed: false,
    createdAt: 1_700_000_000_000 + Number(id.replace(/\D/g, "") || 0),
    modifiedAt: 1_700_000_000_000 + Number(id.replace(/\D/g, "") || 0),
    ...extra,
  };
}

const HIERARCHY = {
  Studio: "Lighting",
  Rim: "Studio",
  Natural: "Lighting",
  GoldenHour: "Natural",
};

test("tagHierarchyIndex resolves descendants, ancestors, cycle safety, and reparent updates", () => {
  const idx = tagHierarchyIndex(HIERARCHY);
  assert.deepEqual(
    [...idx.descendants("lighting")].sort(),
    ["goldenhour", "lighting", "natural", "rim", "studio"],
  );
  assert.deepEqual([...idx.descendants("Studio")].sort(), ["rim", "studio"]);
  assert.deepEqual(idx.ancestors("Rim"), ["studio", "lighting"]);
  assert.equal(idx.parentOf("Rim"), "Studio");
  assert.equal(idx.parentOf("Lighting"), null);
  assert.equal(idx.hasChildren("Lighting"), true);
  assert.equal(idx.hasChildren("Rim"), false);
  assert.equal(idx.isDescendantOrSelf("Rim", "Lighting"), true);
  assert.equal(idx.isDescendantOrSelf("Lighting", "Rim"), false);

  // Cycle safety: A -> B -> A must terminate cleanly.
  const cyclic = tagHierarchyIndex({ Alpha: "Beta", Beta: "Alpha", Leaf: "Alpha" });
  assert.deepEqual([...cyclic.descendants("Alpha")].sort(), ["alpha", "beta", "leaf"]);
  assert.deepEqual(cyclic.ancestors("Leaf"), ["alpha", "beta"]);

  // withUpdatedTagParent moves and promotes cleanly.
  const moved = withUpdatedTagParent(HIERARCHY, "Rim", "Natural");
  assert.equal(moved.Rim, "Natural");
  const promoted = withUpdatedTagParent(moved, "Rim", null);
  assert.equal("Rim" in promoted, false);
});

test("protocol parses tagParents from /api/library/info and falls back to /api/tag/list", async () => {
  const info = normalizeLibraryInfo({
    name: "Studio",
    totalItems: 10,
    folders: [],
    tagGroups: [{ name: "Photo", color: "#336699", tags: ["Lighting"] }],
    tagParents: { Studio: "Lighting", Rim: "Studio", Self: "Self" },
    removeLocation: true,
  });
  assert.deepEqual(info.tagParents, { Studio: "Lighting", Rim: "Studio" });
  assert.equal(info.removeLocation, true);

  const list = normalizeTagList({
    tags: [
      { id: 1, name: "Lighting", group: "Photo", groupId: 10, parentId: null },
      { id: 2, name: "Studio", group: null, groupId: null, parentId: 1 },
      { id: 3, name: "Rim", group: null, groupId: null, parentId: 2 },
    ],
  });
  assert.deepEqual(tagParentsFromTagList(list), { Studio: "Lighting", Rim: "Studio" });

  // Client fetchDirectory falls back to /api/tag/list when tagParents is omitted.
  const originalFetch = globalThis.fetch;
  const requested = [];
  globalThis.fetch = async (url) => {
    requested.push(String(url));
    if (String(url).includes("/api/library/info")) {
      return new Response(
        JSON.stringify({
          status: "success",
          data: { name: "Legacy", totalItems: 2, folders: [], mobileDirectory: true, tagGroups: [] },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    if (String(url).includes("/api/tag/list")) {
      return new Response(
        JSON.stringify({
          status: "success",
          data: {
            tags: [
              { id: 1, name: "Lighting", group: null, groupId: null, parentId: null },
              { id: 2, name: "Studio", group: null, groupId: null, parentId: 1 },
            ],
          },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    throw new Error(`unexpected URL ${url}`);
  };
  try {
    const client = new PhoenixClient("http://127.0.0.1:47120", "tok");
    const dir = await client.fetchDirectory();
    assert.deepEqual(dir.stats.tagParents, { Studio: "Lighting" });
    assert.ok(requested.some((u) => u.includes("/api/tag/list")));
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("recursive inclusion/exclusion and exact_tag:/-exact_tag: match across JS, SQLite, Search, and Smart Folders", (t) => {
  const items = [
    makeItem("1", ["Lighting"]),
    makeItem("2", ["Studio"]),
    makeItem("3", ["Rim"]),
    makeItem("4", ["Lighting", "Rim"]),
    makeItem("5", ["Other"]),
  ];

  // 1. In-memory matchesTagFilter & browseItems
  assert.deepEqual(
    items.filter((i) => matchesTagFilter(i, { include: ["Lighting"], exclude: [], rule: "and" }, HIERARCHY)).map((i) => i.id),
    ["1", "2", "3", "4"],
  );
  assert.deepEqual(
    items.filter((i) => matchesTagFilter(i, { include: [], exclude: ["Studio"], rule: "and" }, HIERARCHY)).map((i) => i.id),
    ["1", "5"],
  );
  assert.deepEqual(
    items.filter((i) => matchesTagFilter(i, { include: [], exclude: [], rule: "and", exactInclude: ["Lighting"] }, HIERARCHY)).map((i) => i.id),
    ["1", "4"],
  );
  assert.deepEqual(
    items.filter((i) => matchesTagFilter(i, { include: ["Lighting"], exclude: [], rule: "and", exactExclude: ["Lighting"] }, HIERARCHY)).map((i) => i.id),
    ["2", "3"],
  );
  assert.deepEqual(
    browseItems(items, { tags: ["Studio"], tagParents: HIERARCHY }).map((i) => i.id).sort(),
    ["2", "3", "4"],
  );

  // 2. Search DSL: `exact_tag:` and `-exact_tag:` evaluate locally (serverOnly === false!)
  const exactCompiled = compileSearch("exact_tag:Lighting", [], Date.now(), {}, HIERARCHY);
  assert.equal(exactCompiled.serverOnly, false);
  assert.deepEqual(items.filter(exactCompiled.options.matches).map((i) => i.id), ["1", "4"]);

  const recAndExactExcl = compileSearch("tag:Lighting -exact_tag:Lighting", [], Date.now(), {}, HIERARCHY);
  assert.equal(recAndExactExcl.serverOnly, false);
  assert.deepEqual(items.filter(recAndExactExcl.options.matches).map((i) => i.id), ["2", "3"]);

  // 3. SQLite catalog parity without bumping CATALOG_FORMAT
  assert.equal(CATALOG_FORMAT, 4);
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  runSql(db, schema);
  runSql(db, updateCatalog(items.map((i) => [i.id, i]), 1));

  const sqlIds = (opts) => runSql(db, [selectCatalog(opts, 50)]).sort();
  assert.deepEqual(
    sqlIds({ tagFilter: { include: ["Lighting"], exclude: [], rule: "and" }, tagParents: HIERARCHY }),
    ["1", "2", "3", "4"],
  );
  assert.deepEqual(
    sqlIds({ tagFilter: { include: [], exclude: ["Studio"], rule: "and" }, tagParents: HIERARCHY }),
    ["1", "5"],
  );
  assert.deepEqual(
    sqlIds(exactCompiled.options),
    ["1", "4"],
  );
  assert.deepEqual(
    sqlIds(recAndExactExcl.options),
    ["2", "3"],
  );

  // 4. Desktop Smart Folder with `exact_tags`, `exact_excluded_tags`, and `exact_tag:` in search_query
  const rawPreset = {
    id: "sf-exact",
    name: "Direct Lighting Only",
    tags: ["Lighting"],
    excluded_tags: [],
    exact_tags: ["Lighting"],
    exact_excluded_tags: ["Rim"],
    search_query: "",
    kinds: [],
    extensions: [],
    oklab_bins: [],
    extra: {},
  };
  const saved = smartFolder(rawPreset);
  assert.ok(saved, "smartFolder must accept exact_tags / exact_excluded_tags");
  const parsedPreset = parseDesktopSmartFolder(rawPreset, []);
  assert.ok(parsedPreset?.supported, "desktop exact-tag preset must be supported offline");

  const compiledQuery = compileCollectionQuery(
    createCollectionQuery({ kind: "smart", presetId: parsedPreset.id }),
    [],
    [parsedPreset],
    Date.now(),
    HIERARCHY,
  );
  assert.equal(compiledQuery.supported, true);
  assert.deepEqual(items.filter(compiledQuery.matches).map((i) => i.id), ["1"]);
  assert.deepEqual(sqlIds(compiledQuery.toBrowseOptions()), ["1"]);

  // Round-trip serialization of exact_tags via serializeDesktopSmartFolder
  const serialized = serializeDesktopSmartFolder("Exact", queryFromSaved(saved), []);
  assert.equal(serialized.ok, true);
  assert.match(serialized.payload.search_query, /exact_tag:lighting/i);
  assert.match(serialized.payload.search_query, /-exact_tag:rim/i);
});

test("deduplicated subtree counts and ungrouped container parent tags work in memory and SQLite", async (t) => {
  const items = [
    // Item 1 carries BOTH Lighting and Rim -> must count once for Lighting, once for Studio, once for Rim!
    makeItem("1", ["Lighting", "Rim"]),
    // Item 2 carries only GoldenHour (grandchild of Lighting; Natural has 0 direct items!)
    makeItem("2", ["GoldenHour"]),
    // Item 3 carries Studio and Rim -> counts once for Studio and Lighting
    makeItem("3", ["Studio", "Rim"]),
    // Trashed item must never contribute to active counts
    makeItem("4", ["Rim"], { trashed: true }),
  ];

  // In-memory tagCounts (active items)
  const active = items.filter((i) => !i.trashed);
  const counts = Object.fromEntries(tagCounts(active, HIERARCHY).map((e) => [e.tag, e.count]));
  assert.equal(counts.Lighting, 3, "items 1, 2, 3 deduplicated");
  assert.equal(counts.Studio, 2, "items 1, 3 deduplicated");
  assert.equal(counts.Rim, 2, "items 1, 3");
  assert.equal(counts.Natural, 1, "container parent with 0 direct items rolls up GoldenHour");
  assert.equal(counts.GoldenHour, 1);

  // Also test an empty container parent with 0 items in its entire subtree
  const withEmptyContainer = { ...HIERARCHY, EmptyChild: "EmptyParent" };
  const summaries = tagSummariesFromItems(items, [], "", withEmptyContainer);
  const byName = new Map(summaries.map((e) => [e.name, e]));
  assert.equal(byName.get("Lighting")?.count, 3);
  assert.equal(byName.get("Natural")?.count, 1);
  assert.equal(byName.get("EmptyParent")?.count, 0, "ungrouped container parent with 0 items is surfaced");
  assert.equal(byName.get("EmptyParent")?.hasChildren, true);
  assert.equal(byName.get("EmptyChild")?.parent, "EmptyParent");

  const sidebar = sidebarCountsFromItems(active, [], [], withEmptyContainer);
  assert.equal(sidebar.tags, 7);

  // SQLite OfflineLibrary readTagPage & subtreeTagCountsSql parity
  const db = new DatabaseSync(":memory:");
  t.after(() => {
    setNativeModuleForTests(undefined);
    db.close();
  });
  setNativeModuleForTests({
    catalog: async (_server, request) => JSON.stringify(runSql(db, JSON.parse(request))),
  });

  const lib = new OfflineLibrary("https://hierarchy.test");
  lib.setTagParents(withEmptyContainer);
  lib.upsert(items);
  const page = await lib.readTagPage("", 0, 100);
  const sqlMap = new Map(page.entries.map((e) => [e.name, e.count]));
  assert.equal(sqlMap.get("Lighting"), 3);
  assert.equal(sqlMap.get("Studio"), 2);
  assert.equal(sqlMap.get("Rim"), 2);
  assert.equal(sqlMap.get("Natural"), 1);
  assert.equal(sqlMap.get("GoldenHour"), 1);
  assert.equal(sqlMap.get("EmptyParent"), 0);
  assert.equal(sqlMap.get("EmptyChild"), 0);

  // Direct SQL check for subtreeTagCountsSql cycle safety
  const cyclicStmt = subtreeTagCountsSql({ Alpha: "Beta", Beta: "Alpha" });
  assert.ok(cyclicStmt);
  runSql(db, [cyclicStmt]);

  // Verify OfflineLibrary.readCollectionPage expands parent tags against SQLite
  const collectionPage = await lib.readCollectionPage(
    createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["Natural"], exclude: [], rule: "and" } }),
    0,
    50,
    () => true,
  );
  assert.deepEqual(collectionPage.items.map((i) => i.id), ["2"]);
  assert.equal(collectionPage.total, 1);

  // Verify nested tree rows indentation, collapse, and filtering auto-expand
  const treeExpanded = buildTagTreeRows(page.entries, withEmptyContainer, new Set(), false);
  const depthOf = (name) => treeExpanded.find((r) => r.entry.name === name)?.depth;
  assert.equal(depthOf("Lighting"), 0);
  assert.equal(depthOf("Studio"), 1);
  assert.equal(depthOf("Rim"), 2);
  assert.equal(depthOf("Natural"), 1);
  assert.equal(depthOf("GoldenHour"), 2);

  const treeCollapsed = buildTagTreeRows(page.entries, withEmptyContainer, new Set(["lighting"]), false);
  assert.equal(treeCollapsed.some((r) => r.entry.name === "Studio"), false);
  assert.equal(treeCollapsed.some((r) => r.entry.name === "Rim"), false);
  assert.equal(treeCollapsed.find((r) => r.entry.name === "Lighting")?.collapsed, true);

  // Filtering ignores collapsed state so matching descendants remain visible
  const treeFiltering = buildTagTreeRows(page.entries, withEmptyContainer, new Set(["lighting"]), true);
  assert.equal(treeFiltering.some((r) => r.entry.name === "Rim"), true);
});

test("PhoenixClient.setTagParent sends POST /api/tag/parent with name and parentId", async () => {
  const originalFetch = globalThis.fetch;
  const calls = [];
  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), method: init?.method, body: JSON.parse(String(init?.body ?? "{}")) });
    return new Response(
      JSON.stringify({ status: "success", data: { tags: [{ id: 2, name: "Studio", parentId: 1 }] } }),
      { status: 200, headers: { "Content-Type": "application/json" } },
    );
  };
  try {
    const client = new PhoenixClient("http://127.0.0.1:47120", "tok");
    await client.setTagParent("Studio", "Lighting");
    await client.setTagParent("Studio", null);
    assert.equal(calls.length, 2);
    assert.match(calls[0].url, /\/api\/tag\/parent$/);
    assert.deepEqual(calls[0].body, { name: "Studio", parentId: "Lighting" });
    assert.deepEqual(calls[1].body, { name: "Studio", parentId: null });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("Strip GPS on share: URL builder, preference persistence, format checks, and error handling", async () => {
  // 1. originalUrl emits removeLocation=1 only when requested
  assert.equal(
    originalUrl("http://127.0.0.1:47120", "ITEM1"),
    "http://127.0.0.1:47120/api/item/original?id=ITEM1",
  );
  assert.equal(
    originalUrl("http://127.0.0.1:47120", "ITEM1", true),
    "http://127.0.0.1:47120/api/item/original?id=ITEM1&removeLocation=1",
  );

  // 2. StudioPreferences persists stripLocationOnShare cleanly
  assert.equal(DEFAULT_STUDIO_PREFS.stripLocationOnShare, false);
  const serialized = serializeStudioPrefs({ ...DEFAULT_STUDIO_PREFS, stripLocationOnShare: true });
  const parsed = parseStudioPrefs(() => serialized);
  assert.equal(parsed.stripLocationOnShare, true);

  // 3. Supported formats check
  assert.equal(supportsRemoveLocationFormat({ kind: "image", ext: "jpg" }), true);
  assert.equal(supportsRemoveLocationFormat({ kind: "image", ext: "HEIC" }), true);
  assert.equal(supportsRemoveLocationFormat({ kind: "image", ext: "dng" }), true);
  assert.equal(supportsRemoveLocationFormat({ kind: "animated_image", ext: "gif" }), false);
  assert.equal(supportsRemoveLocationFormat({ kind: "image", ext: "svg" }), false);
  assert.equal(supportsRemoveLocationFormat({ kind: "video", ext: "mp4" }), false);

  const baseArgs = {
    demoMode: false,
    online: true,
    serverSupportsRemoveLocation: true,
    baseUrl: "http://127.0.0.1:47120",
    bearerToken: "tok",
    readDefaultSource: async () => ({ url: "file:///cached/original.jpg", bearerToken: "" }),
    probeRemoveLocation: async () => ({ ok: true }),
  };

  // Toggle OFF: uses normal default source (may be local cache)
  const unstripped = await resolveShareMediaSource({
    ...baseArgs,
    item: { id: "IMG1", kind: "image", ext: "jpg" },
    stripLocation: false,
  });
  assert.equal(unstripped.ok, true);
  assert.equal(unstripped.stripped, false);
  assert.equal(unstripped.source.url, "file:///cached/original.jpg");

  // Toggle ON for still JPEG: bypasses local cache and uses removeLocation=1 URL
  const stripped = await resolveShareMediaSource({
    ...baseArgs,
    item: { id: "IMG1", kind: "image", ext: "jpg" },
    stripLocation: true,
  });
  assert.equal(stripped.ok, true);
  assert.equal(stripped.stripped, true);
  assert.equal(stripped.source.url, "http://127.0.0.1:47120/api/item/original?id=IMG1&removeLocation=1");
  assert.equal(stripped.source.bearerToken, "tok");

  // Toggle ON for video: shares normal original without error
  const videoShare = await resolveShareMediaSource({
    ...baseArgs,
    item: { id: "VID1", kind: "video", ext: "mp4" },
    stripLocation: true,
  });
  assert.equal(videoShare.ok, true);
  assert.equal(videoShare.stripped, false);

  // Toggle ON for animated GIF: fails closed with unsupported_format (never silently leaks)
  const gifShare = await resolveShareMediaSource({
    ...baseArgs,
    item: { id: "GIF1", kind: "animated_image", ext: "gif" },
    stripLocation: true,
  });
  assert.equal(gifShare.ok, false);
  assert.equal(gifShare.reason, "unsupported_format");
  assert.equal(gifShare.errorKey, "viewerui.strip_location_unsupported");

  // Toggle ON when server rejects APNG with 400: fails closed with server error message
  const apngShare = await resolveShareMediaSource({
    ...baseArgs,
    item: { id: "APNG1", kind: "image", ext: "png" },
    stripLocation: true,
    probeRemoveLocation: async () => ({
      ok: false,
      status: 400,
      message: "removeLocation is not supported for animated PNG images",
    }),
  });
  assert.equal(apngShare.ok, false);
  assert.equal(apngShare.reason, "unsupported_format");
  assert.match(apngShare.detail, /animated PNG/);

  // Toggle ON while offline: fails closed with offline error instead of leaking cached unstripped file
  const offlineShare = await resolveShareMediaSource({
    ...baseArgs,
    online: false,
    item: { id: "IMG1", kind: "image", ext: "jpg" },
    stripLocation: true,
  });
  assert.equal(offlineShare.ok, false);
  assert.equal(offlineShare.reason, "offline");
  assert.equal(offlineShare.errorKey, "viewerui.strip_location_offline");

  // Toggle ON with older desktop that does not advertise removeLocation
  const oldDesktop = await resolveShareMediaSource({
    ...baseArgs,
    serverSupportsRemoveLocation: false,
    item: { id: "IMG1", kind: "image", ext: "jpg" },
    stripLocation: true,
  });
  assert.equal(oldDesktop.ok, false);
  assert.equal(oldDesktop.reason, "server_unsupported");
  assert.equal(oldDesktop.errorKey, "viewerui.strip_location_update_desktop");
});
