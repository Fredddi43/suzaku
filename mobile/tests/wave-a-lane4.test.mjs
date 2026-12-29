import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  addLibraryItemsToBoard,
  createBoardSaveQueue,
  createEmptyBoard,
  mergeMoodboardsThreeWay,
  moveBoardItem,
  nextBoardItemOpacity,
  removeBoardItem,
  renameBoard,
  setBoardItemOpacity,
  syncSaveBoard,
  toggleBoardItemGrayscale,
} from "../src/ui/boards.ts";
import { PhoenixClient, SuzakuApiError } from "../src/ui/api.ts";
import { foldedMenuEntries } from "../src/ui/chrome/geometry.ts";
import { compileCollectionQuery, createCollectionQuery } from "../src/ui/collections/query.ts";
import { parseDesktopSmartFolder } from "../src/ui/collections/presets.ts";
import { runStagedConnect } from "../src/ui/connectionHealth.ts";
import { disambiguateFolderLabels } from "../src/ui/logic.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { normalizeItem } from "../src/ui/protocol.ts";
import { fields, isOcrOnlyScope, smartFolder, validRefine } from "../src/ui/refine.ts";
import { classifyFilterToken, compileSearch, humanQuery } from "../src/ui/search.ts";
import { createSearchPager } from "../src/ui/searchPager.ts";
import {
  beginSessionConnect,
  forgetDesktopProfile,
  resetSessionConnectRefs,
} from "../src/ui/sessionLifecycle.ts";
import {
  getActiveProfileId,
  loadProfiles,
  loadProfileToken,
  removeProfile as removeStoredProfile,
  saveProfile,
  saveSettings,
} from "../src/ui/storage.ts";

const readMobile = (rel) => readFileSync(new URL(`../${rel}`, import.meta.url), "utf8");
const makeItem = (id, extra = {}) => ({
  id,
  name: id,
  ext: "png",
  kind: "image",
  size: 100,
  width: 800,
  height: 600,
  star: 0,
  tags: [],
  folders: [],
  url: "",
  annotation: "",
  palettes: [],
  favourite: false,
  seen: true,
  ...extra,
});
const makeFolder = (id, name, parentId = null) => ({
  id,
  name,
  parentId,
  parent: parentId,
  itemCount: 1,
  recursiveItemCount: 1,
  childCount: 0,
  modifiedAt: 0,
});

test("disambiguateFolderLabels expands same-named folders with parent paths and resolves by folder id", () => {
  const work = makeFolder("f-work", "Work");
  const personal = makeFolder("f-personal", "Personal");
  const refsA = makeFolder("f-refs-a", "Refs", "f-work");
  const refsB = makeFolder("f-refs-b", "Refs", "f-personal");
  const unique = makeFolder("f-unique", "Sketches");
  const siblingDup = makeFolder("f-refs-c", "Refs", "f-work");
  const all = [work, personal, refsA, refsB, unique, siblingDup];

  const { choices, byLabel } = disambiguateFolderLabels([refsA, refsB, unique, siblingDup], all);
  assert.deepEqual(
    choices.map((c) => c.label),
    ["Work / Refs", "Personal / Refs", "Sketches", "Work / Refs (2)"],
  );
  assert.equal(byLabel.get("Work / Refs")?.id, "f-refs-a");
  assert.equal(byLabel.get("Personal / Refs")?.id, "f-refs-b");
  assert.equal(byLabel.get("Work / Refs (2)")?.id, "f-refs-c");

  // Reserved label ("Library root") forces disambiguation even for a single root folder named "Library root".
  const rootNamed = makeFolder("f-root-named", "Library root");
  const reserved = disambiguateFolderLabels([rootNamed], [rootNamed], new Set(["Library root"]));
  assert.notEqual(reserved.choices[0].label, "Library root");
  assert.equal(reserved.byLabel.get(reserved.choices[0].label)?.id, "f-root-named");
});

test("foldedMenuEntries deduplicates mirrored action ids so iPhone overflow never shows duplicate Jump to folder", () => {
  const calls = [];
  const entries = foldedMenuEntries([
    {
      id: "folder",
      label: "Jump to folder",
      icon: "folder",
      onPress: () => calls.push("direct"),
      menu: [{ id: "folder:f1", label: "Work / Refs", icon: "folder", onPress: () => calls.push("sub") }],
    },
    {
      id: "more",
      label: "More",
      icon: "ellipsis",
      menu: [
        { id: "folder", label: "Jump to folder", icon: "folder", onPress: () => calls.push("dup") },
        { label: "Share", icon: "share", onPress: () => calls.push("share") },
      ],
    },
  ]);

  assert.deepEqual(
    entries.map((e) => e.label),
    ["Jump to folder", "Share"],
  );
  entries[0].onPress();
  assert.deepEqual(calls, ["direct"]);
});

test("createBoardSaveQueue serializes rapid edits, sends expectedUpdatedAtMs, and recovers from 409 without snap-back", async () => {
  const queue = createBoardSaveQueue();
  let board = addLibraryItemsToBoard(createEmptyBoard("Study", 1000, "board-1"), [makeItem("i1")], { x: 0, y: 0 }, 1000);
  const pid = board.items[0].id;
  queue.noteServerBoard({ ...board, updated_at_ms: 1000 });

  const calls = [];
  let releaseFirst;
  const firstGate = new Promise((resolve) => {
    releaseFirst = resolve;
  });

  const edit1 = moveBoardItem(board, pid, 100, 50, 0, 1001);
  const edit2 = moveBoardItem(edit1, pid, 200, 75, 0, 1002);
  const edit3 = moveBoardItem(edit2, pid, 300, 90, 0, 1003);

  const settled = [];
  const run = async (latest, expectedUpdatedAtMs) => {
    calls.push({ x: latest.items[0].x, expectedUpdatedAtMs });
    if (calls.length === 1) {
      await firstGate;
      return { ok: true, synced: true, board: { ...latest, updated_at_ms: 2000 } };
    }
    if (calls.length === 2) {
      return { ok: false, synced: false, conflict: true, message: "conflict" };
    }
    return { ok: true, synced: true, board: { ...latest, updated_at_ms: 3500 } };
  };

  const p1 = queue.enqueue(edit1, run, {
    onSettled: (res, sent, hasNewer) => settled.push({ x: sent.items[0].x, ok: res.ok, hasNewer }),
  });
  const p2 = queue.enqueue(edit2, run);
  const p3 = queue.enqueue(edit3, run, {
    refreshServerUpdatedAtMs: async () => 3000,
    onSettled: (res, sent, hasNewer) => settled.push({ x: sent.items[0].x, ok: res.ok, hasNewer }),
  });

  releaseFirst();
  const [r1, r2, r3] = await Promise.all([p1, p2, p3]);
  assert.equal(r1.ok, true);
  assert.equal(r2.ok, true);
  assert.equal(r3.ok, true);
  // First save ran with 1000; edit2 & edit3 coalesced to x=300 with expected=2000 -> 409 -> refreshed 3000 -> succeeded!
  assert.deepEqual(calls, [
    { x: 100, expectedUpdatedAtMs: 1000 },
    { x: 300, expectedUpdatedAtMs: 2000 },
    { x: 300, expectedUpdatedAtMs: 3000 },
  ]);
  assert.equal(settled[0].hasNewer, true, "first response knows newer edits are queued and will not snap cards back");
  assert.equal(settled[1].ok, true);
  assert.equal(settled[1].hasNewer, false);
  assert.equal(queue.expectedUpdatedAtMs("board-1"), 3500);

  // syncSaveBoard classifies HTTP 409 as conflict and forwards expectedUpdatedAtMs.
  let seenExpected;
  const conflictResult = await syncSaveBoard({
    board: edit3,
    libraryKey: "lib",
    demoMode: false,
    online: true,
    readOnlyMode: false,
    expectedUpdatedAtMs: 3500,
    client: {
      saveBoard: async (_b, opts) => {
        seenExpected = opts?.expectedUpdatedAtMs;
        throw new SuzakuApiError("Board changed on desktop", 409);
      },
    },
  });
  assert.equal(seenExpected, 3500);
  assert.equal(conflictResult.ok, false);
  assert.equal(conflictResult.conflict, true);
});

test("board opacity and grayscale helpers update item transforms cleanly", () => {
  const board = addLibraryItemsToBoard(createEmptyBoard("Refs", 10, "b1"), [makeItem("i1")], { x: 0, y: 0 }, 10);
  const pid = board.items[0].id;
  assert.equal(nextBoardItemOpacity(1.0), 0.75);
  assert.equal(nextBoardItemOpacity(0.75), 0.5);
  assert.equal(nextBoardItemOpacity(0.5), 0.25);
  assert.equal(nextBoardItemOpacity(0.25), 1.0);

  const faded = setBoardItemOpacity(board, pid, 0.5, 20);
  assert.equal(faded.items[0].opacity, 0.5);
  const gray = toggleBoardItemGrayscale(faded, pid, 30);
  assert.equal(gray.items[0].grayscale, true);
});

test("SearchPager trusts server-returned fresh hits (OCR/comments/child-tags) while filtering cached rows", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const ocrHit = makeItem("ocr-1", { name: "scan_001", ext: "png" });
  const localHit = makeItem("local-1", { name: "invoice_jan", ext: "png" });
  const localMiss = makeItem("local-miss", { name: "unrelated", ext: "png" });

  const { options } = compileSearch("invoice", []);
  assert.equal(options.matches(ocrHit), false, "client matcher cannot see server-only OCR text");
  assert.equal(options.matches(localHit), true);

  const pager = createSearchPager();
  const stop = pager.start({
    options,
    immediate: () => [localHit, localMiss],
    local: async () => [localHit, localMiss],
    remote: async () => [ocrHit],
    remotePaging: true,
  });

  t.mock.timers.tick(500);
  await new Promise((r) => setImmediate(r));
  await new Promise((r) => setImmediate(r));

  const ids = pager.snapshot().items.map((item) => item.id).sort();
  assert.deepEqual(ids, ["local-1", "ocr-1"], "online OCR hit is preserved while unrelated cached row is filtered");
  stop();
});

test("search operators support jpg/jpeg twins, kind:animated, kind:3d, and refine recognizes ocr_text", () => {
  const jpgSearch = compileSearch("ext:jpg", []);
  assert.equal(jpgSearch.options.matches(makeItem("a", { ext: "jpeg" })), true);
  assert.equal(jpgSearch.options.matches(makeItem("b", { ext: "jpg" })), true);
  assert.equal(jpgSearch.options.matches(makeItem("c", { ext: "png" })), false);

  const jpegSearch = compileSearch("ext:jpeg", []);
  assert.equal(jpegSearch.options.matches(makeItem("a", { ext: "jpg" })), true);

  const animSearch = compileSearch("kind:animated", []);
  assert.equal(animSearch.options.matches(makeItem("g", { kind: "animated_image", ext: "gif" })), true);
  assert.equal(animSearch.options.matches(makeItem("p", { kind: "image", ext: "png" })), false);
  assert.deepEqual(classifyFilterToken("kind:animated"), { kind: "kind" });

  const modelSearch = compileSearch("kind:3d", []);
  assert.equal(modelSearch.options.matches(makeItem("m1", { kind: "other", ext: "glb" })), true);
  assert.equal(modelSearch.options.matches(makeItem("m2", { kind: "other", ext: "fbx" })), true);
  assert.equal(modelSearch.options.matches(makeItem("p", { kind: "image", ext: "png" })), false);
  assert.deepEqual(classifyFilterToken("kind:3d"), { kind: "kind" });
  assert.equal(humanQuery("kind:3d"), "3D");

  // Refine recognizes ocr_text in fields, validRefine, smartFolder defaultScope, and parseDesktopSmartFolder.
  assert.ok("ocr_text" in fields);
  assert.equal(validRefine({ scope: { name: true, ocr_text: true } }), true);
  const desktopDefaultWithOcr = smartFolder({
    id: "sf-ocr-default",
    name: "Default Scope With OCR",
    search_query: "receipt",
    extra: {
      scope: { name: true, tags: true, url: true, notes: true, ocr_text: true, folder_name: false, folder_description: false, extension: false },
    },
  });
  assert.ok(desktopDefaultWithOcr);
  assert.equal(desktopDefaultWithOcr.extra.scope, undefined, "desktop default scope including ocr_text:true normalizes to default");

  const desktopCustomOcr = parseDesktopSmartFolder(
    {
      id: "sf-ocr-only",
      name: "OCR Notes",
      search_query: "tokyo",
      extra: {
        scope: { name: false, tags: false, url: false, notes: false, ocr_text: true, folder_name: false, folder_description: false, extension: false },
      },
    },
    [],
  );
  assert.equal(desktopCustomOcr.supported, false);
  assert.equal(desktopCustomOcr.unsupportedReason, "Open on desktop");
});

test("C1: switching from an active session to another reachable desktop completes onDirectory and persists pairing", async () => {
  const oldAbort = new AbortController();
  const oldSession = { id: "desktop-a", baseUrl: "https://a.local" };
  const newSession = { id: "desktop-b", baseUrl: "https://b.local" };
  const oldRetry = () => {};
  const newRetry = () => {};
  const refs = {
    seq: 1,
    active: oldSession,
    connecting: null,
    connectAbort: oldAbort,
    switchAbort: null,
    retryDeferredDirectory: oldRetry,
  };

  let onFastOnlineRan = false;
  let onDirectoryRan = false;
  let persistedUrl = null;
  let dirSignalAborted = false;

  const handle = beginSessionConnect(refs, {
    session: newSession,
    switching: true,
    reconnect: false,
    registerDeferredRetry: newRetry,
    onPrepareReconnect: () => {},
    onReset: () => resetSessionConnectRefs(refs),
  });

  // Before commit, the old session stays untouched.
  assert.equal(oldAbort.signal.aborted, false);
  assert.equal(refs.active, oldSession);
  assert.equal(refs.retryDeferredDirectory, oldRetry);

  const outcome = await runStagedConnect({
    loadHealth: async () => ({ ok: true, version: "2.0.0" }),
    loadFirstPage: async () => [makeItem("b1")],
    loadDirectory: async () => {
      // Simulate directory resolving AFTER onFastOnline committed the switch.
      await new Promise((r) => setTimeout(r, 10));
      dirSignalAborted = handle.connectAbort.signal.aborted;
      return {
        stats: { name: "Desktop B", totalItems: 1, folderCount: 0, tagGroupCount: 0 },
        folders: [],
      };
    },
    isCurrent: handle.isCurrent,
    signal: handle.connectAbort.signal,
    onFastOnline: () => {
      onFastOnlineRan = true;
      handle.commitSwitch();
      refs.active = newSession;
    },
    onDirectory: async ({ stats }) => {
      assert.equal(refs.seq, handle.activeGeneration());
      assert.equal(refs.active, newSession);
      onDirectoryRan = true;
      persistedUrl = `${newSession.baseUrl}:${stats.name}`;
    },
  });
  handle.finish();

  assert.equal(outcome.kind, "complete");
  assert.equal(onFastOnlineRan, true);
  assert.equal(dirSignalAborted, false, "committing the switch must NOT abort the new connection's signal");
  assert.equal(onDirectoryRan, true, "onDirectory must run after commitSwitch");
  assert.equal(persistedUrl, "https://b.local:Desktop B");
  assert.equal(oldAbort.signal.aborted, true, "old session controller is aborted once switch commits");
  assert.equal(refs.active, newSession);
  assert.equal(refs.retryDeferredDirectory, newRetry);
});

test("H3: switching to an unreachable desktop leaves the active session untouched and surfaces the error", async () => {
  const oldAbort = new AbortController();
  const oldSession = { id: "desktop-a", baseUrl: "https://a.local" };
  const unreachableSession = { id: "desktop-b", baseUrl: "https://unreachable.local" };
  const oldRetry = () => {};
  const newRetry = () => {};
  const refs = {
    seq: 3,
    active: oldSession,
    connecting: null,
    connectAbort: oldAbort,
    switchAbort: null,
    retryDeferredDirectory: oldRetry,
  };

  let resetCalls = 0;
  const handle = beginSessionConnect(refs, {
    session: unreachableSession,
    switching: true,
    reconnect: false,
    registerDeferredRetry: newRetry,
    onPrepareReconnect: () => {},
    onReset: () => {
      resetCalls++;
      resetSessionConnectRefs(refs);
    },
  });

  await assert.rejects(
    runStagedConnect({
      loadHealth: async () => {
        throw new Error("Could not connect to desktop");
      },
      loadFirstPage: async () => [],
      loadDirectory: async () => ({
        stats: { name: "B", totalItems: 0, folderCount: 0, tagGroupCount: 0 },
        folders: [],
      }),
      isCurrent: handle.isCurrent,
      signal: handle.connectAbort.signal,
      onFastOnline: () => handle.commitSwitch(),
      onDirectory: () => {},
    }),
    /Could not connect to desktop/,
  );
  handle.finish();

  assert.equal(handle.isCommitted(), false);
  assert.equal(resetCalls, 0, "unreachable switch must not reset the active session");
  assert.equal(oldAbort.signal.aborted, false, "old session's in-flight connectAbort must stay alive");
  assert.equal(refs.active, oldSession);
  assert.equal(refs.seq, 3);
  assert.equal(refs.retryDeferredDirectory, oldRetry, "old session's deferred-directory retry handler must remain intact");
  assert.equal(refs.connecting, null);
  assert.equal(refs.switchAbort, null);
});

test("H1: 409 conflict performs 3-way merge preserving remote additions and untouched edits alongside local moves", async () => {
  const base = addLibraryItemsToBoard(
    createEmptyBoard("Study", 1000, "board-merge"),
    [makeItem("A"), makeItem("B"), makeItem("C")],
    { x: 0, y: 0 },
    1000,
  );
  const pidA = base.items[0].id;
  const pidB = base.items[1].id;
  const pidC = base.items[2].id;

  // Local device moves A and removes C.
  let local = moveBoardItem(base, pidA, 420, 180, 0, 1100);
  local = removeBoardItem(local, pidC, 1105);

  // Remote device concurrently adds D, toggles grayscale on untouched B, and renames the board.
  let remote = toggleBoardItemGrayscale(base, pidB, 1200);
  remote = addLibraryItemsToBoard(remote, [makeItem("D")], { x: 900, y: 50 }, 1250);
  remote = renameBoard(remote, "Study — Desktop Renamed", 1300);
  const remoteSnapshot = { ...remote, updated_at_ms: 2000 };

  const mergedDirect = mergeMoodboardsThreeWay(base, local, remoteSnapshot);
  assert.equal(mergedDirect.name, "Study — Desktop Renamed", "unchanged local title adopts remote title");
  assert.deepEqual(
    mergedDirect.items.map((it) => it.item_id).sort(),
    ["A", "B", "D"],
    "keeps A-moved, B, and remote D while honoring local deletion of C",
  );
  const mergedA = mergedDirect.items.find((it) => it.item_id === "A");
  const mergedB = mergedDirect.items.find((it) => it.item_id === "B");
  assert.equal(mergedA.x, 420);
  assert.equal(mergedA.y, 180);
  assert.equal(mergedB.grayscale, true, "remote edit to untouched item B is preserved");

  // Exercise the full BoardSaveQueue 409 conflict path end-to-end.
  const queue = createBoardSaveQueue();
  queue.noteServerBoard(base);
  const attempts = [];
  const mergedEvents = [];
  const result = await queue.enqueue(
    local,
    async (latest, expectedUpdatedAtMs) => {
      attempts.push({ itemIds: latest.items.map((it) => it.item_id).sort(), expectedUpdatedAtMs });
      if (attempts.length === 1) {
        return { ok: false, synced: false, conflict: true, message: "409 conflict" };
      }
      return { ok: true, synced: true, board: { ...latest, updated_at_ms: 2500 } };
    },
    {
      refreshServerBoard: async () => remoteSnapshot,
      onConflictMerged: (merged) => mergedEvents.push(merged),
    },
  );

  assert.equal(result.ok, true);
  assert.equal(attempts.length, 2);
  assert.equal(attempts[0].expectedUpdatedAtMs, 1000);
  assert.equal(attempts[1].expectedUpdatedAtMs, 2000);
  assert.deepEqual(attempts[1].itemIds, ["A", "B", "D"]);
  assert.equal(mergedEvents.length, 1);
  assert.equal(mergedEvents[0].items.find((it) => it.item_id === "A")?.x, 420);
  assert.ok(mergedEvents[0].items.some((it) => it.item_id === "D"));
  assert.equal(queue.expectedUpdatedAtMs("board-merge"), 2500);
});

test("H4: forgetting the active desktop clears persisted serverUrl, mode, and token (or switches to fallback profile)", async () => {
  const map = new Map();
  const kv = {
    getString: (k) => map.get(k),
    set: (k, v) => map.set(k, v),
    remove: (k) => map.delete(k),
  };
  const secretMap = new Map();
  const secrets = {
    getSecret: async (k) => secretMap.get(k) ?? "",
    setSecret: async (k, v) => {
      secretMap.set(k, v);
      return true;
    },
    deleteSecret: async (k) => {
      secretMap.delete(k);
      return true;
    },
  };

  // Case 1: Single active profile forgotten -> persisted serverUrl, mode, and bearer_token cleared.
  const profA = await saveProfile(
    {
      serverUrl: "https://desktop-a.local",
      label: "Desktop A",
      libraryName: "Main",
      libraryFingerprint: "fp-a",
      bearerToken: "secret-a",
      activate: true,
    },
    kv,
    secrets,
  );
  assert.equal(kv.getString("serverUrl"), "https://desktop-a.local");
  assert.equal(kv.getString("mode"), "paired");
  assert.equal(await secrets.getSecret("bearer_token"), "secret-a");

  let disconnected = null;
  let appliedSettings = null;
  let connectedFallback = null;
  const res1 = await forgetDesktopProfile({
    profileId: profA.id,
    activeServerUrl: "https://desktop-a.local",
    pairedServerUrl: "https://desktop-a.local",
    currentSettingsServerUrl: "https://desktop-a.local",
    loadProfiles: () => loadProfiles(kv),
    removeStoredProfile: (id) => removeStoredProfile(id, kv, secrets),
    loadProfileToken: (id) => loadProfileToken(id, kv, secrets),
    onForgetBackup: () => {},
    onClearActiveBackup: () => {},
    onPurgeBoards: () => {},
    onProfilesUpdated: () => {},
    onDisconnectActive: (url, demo) => {
      disconnected = { url, demo };
    },
    onApplySettings: (s) => {
      appliedSettings = s;
    },
    saveSettings: (s) => saveSettings(s, kv, secrets),
    connectFallback: async (s) => {
      connectedFallback = s;
    },
  });

  assert.equal(res1.wasActive, true);
  assert.equal(res1.fallback, null);
  assert.deepEqual(disconnected, { url: null, demo: true });
  assert.deepEqual(appliedSettings, { serverUrl: "", bearerToken: "", demoMode: true });
  assert.equal(connectedFallback, null);
  assert.equal(kv.getString("serverUrl"), "");
  assert.equal(kv.getString("mode"), "demo");
  assert.equal(kv.getString("auth"), "none");
  assert.equal(await secrets.getSecret("bearer_token"), "");
  assert.equal(getActiveProfileId(kv), null);
  assert.equal(loadProfiles(kv).length, 0);

  // Case 2: Two profiles saved; forgetting active B switches cleanly to fallback C.
  const profC = await saveProfile(
    {
      serverUrl: "https://desktop-c.local",
      label: "Desktop C",
      libraryName: "Archive",
      libraryFingerprint: "fp-c",
      bearerToken: "secret-c",
      activate: true,
    },
    kv,
    secrets,
  );
  const profB = await saveProfile(
    {
      serverUrl: "https://desktop-b.local",
      label: "Desktop B",
      libraryName: "Studio",
      libraryFingerprint: "fp-b",
      bearerToken: "secret-b",
      activate: true,
    },
    kv,
    secrets,
  );
  const res2 = await forgetDesktopProfile({
    profileId: profB.id,
    activeServerUrl: "https://desktop-b.local",
    pairedServerUrl: "https://desktop-b.local",
    currentSettingsServerUrl: "https://desktop-b.local",
    loadProfiles: () => loadProfiles(kv),
    removeStoredProfile: (id) => removeStoredProfile(id, kv, secrets),
    loadProfileToken: (id) => loadProfileToken(id, kv, secrets),
    onForgetBackup: () => {},
    onClearActiveBackup: () => {},
    onPurgeBoards: () => {},
    onProfilesUpdated: () => {},
    onDisconnectActive: (url, demo) => {
      disconnected = { url, demo };
    },
    onApplySettings: (s) => {
      appliedSettings = s;
    },
    saveSettings: (s) => saveSettings(s, kv, secrets),
    connectFallback: async (s) => {
      connectedFallback = s;
    },
  });

  assert.equal(res2.wasActive, true);
  assert.equal(res2.fallback?.id, profC.id);
  assert.deepEqual(disconnected, { url: "https://desktop-c.local", demo: false });
  assert.deepEqual(connectedFallback, {
    serverUrl: "https://desktop-c.local",
    bearerToken: "secret-c",
    demoMode: false,
  });
  assert.equal(kv.getString("serverUrl"), "https://desktop-c.local");
  assert.equal(kv.getString("mode"), "paired");
  assert.equal(await secrets.getSecret("bearer_token"), "secret-c");
});

test("M3: OCR-only queries are marked serverOnly and unsupported offline without broadening", () => {
  assert.equal(isOcrOnlyScope({ ocr_text: true }), true);
  assert.equal(isOcrOnlyScope({ name: false, tags: false, ocr_text: true }), true);
  assert.equal(isOcrOnlyScope({ name: true, ocr_text: true }), false);
  assert.equal(isOcrOnlyScope(undefined), false);

  const ocrSearch = compileSearch("tokyo", [], 1000, { scope: { ocr_text: true } });
  assert.equal(ocrSearch.serverOnly, true, "OCR-only search requires desktop server");

  const mixedSearch = compileSearch("tokyo", [], 1000, { scope: { name: true, ocr_text: true } });
  assert.equal(mixedSearch.serverOnly, false);

  const ocrQuery = {
    ...createCollectionQuery({ kind: "all" }),
    searchText: "tokyo",
    searchFields: ["ocrText"],
  };
  const compiled = compileCollectionQuery(ocrQuery, [], []);
  assert.equal(compiled.supported, false);
  assert.equal(compiled.unsupportedReason, "Open on desktop");
});

test("M4: BoardSaveQueue.cancelAndDrain drops queued saves and awaits in-flight save before delete", async () => {
  const queue = createBoardSaveQueue();
  const base = addLibraryItemsToBoard(createEmptyBoard("Temp", 1000, "board-del"), [makeItem("i1")], { x: 0, y: 0 }, 1000);
  const pid = base.items[0].id;
  queue.noteServerBoard(base);

  const events = [];
  let releaseInFlight;
  const inFlightGate = new Promise((resolve) => {
    releaseInFlight = resolve;
  });

  const edit1 = moveBoardItem(base, pid, 50, 50, 0, 1001);
  const edit2 = moveBoardItem(edit1, pid, 150, 150, 0, 1002);

  const p1 = queue.enqueue(edit1, async (b) => {
    events.push(`save-start:${b.items[0].x}`);
    await inFlightGate;
    events.push(`save-end:${b.items[0].x}`);
    return { ok: true, synced: true, board: { ...b, updated_at_ms: 1100 } };
  });
  // edit2 is queued behind edit1 while edit1 is in flight.
  const p2 = queue.enqueue(edit2, async (b) => {
    events.push(`save-start:${b.items[0].x}`);
    return { ok: true, synced: true, board: { ...b, updated_at_ms: 1200 } };
  });

  let deleteCompleted = false;
  const deleteTask = queue.cancelAndDrain("board-del").then(() => {
    events.push("delete-sent");
    deleteCompleted = true;
  });

  // Queued edit2 resolves immediately as cancelled; delete waits for in-flight edit1 to finish.
  const r2 = await p2;
  assert.equal(r2.ok, false);
  assert.equal(deleteCompleted, false, "delete must wait for in-flight save before proceeding");

  releaseInFlight();
  await Promise.all([p1, deleteTask]);

  assert.deepEqual(events, ["save-start:50", "save-end:50", "delete-sent"]);
  assert.equal(queue.hasPending("board-del"), false);
  assert.equal(queue.lastConfirmedBoard("board-del"), undefined);
});

test("M5: PhoenixClient.assistantChat forwards AbortSignal and aborts the in-flight HTTP request", async () => {
  const originalFetch = globalThis.fetch;
  let capturedSignal = null;
  let abortedObserved = false;

  globalThis.fetch = (_url, init) =>
    new Promise((_resolve, reject) => {
      capturedSignal = init?.signal ?? null;
      if (capturedSignal?.aborted) {
        abortedObserved = true;
        reject(new DOMException("Aborted", "AbortError"));
        return;
      }
      capturedSignal?.addEventListener(
        "abort",
        () => {
          abortedObserved = true;
          reject(new DOMException("Aborted", "AbortError"));
        },
        { once: true },
      );
    });

  try {
    const client = new PhoenixClient("https://desktop.local", "tok");
    const controller = new AbortController();
    const pending = client.assistantChat("find landscapes", ["id-1"], controller.signal);
    await new Promise((r) => setImmediate(r));
    assert.ok(capturedSignal, "fetch must receive an AbortSignal");
    assert.equal(capturedSignal.aborted, false);
    controller.abort();
    await assert.rejects(pending);
    assert.equal(abortedObserved, true, "aborting controller must abort the underlying HTTP request");
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("L1 & L3: rollback preserves last server-confirmed board across double failures and throwing runners never hang", async () => {
  const queue = createBoardSaveQueue();
  const s0 = addLibraryItemsToBoard(createEmptyBoard("Board", 1000, "board-rb"), [makeItem("i1")], { x: 10, y: 10 }, 1000);
  const pid = s0.items[0].id;
  queue.noteServerBoard(s0);

  const editA = moveBoardItem(s0, pid, 100, 100, 0, 1001);
  const editB = moveBoardItem(editA, pid, 200, 200, 0, 1002);

  let releaseA;
  const gateA = new Promise((resolve) => {
    releaseA = resolve;
  });

  let rollbackObserved = null;
  const pA = queue.enqueue(
    editA,
    async () => {
      await gateA;
      return { ok: false, synced: false, readOnly: true, message: "Read-only" };
    },
    {
      onSettled: (res, sent, hasNewer) => {
        if (!res.ok && !hasNewer) rollbackObserved = queue.lastConfirmedBoard(sent.id);
      },
    },
  );
  const pB = queue.enqueue(
    editB,
    async () => {
      // L3: runner throws unexpectedly instead of returning a result object.
      throw new Error("boom");
    },
    {
      onSettled: (res, sent, hasNewer) => {
        if (!res.ok && !hasNewer) rollbackObserved = queue.lastConfirmedBoard(sent.id);
      },
    },
  );

  releaseA();
  const [resA, resB] = await Promise.all([pA, pB]);
  assert.equal(resA.ok, false);
  assert.equal(resB.ok, false);
  assert.equal(resB.message, "boom", "throwing runner resolves waiter cleanly instead of hanging");
  assert.equal(rollbackObserved, s0, "rollback target must be server-confirmed S0, not unsaved edit A");
  assert.equal(queue.hasPending("board-rb"), false);

  // Queue stays healthy and accepts subsequent saves after a thrown runner.
  const editC = moveBoardItem(s0, pid, 300, 300, 0, 1003);
  const resC = await queue.enqueue(editC, async (b) => ({ ok: true, synced: true, board: { ...b, updated_at_ms: 2000 } }));
  assert.equal(resC.ok, true);
  assert.equal(queue.lastConfirmedBoard("board-rb")?.items[0].x, 300);
});

test("OfflineLibrary persists readOnlyMode in summary and normalizes optional item ocrText", () => {
  const map = new Map();
  const kv = {
    getString: (k) => map.get(k),
    set: (k, v) => map.set(k, v),
    remove: (k) => map.delete(k),
  };
  const lib = new OfflineLibrary("https://desktop.local", kv);
  lib.setSummary({ name: "Studio", totalItems: 42, folderCount: 3, tagGroupCount: 0, readOnlyMode: false });
  assert.equal(lib.summary?.readOnlyMode, false);
  lib.setSummary({ name: "Studio", totalItems: 42, folderCount: 3, tagGroupCount: 0, readOnlyMode: true });
  assert.equal(lib.summary?.readOnlyMode, true);

  const parsedCamel = normalizeItem({ id: "ocr1", name: "Page", ext: "png", ocrText: "  Invoice #42  " });
  assert.equal(parsedCamel?.ocrText, "Invoice #42");
  const parsedSnake = normalizeItem({ id: "ocr2", name: "Page", ext: "png", ocr_text: "Receipt" });
  assert.equal(parsedSnake?.ocrText, "Receipt");
  const parsedBlank = normalizeItem({ id: "ocr3", name: "Page", ext: "png", ocrText: "   " });
  assert.equal(parsedBlank?.ocrText, undefined);
});

test("native Android/iOS safety, locked-folder workspace, and P2 UX polish are wired", () => {
  const manifest = readMobile("android/app/src/main/AndroidManifest.xml");
  assert.match(manifest, /ACCESS_MEDIA_LOCATION/);
  assert.match(manifest, /android:allowBackup="false"/);
  assert.match(manifest, /android:dataExtractionRules="@xml\/data_extraction_rules"/);
  const rules = readMobile("android/app/src/main/res/xml/data_extraction_rules.xml");
  assert.match(rules, /<exclude domain="file" path="\." \/>/);

  const camKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/CameraBackup.kt");
  assert.match(camKt, /MediaStore\.setRequireOriginal/);
  assert.match(camKt, /ACCESS_MEDIA_LOCATION/);

  const gesturesKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/WorkspaceGestures.kt");
  assert.match(gesturesKt, /findPinchHandler/);
  assert.match(gesturesKt, /fun viewScreenRect/);

  const interactionKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/Interaction.kt");
  assert.match(interactionKt, /isOccludedAt/);
  assert.match(interactionKt, /WorkspaceGestures\.viewScreenRect/);

  const presenterKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/MediaPresenter.kt");
  assert.match(presenterKt, /setHandleAudioBecomingNoisy\(true\)/);
  assert.match(presenterKt, /Lifecycle\.Event\.ON_STOP/);

  const playerKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/InlineVideoPlayer.kt");
  assert.match(playerKt, /abandonAudioFocus\(s\)/);
  assert.match(playerKt, /s\.hasAudioFocus = false/);

  const transfersKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/Transfers.kt");
  assert.match(transfersKt, /isTransientFailureMessage/);
  assert.match(transfersKt, /Result\.retry\(\)/);

  const cacheKt = readMobile("Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/OfflineCache.kt");
  assert.match(cacheKt, /filesDir, "SuzakuCache"/);

  const downloaderSwift = readMobile("Modules/SuzakuNative/ios/Downloader.swift");
  assert.match(downloaderSwift, /timeoutIntervalForResource = 4 \* 60 \* 60/);
  assert.match(downloaderSwift, /timeoutIntervalForRequest = 30/);

  const cacheSwift = readMobile("Modules/SuzakuNative/ios/OfflineCache.swift");
  assert.match(cacheSwift, /applicationSupportDirectory/);
  assert.match(cacheSwift, /isExcludedFromBackup = true/);

  const hybridSwift = readMobile("Modules/SuzakuNative/ios/HybridSuzakuNative.swift");
  assert.match(hybridSwift, /if original != nil \|\| touches\.count > 1/);

  const camSwift = readMobile("Modules/SuzakuNative/ios/CameraBackup.swift");
  assert.match(camSwift, /loadKnownTooLarge/);
  assert.match(camSwift, /value\(forKey: "fileSize"\)/);

  const workspaceTsx = readMobile("src/ui/screens/WorkspaceScreen.tsx");
  assert.match(workspaceTsx, /<LockedFolderPrompt/);
  assert.match(workspaceTsx, /blockingLockedFolder/);

  const infoTsx = readMobile("src/ui/screens/InfoScreen.tsx");
  assert.match(infoTsx, /flexShrink: 1, minWidth: 0[\s\S]*?<Label role="meta"[\s\S]*?oneLine/);
  assert.match(infoTsx, /item\.ocrText \?\? loadedOcrText/);

  const compareTsx = readMobile("src/ui/screens/CompareScreen.tsx");
  assert.match(compareTsx, /\{undo\.toast\}/);
  assert.match(compareTsx, /<HScroll/);

  const serverTsx = readMobile("src/ui/screens/ServerScreen.tsx");
  assert.match(serverTsx, /disambiguateFolderLabels/);
  assert.match(serverTsx, /profiles\.removeProfile/);
  assert.doesNotMatch(
    serverTsx.slice(serverTsx.indexOf("const toggleAlbum"), serverTsx.indexOf("const folderOptions")),
    /runPass/,
  );

  const smartTsx = readMobile("src/ui/screens/SmartFoldersScreen.tsx");
  assert.match(smartTsx, /key=\{editing \? `editor:/);

  const assistantTsx = readMobile("src/ui/screens/AssistantScreen.tsx");
  assert.match(assistantTsx, /assistantBusy && store\.stopAssistantReply/);

  const searchTsx = readMobile("src/ui/screens/SearchScreen.tsx");
  assert.match(searchTsx, /total: more \? undefined : results\.length/);
});
