import { DatabaseSync } from "node:sqlite";
import assert from "node:assert/strict";
import test from "node:test";
import {
  countCatalog,
  duplicateClustersSql,
  duplicateMembersSql,
  randomImageIdSql,
  schema,
  selectCatalog,
  sidebarCountsSql,
  assignedTagsSql,
  updateCatalog,
} from "../src/ui/catalog.ts";
import {
  allSmartFolderPresets,
  BUILTIN_SMART_FOLDERS,
  clearTransientQueryFilters,
  collectionQueryKey,
  compileCollectionQuery,
  countActiveQueryFilters,
  createCollectionQuery,
  deleteLocalPreset,
  duplicateClustersFromItems,
  loadLocalPresets,
  mergeCollectionQueries,
  parseDesktopSmartFolder,
  pickRandomFolder,
  pickRandomImage,
  saveLocalPreset,
  SIDEBAR_RECENT_CAP,
  sidebarCountsFromItems,
  tagSummariesFromItems,
} from "../src/ui/collections/index.ts";
import {
  DEFAULT_STUDIO_PREFS,
  legacySortFrom,
  matchesRating,
  matchesShape,
  parseStudioPrefs,
  serializeStudioPrefs,
  sortFromLegacy,
} from "../src/ui/logic.ts";
import {
  computeLibraryFingerprint,
  itemListUrl,
  normalizeItem,
  normalizeLibraryInfo,
} from "../src/ui/protocol.ts";
import {
  checkLibraryFingerprint,
  loadProfiles,
  loadProfileToken,
  removeProfile,
  saveProfile,
} from "../src/ui/storage.ts";
import { setNativeModuleForTests } from "../src/ui/nativeBridge.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";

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
  } catch (err) {
    db.exec("ROLLBACK");
    throw err;
  }
}

function makeMemoryKv(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getString: (k) => map.get(k),
    set: (k, v) => { map.set(k, v); },
    remove: (k) => { map.delete(k); },
    entries: () => [...map.entries()],
  };
}

function makeMemorySecrets() {
  const map = new Map();
  return {
    getSecret: async (k) => map.get(k) ?? "",
    setSecret: async (k, v) => { map.set(k, v); return true; },
    deleteSecret: async (k) => { map.delete(k); return true; },
    has: (k) => map.has(k),
  };
}

const HASH_A = "a".repeat(64);
const HASH_B = "b".repeat(64);
const HASH_C = "c".repeat(64);

const FOLDERS = [
  { id: "f-root", name: "Trips", parentId: null, parent: null, itemCount: 2, recursiveItemCount: 4, childCount: 1, modifiedAt: 1000, description: "Outdoor travel shoots" },
  { id: "f-child", name: "Kyoto", parentId: "f-root", parent: "f-root", itemCount: 2, recursiveItemCount: 2, childCount: 0, modifiedAt: 2000, description: "Autumn shrines" },
  { id: "f-empty", name: "Empty", parentId: null, parent: null, itemCount: 0, recursiveItemCount: 0, childCount: 0, modifiedAt: 500 },
];

const ITEMS = [
  {
    id: "i1", name: "Kyoto Temple 2", ext: "jpg", kind: "image", size: 5_000_000, width: 4000, height: 2000, // panoramic (2.0)
    star: 5, tags: ["Travel", "Autumn"], folders: ["f-child"], url: "https://example.com/kyoto", annotation: "Golden hour panorama",
    palettes: [{ color: [220, 60, 40], ratio: 0.7 }], favourite: true, seen: true, createdAt: 10_000, modifiedAt: 50_000, blake3: HASH_A,
  },
  {
    id: "i2", name: "Kyoto Temple 10", ext: "png", kind: "image", size: 2_000_000, width: 1200, height: 1800, // portrait
    star: 4, tags: ["Travel", "Draft"], folders: ["f-child"], url: "", annotation: "Vertical portrait",
    palettes: [{ color: [40, 120, 230], ratio: 0.8 }], favourite: false, seen: false, createdAt: 20_000, modifiedAt: 40_000, blake3: HASH_A,
  },
  {
    id: "i3", name: "Street Clip", ext: "mp4", kind: "video", size: 15_000_000, width: 1920, height: 1080, // landscape (1.77 < 2.0)
    star: 3, tags: ["Motion"], folders: ["f-root"], url: "", annotation: "B-roll clip",
    palettes: [{ color: [60, 180, 90], ratio: 0.6 }], favourite: false, seen: false, durationMs: 12_000, createdAt: 30_000, modifiedAt: 60_000, blake3: HASH_B,
  },
  {
    id: "i4", name: "Square Loop", ext: "gif", kind: "animated_image", size: 800_000, width: 800, height: 800, // square
    star: 0, tags: [], folders: ["f-root"], url: "https://example.com/loop", annotation: "",
    palettes: [{ color: [120, 120, 120], ratio: 1 }], favourite: false, seen: true, createdAt: 40_000, modifiedAt: 35_000, blake3: HASH_B,
  },
  {
    id: "i5", name: "Unfiled Raw", ext: "dng", kind: "image", size: 30_000_000, width: 3000, height: 1000, // panoramic (3.0)
    star: 2, tags: ["Autumn"], folders: [], url: "", annotation: "Unfiled raw",
    palettes: [{ color: [230, 190, 40], ratio: 0.9 }], favourite: true, seen: false, createdAt: 50_000, modifiedAt: 25_000, blake3: HASH_C,
  },
  {
    id: "i6", name: "Trashed Photo", ext: "jpg", kind: "image", size: 1_000_000, width: 1000, height: 1000,
    star: 5, tags: ["Travel"], folders: ["f-root"], url: "", annotation: "In trash",
    palettes: [{ color: [220, 60, 40], ratio: 0.8 }], favourite: true, seen: true, createdAt: 60_000, modifiedAt: 70_000, trashed: true, blake3: HASH_A,
  },
];

const TAG_GROUPS = [
  { name: "Places", color: "#339079", tags: ["Travel", "UnusedPlace"] },
  { name: "Season", color: "#c08c32", tags: ["Autumn"] },
];

test("schema defines the (trash, modified DESC, id) index and shape/rating helpers follow spec", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  runSql(db, schema);
  const indexes = db.prepare("SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='media'").all().map((r) => r.sql ?? "");
  assert.ok(indexes.some((sql) => /trash,\s*modified DESC,\s*id/i.test(sql)), "missing (trash, modified DESC, id) index");

  assert.equal(matchesShape(ITEMS[0], "panoramic"), true);
  assert.equal(matchesShape(ITEMS[0], "landscape"), true);
  assert.equal(matchesShape(ITEMS[2], "panoramic"), false);
  assert.equal(matchesShape(ITEMS[2], "landscape"), true);

  assert.equal(matchesRating(ITEMS[0], { mode: "min", stars: 4 }), true);
  assert.equal(matchesRating(ITEMS[1], { mode: "exact", stars: 4 }), true);
  assert.equal(matchesRating(ITEMS[0], { mode: "exact", stars: 4 }), false);
  assert.equal(matchesRating(ITEMS[3], { mode: "exact", stars: 0 }), true);
});

test("CollectionQuery JS and SQLite parity across ALL bases, ALL facets, and ALL sort keys/directions + seeded random", (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => db.close());
  runSql(db, schema);
  runSql(db, updateCatalog(ITEMS.map((i) => [i.id, i]), 1));

  const queries = [
    createCollectionQuery({ kind: "all" }),
    createCollectionQuery({ kind: "recent" }),
    createCollectionQuery({ kind: "unsorted" }),
    createCollectionQuery({ kind: "favorites" }),
    createCollectionQuery({ kind: "untagged" }),
    createCollectionQuery({ kind: "trash" }),
    createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: false }),
    createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: true }),
    createCollectionQuery({ kind: "smart", presetId: "builtin:top-rated" }),
    createCollectionQuery({ kind: "smart", presetId: "builtin:unseen-videos" }),
    createCollectionQuery({ kind: "search", query: "Temple" }),
    createCollectionQuery({ kind: "search", query: "shrines", folderId: "f-root", recursive: true }, { searchFields: ["folderDescription"] }),
    createCollectionQuery({ kind: "all" }, { colorFamily: "red" }),
    createCollectionQuery({ kind: "all" }, { shape: "panoramic" }),
    createCollectionQuery({ kind: "all" }, { shape: "portrait" }),
    createCollectionQuery({ kind: "all" }, { shape: "square" }),
    createCollectionQuery({ kind: "all" }, { rating: { mode: "min", stars: 4 } }),
    createCollectionQuery({ kind: "all" }, { rating: { mode: "exact", stars: 3 } }),
    createCollectionQuery({ kind: "all" }, { rating: { mode: "exact", stars: 0 } }),
    createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["Travel", "Autumn"], exclude: [], rule: "and" } }),
    createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["Motion", "Autumn"], exclude: ["Draft"], rule: "or" } }),
    createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["Travel"], exclude: ["Travel"], rule: "and" } }),
    createCollectionQuery({ kind: "all" }, { kinds: ["video", "animated_image"] }),
    createCollectionQuery({ kind: "all" }, { extensions: ["jpg", "dng"] }),
    createCollectionQuery({ kind: "all" }, { unseenOnly: true }),
    createCollectionQuery({ kind: "all" }, { favoritesOnly: true }),
    createCollectionQuery({ kind: "all" }, { dateFromMs: 20_000, dateToMs: 40_000 }),
    createCollectionQuery({ kind: "all" }, { searchText: "kyoto", searchFields: ["url"] }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "created", direction: "asc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "modified", direction: "desc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "modified", direction: "asc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "name", direction: "asc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "name", direction: "desc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "size", direction: "desc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "size", direction: "asc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "rating", direction: "desc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "rating", direction: "asc" } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "random", direction: "asc", seed: 42 } }),
    createCollectionQuery({ kind: "all" }, { sort: { key: "random", direction: "asc", seed: 1337 } }),
  ];

  for (const query of queries) {
    const compiled = compileCollectionQuery(query, FOLDERS, BUILTIN_SMART_FOLDERS);
    const jsIds = ITEMS.filter(compiled.matches).sort(compiled.compare).map((i) => i.id);
    const sqlIds = runSql(db, [selectCatalog(compiled.toBrowseOptions(), 100, 0, compiled.trash, compiled.folderScope)]);
    const sqlCount = Number(runSql(db, [countCatalog(compiled.toBrowseOptions(), compiled.trash, compiled.folderScope)])[0]);
    assert.deepEqual(sqlIds, jsIds, `SQLite mismatch for ${JSON.stringify(query)}`);
    assert.equal(sqlCount, jsIds.length, `SQLite count mismatch for ${JSON.stringify(query)}`);
  }

  // Verify two different random seeds produce distinct orderings and wire URL carries seed.
  const q42 = createCollectionQuery({ kind: "all" }, { sort: { key: "random", direction: "asc", seed: 42 } });
  const q1337 = createCollectionQuery({ kind: "all" }, { sort: { key: "random", direction: "asc", seed: 1337 } });
  const c42 = compileCollectionQuery(q42, FOLDERS);
  const c1337 = compileCollectionQuery(q1337, FOLDERS);
  const order42 = runSql(db, [selectCatalog(c42.toBrowseOptions(), 100)]);
  const order1337 = runSql(db, [selectCatalog(c1337.toBrowseOptions(), 100)]);
  assert.notDeepEqual(order42, order1337);
  const wire = c42.toItemListQuery(0, 60, 2);
  assert.equal(wire?.orderBy, "RANDOM");
  assert.equal(wire?.seed, 42);
  assert.match(itemListUrl("http://localhost:41595", wire), /seed=42/);

  // Verify key normalization & transient clear preserves base & sort.
  const k1 = collectionQueryKey("s1", createCollectionQuery({ kind: "all" }, { extensions: ["PNG", ".jpg"], kinds: ["video", "image"] }));
  const k2 = collectionQueryKey("s1", createCollectionQuery({ kind: "all" }, { extensions: ["jpg", "png"], kinds: ["image", "video"] }));
  assert.equal(k1, k2);
  const dirty = createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: true }, { colorFamily: "red", unseenOnly: true, sort: { key: "size", direction: "desc" } });
  assert.equal(countActiveQueryFilters(dirty), 2);
  const cleared = clearTransientQueryFilters(dirty);
  assert.deepEqual(cleared.base, dirty.base);
  assert.deepEqual(cleared.sort, dirty.sort);
  assert.equal(countActiveQueryFilters(cleared), 0);
});

test("legacy 6 SortId values migrate cleanly to and from CollectionSort", () => {
  assert.deepEqual(sortFromLegacy("manual"), { key: "manual", direction: "asc" });
  assert.deepEqual(sortFromLegacy("newest"), { key: "created", direction: "desc" });
  assert.deepEqual(sortFromLegacy("oldest"), { key: "created", direction: "asc" });
  assert.deepEqual(sortFromLegacy("name"), { key: "name", direction: "asc" });
  assert.deepEqual(sortFromLegacy("size"), { key: "size", direction: "desc" });
  assert.deepEqual(sortFromLegacy("rating"), { key: "rating", direction: "desc" });
  assert.deepEqual(sortFromLegacy("random", 99), { key: "random", direction: "asc", seed: 99 });
  assert.equal(legacySortFrom({ key: "manual", direction: "asc" }), "manual");
  assert.equal(legacySortFrom({ key: "created", direction: "desc" }), "newest");
  assert.equal(legacySortFrom({ key: "created", direction: "asc" }), "oldest");
  assert.equal(legacySortFrom({ key: "modified", direction: "desc" }), "newest");
  assert.equal(legacySortFrom({ key: "rating", direction: "asc" }), "rating");
});

test("manual folder item order aligns wire orderBy, SQLite paths.pos, and JS comparators", () => {
  const db = new DatabaseSync(":memory:");
  runSql(db, schema);
  const items = [
    normalizeItem({ id: "A", name: "Alpha", ext: "jpg", folders: ["f-root"], folderPositions: { "f-root": 30 }, btime: 1000 }),
    normalizeItem({ id: "B", name: "Beta", ext: "jpg", folders: ["f-root"], folderPositions: { "f-root": 10 }, btime: 3000 }),
    normalizeItem({ id: "C", name: "Gamma", ext: "jpg", folders: ["f-root"], folderPositions: { "f-root": -5 }, btime: 2000 }),
  ];
  runSql(db, updateCatalog(items.map((item) => [item.id, item]), 1));

  const ascQuery = createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: false }, { sort: { key: "manual", direction: "asc" } });
  const ascCompiled = compileCollectionQuery(ascQuery, FOLDERS);
  assert.equal(ascCompiled.toItemListQuery(0, 50, 2)?.orderBy, "MANUAL");
  const ascSql = runSql(db, [selectCatalog(ascCompiled.toBrowseOptions(), 50)]);
  assert.deepEqual(ascSql, ["C", "B", "A"]);
  assert.deepEqual([...items].sort(ascCompiled.compare).map((i) => i.id), ["C", "B", "A"]);

  const descQuery = createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: false }, { sort: { key: "manual", direction: "desc" } });
  const descCompiled = compileCollectionQuery(descQuery, FOLDERS);
  assert.equal(descCompiled.toItemListQuery(0, 50, 2)?.orderBy, "-MANUAL");
  const descSql = runSql(db, [selectCatalog(descCompiled.toBrowseOptions(), 50)]);
  assert.deepEqual(descSql, ["A", "B", "C"]);
  assert.deepEqual([...items].sort(descCompiled.compare).map((i) => i.id), ["A", "B", "C"]);

  // Recursive folder queries fall back to creation timestamp order (matching desktop & phoenixd).
  const recCompiled = compileCollectionQuery(
    createCollectionQuery({ kind: "folder", folderId: "f-root", recursive: true }, { sort: { key: "manual", direction: "desc" } }),
    FOLDERS,
  );
  assert.deepEqual(runSql(db, [selectCatalog(recCompiled.toBrowseOptions(), 50)]), ["B", "C", "A"]);
  assert.deepEqual([...items].sort(recCompiled.compare).map((i) => i.id), ["B", "C", "A"]);
  db.close();
});

test("SQLite aggregate JSON queries: readCounts (5,000 recent cap), readTagPage, readDuplicatePage, randomFolder, randomImage", async (t) => {
  const db = new DatabaseSync(":memory:");
  t.after(() => { setNativeModuleForTests(undefined); db.close(); });
  setNativeModuleForTests({
    catalog: async (_, request) => JSON.stringify(runSql(db, JSON.parse(request))),
  });

  const lib = new OfflineLibrary("https://agg.test");
  lib.setFolders(FOLDERS);
  lib.setTagGroups(TAG_GROUPS);
  lib.upsert(ITEMS);

  const counts = await lib.readCounts(TAG_GROUPS);
  assert.equal(counts.all, 5);
  assert.equal(counts.recent, 5);
  assert.equal(counts.unsorted, 1);
  assert.equal(counts.favorites, 2);
  assert.equal(counts.untagged, 1);
  assert.equal(counts.duplicates, 2);
  assert.equal(counts.trash, 1);

  // Verify direct SQLite aggregate statements return column-0 JSON strings.
  const rawCounts = JSON.parse(runSql(db, [sidebarCountsSql])[0]);
  assert.equal(rawCounts.all, 5);
  assert.equal(rawCounts.unsorted, 1);
  assert.equal(rawCounts.favorites, 2);
  assert.equal(rawCounts.untagged, 1);
  assert.equal(rawCounts.trash, 1);
  assert.equal(rawCounts.duplicates, 2); // HASH_A (i1,i2) and HASH_B (i3,i4); trashed i6 excluded!

  // Verify 5,000 recent cap in sidebarCountsFromItems.
  const huge = Array.from({ length: 5_200 }, (_, i) => ({ ...ITEMS[0], id: `big-${i}`, trashed: false }));
  const hugeCounts = sidebarCountsFromItems(huge, [], []);
  assert.equal(hugeCounts.all, 5_200);
  assert.equal(hugeCounts.recent, SIDEBAR_RECENT_CAP);

  // readTagPage merges tagGroups (preserving 0-count group members) + ungrouped assigned tags.
  const rawTagRows = runSql(db, [assignedTagsSql]).map((s) => JSON.parse(s));
  assert.ok(rawTagRows.some(([tag, count]) => tag === "travel" && count === 2));

  const tagPage = await lib.readTagPage("", 0, 100, TAG_GROUPS);
  const byName = new Map(tagPage.entries.map((e) => [e.name, e]));
  assert.deepEqual(byName.get("Travel"), { name: "Travel", group: "Places", color: "#339079", count: 2 });
  assert.deepEqual(byName.get("UnusedPlace"), { name: "UnusedPlace", group: "Places", color: "#339079", count: 0 });
  assert.deepEqual(byName.get("Autumn"), { name: "Autumn", group: "Season", color: "#c08c32", count: 2 });
  assert.equal((byName.get("draft") ?? byName.get("Draft"))?.group, null);
  assert.deepEqual(
    tagSummariesFromItems(ITEMS, TAG_GROUPS, "places").map((e) => e.name),
    ["Travel", "UnusedPlace"],
  );

  // readDuplicatePage returns ONLY exact BLAKE3 clusters with count > 1 (trashed excluded).
  const rawDupes = runSql(db, [duplicateClustersSql(50, 0)]).map((s) => JSON.parse(s));
  assert.equal(rawDupes.length, 2);
  const memberIds = runSql(db, [duplicateMembersSql([HASH_A, HASH_B])]);
  assert.equal(memberIds.length, 4);

  const dupPage = await lib.readDuplicatePage(0, 50);
  assert.equal(dupPage.clusters.length, 2);
  assert.deepEqual(dupPage.clusters.map((c) => c.count), [2, 2]);
  assert.equal(dupPage.clusters.flatMap((c) => c.items).some((i) => i.id === "i6"), false);
  assert.equal(duplicateClustersFromItems(ITEMS).length, 2);

  // randomFolder excludes empty folders and current folder when possible.
  const rf = pickRandomFolder(FOLDERS, "f-root", () => 0);
  assert.equal(rf?.id, "f-child");
  // randomImage picks active image excluding current.
  const ri = await lib.randomImage("i1", () => 0.5);
  assert.ok(ri && (ri.kind === "image" || ri.kind === "animated_image") && ri.id !== "i1");
  const riSql = runSql(db, [randomImageIdSql(12345, "i1")]);
  assert.equal(riSql.length, 1);
  assert.notEqual(riSql[0], "i1");
  assert.equal(pickRandomImage(ITEMS, "i1", () => 0)?.id, "i2");
});

test("initialSyncComplete flag persists ONLY after terminal delta page and projection commit", async () => {
  const kv = makeMemoryKv();
  const lib = new OfflineLibrary("https://syncflag.test", kv);
  assert.equal(lib.initialSyncComplete, false);

  let pageNum = 0;
  const client = {
    syncDelta: async () => {
      pageNum += 1;
      if (pageNum === 1) {
        return {
          items: [ITEMS[0]],
          deletedIds: [],
          serverEpoch: 1,
          nextSince: 100,
          nextAfterId: 1,
          hasMore: true,
        };
      }
      return {
        items: [ITEMS[1]],
        deletedIds: [],
        serverEpoch: 1,
        nextSince: 200,
        nextAfterId: 2,
        hasMore: false,
      };
    },
  };

  // Stop after first page (hasMore=true): initialSyncComplete must stay false!
  await lib.sync(client, () => pageNum < 1);
  assert.equal(lib.initialSyncComplete, false);

  // Complete sync through terminal page: initialSyncComplete becomes true!
  pageNum = 0;
  await lib.sync(client, () => true);
  assert.equal(lib.initialSyncComplete, true);
});

test("StudioPreferences defaults to justified/3/5 on fresh install and migrates legacy uniform cleanly", () => {
  const fresh = parseStudioPrefs(() => undefined);
  assert.deepEqual(fresh, DEFAULT_STUDIO_PREFS);
  assert.equal(fresh.displayMode, "justified");
  assert.equal(fresh.compactColumns, 3);
  assert.equal(fresh.wideColumns, 5);
  assert.equal(fresh.aspect, "square");

  const legacyStore = new Map([
    ["displayMode", "uniform"],
    ["columns", "4"],
    ["thumbnailAspect", "tall"],
    ["showFilenames", "true"],
    ["showMetadata", "false"],
    ["showBadges", "false"],
  ]);
  const migrated = parseStudioPrefs((k) => legacyStore.get(k));
  assert.equal(migrated.displayMode, "uniform");
  assert.equal(migrated.compactColumns, 4);
  assert.equal(migrated.wideColumns, 5);
  assert.equal(migrated.aspect, "tall");
  assert.equal(migrated.showNames, true);
  assert.equal(migrated.showBadges, false);

  const custom = {
    ...DEFAULT_STUDIO_PREFS,
    scheme: "dark",
    displayMode: "masonry",
    compactColumns: 99,
    wideColumns: 1,
    showExtension: true,
    includeSubfolders: false,
    videoAutoplay: false,
    videoRate: 1.5,
    wideSidebarCollapsed: true,
  };
  const roundTripped = parseStudioPrefs((k) => (k === "studio/prefs/v1" ? serializeStudioPrefs(custom) : undefined));
  assert.equal(roundTripped.scheme, "dark");
  assert.equal(roundTripped.displayMode, "masonry");
  assert.equal(roundTripped.compactColumns, 5);
  assert.equal(roundTripped.wideColumns, 3);
  assert.equal(roundTripped.showExtension, true);
  assert.equal(roundTripped.includeSubfolders, false);
  assert.equal(roundTripped.videoAutoplay, false);
  assert.equal(roundTripped.videoRate, 1.5);
  assert.equal(roundTripped.wideSidebarCollapsed, true);
});

test("multi-desktop profile storage keeps tokens strictly in Keychain/Keystore and detects library fingerprint changes", async () => {
  const kv = makeMemoryKv();
  const secrets = makeMemorySecrets();

  const statsA = normalizeLibraryInfo({ name: "Studio A", path: "/Users/alex/Pictures/StudioA.library", totalItems: 100 });
  const statsB = normalizeLibraryInfo({ name: "Studio B", path: "/Users/alex/Pictures/StudioB.library", totalItems: 200 });
  assert.ok(statsA.libraryFingerprint);
  assert.ok(statsB.libraryFingerprint);
  assert.notEqual(statsA.libraryFingerprint, statsB.libraryFingerprint);
  assert.equal(computeLibraryFingerprint("/Users/alex/Pictures/StudioA.library", "Studio A"), statsA.libraryFingerprint);

  const p1 = await saveProfile({
    serverUrl: "http://192.168.1.10:41595",
    label: "Mac Studio",
    libraryName: "Studio A",
    libraryFingerprint: statsA.libraryFingerprint ?? null,
    bearerToken: "super-secret-token-1",
  }, kv, secrets);
  const p2 = await saveProfile({
    serverUrl: "http://192.168.1.20:41595",
    label: "Linux Box",
    libraryName: "Studio B",
    libraryFingerprint: statsB.libraryFingerprint ?? null,
    bearerToken: "super-secret-token-2",
  }, kv, secrets);

  // Tokens MUST NOT appear anywhere in MMKV!
  const allKvText = kv.entries().map(([k, v]) => `${k}=${v}`).join("\n");
  assert.doesNotMatch(allKvText, /super-secret-token-1/);
  assert.doesNotMatch(allKvText, /super-secret-token-2/);

  assert.equal(await loadProfileToken(p1.id, kv, secrets), "super-secret-token-1");
  assert.equal(await loadProfileToken(p2.id, kv, secrets), "super-secret-token-2");

  const list = loadProfiles(kv);
  assert.equal(list.length, 2);
  assert.equal(list.find((p) => p.id === p2.id)?.active, true);

  // Fingerprint check detects same-origin library swap!
  assert.equal(checkLibraryFingerprint("http://192.168.1.10:41595", statsA.libraryFingerprint, kv).changed, false);
  assert.equal(checkLibraryFingerprint("http://192.168.1.10:41595", statsB.libraryFingerprint, kv).changed, true);

  const afterRemove = await removeProfile(p1.id, kv, secrets);
  assert.equal(afterRemove.length, 1);
  assert.equal(await loadProfileToken(p1.id, kv, secrets), "");
});

test("SmartFolderPreset built-ins, desktop supported/unsupported parsing, local CRUD and legacy saved-search migration", () => {
  const kv = makeMemoryKv({
    "search/saved/v1/lib1": JSON.stringify([
      { name: "Legacy 4+ Photos", query: "kind:image rating:4 #travel", color: "blue", any: false },
    ]),
  });

  // Non-destructive migration from legacy saved searches.
  const migrated = loadLocalPresets("lib1", kv);
  assert.equal(migrated.length, 1);
  assert.equal(migrated[0].name, "Legacy 4+ Photos");
  assert.equal(migrated[0].origin, "local");
  assert.equal(migrated[0].query.colorFamily, "blue");
  assert.ok(kv.getString("search/saved/v1/lib1"), "legacy saved searches key must remain intact");

  // Desktop presets: supported vs unsupported ("Open on desktop").
  const supportedDesktop = parseDesktopSmartFolder({
    id: "sf-1",
    name: "Desktop Videos",
    kinds: ["video"],
    min_rating: 4,
  });
  assert.equal(supportedDesktop?.origin, "desktop");
  assert.equal(supportedDesktop?.id, "desktop:sf-1");
  assert.equal(supportedDesktop?.supported, true);

  const unsupportedDesktop = parseDesktopSmartFolder({
    id: "sf-2",
    name: "Custom OKLab",
    oklab_bins: [1, 2, 3],
  });
  assert.equal(unsupportedDesktop?.origin, "desktop");
  assert.equal(unsupportedDesktop?.id, "desktop:sf-2");
  assert.equal(unsupportedDesktop?.supported, false);
  assert.equal(unsupportedDesktop?.unsupportedReason, "Open on desktop");

  // Local CRUD.
  const created = {
    id: "local:my-panos",
    name: "Panoramas",
    origin: "local",
    supported: true,
    query: createCollectionQuery({ kind: "all" }, { shape: "panoramic" }),
  };
  saveLocalPreset("lib1", created, kv);
  const all = allSmartFolderPresets("lib1", [{ id: "sf-1", name: "Desktop Videos", kinds: ["video"] }], kv);
  assert.ok(all.some((p) => p.id === "builtin:top-rated"));
  assert.ok(all.some((p) => p.id === "desktop:sf-1"));
  assert.ok(all.some((p) => p.id === "local:my-panos"));

  deleteLocalPreset("lib1", "local:my-panos", kv);
  assert.equal(loadLocalPresets("lib1", kv).some((p) => p.id === "local:my-panos"), false);
});

test("empty predicate intersections across smart folders and filter overlays produce zero matches", () => {
  const unseenVideos = BUILTIN_SMART_FOLDERS.find((p) => p.id === "builtin:unseen-videos");
  assert.ok(unseenVideos);

  // Direct mergeCollectionQueries (e.g. Photos filter applied on Unseen Videos collection).
  const merged = mergeCollectionQueries(unseenVideos.query, { kinds: ["image"] });
  const compiledMerged = compileCollectionQuery(merged, FOLDERS, BUILTIN_SMART_FOLDERS);
  assert.equal(compiledMerged.empty, true);
  assert.equal(ITEMS.filter(compiledMerged.matches).length, 0);
  assert.equal(compiledMerged.toItemListQuery(0, 100, 1), null);
  assert.equal(compiledMerged.toBatchScope(), undefined);

  // Smart preset base with disjoint kinds overlay.
  const compiledSmart = compileCollectionQuery(
    createCollectionQuery({ kind: "smart", presetId: "builtin:unseen-videos" }, { kinds: ["image"] }),
    FOLDERS,
    BUILTIN_SMART_FOLDERS,
  );
  assert.equal(compiledSmart.empty, true);
  assert.equal(ITEMS.filter(compiledSmart.matches).length, 0);

  // Disjoint extensions, conflicting shape/color/rating, and untagged + include tag.
  const disjointExt = compileCollectionQuery(
    mergeCollectionQueries(createCollectionQuery({ kind: "all" }, { extensions: ["mp4"] }), { extensions: ["jpg"] }),
    FOLDERS,
  );
  assert.equal(disjointExt.empty, true);
  assert.equal(ITEMS.filter(disjointExt.matches).length, 0);

  const disjointRating = compileCollectionQuery(
    mergeCollectionQueries(
      createCollectionQuery({ kind: "all" }, { rating: { mode: "min", stars: 4 } }),
      { rating: { mode: "exact", stars: 2 } },
    ),
    FOLDERS,
  );
  assert.equal(disjointRating.empty, true);
  assert.equal(ITEMS.filter(disjointRating.matches).length, 0);

  const disjointShape = compileCollectionQuery(
    mergeCollectionQueries(createCollectionQuery({ kind: "all" }, { shape: "portrait" }), { shape: "landscape" }),
    FOLDERS,
  );
  assert.equal(disjointShape.empty, true);

  const disjointUntagged = compileCollectionQuery(
    createCollectionQuery({ kind: "untagged" }, { tagFilter: { include: ["travel"], exclude: [], rule: "and" } }),
    FOLDERS,
  );
  assert.equal(disjointUntagged.empty, true);
  assert.equal(ITEMS.filter(disjointUntagged.matches).length, 0);

  // Mixed AND/OR tags: required `travel` + (`city` OR `nature` excluding `travel`) MUST be impossible (0 matches).
  const mixedTagContradiction = compileCollectionQuery(
    mergeCollectionQueries(
      createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["travel"], exclude: [], rule: "and" } }),
      { tagFilter: { include: ["city", "nature"], exclude: ["travel"], rule: "or" } },
    ),
    FOLDERS,
  );
  assert.equal(mixedTagContradiction.empty, true);
  assert.equal(ITEMS.filter(mixedTagContradiction.matches).length, 0);

  // Mixed AND/OR tags without contradiction: requires `travel` AND (`autumn` OR `draft`).
  const mixedTagValid = compileCollectionQuery(
    mergeCollectionQueries(
      createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["travel"], exclude: [], rule: "and" } }),
      { tagFilter: { include: ["autumn", "draft"], exclude: [], rule: "or" } },
    ),
    FOLDERS,
  );
  assert.equal(mixedTagValid.empty, false);
  const mixedMatchedIds = ITEMS.filter(mixedTagValid.matches).map((i) => i.id);
  assert.deepEqual(mixedMatchedIds, ["i1", "i2"]); // i1 & i2 have travel+autumn; i3 (draft only, no travel) excluded!

  // Shape subset intersection: landscape ∩ panoramic = panoramic (NOT empty!), whereas portrait ∩ panoramic = empty.
  const landscapeAndPano = compileCollectionQuery(
    mergeCollectionQueries(createCollectionQuery({ kind: "all" }, { shape: "landscape" }), { shape: "panoramic" }),
    FOLDERS,
  );
  assert.equal(landscapeAndPano.empty, false);
  assert.equal(landscapeAndPano.resolved.shape, "panoramic");
  assert.deepEqual(ITEMS.filter(landscapeAndPano.matches).map((i) => i.id), ["i1", "i5"]);

  const portraitAndPano = compileCollectionQuery(
    mergeCollectionQueries(createCollectionQuery({ kind: "all" }, { shape: "portrait" }), { shape: "panoramic" }),
    FOLDERS,
  );
  assert.equal(portraitAndPano.empty, true);
  assert.equal(ITEMS.filter(portraitAndPano.matches).length, 0);

  // Literal quotes inside mixed AND/OR tags MUST survive both merge orders (never match unquoted variant).
  const quotedItems = [
    { ...ITEMS[0], id: "q-quoted", tags: ['New "York"', "city"] },
    { ...ITEMS[0], id: "q-plain", tags: ["New York", "city"] },
    { ...ITEMS[0], id: "q-other", tags: ['New "York"', "other"] },
  ];
  const orderA = compileCollectionQuery(
    mergeCollectionQueries(
      createCollectionQuery({ kind: "all" }, { tagFilter: { include: ['New "York"'], exclude: [], rule: "and" } }),
      { tagFilter: { include: ["city", "nature"], exclude: [], rule: "or" } },
    ),
    FOLDERS,
  );
  const orderB = compileCollectionQuery(
    mergeCollectionQueries(
      createCollectionQuery({ kind: "all" }, { tagFilter: { include: ["city", "nature"], exclude: [], rule: "or" } }),
      { tagFilter: { include: ['New "York"'], exclude: [], rule: "and" } },
    ),
    FOLDERS,
  );
  assert.deepEqual(quotedItems.filter(orderA.matches).map((i) => i.id), ["q-quoted"]);
  assert.deepEqual(quotedItems.filter(orderB.matches).map((i) => i.id), ["q-quoted"]);
  assert.equal(orderA.localOnlyReason, "Indexed items only");
  assert.equal(orderB.localOnlyReason, "Indexed items only");

  // Also verify SQLite selectCatalog matches the exact same literal-quote mixed AND/OR tag filter!
  const db = new DatabaseSync(":memory:");
  try {
    runSql(db, schema);
    runSql(db, updateCatalog(quotedItems.map((i) => [i.id, i]), 1));
    const sqlA = runSql(db, [selectCatalog(orderA.toBrowseOptions(), 50, 0)]);
    const sqlB = runSql(db, [selectCatalog(orderB.toBrowseOptions(), 50, 0)]);
    assert.deepEqual(sqlA, ["q-quoted"]);
    assert.deepEqual(sqlB, ["q-quoted"]);
  } finally {
    db.close();
  }
});
