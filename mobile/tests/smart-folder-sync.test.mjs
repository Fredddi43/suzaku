import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { NetworkError, PhoenixClient, SuzakuApiError } from "../src/ui/api.ts";
import { countCatalog, schema, selectCatalog, updateCatalog } from "../src/ui/catalog.ts";
import {
  compileCollectionQuery,
  createCollectionQuery,
  desktopSmartFolderId,
  loadLocalPresets,
  parseDesktopSmartFolder,
  removeSmartRule,
  saveLocalPreset,
  serializeDesktopSmartFolder,
  smartRuleChips,
  summarizeCollectionQuery,
  syncDeleteSmartFolder,
  syncSaveSmartFolder,
} from "../src/ui/collections/index.ts";
import { smartFolder } from "../src/ui/refine.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");

function makeMemoryKv() {
  const map = new Map();
  return {
    getString: (key) => map.get(key),
    set: (key, value) => map.set(key, value),
    remove: (key) => map.delete(key),
    dump: () => map,
  };
}

const FOLDERS = [
  { id: "f-docs", numericId: 4, name: "Docs", parentId: null, parent: null, itemCount: 2, recursiveItemCount: 2, childCount: 0, modifiedAt: 0 },
  { id: "f-art", numericId: 9, name: "Art", parentId: null, parent: null, itemCount: 1, recursiveItemCount: 1, childCount: 0, modifiedAt: 0 },
];

const ITEMS = [
  {
    id: "i-photo",
    name: "Sunset",
    ext: "jpg",
    kind: "image",
    size: 1000,
    width: 800,
    height: 600,
    star: 5,
    tags: ["ref"],
    folders: ["f-art"],
    url: "",
    annotation: "",
    palettes: [],
    favourite: false,
    seen: false,
    createdAt: 1000,
    modifiedAt: 1000,
  },
  {
    id: "i-pdf",
    name: "Manual",
    ext: "pdf",
    kind: "other",
    size: 2048,
    width: 0,
    height: 0,
    star: 4,
    tags: ["ref"],
    folders: ["f-docs"],
    url: "",
    annotation: "",
    palettes: [],
    favourite: true,
    seen: false,
    createdAt: 2000,
    modifiedAt: 2000,
  },
  {
    id: "i-zip",
    name: "Archive",
    ext: "zip",
    kind: "other",
    size: 4096,
    width: 0,
    height: 0,
    star: 0,
    tags: [],
    folders: ["f-docs"],
    url: "",
    annotation: "",
    palettes: [],
    favourite: false,
    seen: true,
    createdAt: 3000,
    modifiedAt: 3000,
  },
];

function runSql(db, [sql, rows]) {
  const stmt = db.prepare(sql);
  if (!rows) {
    stmt.run();
    return [];
  }
  if (sql.trimStart().toUpperCase().startsWith("SELECT")) {
    return stmt.all(...(rows[0] ?? []));
  }
  for (const params of rows) stmt.run(...params);
  return [];
}

test("desktop smart folders filtering 'other' media parse, summarize, chip, and filter across JS, SQLite, and wire", () => {
  const raw = {
    id: "sf-other",
    name: "Reference Files",
    kinds: ["other"],
    tags: ["ref"],
    min_rating: 4,
    extra: { folders: [4] },
  };
  const saved = smartFolder(raw);
  assert.ok(saved, "smartFolder() must accept kind 'other'");
  assert.match(saved.query, /\bkind:other\b/);

  const parsed = parseDesktopSmartFolder(raw, FOLDERS);
  assert.ok(parsed);
  assert.equal(parsed.supported, true, "other media smart folder must not be marked Open on desktop");
  assert.equal(parsed.id, "desktop:sf-other");
  assert.deepEqual(parsed.query.kinds, ["other"]);
  assert.deepEqual(parsed.query.base, { kind: "folder", folderId: "f-docs", recursive: true });
  assert.match(summarizeCollectionQuery(parsed.query), /\bOther\b/);

  const chips = smartRuleChips(parsed.query, (id) => FOLDERS.find((f) => f.id === id)?.name);
  assert.ok(chips.some((c) => c.id === "kind:other" && c.label === "Other"));
  const removed = removeSmartRule(parsed.query, "kind:other");
  assert.equal(removed.kinds, undefined);

  // Compile & evaluate in JS, wire query, batch scope, and SQLite catalog.
  const compiled = compileCollectionQuery(parsed.query, FOLDERS, [parsed]);
  assert.equal(compiled.supported, true);
  assert.deepEqual(ITEMS.filter(compiled.matches).map((i) => i.id), ["i-pdf"]);
  assert.equal(compiled.toItemListQuery(0, 50, 1)?.dsl?.includes("kind:other"), true);
  assert.equal(compiled.toBatchScope()?.dsl?.includes("kind:other"), true);

  // Single kind 'other' on legacy v0 server uses `kind: "other"`.
  const plainOther = compileCollectionQuery(createCollectionQuery({ kind: "all" }, { kinds: ["other"] }), FOLDERS);
  assert.equal(plainOther.toItemListQuery(0, 50, 0)?.kind, "other");
  assert.deepEqual(ITEMS.filter(plainOther.matches).map((i) => i.id), ["i-pdf", "i-zip"]);

  const db = new DatabaseSync(":memory:");
  for (const stmt of schema) runSql(db, stmt);
  for (const stmt of updateCatalog(ITEMS.map((item) => [item.id, item]), 1)) runSql(db, stmt);
  const rows = runSql(db, selectCatalog(plainOther.toBrowseOptions(), 50, 0, false));
  assert.deepEqual(rows.map((r) => r.id).sort(), ["i-pdf", "i-zip"]);
  const countRow = runSql(db, countCatalog(compiled.toBrowseOptions(), false, compiled.folderScope));
  assert.equal(Object.values(countRow[0])[0], 1);

  // SmartFoldersScreen exposes the "Other" media type chip and synced preset edit/delete actions.
  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  assert.match(screen, /(?:label:\s*"Other"|labelKey:\s*"filter\.other"),\s*value:\s*"other"/);
  assert.match(screen, /desktop:/);
});

test("serializeDesktopSmartFolder round-trips cleanly with parseDesktopSmartFolder and rejects mobile-only rules", () => {
  const query = createCollectionQuery(
    { kind: "folder", folderId: "f-docs", recursive: true },
    {
      searchText: "manual",
      searchFields: ["name", "folderName"],
      tagFilter: { include: ["ref", "guide"], exclude: ["draft"], rule: "or" },
      colorFamily: "neutral",
      shape: "portrait",
      rating: { mode: "exact", stars: 0 },
      kinds: ["other", "video"],
      extensions: ["pdf", "zip"],
      unseenOnly: true,
      favoritesOnly: true,
      dateFromMs: 1_000,
      dateToMs: 4_999,
    },
  );
  const serialized = serializeDesktopSmartFolder("Other Refs", query, FOLDERS);
  assert.equal(serialized.ok, true);
  assert.equal(serialized.payload.name, "Other Refs");
  assert.deepEqual(serialized.payload.kinds, ["other", "video"]);
  assert.equal(serialized.payload.color, "monochrome");
  assert.equal(serialized.payload.orientation, "portrait");
  assert.equal(serialized.payload.tags_any, true);
  assert.deepEqual(serialized.payload.extra.folders, [4]);
  assert.equal(serialized.payload.extra.rating_set, 1);
  assert.deepEqual(serialized.payload.extra.added, { preset: "Custom", from_ms: 1_000, to_ms: 5_000 });

  const roundTripped = parseDesktopSmartFolder({ id: "api-42", ...serialized.payload }, FOLDERS);
  assert.ok(roundTripped);
  assert.equal(roundTripped.supported, true);
  assert.equal(roundTripped.id, "desktop:api-42");
  assert.deepEqual(roundTripped.query.base, { kind: "folder", folderId: "f-docs", recursive: true });
  assert.deepEqual(roundTripped.query.kinds, ["other", "video"]);
  assert.equal(roundTripped.query.colorFamily, "neutral");
  assert.equal(roundTripped.query.shape, "portrait");
  assert.deepEqual(roundTripped.query.rating, { mode: "exact", stars: 0 });
  assert.deepEqual(roundTripped.query.tagFilter, { include: ["guide", "ref"], exclude: ["draft"], rule: "or" });
  assert.deepEqual(roundTripped.query.extensions, ["pdf", "zip"]);
  assert.equal(roundTripped.query.unseenOnly, true);
  assert.equal(roundTripped.query.favoritesOnly, true);
  assert.equal(roundTripped.query.dateFromMs, 1_000);
  assert.equal(roundTripped.query.dateToMs, 4_999);
  assert.deepEqual(roundTripped.query.searchFields, ["folderName", "name"]);

  // Mobile-only rules are refused from desktop serialization instead of silently widening.
  assert.equal(serializeDesktopSmartFolder("Panos", createCollectionQuery({ kind: "all" }, { shape: "panoramic" }), FOLDERS).ok, false);
  assert.equal(serializeDesktopSmartFolder("Shallow", createCollectionQuery({ kind: "folder", folderId: "f-docs", recursive: false }), FOLDERS).ok, false);
  assert.equal(serializeDesktopSmartFolder("Trash", createCollectionQuery({ kind: "trash" }), FOLDERS).ok, false);
  assert.equal(desktopSmartFolderId("desktop:api-42"), "api-42");
  assert.equal(desktopSmartFolderId("local:123"), null);
});

test("PhoenixClient smart folder HTTP methods send expected routes, auth, and clear library ETag cache", async () => {
  const calls = [];
  const originalFetch = globalThis.fetch;
  let infoHits = 0;
  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url: String(url), method: init.method ?? "GET", headers: init.headers, body: init.body });
    if (String(url).includes("/api/library/info")) {
      infoHits += 1;
      return new Response(
        JSON.stringify({ status: "success", data: { name: "Lib", totalItems: 1, folders: [], smartFolders: [] } }),
        { status: 200, headers: { etag: `"v${infoHits}"`, "content-type": "application/json" } },
      );
    }
    if (String(url).endsWith("/api/smartFolder/list")) {
      return new Response(
        JSON.stringify({ status: "success", data: [{ id: "api-1", name: "PDFs", kinds: ["other"] }] }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (String(url).endsWith("/api/smartFolder/create") || String(url).endsWith("/api/smartFolder/update")) {
      const parsed = JSON.parse(String(init.body));
      return new Response(
        JSON.stringify({
          status: "success",
          data: { smartFolder: { id: parsed.id ?? "api-1", ...parsed }, droppedRules: [] },
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (String(url).endsWith("/api/smartFolder/delete")) {
      return new Response(
        JSON.stringify({ status: "success", data: { deleted: { id: "api-1", name: "PDFs" }, undoable: false } }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    return new Response(JSON.stringify({ status: "error", error: "not found" }), { status: 404 });
  };
  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "phone-tok");
    await client.libraryInfo();
    const created = await client.createSmartFolder({ name: "PDFs", kinds: ["other"] });
    assert.equal(created.smartFolder.id, "api-1");
    assert.deepEqual(created.droppedRules, []);

    // ETag cache must have been invalidated by createSmartFolder.
    await client.libraryInfo();
    const secondInfoCall = calls.filter((c) => c.url.includes("/api/library/info"))[1];
    assert.equal(secondInfoCall.headers["If-None-Match"], undefined);

    const updated = await client.updateSmartFolder("api-1", { name: "All Other", kinds: ["other"] });
    assert.equal(updated.smartFolder.name, "All Other");

    const list = await client.smartFolders();
    assert.equal(list.length, 1);

    const deleted = await client.deleteSmartFolder("api-1");
    assert.equal(deleted.undoable, false);
    assert.equal(deleted.deleted?.id, "api-1");

    const createCall = calls.find((c) => c.url.endsWith("/api/smartFolder/create"));
    assert.equal(createCall.method, "POST");
    assert.equal(createCall.headers["Authorization"], "Bearer phone-tok");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("syncSaveSmartFolder and syncDeleteSmartFolder sync online and handle 423 Read-Only, offline, demo, and fallback", async () => {
  const kv = makeMemoryKv();
  let serverStore = [{ id: "top-rated", name: "Top Rated", min_rating: 4 }];
  let latestServerList = serverStore;
  const mockClient = {
    smartFolders: async () => [...serverStore],
    createSmartFolder: async (body) => {
      const created = { id: `api-${serverStore.length + 1}`, ...body };
      serverStore = [...serverStore, created];
      return { smartFolder: created, droppedRules: [] };
    },
    updateSmartFolder: async (id, body) => {
      const updated = { id, ...body };
      serverStore = serverStore.map((p) => (p.id === id ? updated : p));
      return { smartFolder: updated, droppedRules: [] };
    },
    deleteSmartFolder: async (id) => {
      const deleted = serverStore.find((p) => p.id === id) ?? null;
      serverStore = serverStore.filter((p) => p.id !== id);
      return { deleted, undoable: false };
    },
  };

  // 1. Online create syncs to server and removes any pre-existing local copy.
  const draftPreset = {
    id: "local:100",
    name: "Other Media",
    origin: "local",
    supported: true,
    query: createCollectionQuery({ kind: "all" }, { kinds: ["other"] }),
  };
  saveLocalPreset("http://desktop", draftPreset, kv);
  const created = await syncSaveSmartFolder({
    preset: draftPreset,
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: mockClient,
    kv,
    onServerList: (list) => { latestServerList = list; },
  });
  assert.equal(created.synced, true);
  assert.equal(created.preset?.id, "desktop:api-2");
  assert.deepEqual(created.preset?.query.kinds, ["other"]);
  assert.equal(loadLocalPresets("http://desktop", kv).length, 0, "promoted local copy is cleaned up");
  assert.equal(latestServerList.length, 2);

  // 2. Online update edits the existing synced preset by raw server ID.
  const updated = await syncSaveSmartFolder({
    preset: { ...created.preset, name: "PDFs & Other" },
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: mockClient,
    kv,
    onServerList: (list) => { latestServerList = list; },
  });
  assert.equal(updated.synced, true);
  assert.equal(updated.preset?.id, "desktop:api-2");
  assert.equal(updated.preset?.name, "PDFs & Other");

  // 3. Read-Only Mode (423) refuses cleanly without saving a ghost local duplicate or deleting.
  const readOnlyClient = {
    smartFolders: async () => [...serverStore],
    createSmartFolder: async () => { throw new SuzakuApiError("Library is in Read-Only Mode", 423); },
    updateSmartFolder: async () => { throw new SuzakuApiError("Library is in Read-Only Mode", 423); },
    deleteSmartFolder: async () => { throw new SuzakuApiError("Library is in Read-Only Mode", 423); },
  };
  const roCreate = await syncSaveSmartFolder({
    preset: { ...draftPreset, id: "local:200" },
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: readOnlyClient,
    kv,
  });
  assert.equal(roCreate.synced, false);
  assert.equal(roCreate.readOnly, true);
  assert.match(roCreate.message ?? "", /Read-Only Mode/i);
  assert.equal(loadLocalPresets("http://desktop", kv).length, 0, "423 must not create a local ghost copy");

  const roDelete = await syncDeleteSmartFolder({
    presetId: "desktop:api-2",
    libraryKey: "http://desktop",
    demoMode: false,
    online: true,
    client: readOnlyClient,
    kv,
  });
  assert.equal(roDelete.synced, false);
  assert.equal(roDelete.readOnly, true);

  // 4. Online delete removes from server and refreshes server list.
  const deleted = await syncDeleteSmartFolder({
    presetId: "desktop:api-2",
    libraryKey: "http://desktop",
    demoMode: false,
    online: true,
    client: mockClient,
    kv,
    onServerList: (list) => { latestServerList = list; },
  });
  assert.equal(deleted.synced, true);
  assert.equal(latestServerList.length, 1);

  // 5. Offline and demo mode save locally; offline synced edits report a clear message.
  const offlineCreate = await syncSaveSmartFolder({
    preset: { ...draftPreset, id: "local:300" },
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: false,
    client: mockClient,
    kv,
  });
  assert.equal(offlineCreate.synced, false);
  assert.match(offlineCreate.message ?? "", /offline/i);
  assert.equal(loadLocalPresets("http://desktop", kv).some((p) => p.id === "local:300"), true);

  const offlineEditSynced = await syncSaveSmartFolder({
    preset: { ...created.preset, name: "Offline Edit" },
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: false,
    client: mockClient,
    kv,
  });
  assert.equal(offlineEditSynced.synced, false);
  assert.match(offlineEditSynced.message ?? "", /Offline/i);

  // 6. NetworkError during create falls back locally and reports the network error.
  let sawNetworkError = false;
  const flakyClient = {
    ...mockClient,
    createSmartFolder: async () => { throw new NetworkError("Could not reach the server"); },
  };
  const netFallback = await syncSaveSmartFolder({
    preset: { ...draftPreset, id: "local:400" },
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: flakyClient,
    kv,
    onNetworkError: () => { sawNetworkError = true; },
  });
  assert.equal(sawNetworkError, true);
  assert.equal(netFallback.synced, false);
  assert.equal(loadLocalPresets("http://desktop", kv).some((p) => p.id === "local:400"), true);

  // 7. Mobile-only predicate (panoramic) stays on device without hitting server.
  const panoPreset = {
    id: "local:500",
    name: "Panos",
    origin: "local",
    supported: true,
    query: createCollectionQuery({ kind: "all" }, { shape: "panoramic" }),
  };
  const panoSaved = await syncSaveSmartFolder({
    preset: panoPreset,
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: readOnlyClient, // would throw 423 if called
    kv,
  });
  assert.equal(panoSaved.ok, true);
  assert.equal(panoSaved.synced, false);
  assert.equal(panoSaved.readOnly, undefined);
  assert.equal(loadLocalPresets("http://desktop", kv).some((p) => p.id === "local:500"), true);
});

test("tag_untagged presets stay non-editable, rename-only sends {name}, errors preserve drafts, and local presets stay local", async () => {
  const kv = makeMemoryKv();

  // 1. Desktop preset with `tag_untagged: true` is marked `editable: false` and cannot be overwritten with rule edits.
  const tagUntaggedRaw = {
    id: "sf-untagged",
    name: "Ref or Untagged",
    tags: ["ref"],
    tag_untagged: true,
  };
  const parsedUntagged = parseDesktopSmartFolder(tagUntaggedRaw, FOLDERS);
  assert.ok(parsedUntagged);
  assert.equal(parsedUntagged.supported, true);
  assert.equal(parsedUntagged.editable, false);

  const updateCalls = [];
  let createCount = 0;
  const spyClient = {
    smartFolders: async () => [tagUntaggedRaw, { id: "sf-sync", name: "Renamed", kinds: ["other"] }],
    createSmartFolder: async (body) => {
      createCount += 1;
      return { smartFolder: { id: `api-${createCount}`, ...body }, droppedRules: [] };
    },
    updateSmartFolder: async (id, body) => {
      updateCalls.push({ id, body });
      return { smartFolder: { id, ...body }, droppedRules: [] };
    },
    deleteSmartFolder: async () => ({ deleted: null, undoable: false }),
  };

  const blockedEdit = await syncSaveSmartFolder({
    preset: { ...parsedUntagged, query: createCollectionQuery({ kind: "all" }, { kinds: ["other"] }) },
    previousPreset: parsedUntagged,
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: spyClient,
    kv,
  });
  assert.equal(blockedEdit.ok, false);
  assert.equal(blockedEdit.synced, false);
  assert.equal(updateCalls.length, 0);

  // 2. Rename-only edit on a synced desktop preset sends ONLY `{ name }` so untouched rules are preserved.
  const syncedPreset = parseDesktopSmartFolder({ id: "sf-sync", name: "Old Name", kinds: ["other"] }, FOLDERS);
  assert.ok(syncedPreset);
  const renameRes = await syncSaveSmartFolder({
    preset: { ...syncedPreset, name: "New Name" },
    previousPreset: syncedPreset,
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    client: spyClient,
    kv,
  });
  assert.equal(renameRes.ok, true);
  assert.equal(renameRes.synced, true);
  assert.deepEqual(updateCalls, [{ id: "sf-sync", body: { name: "New Name" } }]);

  // 3. Server 400 / 401 / 500 errors return `ok: false` so SmartFoldersScreen never closes the editor or drops the draft.
  for (const status of [400, 401, 500]) {
    const failingClient = {
      ...spyClient,
      createSmartFolder: async () => { throw new SuzakuApiError(`HTTP ${status}`, status); },
    };
    const res = await syncSaveSmartFolder({
      preset: {
        id: `local:err-${status}`,
        name: "Unsaved Draft",
        origin: "local",
        supported: true,
        query: createCollectionQuery({ kind: "all" }, { kinds: ["other"] }),
      },
      libraryKey: "http://desktop",
      folders: FOLDERS,
      demoMode: false,
      online: true,
      client: failingClient,
      kv,
    });
    assert.equal(res.ok, false, `HTTP ${status} must report ok: false`);
    assert.equal(res.synced, false);
    assert.match(res.message ?? "", new RegExp(String(status)));
    assert.equal(loadLocalPresets("http://desktop", kv).some((p) => p.id === `local:err-${status}`), false);
  }

  // 4. Local-only presets (`localOnly: true`) stay local on edit and delete-Undo without uploading to server.
  const localPreset = {
    id: "local:keep-local",
    name: "Local Only",
    origin: "local",
    supported: true,
    query: createCollectionQuery({ kind: "all" }, { kinds: ["other"] }),
  };
  const localRes = await syncSaveSmartFolder({
    preset: localPreset,
    libraryKey: "http://desktop",
    folders: FOLDERS,
    demoMode: false,
    online: true,
    localOnly: true,
    client: spyClient,
    kv,
  });
  assert.equal(localRes.ok, true);
  assert.equal(localRes.synced, false);
  assert.equal(createCount, 0, "localOnly save must never upload to server");
  assert.equal(loadLocalPresets("http://desktop", kv).some((p) => p.id === "local:keep-local"), true);

  // 5. SmartFoldersScreen wires non-editable guard, `!result.ok` draft preservation, in-flight guard, and local Undo.
  const screen = readSrc("screens/SmartFoldersScreen.tsx");
  assert.match(screen, /preset\.editable !== false/);
  assert.match(screen, /if \(!result\.ok\)/);
  assert.match(screen, /savingRef\.current/);
  assert.match(screen, /localOnly:\s*true/);
});

test("font Smart Folders (extensions and kind:font) parse and filter accurately without silent broadening", () => {
  const fontItems = [
    ...ITEMS,
    {
      id: "i-ttf",
      name: "Inter",
      ext: "ttf",
      kind: "other",
      size: 51200,
      width: 0,
      height: 0,
      star: 5,
      tags: ["ui"],
      folders: ["f-docs"],
      url: "",
      annotation: "",
      palettes: [],
      favourite: false,
      seen: false,
      createdAt: 4000,
      modifiedAt: 4000,
    },
    {
      id: "i-woff2",
      name: "JetBrains Mono",
      ext: "woff2",
      kind: "other",
      size: 32000,
      width: 0,
      height: 0,
      star: 4,
      tags: ["code"],
      folders: ["f-docs"],
      url: "",
      annotation: "",
      palettes: [],
      favourite: false,
      seen: false,
      createdAt: 5000,
      modifiedAt: 5000,
    },
  ];

  // 1. Canonical Eagle-translated font Smart Folder (`extensions: ["ttf", "otf", "woff", "woff2", "ttc"]`).
  const eagleFontPreset = {
    id: "eagle-fonts",
    name: "Typefaces",
    extensions: ["ttf", "otf", "woff", "woff2", "ttc"],
    kinds: [],
  };
  const savedFromExts = smartFolder(eagleFontPreset);
  assert.ok(savedFromExts, "smartFolder() accepts font extension presets");
  const parsedFromExts = parseDesktopSmartFolder(eagleFontPreset, FOLDERS);
  assert.equal(parsedFromExts.supported, true);
  assert.deepEqual(parsedFromExts.query.extensions, ["otf", "ttc", "ttf", "woff", "woff2"]);

  // 2. Native preset with `kinds: ["font"]` expands to font extensions cleanly.
  const kindFontPreset = { id: "sf-font-kind", name: "Fonts", kinds: ["font"] };
  const savedFromKind = smartFolder(kindFontPreset);
  assert.ok(savedFromKind, "smartFolder() accepts kinds: ['font']");
  const parsedFromKind = parseDesktopSmartFolder(kindFontPreset, FOLDERS);
  assert.equal(parsedFromKind.supported, true);
  assert.deepEqual(parsedFromKind.query.extensions, ["otf", "ttc", "ttf", "woff", "woff2"]);

  // 3. Evaluate compiled query against JS matcher AND SQLite catalog: matches ONLY font items.
  const compiled = compileCollectionQuery(parsedFromKind.query, FOLDERS, [parsedFromKind]);
  assert.equal(compiled.supported, true);
  assert.deepEqual(
    fontItems.filter(compiled.matches).map((i) => i.id).sort(),
    ["i-ttf", "i-woff2"],
    "JS matcher must match only font items",
  );
  const db = new DatabaseSync(":memory:");
  for (const stmt of schema) runSql(db, stmt);
  for (const stmt of updateCatalog(fontItems.map((item) => [item.id, item]), 1)) runSql(db, stmt);
  const rows = runSql(db, selectCatalog(compiled.toBrowseOptions(), 50, 0, false));
  assert.deepEqual(
    rows.map((r) => r.id).sort(),
    ["i-ttf", "i-woff2"],
    "SQLite catalog must match only font items",
  );
  const countRow = runSql(db, countCatalog(compiled.toBrowseOptions(), false, compiled.folderScope));
  assert.equal(Object.values(countRow[0])[0], 2);

  // 4. Mixed `kinds: ["image", "font"]` and conflicting `{ kinds: ["font"], extensions: ["png"] }`
  //    must be rejected (return undefined / supported: false), never silently broadened!
  assert.equal(smartFolder({ id: "bad-mix", name: "Mixed", kinds: ["image", "font"] }), undefined);
  assert.equal(
    smartFolder({ id: "bad-conflict", name: "Conflict", kinds: ["font"], extensions: ["png"] }),
    undefined,
  );
  assert.equal(
    parseDesktopSmartFolder({ id: "bad-mix", name: "Mixed", kinds: ["image", "font"] }, FOLDERS).supported,
    false,
  );
});
