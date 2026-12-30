import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { PhoenixClient } from "../src/ui/api.ts";
import {
  BOARD_NOTE_ITEM_ID,
  CROP_UNIT,
  DEFAULT_CULL_MARGIN_PT,
  MAX_BOARD_NAME_CHARS,
  MAX_BOARD_NOTE_CHARS,
  MAX_COORD_ABS,
  MAX_ITEM_EXTENT,
  MAX_VIEWPORT_ZOOM,
  MIN_ITEM_EXTENT,
  MIN_VIEWPORT_ZOOM,
  addLibraryItemsToBoard,
  addStickyNoteToBoard,
  autoArrangeBoardGrid,
  boardCacheKey,
  bringItemToFront,
  createEmptyBoard,
  cullBoardItems,
  demoBoards,
  fitAllViewport,
  focalZoom,
  isBoardItemCurrentlyLocked,
  isBoardItemInBounds,
  isBoardItemProtectedForCache,
  isStickyNoteItem,
  isValidBoardCrop,
  loadCachedBoards,
  mergeMoodboardsThreeWay,
  moveBoardItem,
  normalizeBoard,
  normalizeBoardDeleteReply,
  normalizeBoardItem,
  normalizeBoardSaveReply,
  normalizeBoards,
  normalizeZOrder,
  pinchFocusToCanvasPoint,
  prepareLiveBoardsForEdit,
  purgeAllCachedBoards,
  purgeCachedBoards,
  purgeLockedItemsFromCachedBoards,
  removeBoardItem,
  removeCachedBoard,
  renameBoard,
  resetViewport,
  resizeBoardItem,
  rotateBoardItem90,
  sanitizeBoardCrop,
  sanitizeBoardName,
  sanitizeBoardNote,
  sanitizeBoardsForOfflineCache,
  saveCachedBoards,
  screenToWorld,
  sendItemToBack,
  serializeBoardForSave,
  setBoardBackground,
  stripLockedBoardItems,
  syncDeleteBoard,
  syncLoadBoards,
  syncSaveBoard,
  toggleBoardItemFlipH,
  toggleBoardItemGrayscale,
  updateBoardItemNote,
  upsertCachedBoard,
  visibleWorldBounds,
  worldToScreen,
} from "../src/ui/boards.ts";
import { SuzakuApiError } from "../src/ui/protocol.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

function memoryKv() {
  const map = new Map();
  return {
    map,
    getString: (key) => map.get(key),
    set: (key, value) => {
      map.set(key, value);
    },
    remove: (key) => {
      map.delete(key);
    },
  };
}

function sampleDaemonBoard(overrides = {}) {
  return {
    id: "board-1700000-0",
    name: "Character Lighting",
    created_at_ms: 1_700_000_000_000,
    updated_at_ms: 1_700_000_005_000,
    viewport_x: -120.5,
    viewport_y: 42.25,
    viewport_zoom: 1.5,
    background_hex: "#1A1B1E",
    items: [
      {
        id: "bi-1",
        item_id: "EAGLE00001",
        x: 100,
        y: 200,
        width: 320,
        height: 240,
        z_index: 1,
        flip_h: false,
        grayscale: true,
        rotation_deg: 90,
        opacity: 0.85,
        note: "Lighting reference",
      },
      {
        id: "bi-note-1",
        item_id: BOARD_NOTE_ITEM_ID,
        x: 460,
        y: 200,
        width: 240,
        height: 160,
        z_index: 2,
        flip_h: false,
        grayscale: false,
        rotation_deg: 0,
        opacity: 1,
        note: "Warm rim light\n\tKey 3200K",
      },
    ],
    ...overrides,
  };
}

test("protocol parsing matches daemon JSON shape and tolerates unknown fields & edge cases", () => {
  const raw = sampleDaemonBoard({
    unknownFutureField: { nested: [1, 2, 3] },
    items: [
      {
        id: "bi-1",
        item_id: "ITEM01",
        x: 9_999_999,
        y: -9_999_999,
        width: 4,
        height: 500_000,
        z_index: 5,
        flip_h: true,
        grayscale: false,
        rotation_deg: 45,
        opacity: 2.5,
        note: "Line 1\r\nLine 2\x07\tOK",
        extraItemField: "ignored",
      },
      // Duplicate placement ID should be skipped
      {
        id: "bi-1",
        item_id: "ITEM02",
        x: 0,
        y: 0,
        width: 100,
        height: 100,
      },
      // Invalid placement ID should be skipped
      {
        id: "../escape",
        item_id: "ITEM03",
        x: 0,
        y: 0,
        width: 100,
        height: 100,
      },
    ],
  });

  const parsed = normalizeBoards([
    raw,
    { id: "bad/id", name: "Invalid" },
    { id: "empty-board", name: "  Empty Board  ", viewport_zoom: 0, background_hex: "not-a-hex" },
  ]);

  assert.equal(parsed.length, 2);

  const first = parsed[0];
  assert.equal(first.id, "board-1700000-0");
  assert.equal(first.name, "Character Lighting");
  assert.equal(first.viewport_zoom, 1.5);
  assert.equal(first.background_hex, "#1A1B1E");
  assert.equal(first.items.length, 1);
  assert.equal(first.items[0].x, MAX_COORD_ABS);
  assert.equal(first.items[0].y, -MAX_COORD_ABS);
  assert.equal(first.items[0].width, MIN_ITEM_EXTENT);
  assert.equal(first.items[0].height, MAX_ITEM_EXTENT);
  assert.equal(first.items[0].opacity, 1);
  assert.equal(first.items[0].note, "Line 1\nLine 2\tOK");

  const empty = parsed[1];
  assert.equal(empty.id, "empty-board");
  assert.equal(empty.name, "Empty Board");
  assert.equal(empty.viewport_zoom, 1);
  assert.equal(empty.background_hex, undefined);
  assert.deepEqual(empty.items, []);

  // Serialization strips unknown fields and validates cleanly
  const serialized = serializeBoardForSave(first);
  assert.equal("unknownFutureField" in serialized, false);
  assert.equal(serialized.background_hex, "#1A1B1E");
  assert.equal(Array.isArray(serialized.items), true);
  assert.equal(serialized.items.length, 1);

  // New board with empty id serializes cleanly so daemon assigns fresh board-* ID
  const fresh = createEmptyBoard("  New Study\x00  ");
  assert.equal(fresh.id, "");
  assert.equal(fresh.name, "New Study");
  const serializedFresh = serializeBoardForSave(fresh);
  assert.equal(serializedFresh.id, "");
  assert.equal(serializedFresh.name, "New Study");

  // Save / delete reply normalizers
  const savedReply = normalizeBoardSaveReply({ board: sampleDaemonBoard() });
  assert.equal(savedReply.id, "board-1700000-0");
  const deletedReply = normalizeBoardDeleteReply({ deleted: sampleDaemonBoard(), undoable: false });
  assert.equal(deletedReply.deleted?.id, "board-1700000-0");
  assert.equal(deletedReply.undoable, false);

  // Unicode truncation bounds & C1 control characters (0x80..=0x9F)
  assert.equal(Array.from(sanitizeBoardName("a".repeat(200))).length, MAX_BOARD_NAME_CHARS);
  assert.equal(Array.from(sanitizeBoardNote("x".repeat(3000)) ?? "").length, MAX_BOARD_NOTE_CHARS);
  assert.equal(sanitizeBoardNote("   \r\n  "), undefined);
  assert.equal(sanitizeBoardName("Study\u0085Next\u009F"), "Study Next");
  assert.equal(sanitizeBoardNote("Line1\u0080\nLine2\u009B\tOK"), "Line1\nLine2\tOK");
});

test("locked-folder privacy strips protected items while keeping sticky notes and offline cache purges cleanly", () => {
  const kv = memoryKv();
  const libA = "http://192.168.1.10:41595";
  const libB = "http://192.168.1.20:41595";
  const lockedSet = new Set(["LOCKED_1", "LOCKED_2"]);
  const isProtected = (itemId) => lockedSet.has(itemId);

  const board = normalizeBoard(
    sampleDaemonBoard({
      items: [
        { id: "bi-pub", item_id: "PUBLIC_1", x: 0, y: 0, width: 200, height: 200, z_index: 1 },
        { id: "bi-sec", item_id: "LOCKED_1", x: 220, y: 0, width: 200, height: 200, z_index: 2 },
        { id: "bi-note", item_id: BOARD_NOTE_ITEM_ID, x: 0, y: 240, width: 240, height: 160, z_index: 3, note: "Keep me" },
      ],
    }),
  );
  assert.ok(board);

  // Strip helper drops locked library items but preserves sticky notes
  const stripped = stripLockedBoardItems(board, isProtected);
  assert.deepEqual(
    stripped.items.map((i) => i.item_id),
    ["PUBLIC_1", BOARD_NOTE_ITEM_ID],
  );
  assert.equal(isStickyNoteItem(stripped.items[1]), true);

  // Offline cache refuses to persist protected items
  const cachedA = saveCachedBoards(libA, [board], isProtected, kv);
  assert.equal(cachedA[0].items.length, 2);
  const rawStored = kv.getString(boardCacheKey(libA)) ?? "";
  assert.equal(rawStored.includes("LOCKED_1"), false);
  assert.equal(rawStored.includes("PUBLIC_1"), true);

  // Round-trip load + upsert + remove
  assert.equal(loadCachedBoards(libA, kv).length, 1);
  const board2 = createEmptyBoard("Second Board", 1_700_000_010_000, "board-2");
  upsertCachedBoard(libA, board2, isProtected, kv);
  assert.deepEqual(
    loadCachedBoards(libA, kv).map((b) => b.id),
    ["board-1700000-0", "board-2"],
  );
  removeCachedBoard(libA, "board-2", kv);
  assert.deepEqual(
    loadCachedBoards(libA, kv).map((b) => b.id),
    ["board-1700000-0"],
  );

  // Library isolation (libB is separate)
  saveCachedBoards(libB, [board2], undefined, kv);
  assert.equal(loadCachedBoards(libB, kv).length, 1);
  assert.equal(loadCachedBoards(libB, kv)[0].id, "board-2");

  // Newly locked folder purges existing cached items
  const newlyLocked = (itemId) => itemId === "PUBLIC_1";
  purgeLockedItemsFromCachedBoards(libA, newlyLocked, kv);
  assert.deepEqual(
    loadCachedBoards(libA, kv)[0].items.map((i) => i.item_id),
    [BOARD_NOTE_ITEM_ID],
  );

  // Purge on library switch / folder lock clears only target library
  purgeCachedBoards(libA, kv);
  assert.deepEqual(loadCachedBoards(libA, kv), []);
  assert.equal(loadCachedBoards(libB, kv).length, 1);

  // Purge all clears every library cache
  purgeAllCachedBoards(kv);
  assert.deepEqual(loadCachedBoards(libB, kv), []);

  // Corrupt / unsupported schema cache returns empty safely
  kv.set(boardCacheKey(libA), JSON.stringify({ version: 99, boards: [board] }));
  assert.deepEqual(loadCachedBoards(libA, kv), []);
  kv.set(boardCacheKey(libA), "{not valid json");
  assert.deepEqual(loadCachedBoards(libA, kv), []);

  // Sanitize helper preserves input when no predicate is given
  assert.equal(sanitizeBoardsForOfflineCache([board]).length, 1);
});

test("canvas geometry helpers: world/screen round-trip, focalZoom, and fitAllViewport", () => {
  const vp = { x: -120, y: 45, zoom: 1.5 };
  const screen = worldToScreen(100, 200, vp);
  const back = screenToWorld(screen.x, screen.y, vp);
  assert.ok(Math.abs(back.x - 100) < 1e-6);
  assert.ok(Math.abs(back.y - 200) < 1e-6);

  // Focal zoom keeps world point under focus screen pixel fixed
  const focus = { x: 180, y: 240 };
  const worldBefore = screenToWorld(focus.x, focus.y, vp);
  const zoomed = focalZoom(vp, 2.0, focus);
  assert.equal(zoomed.zoom, 3.0);
  const worldAfter = screenToWorld(focus.x, focus.y, zoomed);
  assert.ok(Math.abs(worldAfter.x - worldBefore.x) < 1e-4);
  assert.ok(Math.abs(worldAfter.y - worldBefore.y) < 1e-4);

  // Clamping at min/max zoom
  assert.equal(focalZoom(vp, 1000, focus).zoom, MAX_VIEWPORT_ZOOM);
  assert.equal(focalZoom(vp, 0.0001, focus).zoom, MIN_VIEWPORT_ZOOM);

  // Fit all centers items inside canvas with padding
  const board = normalizeBoard(sampleDaemonBoard());
  assert.ok(board);
  const fitted = fitAllViewport(board.items, 400, 600, 40);
  assert.ok(fitted.zoom > 0 && fitted.zoom <= 4);
  const topLeft = worldToScreen(100, 200, fitted);
  const bottomRight = worldToScreen(700, 440, fitted);
  assert.ok(topLeft.x >= 39 && bottomRight.x <= 361);
  assert.ok(topLeft.y >= 39 && bottomRight.y <= 561);

  assert.deepEqual(fitAllViewport([], 400, 600), resetViewport());
});

test("board mutations: add items, sticky notes, move/snap, resize, z-order, transforms, auto-arrange", () => {
  let board = createEmptyBoard("Reference Wall", 1000, "board-1");
  board = renameBoard(board, "  Lighting Wall  ", 1100);
  assert.equal(board.name, "Lighting Wall");

  board = setBoardBackground(board, "#141518", 1200);
  assert.equal(board.background_hex, "#141518");
  board = setBoardBackground(board, "bad-hex", 1201);
  assert.equal(board.background_hex, "#141518");
  board = setBoardBackground(board, null, 1202);
  assert.equal(board.background_hex, undefined);

  // Add library items preserving aspect ratios
  board = addLibraryItemsToBoard(
    board,
    [
      { id: "IMG_WIDE", width: 1600, height: 800 },
      { id: "IMG_TALL", width: 600, height: 1200 },
    ],
    { x: 0, y: 0 },
    2000,
  );
  assert.equal(board.items.length, 2);
  assert.equal(board.items[0].width, 560);
  assert.equal(board.items[0].height, 280);
  assert.equal(board.items[1].width, 140);
  assert.equal(board.items[1].height, 280);

  // Add sticky note
  board = addStickyNoteToBoard(board, "Key mood note", { x: 50, y: 50 }, 2100);
  assert.equal(board.items.length, 3);
  const noteCard = board.items[2];
  assert.equal(isStickyNoteItem(noteCard), true);
  assert.equal(noteCard.note, "Key mood note");

  // Move with grid snap and coordinate clamp
  const firstId = board.items[0].id;
  board = moveBoardItem(board, firstId, 113, 227, 16, 2200);
  assert.equal(board.items[0].x, 112);
  assert.equal(board.items[0].y, 224);

  board = moveBoardItem(board, firstId, 9_999_999, -9_999_999, 0, 2201);
  assert.equal(board.items[0].x, MAX_COORD_ABS);
  assert.equal(board.items[0].y, -MAX_COORD_ABS);

  // Resize with clamping
  board = resizeBoardItem(board, firstId, 5, 200_000, 2202);
  assert.equal(board.items[0].width, MIN_ITEM_EXTENT);
  assert.equal(board.items[0].height, MAX_ITEM_EXTENT);

  // Z-order: bring first to front, then send back
  board = bringItemToFront(board, firstId, 2300);
  const maxZ = Math.max(...board.items.map((i) => i.z_index));
  assert.equal(board.items.find((i) => i.id === firstId)?.z_index, maxZ);

  board = sendItemToBack(board, firstId, 2301);
  assert.equal(board.items.find((i) => i.id === firstId)?.z_index, 1);

  const normalized = normalizeZOrder(board.items);
  assert.deepEqual(
    normalized.map((i) => i.z_index).sort((a, b) => a - b),
    [1, 2, 3],
  );

  // Transforms: flip, grayscale, rotate
  board = toggleBoardItemFlipH(board, firstId, 2400);
  board = toggleBoardItemGrayscale(board, firstId, 2401);
  board = rotateBoardItem90(board, firstId, 90, 2402);
  const transformed = board.items.find((i) => i.id === firstId);
  assert.equal(transformed?.flip_h, true);
  assert.equal(transformed?.grayscale, true);
  assert.equal(transformed?.rotation_deg, 90);

  // Edit caption on image card, then clear caption (card stays)
  board = updateBoardItemNote(board, firstId, "Focal silhouette", 2500);
  assert.equal(board.items.find((i) => i.id === firstId)?.note, "Focal silhouette");
  board = updateBoardItemNote(board, firstId, "   ", 2501);
  assert.equal(board.items.find((i) => i.id === firstId)?.note, undefined);
  assert.equal(board.items.length, 3);

  // Clearing a standalone sticky note removes it
  board = updateBoardItemNote(board, noteCard.id, "", 2502);
  assert.equal(board.items.length, 2);

  // Auto-arrange resets rotation and lays out items cleanly
  board = autoArrangeBoardGrid(board, 280, 24, 2600);
  assert.equal(board.items[0].x, 0);
  assert.equal(board.items[0].y, 0);
  assert.equal(board.items[0].rotation_deg, 0);
  assert.ok(board.items[1].x > 0);

  // Remove placement
  board = removeBoardItem(board, firstId, 2700);
  assert.equal(board.items.length, 1);

  // Demo boards helper seeds sample moodboard
  const seeded = demoBoards([
    { id: "d1", name: "Demo 1", ext: "jpg", kind: "image", size: 100, width: 1200, height: 800, star: 5, tags: [], folders: [], url: "", annotation: "", palettes: [], favourite: false, seen: true },
  ]);
  assert.equal(seeded.length, 1);
  assert.equal(seeded[0].items.length, 2);
});

test("PhoenixClient board endpoints send device identity headers and surface 423 Read-Only Mode & 403 locked errors", async () => {
  const originalFetch = globalThis.fetch;
  const calls = [];
  let nextResponse = { status: 200, ok: true, json: async () => ({ status: "success", data: [] }) };

  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), init });
    return nextResponse;
  };

  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "test-token");

    // 1. GET /api/board/list
    nextResponse = {
      status: 200,
      ok: true,
      json: async () => ({ status: "success", data: [sampleDaemonBoard()] }),
    };
    const listed = await client.boards();
    assert.equal(listed.length, 1);
    assert.equal(listed[0].id, "board-1700000-0");
    assert.equal(calls[0].url, "http://127.0.0.1:41595/api/board/list");
    assert.equal(calls[0].init.method, "GET");
    assert.equal(calls[0].init.headers["Authorization"], "Bearer test-token");
    assert.ok(typeof calls[0].init.headers["X-Suzaku-Device-Id"] === "string");
    assert.ok(typeof calls[0].init.headers["X-Suzaku-Device-Name"] === "string");

    // 2. POST /api/board/save
    const savedBoard = sampleDaemonBoard({ name: "Renamed Lighting" });
    nextResponse = {
      status: 200,
      ok: true,
      json: async () => ({ status: "success", data: { board: savedBoard } }),
    };
    const saved = await client.saveBoard(normalizeBoard(savedBoard));
    assert.equal(saved.name, "Renamed Lighting");
    assert.equal(calls[1].url, "http://127.0.0.1:41595/api/board/save");
    assert.equal(calls[1].init.method, "POST");
    const sentBody = JSON.parse(calls[1].init.body);
    assert.equal(sentBody.board.name, "Renamed Lighting");

    // 3. POST /api/board/save -> 423 Locked (Read-Only Mode)
    nextResponse = {
      status: 423,
      ok: false,
      json: async () => ({ status: "error", error: "Read-Only Mode is active" }),
    };
    await assert.rejects(
      () => client.saveBoard(normalizeBoard(savedBoard)),
      (err) => err instanceof SuzakuApiError && err.status === 423,
    );

    // 4. POST /api/board/delete -> 403 Forbidden (locked folder item)
    nextResponse = {
      status: 403,
      ok: false,
      json: async () => ({ status: "error", error: "password-locked folder" }),
    };
    await assert.rejects(
      () => client.deleteBoard("board-1700000-0"),
      (err) => err instanceof SuzakuApiError && err.status === 403,
    );

    // 5. POST /api/board/delete -> 200 success
    nextResponse = {
      status: 200,
      ok: true,
      json: async () => ({ status: "success", data: { deleted: savedBoard, undoable: false } }),
    };
    const deleted = await client.deleteBoard("board-1700000-0");
    assert.equal(deleted.deleted?.id, "board-1700000-0");
    assert.equal(deleted.undoable, false);
    assert.equal(calls[4].url, "http://127.0.0.1:41595/api/board/delete");
    assert.deepEqual(JSON.parse(calls[4].init.body), { id: "board-1700000-0" });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("sync helpers enforce Read-Only Mode 423, offline browsing, and locked-folder 403 without corrupting cache", async () => {
  const kv = memoryKv();
  const libKey = "http://desktop.local:41595";
  const board = normalizeBoard(sampleDaemonBoard());
  assert.ok(board);

  // Online load populates offline cache (stripping protected items)
  const loadedOnline = await syncLoadBoards({
    libraryKey: libKey,
    demoMode: false,
    online: true,
    client: { boards: async () => [board] },
    isProtectedItemId: (id) => id === "EAGLE00001",
    kv,
  });
  assert.equal(loadedOnline.fromCache, false);
  assert.equal(loadedOnline.boards.length, 1);
  // Cached version stripped EAGLE00001, keeping only sticky note
  assert.deepEqual(
    loadCachedBoards(libKey, kv)[0].items.map((i) => i.item_id),
    [BOARD_NOTE_ITEM_ID],
  );

  // Offline load serves sanitized cached boards
  const loadedOffline = await syncLoadBoards({
    libraryKey: libKey,
    demoMode: false,
    online: false,
    client: null,
    kv,
  });
  assert.equal(loadedOffline.fromCache, true);
  assert.equal(loadedOffline.boards.length, 1);

  // Offline save is cleanly blocked without mutating cache
  const offlineSave = await syncSaveBoard({
    board: renameBoard(board, "Should Not Save"),
    libraryKey: libKey,
    demoMode: false,
    online: false,
    readOnlyMode: false,
    client: null,
    kv,
  });
  assert.equal(offlineSave.ok, false);
  assert.equal(offlineSave.offline, true);
  assert.equal(loadCachedBoards(libKey, kv)[0].name, "Character Lighting");

  // Pre-flight Read-Only Mode blocks save & delete without calling server
  let calledServer = false;
  const preflightSave = await syncSaveBoard({
    board: renameBoard(board, "Blocked"),
    libraryKey: libKey,
    demoMode: false,
    online: true,
    readOnlyMode: true,
    client: {
      saveBoard: async () => {
        calledServer = true;
        return board;
      },
    },
    kv,
  });
  assert.equal(preflightSave.ok, false);
  assert.equal(preflightSave.readOnly, true);
  assert.equal(calledServer, false);

  // Server 423 Read-Only Mode triggers onReadOnly and keeps cache intact
  let latchedReadOnly = false;
  const serverReadOnlySave = await syncSaveBoard({
    board: renameBoard(board, "Blocked By 423"),
    libraryKey: libKey,
    demoMode: false,
    online: true,
    readOnlyMode: false,
    client: {
      saveBoard: async () => {
        throw new SuzakuApiError("Read-Only Mode is on", 423);
      },
    },
    kv,
    onReadOnly: () => {
      latchedReadOnly = true;
    },
  });
  assert.equal(serverReadOnlySave.ok, false);
  assert.equal(serverReadOnlySave.readOnly, true);
  assert.equal(latchedReadOnly, true);
  assert.equal(loadCachedBoards(libKey, kv)[0].name, "Character Lighting");

  // Server 423 on delete triggers onReadOnly and preserves cached board
  latchedReadOnly = false;
  const serverReadOnlyDelete = await syncDeleteBoard({
    boardId: board.id,
    libraryKey: libKey,
    demoMode: false,
    online: true,
    readOnlyMode: false,
    client: {
      deleteBoard: async () => {
        throw new SuzakuApiError("Read-Only Mode is on", 423);
      },
    },
    kv,
    onReadOnly: () => {
      latchedReadOnly = true;
    },
  });
  assert.equal(serverReadOnlyDelete.ok, false);
  assert.equal(serverReadOnlyDelete.readOnly, true);
  assert.equal(latchedReadOnly, true);
  assert.equal(loadCachedBoards(libKey, kv).length, 1);

  // Server 403 locked-folder delete refuses cleanly
  const lockedDelete = await syncDeleteBoard({
    boardId: board.id,
    libraryKey: libKey,
    demoMode: false,
    online: true,
    readOnlyMode: false,
    client: {
      deleteBoard: async () => {
        throw new SuzakuApiError("password-locked folder", 403);
      },
    },
    kv,
  });
  assert.equal(lockedDelete.ok, false);
  assert.equal(lockedDelete.lockedFolder, true);
  assert.equal(loadCachedBoards(libKey, kv).length, 1);
});

test("pinchFocusToCanvasPoint offsets center-relative native pinch coordinates onto top-left canvas origin", () => {
  const canvas = { width: 400, height: 600 };
  // Native center (0, 0) maps to canvas center (200, 300)
  assert.deepEqual(pinchFocusToCanvasPoint({ x: 0, y: 0 }, canvas), { x: 200, y: 300 });
  // Negative and positive offsets shift relative to canvas center
  assert.deepEqual(pinchFocusToCanvasPoint({ x: -50, y: 75 }, canvas), { x: 150, y: 375 });

  // Focal zoom around center-relative pinch point keeps the exact world point under fingers fixed
  const vp = { x: -100, y: 50, zoom: 1.25 };
  const focus = pinchFocusToCanvasPoint({ x: 60, y: -40 }, canvas);
  const worldBefore = screenToWorld(focus.x, focus.y, vp);
  const zoomed = focalZoom(vp, 1.8, focus);
  const worldAfter = screenToWorld(focus.x, focus.y, zoomed);
  assert.ok(Math.abs(worldAfter.x - worldBefore.x) < 1e-4);
  assert.ok(Math.abs(worldAfter.y - worldBefore.y) < 1e-4);
});

test("protected-for-cache vs currently-locked separation avoids poisoning unpaged public items and shows unlocked vault items", () => {
  const protectedFolders = new Set(["vault-1"]);
  const unlockedState = new Set(); // vault-1 is password-protected, currently UNLOCKED
  const lockedState = new Set(["vault-1"]); // vault-1 is currently LOCKED

  const loadedItems = new Map([
    ["PUB_LOADED", { folders: ["public-1"] }],
    ["VAULT_ITEM", { folders: ["vault-1"] }],
  ]);
  const resolveItem = (id) => loadedItems.get(id);
  const seenProtected = new Map([["VAULT_UNPAGED", new Set(["vault-1"])]]);

  // 1. Offline disk-cache predicate fails closed for unpaged items without mutating any map
  assert.equal(isBoardItemProtectedForCache("PUB_LOADED", protectedFolders, resolveItem), false);
  assert.equal(isBoardItemProtectedForCache("VAULT_ITEM", protectedFolders, resolveItem), true);
  assert.equal(isBoardItemProtectedForCache("PUB_UNPAGED", protectedFolders, resolveItem), true);
  // Once PUB_UNPAGED finishes paging in as public, cache check immediately returns false (never poisoned!)
  loadedItems.set("PUB_UNPAGED", { folders: ["public-1"] });
  assert.equal(isBoardItemProtectedForCache("PUB_UNPAGED", protectedFolders, resolveItem), false);

  // 2. In-memory visibility predicate gates strictly on currently LOCKED folders:
  // When vault-1 is UNLOCKED, VAULT_ITEM stays visible on canvas/preview/Viewer/picker
  assert.equal(isBoardItemCurrentlyLocked("VAULT_ITEM", unlockedState, resolveItem, seenProtected), false);
  assert.equal(isBoardItemCurrentlyLocked("VAULT_UNPAGED", unlockedState, resolveItem, seenProtected), false);
  // When vault-1 is LOCKED, both loaded and tracked vault items are hidden while public items stay visible
  assert.equal(isBoardItemCurrentlyLocked("VAULT_ITEM", lockedState, resolveItem, seenProtected), true);
  assert.equal(isBoardItemCurrentlyLocked("VAULT_UNPAGED", lockedState, resolveItem, seenProtected), true);
  assert.equal(isBoardItemCurrentlyLocked("PUB_LOADED", lockedState, resolveItem, seenProtected), false);
  assert.equal(isBoardItemCurrentlyLocked("PUB_UNPAGED", lockedState, resolveItem, seenProtected), false);
});

test("prepareLiveBoardsForEdit forces live refresh online and refuses stale offline caches before mutation", async () => {
  const staleCached = [normalizeBoard(sampleDaemonBoard({ name: "Stale Offline Copy" }))];
  const freshServer = [normalizeBoard(sampleDaemonBoard({ name: "Fresh Server Copy" }))];

  // Read-Only Mode refuses immediately without refreshing
  let refreshed = false;
  const ro = await prepareLiveBoardsForEdit({
    demoMode: false,
    readOnlyMode: true,
    currentBoards: staleCached,
    refreshLive: async () => {
      refreshed = true;
      return { boards: freshServer, fromCache: false };
    },
  });
  assert.equal(ro.ok, false);
  assert.equal(ro.readOnly, true);
  assert.equal(refreshed, false);

  // When server refresh falls back to cache (offline/network failure), refuse mutation so stale cache never overwrites boards.json
  const offlineFallback = await prepareLiveBoardsForEdit({
    demoMode: false,
    readOnlyMode: false,
    currentBoards: staleCached,
    refreshLive: async () => ({ boards: staleCached, fromCache: true }),
  });
  assert.equal(offlineFallback.ok, false);
  assert.equal(offlineFallback.offline, true);
  assert.deepEqual(offlineFallback.boards, []);

  // Online live refresh returns fresh server boards (never stale currentBoards)
  const live = await prepareLiveBoardsForEdit({
    demoMode: false,
    readOnlyMode: false,
    currentBoards: staleCached,
    refreshLive: async () => ({ boards: freshServer, fromCache: false }),
  });
  assert.equal(live.ok, true);
  assert.equal(live.boards[0].name, "Fresh Server Copy");
});

test("moodboard navigation, Viewer, ActionDrawer, store lifecycle, and canvas guards stay wired cleanly", () => {
  const readUi = (rel) => fs.readFileSync(path.resolve(__dirname, "../src/ui", rel), "utf8");
  const sidebar = readUi("chrome/Sidebar.tsx");
  const workspace = readUi("screens/WorkspaceScreen.tsx");
  const utilities = readUi("workspace/utilities.tsx");
  const viewer = readUi("screens/ViewerScreen.tsx");
  const drawer = readUi("screens/ActionDrawer.tsx");
  const boardsScreen = readUi("screens/BoardsScreen.tsx");
  const storeSrc = readUi("store.tsx");

  assert.match(sidebar, /destination: "boards"/);
  assert.match(sidebar, /section\("boards"\)/);
  assert.match(sidebar, /activeDestination === "board:" \+ board\.id/);
  assert.match(workspace, /boards: "nav\.boards"/);
  assert.match(workspace, /boardNavSeq/);
  assert.match(utilities, /boards: BoardsBody/);
  assert.match(viewer, /t\("boards\.add_to_board"\)/);
  assert.match(viewer, /prepareBoardsForEdit/);
  assert.match(drawer, /t\("boards\.add_to_board"\)/);
  assert.match(drawer, /prepareBoardsForEdit/);
  assert.match(boardsScreen, /setPinchHandler/);
  assert.match(boardsScreen, /pinchFocusToCanvasPoint/);
  assert.match(boardsScreen, /PanGestureRecognizer/);
  assert.match(boardsScreen, /fitAllViewport/);
  assert.match(boardsScreen, /cullBoardItems/);
  assert.match(boardsScreen, /const BoardCanvasCard = memo\(/);
  assert.match(boardsScreen, /const BoardCardContent = memo\(/);
  assert.match(boardsScreen, /openViewer/);
  assert.match(boardsScreen, /fullResolution=\{false\}/);
  assert.match(boardsScreen, /store\.isItemLocked/);
  // Card removal button uses clear non-destructive "Remove from Board" label & neutral styling (not red "Delete")
  const removeBlockMatch = boardsScreen.match(
    /label=\{t\("boards\.remove_from_board"\)\}[\s\S]*?<\/Tap>/,
  );
  assert.ok(removeBlockMatch, "expected card removal button in BoardsScreen");
  assert.match(removeBlockMatch[0], /\{t\("boards\.remove_from_board"\)\}/);
  assert.doesNotMatch(removeBlockMatch[0], /common\.delete/);
  assert.doesNotMatch(removeBlockMatch[0], /palette\.danger/);
  assert.doesNotMatch(removeBlockMatch[0], /name="trash"/);
  assert.match(storeSrc, /isBoardItemProtectedForDisk/);
  assert.match(storeSrc, /onPurgeBoards:\s*purgeCachedBoards/);
  assert.match(storeSrc, /latchIfReadOnlyResult/);
});

test("viewport culling computes world bounds across pan/zoom states and retains selected or dragging cards", () => {
  const canvas = { width: 400, height: 600 };

  // Default zoom = 1.0 with default screen-space overscan margin
  const baseBounds = visibleWorldBounds({ x: 0, y: 0, zoom: 1 }, canvas);
  assert.deepEqual(baseBounds, {
    minX: -DEFAULT_CULL_MARGIN_PT,
    minY: -DEFAULT_CULL_MARGIN_PT,
    maxX: 400 + DEFAULT_CULL_MARGIN_PT,
    maxY: 600 + DEFAULT_CULL_MARGIN_PT,
  });

  // Zoomed in (2x): world-space visible span and overscan shrink by 2x
  const zoomedIn = visibleWorldBounds({ x: 100, y: -50, zoom: 2 }, canvas, 100);
  assert.deepEqual(zoomedIn, {
    minX: 50,
    minY: -100,
    maxX: 350,
    maxY: 300,
  });

  // Zoomed out (0.25x): world-space visible span and overscan expand by 4x
  const zoomedOut = visibleWorldBounds({ x: -200, y: 100, zoom: 0.25 }, canvas, 100);
  assert.deepEqual(zoomedOut, {
    minX: -600,
    minY: -300,
    maxX: 1800,
    maxY: 2900,
  });

  // Edge / corner intersection checks with zero margin
  const exact = visibleWorldBounds({ x: 0, y: 0, zoom: 1 }, canvas, 0);
  assert.equal(isBoardItemInBounds({ x: -200, y: 0, width: 200, height: 100 }, exact), true); // touches left edge
  assert.equal(isBoardItemInBounds({ x: -201, y: 0, width: 200, height: 100 }, exact), false); // strictly left
  assert.equal(isBoardItemInBounds({ x: 401, y: 0, width: 100, height: 100 }, exact), false); // strictly right
  assert.equal(isBoardItemInBounds({ x: 0, y: -101, width: 100, height: 100 }, exact), false); // strictly above
  assert.equal(isBoardItemInBounds({ x: 0, y: 601, width: 100, height: 100 }, exact), false); // strictly below
  assert.equal(isBoardItemInBounds({ x: -500, y: -500, width: 2000, height: 2000 }, exact), true); // spans viewport

  // 500-card grid laid out across world space: culling mounts only a small visible window
  const placements = Array.from({ length: 500 }, (_, i) => {
    const col = i % 25;
    const row = Math.floor(i / 25);
    return {
      id: `bi-${i}`,
      item_id: `ITEM-${i}`,
      x: col * 300,
      y: row * 300,
      width: 240,
      height: 240,
      z_index: i + 1,
      flip_h: false,
      grayscale: false,
      rotation_deg: 0,
      opacity: 1,
    };
  });

  const nearOrigin = cullBoardItems(placements, { x: 0, y: 0, zoom: 1 }, canvas, { marginPt: 160 });
  assert.ok(nearOrigin.length > 0 && nearOrigin.length < 30, `expected small culled set, got ${nearOrigin.length}`);
  assert.equal(nearOrigin[0].id, "bi-0");
  // Preserves ascending z_index order
  for (let i = 1; i < nearOrigin.length; i += 1) {
    assert.ok(nearOrigin[i].z_index > nearOrigin[i - 1].z_index);
  }

  // Panning far across the canvas shifts the culled subset to cards near the panned region
  const panned = cullBoardItems(placements, { x: 3000, y: 2400, zoom: 1 }, canvas, { marginPt: 100 });
  assert.ok(panned.length > 0 && panned.length < 30);
  assert.equal(panned.some((p) => p.id === "bi-0"), false);
  assert.equal(panned.some((p) => p.x === 3000 && p.y === 2400), true);

  // Zooming in reduces visible count; zooming out increases it
  const tight = cullBoardItems(placements, { x: 3000, y: 2400, zoom: 2.5 }, canvas, { marginPt: 100 });
  const wide = cullBoardItems(placements, { x: 3000, y: 2400, zoom: 0.25 }, canvas, { marginPt: 100 });
  assert.ok(tight.length <= panned.length);
  assert.ok(wide.length > panned.length);

  // Selected and actively dragging cards stay mounted even when scrolled completely offscreen
  const farOffscreenSelected = "bi-499";
  const farOffscreenDragging = "bi-0";
  const kept = cullBoardItems(placements, { x: 3000, y: 2400, zoom: 1 }, canvas, {
    marginPt: 100,
    keepIds: [farOffscreenSelected, farOffscreenDragging, null, undefined],
  });
  assert.equal(kept.some((p) => p.id === farOffscreenSelected), true);
  assert.equal(kept.some((p) => p.id === farOffscreenDragging), true);
  assert.equal(kept[0].id, farOffscreenDragging);
  assert.equal(kept[kept.length - 1].id, farOffscreenSelected);

  // Empty list short-circuits cleanly
  assert.deepEqual(cullBoardItems([], { x: 0, y: 0, zoom: 1 }, canvas), []);
});

test("board item crop normalizes, validates, round-trips through save, and survives 3-way conflict merge", () => {
  const validCrop = { x: 8_192, y: 4_096, w: 32_768, h: 49_152 };
  assert.equal(isValidBoardCrop(validCrop), true);
  assert.equal(isValidBoardCrop({ x: 0, y: 0, w: 0, h: 100 }), false);
  assert.equal(isValidBoardCrop({ x: 0, y: 0, w: 100, h: 0 }), false);
  assert.equal(isValidBoardCrop({ x: 40_000, y: 0, w: 30_000, h: 100 }), false);
  assert.equal(isValidBoardCrop({ x: -1, y: 0, w: 100, h: 100 }), false);
  assert.equal(isValidBoardCrop({ x: 1.5, y: 0, w: 100, h: 100 }), false);

  // Full-frame crop and sticky-note crops normalize to undefined.
  assert.equal(sanitizeBoardCrop({ x: 0, y: 0, w: CROP_UNIT, h: CROP_UNIT }, false), undefined);
  assert.equal(sanitizeBoardCrop(validCrop, true), undefined);
  assert.deepEqual(sanitizeBoardCrop(validCrop, false), validCrop);

  // Normalization preserves valid crop on images, drops invalid/sticky crops, and omits when absent.
  const imgWithCrop = normalizeBoardItem({
    id: "bi-crop",
    item_id: "EAGLE00001",
    x: 10,
    y: 20,
    width: 300,
    height: 200,
    crop: validCrop,
  });
  assert.ok(imgWithCrop);
  assert.deepEqual(imgWithCrop.crop, validCrop);

  const imgNoCrop = normalizeBoardItem({
    id: "bi-plain",
    item_id: "EAGLE00002",
    x: 10,
    y: 20,
    width: 300,
    height: 200,
  });
  assert.ok(imgNoCrop);
  assert.equal("crop" in imgNoCrop, false);

  const stickyWithBadCrop = normalizeBoardItem({
    id: "bi-note",
    item_id: BOARD_NOTE_ITEM_ID,
    x: 10,
    y: 20,
    width: 240,
    height: 160,
    note: "Note",
    crop: validCrop,
  });
  assert.ok(stickyWithBadCrop);
  assert.equal("crop" in stickyWithBadCrop, false);

  const imgBadCrop = normalizeBoardItem({
    id: "bi-bad",
    item_id: "EAGLE00003",
    x: 10,
    y: 20,
    width: 300,
    height: 200,
    crop: { x: 50_000, y: 0, w: 30_000, h: 10_000 },
  });
  assert.ok(imgBadCrop);
  assert.equal("crop" in imgBadCrop, false);

  // Mobile mutations and serializeBoardForSave preserve desktop crop intact.
  const baseBoard = normalizeBoard(
    sampleDaemonBoard({
      items: [
        {
          id: "bi-1",
          item_id: "EAGLE00001",
          x: 100,
          y: 200,
          width: 320,
          height: 240,
          z_index: 1,
          flip_h: false,
          grayscale: false,
          rotation_deg: 0,
          opacity: 1,
          crop: validCrop,
        },
      ],
    }),
  );
  assert.ok(baseBoard);
  const moved = moveBoardItem(baseBoard, "bi-1", 180, 260, 0, 1_700_000_010_000);
  const flipped = toggleBoardItemFlipH(moved, "bi-1", 1_700_000_011_000);
  assert.deepEqual(flipped.items[0].crop, validCrop);
  const payload = serializeBoardForSave(flipped);
  assert.deepEqual(payload.items[0].crop, validCrop);

  // 3-way conflict merge:
  // 1) Base has no crop; mobile moves card while desktop crops card -> merged keeps both!
  const uncroppedBase = normalizeBoard(
    sampleDaemonBoard({
      updated_at_ms: 1000,
      items: [
        {
          id: "bi-1",
          item_id: "EAGLE00001",
          x: 100,
          y: 200,
          width: 320,
          height: 240,
          z_index: 1,
          flip_h: false,
          grayscale: false,
          rotation_deg: 0,
          opacity: 1,
        },
      ],
    }),
  );
  assert.ok(uncroppedBase);
  const mobileMoved = moveBoardItem(uncroppedBase, "bi-1", 250, 300, 0, 1005);
  const desktopCropped = {
    ...uncroppedBase,
    updated_at_ms: 1010,
    items: [
      {
        ...uncroppedBase.items[0],
        width: 160,
        height: 180,
        crop: validCrop,
      },
    ],
  };
  const mergedAddCrop = mergeMoodboardsThreeWay(uncroppedBase, mobileMoved, desktopCropped);
  assert.equal(mergedAddCrop.items[0].x, 250);
  assert.equal(mergedAddCrop.items[0].y, 300);
  assert.equal(mergedAddCrop.items[0].width, 160);
  assert.equal(mergedAddCrop.items[0].height, 180);
  assert.deepEqual(mergedAddCrop.items[0].crop, validCrop);

  // 2) Base already has desktop crop; mobile updates note while desktop toggles grayscale -> crop preserved!
  const mobileNoted = updateBoardItemNote(baseBoard, "bi-1", "Rim light", 2005);
  const desktopGray = toggleBoardItemGrayscale(baseBoard, "bi-1", 2010);
  const mergedKeepCrop = mergeMoodboardsThreeWay(baseBoard, mobileNoted, desktopGray);
  assert.equal(mergedKeepCrop.items[0].note, "Rim light");
  assert.equal(mergedKeepCrop.items[0].grayscale, true);
  assert.deepEqual(mergedKeepCrop.items[0].crop, validCrop);

  // 3) Desktop resets crop (crop removed remotely) while mobile only changed note -> crop reset honored!
  const { crop: _dropped, ...resetItem } = baseBoard.items[0];
  const desktopResetCrop = { ...baseBoard, updated_at_ms: 2020, items: [resetItem] };
  const mergedResetCrop = mergeMoodboardsThreeWay(baseBoard, mobileNoted, desktopResetCrop);
  assert.equal(mergedResetCrop.items[0].note, "Rim light");
  assert.equal(mergedResetCrop.items[0].crop, undefined);
});
