import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  addLibraryItemsToBoard,
  createBoardSaveQueue,
  createEmptyBoard,
  moveBoardItem,
  nextBoardItemOpacity,
  setBoardItemOpacity,
  syncSaveBoard,
  toggleBoardItemGrayscale,
} from "../src/ui/boards.ts";
import { SuzakuApiError } from "../src/ui/api.ts";
import { foldedMenuEntries } from "../src/ui/chrome/geometry.ts";
import { parseDesktopSmartFolder } from "../src/ui/collections/presets.ts";
import { disambiguateFolderLabels } from "../src/ui/logic.ts";
import { OfflineLibrary } from "../src/ui/offline.ts";
import { normalizeItem } from "../src/ui/protocol.ts";
import { fields, smartFolder, validRefine } from "../src/ui/refine.ts";
import { classifyFilterToken, compileSearch, humanQuery } from "../src/ui/search.ts";
import { createSearchPager } from "../src/ui/searchPager.ts";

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
  assert.equal(desktopCustomOcr.supported, true);
  assert.deepEqual(desktopCustomOcr.query.searchFields, ["ocrText"]);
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
