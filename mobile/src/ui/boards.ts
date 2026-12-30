// Reference Moodboard / Infinite Canvas protocol, canvas math, mutations, offline cache, and sync.
// Mirrors `crates/phoenix-core/src/board.rs` and `crates/phoenixd/src/board_api.rs`.
// Pure TypeScript (no native UI imports) so `node --test` can exercise every code path directly.

import { tr, type TranslationKey } from "../i18n/core.ts";
import { SuzakuApiError, type PhoenixItem } from "./protocol.ts";
import { isReadOnlyError, readOnlyMessage } from "./readOnly.ts";
import { storage, type KeyValueStore } from "./storage.ts";

// ---------------------------------------------------------------------------
// Constants (exact parity with crates/phoenix-core/src/board.rs)
// ---------------------------------------------------------------------------

export const BOARDS_SCHEMA_VERSION = 1;
export const MAX_BOARDS = 200;
export const MAX_ITEMS_PER_BOARD = 500;
export const MAX_BOARD_NAME_CHARS = 120;
export const MAX_BOARD_NOTE_CHARS = 2_000;
export const MAX_BOARD_ID_LEN = 80;
export const MIN_VIEWPORT_ZOOM = 0.05;
export const MAX_VIEWPORT_ZOOM = 16.0;
export const MIN_ITEM_EXTENT = 16.0;
export const MAX_ITEM_EXTENT = 100_000.0;
export const MAX_COORD_ABS = 1_000_000.0;
export const CROP_UNIT = 65_536;

export const DEFAULT_ITEM_HEIGHT = 280;
export const DEFAULT_NOTE_WIDTH = 240;
export const DEFAULT_NOTE_HEIGHT = 160;
export const DEFAULT_GRID_GAP = 28;
export const FIT_PADDING_PT = 48;
/** Screen-space overscan margin (pt) kept mounted outside the viewport for smooth panning. */
export const DEFAULT_CULL_MARGIN_PT = 160;

/**
 * Sentinel `BoardItem.item_id` for standalone sticky notes placed on a moodboard canvas.
 * Valid under `phoenix_core::board::is_valid_item_ref`, never matches a real library item ID,
 * and round-trips through `POST /api/board/save` and `GET /api/board/list` unchanged.
 */
export const BOARD_NOTE_ITEM_ID = "board-note";

export const BOARD_BACKGROUND_SWATCHES: readonly {
  readonly labelKey: TranslationKey;
  readonly hex: string | null;
}[] = [
  { labelKey: "boards.bg_theme_default", hex: null },
  { labelKey: "settings.obsidian", hex: "#141518" },
  { labelKey: "boards.bg_charcoal", hex: "#1F2229" },
  { labelKey: "boards.bg_warm_slate", hex: "#262320" },
  { labelKey: "boards.bg_paper", hex: "#F4F2ED" },
  { labelKey: "boards.bg_pure_white", hex: "#FFFFFF" },
];

// ---------------------------------------------------------------------------
// Data Model
// ---------------------------------------------------------------------------

export interface BoardCropRect {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

export interface BoardItem {
  readonly id: string;
  readonly item_id: string;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly z_index: number;
  readonly flip_h: boolean;
  readonly grayscale: boolean;
  readonly rotation_deg: number;
  readonly opacity: number;
  readonly note?: string;
  readonly crop?: BoardCropRect;
}

export interface Moodboard {
  readonly id: string;
  readonly name: string;
  readonly created_at_ms: number;
  readonly updated_at_ms: number;
  readonly viewport_x: number;
  readonly viewport_y: number;
  readonly viewport_zoom: number;
  readonly background_hex?: string;
  readonly items: readonly BoardItem[];
}

export interface BoardViewport {
  readonly x: number;
  readonly y: number;
  readonly zoom: number;
}

export interface BoardWriteResult {
  readonly ok: boolean;
  readonly board?: Moodboard;
  readonly synced: boolean;
  readonly readOnly?: boolean;
  readonly lockedFolder?: boolean;
  readonly offline?: boolean;
  readonly conflict?: boolean;
  readonly message?: string;
}

export interface BoardDeleteResult {
  readonly ok: boolean;
  readonly deleted?: Moodboard | null;
  readonly synced: boolean;
  readonly readOnly?: boolean;
  readonly lockedFolder?: boolean;
  readonly offline?: boolean;
  readonly message?: string;
}

export interface BoardSyncClient {
  boards(): Promise<Moodboard[]>;
  saveBoard(
    board: Moodboard,
    options?: { readonly expectedUpdatedAtMs?: number },
  ): Promise<Moodboard>;
  deleteBoard(id: string): Promise<{ readonly deleted: Moodboard | null; readonly undoable: boolean }>;
}

// ---------------------------------------------------------------------------
// Validation & Clamping
// ---------------------------------------------------------------------------

const BOARD_ID_RE = /^[A-Za-z0-9_-]+$/;
const HEX_COLOR_RE = /^#(?:[0-9A-Fa-f]{6}|[0-9A-Fa-f]{8})$/;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isUnicodeControlCode(code: number): boolean {
  return code < 0x20 || (code >= 0x7f && code <= 0x9f);
}

function hasControlChars(text: string, allowNewlineTab: boolean): boolean {
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    if (!isUnicodeControlCode(code)) continue;
    if (allowNewlineTab && (code === 0x0a || code === 0x09)) continue;
    return true;
  }
  return false;
}

function truncateUnicode(text: string, maxChars: number): string {
  const chars = Array.from(text);
  return chars.length <= maxChars ? text : chars.slice(0, maxChars).join("");
}

export function isValidBoardId(id: string): boolean {
  return id.length > 0 && id.length <= MAX_BOARD_ID_LEN && BOARD_ID_RE.test(id);
}

export function isValidItemRef(itemId: string): boolean {
  const trimmed = itemId.trim();
  return (
    trimmed.length > 0 &&
    trimmed.length <= MAX_BOARD_ID_LEN &&
    trimmed === itemId &&
    !hasControlChars(trimmed, false)
  );
}

export function isValidHexColor(hex: string): boolean {
  return HEX_COLOR_RE.test(hex);
}

export function isStickyNoteItem(item: Pick<BoardItem, "item_id">): boolean {
  return item.item_id === BOARD_NOTE_ITEM_ID;
}

export function isValidBoardCrop(crop: unknown): crop is BoardCropRect {
  if (!isRecord(crop)) return false;
  const x = crop["x"];
  const y = crop["y"];
  const w = crop["w"];
  const h = crop["h"];
  return (
    typeof x === "number" &&
    typeof y === "number" &&
    typeof w === "number" &&
    typeof h === "number" &&
    Number.isInteger(x) &&
    Number.isInteger(y) &&
    Number.isInteger(w) &&
    Number.isInteger(h) &&
    x >= 0 &&
    y >= 0 &&
    w > 0 &&
    h > 0 &&
    x + w <= CROP_UNIT &&
    y + h <= CROP_UNIT
  );
}

export function sanitizeBoardCrop(raw: unknown, stickyNote = false): BoardCropRect | undefined {
  if (stickyNote || !isValidBoardCrop(raw)) return undefined;
  if (raw.x === 0 && raw.y === 0 && raw.w === CROP_UNIT && raw.h === CROP_UNIT) {
    return undefined;
  }
  return { x: raw.x, y: raw.y, w: raw.w, h: raw.h };
}

export function clampBoardCoord(value: number, fallback = 0): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(-MAX_COORD_ABS, Math.min(MAX_COORD_ABS, value));
}

export function clampBoardExtent(value: number, fallback = DEFAULT_ITEM_HEIGHT): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(MIN_ITEM_EXTENT, Math.min(MAX_ITEM_EXTENT, value));
}

export function clampViewportZoom(value: number, fallback = 1.0): number {
  if (!Number.isFinite(value) || value <= 0) return fallback;
  return Math.max(MIN_VIEWPORT_ZOOM, Math.min(MAX_VIEWPORT_ZOOM, value));
}

export function clampOpacity(value: number, fallback = 1.0): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(0.0, Math.min(1.0, value));
}

export function clampRotationDeg(value: number, fallback = 0): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.max(-360_000, Math.min(360_000, value));
}

export function clampZIndex(value: number, fallback = 0): number {
  if (!Number.isFinite(value)) return fallback;
  const rounded = Math.trunc(value);
  return Math.max(-2_147_483_648, Math.min(2_147_483_647, rounded));
}

export function sanitizeBoardName(raw: string): string {
  let cleaned = "";
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (isUnicodeControlCode(code)) {
      cleaned += " ";
    } else {
      cleaned += raw[i]!;
    }
  }
  return truncateUnicode(cleaned.trim(), MAX_BOARD_NAME_CHARS).trim();
}

export function sanitizeBoardNote(raw: string | null | undefined): string | undefined {
  if (typeof raw !== "string") return undefined;
  const normalized = raw.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  let cleaned = "";
  for (let i = 0; i < normalized.length; i++) {
    const code = normalized.charCodeAt(i);
    if (isUnicodeControlCode(code) && code !== 0x0a && code !== 0x09) continue;
    cleaned += normalized[i]!;
  }
  const truncated = truncateUnicode(cleaned, MAX_BOARD_NOTE_CHARS);
  return truncated.trim().length > 0 ? truncated : undefined;
}

function readNum(raw: Record<string, unknown>, ...keys: string[]): number | undefined {
  for (const key of keys) {
    const v = raw[key];
    if (typeof v === "number" && Number.isFinite(v)) return v;
  }
  return undefined;
}

function readStr(raw: Record<string, unknown>, ...keys: string[]): string | undefined {
  for (const key of keys) {
    const v = raw[key];
    if (typeof v === "string") return v;
  }
  return undefined;
}

function readBool(raw: Record<string, unknown>, ...keys: string[]): boolean | undefined {
  for (const key of keys) {
    const v = raw[key];
    if (typeof v === "boolean") return v;
  }
  return undefined;
}

// ---------------------------------------------------------------------------
// Protocol Parsing & Serialization
// ---------------------------------------------------------------------------

/** Normalizes one daemon `BoardItem` JSON payload; returns `null` when required IDs are invalid. */
export function normalizeBoardItem(raw: unknown): BoardItem | null {
  if (!isRecord(raw)) return null;
  const id = (readStr(raw, "id") ?? "").trim();
  const itemId = (readStr(raw, "item_id", "itemId") ?? "").trim();
  if (!isValidBoardId(id) || !isValidItemRef(itemId)) return null;

  const x = clampBoardCoord(readNum(raw, "x") ?? 0, 0);
  const y = clampBoardCoord(readNum(raw, "y") ?? 0, 0);
  const width = clampBoardExtent(readNum(raw, "width") ?? DEFAULT_ITEM_HEIGHT, DEFAULT_ITEM_HEIGHT);
  const height = clampBoardExtent(readNum(raw, "height") ?? DEFAULT_ITEM_HEIGHT, DEFAULT_ITEM_HEIGHT);
  const zIndex = clampZIndex(readNum(raw, "z_index", "zIndex") ?? 0, 0);
  const flipH = readBool(raw, "flip_h", "flipH") ?? false;
  const grayscale = readBool(raw, "grayscale") ?? false;
  const rotationDeg = clampRotationDeg(readNum(raw, "rotation_deg", "rotationDeg") ?? 0, 0);
  const opacity = clampOpacity(readNum(raw, "opacity") ?? 1.0, 1.0);
  const note = sanitizeBoardNote(readStr(raw, "note"));
  const crop = sanitizeBoardCrop(raw["crop"], itemId === BOARD_NOTE_ITEM_ID);

  return {
    id,
    item_id: itemId,
    x,
    y,
    width,
    height,
    z_index: zIndex,
    flip_h: flipH,
    grayscale,
    rotation_deg: rotationDeg,
    opacity,
    ...(note !== undefined ? { note } : {}),
    ...(crop !== undefined ? { crop } : {}),
  };
}

/** Normalizes one daemon `Moodboard` JSON payload; returns `null` when id or name is invalid. */
export function normalizeBoard(raw: unknown): Moodboard | null {
  if (!isRecord(raw)) return null;
  const id = (readStr(raw, "id") ?? "").trim();
  const name = sanitizeBoardName(readStr(raw, "name") ?? "");
  if (!isValidBoardId(id) || name.length === 0) return null;

  const createdRaw = readNum(raw, "created_at_ms", "createdAtMs") ?? 0;
  const updatedRaw = readNum(raw, "updated_at_ms", "updatedAtMs") ?? createdRaw;
  const createdAtMs = Math.max(0, Math.trunc(createdRaw));
  const updatedAtMs = Math.max(0, Math.trunc(updatedRaw));
  const viewportX = clampBoardCoord(readNum(raw, "viewport_x", "viewportX") ?? 0, 0);
  const viewportY = clampBoardCoord(readNum(raw, "viewport_y", "viewportY") ?? 0, 0);
  const viewportZoom = clampViewportZoom(readNum(raw, "viewport_zoom", "viewportZoom") ?? 1.0, 1.0);

  const bgRaw = readStr(raw, "background_hex", "backgroundHex")?.trim();
  const backgroundHex = bgRaw && isValidHexColor(bgRaw) ? bgRaw : undefined;

  const rawItems = Array.isArray(raw["items"]) ? raw["items"] : [];
  const items: BoardItem[] = [];
  const seenIds = new Set<string>();
  for (const entry of rawItems) {
    if (items.length >= MAX_ITEMS_PER_BOARD) break;
    const parsed = normalizeBoardItem(entry);
    if (!parsed || seenIds.has(parsed.id)) continue;
    seenIds.add(parsed.id);
    items.push(parsed);
  }

  return {
    id,
    name,
    created_at_ms: createdAtMs,
    updated_at_ms: updatedAtMs,
    viewport_x: viewportX,
    viewport_y: viewportY,
    viewport_zoom: viewportZoom,
    ...(backgroundHex !== undefined ? { background_hex: backgroundHex } : {}),
    items,
  };
}

/** Normalizes `GET /api/board/list` JSend `data` payload (`Moodboard[]`). */
export function normalizeBoards(data: unknown): Moodboard[] {
  if (!Array.isArray(data)) {
    throw new SuzakuApiError("Invalid moodboards response");
  }
  const boards: Moodboard[] = [];
  const seen = new Set<string>();
  for (const entry of data) {
    if (boards.length >= MAX_BOARDS) break;
    const board = normalizeBoard(entry);
    if (!board || seen.has(board.id)) continue;
    seen.add(board.id);
    boards.push(board);
  }
  return boards;
}

/** Normalizes `POST /api/board/save` JSend `data` payload (`{ board }`). */
export function normalizeBoardSaveReply(data: unknown): Moodboard {
  if (!isRecord(data)) throw new SuzakuApiError("Invalid board save reply");
  const candidate = isRecord(data["board"]) ? data["board"] : data;
  const board = normalizeBoard(candidate);
  if (!board) throw new SuzakuApiError("Board save reply is missing a valid board");
  return board;
}

/** Normalizes `POST /api/board/delete` JSend `data` payload (`{ deleted, undoable }`). */
export function normalizeBoardDeleteReply(
  data: unknown,
): { readonly deleted: Moodboard | null; readonly undoable: boolean } {
  if (!isRecord(data)) throw new SuzakuApiError("Invalid board delete reply");
  return {
    deleted: data["deleted"] !== undefined ? normalizeBoard(data["deleted"]) : null,
    undoable: data["undoable"] === true,
  };
}

/**
 * Serializes a `Moodboard` into the exact JSON schema accepted by `POST /api/board/save`.
 * Clamps all floats/extents, strips control characters, drops duplicate item IDs, and allows
 * an empty `id` on newly created boards so `phoenixd` assigns a fresh server ID.
 */
export function serializeBoardForSave(board: Moodboard): Record<string, unknown> {
  const id = board.id.trim();
  if (id.length > 0 && !isValidBoardId(id)) {
    throw new SuzakuApiError(`Invalid board id "${id}"`, 400);
  }
  const name = sanitizeBoardName(board.name);
  if (name.length === 0) {
    throw new SuzakuApiError("Board name must not be empty", 400);
  }
  const seenIds = new Set<string>();
  const items: Record<string, unknown>[] = [];
  for (const item of board.items) {
    if (items.length >= MAX_ITEMS_PER_BOARD) break;
    if (!isValidBoardId(item.id) || !isValidItemRef(item.item_id) || seenIds.has(item.id)) continue;
    seenIds.add(item.id);
    const note = sanitizeBoardNote(item.note);
    const crop = sanitizeBoardCrop(item.crop, isStickyNoteItem(item));
    items.push({
      id: item.id,
      item_id: item.item_id,
      x: clampBoardCoord(item.x, 0),
      y: clampBoardCoord(item.y, 0),
      width: clampBoardExtent(item.width, DEFAULT_ITEM_HEIGHT),
      height: clampBoardExtent(item.height, DEFAULT_ITEM_HEIGHT),
      z_index: clampZIndex(item.z_index, 0),
      flip_h: Boolean(item.flip_h),
      grayscale: Boolean(item.grayscale),
      rotation_deg: clampRotationDeg(item.rotation_deg, 0),
      opacity: clampOpacity(item.opacity, 1.0),
      ...(note !== undefined ? { note } : {}),
      ...(crop !== undefined ? { crop } : {}),
    });
  }
  const backgroundHex =
    board.background_hex && isValidHexColor(board.background_hex.trim())
      ? board.background_hex.trim()
      : undefined;

  return {
    id,
    name,
    created_at_ms: Math.max(0, Math.trunc(Number.isFinite(board.created_at_ms) ? board.created_at_ms : 0)),
    updated_at_ms: Math.max(0, Math.trunc(Number.isFinite(board.updated_at_ms) ? board.updated_at_ms : 0)),
    viewport_x: clampBoardCoord(board.viewport_x, 0),
    viewport_y: clampBoardCoord(board.viewport_y, 0),
    viewport_zoom: clampViewportZoom(board.viewport_zoom, 1.0),
    ...(backgroundHex !== undefined ? { background_hex: backgroundHex } : {}),
    items,
  };
}

// ---------------------------------------------------------------------------
// Locked-Folder Privacy & Offline Cache
// ---------------------------------------------------------------------------

/** Removes any non-sticky placement whose `item_id` belongs to a locked/protected folder. */
export function stripLockedBoardItems(
  board: Moodboard,
  isLockedItemId: (itemId: string) => boolean,
): Moodboard {
  if (board.items.length === 0) return board;
  const visible = board.items.filter((item) => isStickyNoteItem(item) || !isLockedItemId(item.item_id));
  if (visible.length === board.items.length) return board;
  return { ...board, items: visible };
}

export function stripLockedItemsFromBoards(
  boards: readonly Moodboard[],
  isLockedItemId: (itemId: string) => boolean,
): Moodboard[] {
  return boards.map((board) => stripLockedBoardItems(board, isLockedItemId));
}

/** Sanitizes boards before persisting to offline storage so password-protected items never hit disk. */
export function sanitizeBoardsForOfflineCache(
  boards: readonly Moodboard[],
  isProtectedItemId?: (itemId: string) => boolean,
): Moodboard[] {
  if (!isProtectedItemId) return [...boards];
  return stripLockedItemsFromBoards(boards, isProtectedItemId);
}

/**
 * Read-only fail-closed check for offline board disk caching.
 * Never mutates `seenProtectedItems` when an item ID is not yet paged into memory, so public
 * items cannot be permanently poisoned before they load.
 */
export function isBoardItemProtectedForCache(
  itemId: string,
  protectedFolderIds: ReadonlySet<string>,
  resolveItem: (id: string) => Pick<PhoenixItem, "folders"> | undefined,
): boolean {
  if (protectedFolderIds.size === 0) return false;
  const item = resolveItem(itemId);
  if (!item) return true;
  return item.folders.some((fid) => protectedFolderIds.has(fid));
}

/**
 * Visibility check for in-memory board rendering, picker, preview strips, and Viewer opening.
 * Gates strictly on **currently locked** folders (`lockedFolderSubtreeIds`) so items inside an
 * unlocked password-protected folder remain visible while locked items stay hidden.
 */
export function isBoardItemCurrentlyLocked(
  itemId: string,
  lockedFolderIds: ReadonlySet<string>,
  resolveItem: (id: string) => Pick<PhoenixItem, "folders"> | undefined,
  seenProtectedItems?: ReadonlyMap<string, ReadonlySet<string>>,
): boolean {
  if (lockedFolderIds.size === 0) return false;
  const item = resolveItem(itemId);
  if (item) {
    return item.folders.some((fid) => lockedFolderIds.has(fid));
  }
  const tracked = seenProtectedItems?.get(itemId);
  if (!tracked || tracked.size === 0) return false;
  for (const fid of tracked) {
    if (lockedFolderIds.has(fid)) return true;
  }
  return false;
}

export interface LiveBoardsEditPrep {
  readonly ok: boolean;
  readonly boards: readonly Moodboard[];
  readonly readOnly?: boolean;
  readonly offline?: boolean;
  readonly message?: string;
}

/**
 * Refreshes boards live from `phoenixd` before mutating ("Add to Board"), preventing stale or
 * offline-cached boards (which strip protected-folder items) from overwriting `boards.json`.
 */
export async function prepareLiveBoardsForEdit(options: {
  readonly demoMode: boolean;
  readonly readOnlyMode: boolean;
  readonly currentBoards: readonly Moodboard[];
  readonly refreshLive: () => Promise<{ readonly boards: readonly Moodboard[]; readonly fromCache: boolean }>;
}): Promise<LiveBoardsEditPrep> {
  if (!options.demoMode && options.readOnlyMode) {
    return { ok: false, boards: [], readOnly: true, message: readOnlyMessage() };
  }
  if (options.demoMode) {
    const boards = options.currentBoards.length > 0 ? options.currentBoards : (await options.refreshLive()).boards;
    return { ok: true, boards };
  }
  const fresh = await options.refreshLive();
  if (fresh.fromCache) {
    return {
      ok: false,
      boards: [],
      offline: true,
      message: tr("boards.connect_to_edit"),
    };
  }
  return { ok: true, boards: fresh.boards };
}

const BOARD_CACHE_PREFIX = "boards/cache/v1/";
const BOARD_CACHE_REGISTRY_KEY = "boards/cache/keys/v1";

interface CachedBoardsEnvelope {
  readonly version: number;
  readonly updatedAtMs: number;
  readonly boards: readonly Moodboard[];
}

export function boardCacheKey(libraryKey: string): string {
  return `${BOARD_CACHE_PREFIX}${encodeURIComponent(libraryKey || "default")}`;
}

function readRegistryKeys(kv: Pick<KeyValueStore, "getString">): string[] {
  try {
    const raw = kv.getString(BOARD_CACHE_REGISTRY_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((k): k is string => typeof k === "string" && k.length > 0) : [];
  } catch {
    return [];
  }
}

function registerCacheKey(key: string, kv: KeyValueStore): void {
  const existing = readRegistryKeys(kv);
  if (existing.includes(key)) return;
  try {
    kv.set(BOARD_CACHE_REGISTRY_KEY, JSON.stringify([...existing, key]));
  } catch {
    // Persistence is best-effort.
  }
}

export function loadCachedBoards(
  libraryKey: string,
  kv: Pick<KeyValueStore, "getString"> = storage,
): Moodboard[] {
  if (!libraryKey) return [];
  try {
    const raw = kv.getString(boardCacheKey(libraryKey));
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) return [];
    const version = parsed["version"];
    if (typeof version !== "number" || version < 1 || version > BOARDS_SCHEMA_VERSION) return [];
    const rawBoards = parsed["boards"];
    if (!Array.isArray(rawBoards)) return [];
    return normalizeBoards(rawBoards);
  } catch {
    return [];
  }
}

export function saveCachedBoards(
  libraryKey: string,
  boards: readonly Moodboard[],
  isProtectedItemId?: (itemId: string) => boolean,
  kv: KeyValueStore = storage,
  nowMs: number = Date.now(),
): Moodboard[] {
  if (!libraryKey) return [];
  const sanitized = sanitizeBoardsForOfflineCache(boards, isProtectedItemId);
  const envelope: CachedBoardsEnvelope = {
    version: BOARDS_SCHEMA_VERSION,
    updatedAtMs: Math.max(0, Math.trunc(nowMs)),
    boards: sanitized,
  };
  const key = boardCacheKey(libraryKey);
  try {
    kv.set(key, JSON.stringify(envelope));
    registerCacheKey(key, kv);
  } catch {
    // Persistence is best-effort.
  }
  return sanitized;
}

export function upsertCachedBoard(
  libraryKey: string,
  board: Moodboard,
  isProtectedItemId?: (itemId: string) => boolean,
  kv: KeyValueStore = storage,
): Moodboard[] {
  const existing = loadCachedBoards(libraryKey, kv);
  const idx = existing.findIndex((entry) => entry.id === board.id);
  const next = idx >= 0 ? existing.map((entry, i) => (i === idx ? board : entry)) : [...existing, board];
  return saveCachedBoards(libraryKey, next, isProtectedItemId, kv);
}

export function removeCachedBoard(
  libraryKey: string,
  boardId: string,
  kv: KeyValueStore = storage,
): Moodboard[] {
  const existing = loadCachedBoards(libraryKey, kv);
  const next = existing.filter((entry) => entry.id !== boardId);
  return saveCachedBoards(libraryKey, next, undefined, kv);
}

/** Removes cached moodboards for one library (e.g., library switch, disconnect, or cache clear). */
export function purgeCachedBoards(
  libraryKey: string,
  kv: Pick<KeyValueStore, "getString" | "set" | "remove"> = storage,
): void {
  if (!libraryKey) return;
  const key = boardCacheKey(libraryKey);
  try {
    kv.remove(key);
    const remaining = readRegistryKeys(kv).filter((entry) => entry !== key);
    if (remaining.length === 0) kv.remove(BOARD_CACHE_REGISTRY_KEY);
    else kv.set(BOARD_CACHE_REGISTRY_KEY, JSON.stringify(remaining));
  } catch {
    // Ignore storage errors.
  }
}

/** Removes cached moodboards across every tracked library (e.g., Clear Disk Cache). */
export function purgeAllCachedBoards(
  kv: Pick<KeyValueStore, "getString" | "set" | "remove"> = storage,
): void {
  for (const key of readRegistryKeys(kv)) {
    try {
      kv.remove(key);
    } catch {
      // Ignore storage errors.
    }
  }
  try {
    kv.remove(BOARD_CACHE_REGISTRY_KEY);
  } catch {
    // Ignore storage errors.
  }
}

/**
 * Scrubs any item belonging to a newly locked or protected folder from offline cached boards,
 * guaranteeing locked-folder items never remain readable offline.
 */
export function purgeLockedItemsFromCachedBoards(
  libraryKey: string,
  isProtectedItemId: (itemId: string) => boolean,
  kv: KeyValueStore = storage,
): Moodboard[] {
  const existing = loadCachedBoards(libraryKey, kv);
  if (existing.length === 0) return [];
  return saveCachedBoards(libraryKey, existing, isProtectedItemId, kv);
}

// ---------------------------------------------------------------------------
// Canvas Geometry (parity with crates/phoenix-desktop/src/board.rs)
// ---------------------------------------------------------------------------

export function worldToScreen(
  wx: number,
  wy: number,
  vp: BoardViewport,
): { readonly x: number; readonly y: number } {
  const z = clampViewportZoom(vp.zoom);
  return { x: (wx - vp.x) * z, y: (wy - vp.y) * z };
}

export function screenToWorld(
  sx: number,
  sy: number,
  vp: BoardViewport,
): { readonly x: number; readonly y: number } {
  const z = clampViewportZoom(vp.zoom);
  return { x: sx / z + vp.x, y: sy / z + vp.y };
}

/**
 * Converts a native center-relative pinch focus `(x, y)` (emitted by iOS/Android `setPinchHandler`)
 * into top-left-origin canvas coordinates expected by `focalZoom`.
 */
export function pinchFocusToCanvasPoint(
  centerRelative: { readonly x: number; readonly y: number },
  canvasSize: { readonly width: number; readonly height: number },
): { readonly x: number; readonly y: number } {
  const halfW = Number.isFinite(canvasSize.width) ? canvasSize.width * 0.5 : 0;
  const halfH = Number.isFinite(canvasSize.height) ? canvasSize.height * 0.5 : 0;
  return {
    x: halfW + (Number.isFinite(centerRelative.x) ? centerRelative.x : 0),
    y: halfH + (Number.isFinite(centerRelative.y) ? centerRelative.y : 0),
  };
}

/** Zooms the viewport by `factor` while keeping the world point under `focusScreen` fixed. */
export function focalZoom(
  vp: BoardViewport,
  factor: number,
  focusScreen: { readonly x: number; readonly y: number },
): BoardViewport {
  const curZoom = clampViewportZoom(vp.zoom);
  const nextZoom =
    Number.isFinite(factor) && factor > 0 ? clampViewportZoom(curZoom * factor, curZoom) : curZoom;
  const world = screenToWorld(focusScreen.x, focusScreen.y, { x: vp.x, y: vp.y, zoom: curZoom });
  return {
    x: clampBoardCoord(world.x - focusScreen.x / nextZoom, vp.x),
    y: clampBoardCoord(world.y - focusScreen.y / nextZoom, vp.y),
    zoom: nextZoom,
  };
}

/** Computes a viewport that centers all `items` inside `(canvasW, canvasH)` with `pad` points of margin. */
export function fitAllViewport(
  items: readonly BoardItem[],
  canvasW: number,
  canvasH: number,
  pad: number = FIT_PADDING_PT,
): BoardViewport {
  if (items.length === 0 || !Number.isFinite(canvasW) || !Number.isFinite(canvasH) || canvasW <= 1 || canvasH <= 1) {
    return { x: 0, y: 0, zoom: 1 };
  }
  let minX = Number.POSITIVE_INFINITY;
  let minY = Number.POSITIVE_INFINITY;
  let maxX = Number.NEGATIVE_INFINITY;
  let maxY = Number.NEGATIVE_INFINITY;
  for (const item of items) {
    minX = Math.min(minX, item.x);
    minY = Math.min(minY, item.y);
    maxX = Math.max(maxX, item.x + item.width);
    maxY = Math.max(maxY, item.y + item.height);
  }
  const boundsW = Math.max(1, maxX - minX);
  const boundsH = Math.max(1, maxY - minY);
  const availW = Math.max(32, canvasW - 2 * pad);
  const availH = Math.max(32, canvasH - 2 * pad);
  const zoom = Math.max(MIN_VIEWPORT_ZOOM, Math.min(4.0, Math.min(availW / boundsW, availH / boundsH)));
  const cx = (minX + maxX) * 0.5;
  const cy = (minY + maxY) * 0.5;
  return {
    x: clampBoardCoord(cx - (canvasW * 0.5) / zoom, 0),
    y: clampBoardCoord(cy - (canvasH * 0.5) / zoom, 0),
    zoom,
  };
}

export function resetViewport(): BoardViewport {
  return { x: 0, y: 0, zoom: 1 };
}

export interface BoardWorldBounds {
  readonly minX: number;
  readonly minY: number;
  readonly maxX: number;
  readonly maxY: number;
}

/**
 * Computes the visible world-space rectangle for `vp` and `canvasSize`, expanded by `marginPt`
 * screen points on every edge so cards mount just before panning into view.
 */
export function visibleWorldBounds(
  vp: BoardViewport,
  canvasSize: { readonly width: number; readonly height: number },
  marginPt: number = DEFAULT_CULL_MARGIN_PT,
): BoardWorldBounds {
  const z = clampViewportZoom(vp.zoom);
  const w = Number.isFinite(canvasSize.width) && canvasSize.width > 0 ? canvasSize.width : 0;
  const h = Number.isFinite(canvasSize.height) && canvasSize.height > 0 ? canvasSize.height : 0;
  const safeMargin = Number.isFinite(marginPt) ? Math.max(0, marginPt) : DEFAULT_CULL_MARGIN_PT;
  const padWorld = safeMargin / z;
  const vx = Number.isFinite(vp.x) ? vp.x : 0;
  const vy = Number.isFinite(vp.y) ? vp.y : 0;
  return {
    minX: vx - padWorld,
    minY: vy - padWorld,
    maxX: vx + w / z + padWorld,
    maxY: vy + h / z + padWorld,
  };
}

/** Returns `true` when a placement's world-space AABB intersects `bounds`. */
export function isBoardItemInBounds(
  item: Pick<BoardItem, "x" | "y" | "width" | "height">,
  bounds: BoardWorldBounds,
): boolean {
  return (
    item.x + item.width >= bounds.minX &&
    item.x <= bounds.maxX &&
    item.y + item.height >= bounds.minY &&
    item.y <= bounds.maxY
  );
}

/**
 * Filters `items` to those intersecting the visible world bounds (plus overscan margin), always
 * retaining any placement IDs in `keepIds` (such as the currently selected or actively dragged
 * card) and preserving the original order.
 */
export function cullBoardItems(
  items: readonly BoardItem[],
  vp: BoardViewport,
  canvasSize: { readonly width: number; readonly height: number },
  options: {
    readonly marginPt?: number;
    readonly keepIds?: ReadonlySet<string> | readonly (string | null | undefined)[];
  } = {},
): BoardItem[] {
  if (items.length === 0) return [];
  const bounds = visibleWorldBounds(vp, canvasSize, options.marginPt);
  let keepSet: ReadonlySet<string> | null = null;
  if (options.keepIds instanceof Set) {
    keepSet = options.keepIds.size > 0 ? options.keepIds : null;
  } else if (Array.isArray(options.keepIds) && options.keepIds.length > 0) {
    const built = new Set<string>();
    for (const id of options.keepIds) {
      if (typeof id === "string" && id.length > 0) built.add(id);
    }
    if (built.size > 0) keepSet = built;
  }
  const visible: BoardItem[] = [];
  for (const item of items) {
    if ((keepSet !== null && keepSet.has(item.id)) || isBoardItemInBounds(item, bounds)) {
      visible.push(item);
    }
  }
  return visible;
}

// ---------------------------------------------------------------------------
// Pure Board Mutations
// ---------------------------------------------------------------------------

function freshPlacementId(existing: readonly BoardItem[], nowMs: number, offset = 0): string {
  const used = new Set(existing.map((i) => i.id));
  const stamp = Math.max(0, Math.trunc(nowMs)).toString(16);
  for (let n = offset; ; n++) {
    const candidate = `bi-${stamp}-${n}`;
    if (!used.has(candidate)) return candidate;
  }
}

export function normalizeZOrder(items: readonly BoardItem[]): BoardItem[] {
  const order = items.map((item, idx) => ({ item, idx }));
  order.sort((a, b) => a.item.z_index - b.item.z_index || a.idx - b.idx);
  const rankByIdx = new Map<number, number>();
  order.forEach((entry, rank) => {
    rankByIdx.set(entry.idx, rank + 1);
  });
  return items.map((item, idx) => ({
    ...item,
    z_index: rankByIdx.get(idx) ?? idx + 1,
  }));
}

export function createEmptyBoard(name: string, nowMs: number = Date.now(), id = ""): Moodboard {
  const cleanName = sanitizeBoardName(name) || tr("boards.untitled");
  return {
    id,
    name: cleanName,
    created_at_ms: nowMs,
    updated_at_ms: nowMs,
    viewport_x: 0,
    viewport_y: 0,
    viewport_zoom: 1.0,
    items: [],
  };
}

export function renameBoard(board: Moodboard, nextName: string, nowMs: number = Date.now()): Moodboard {
  const cleanName = sanitizeBoardName(nextName);
  if (!cleanName || cleanName === board.name) return board;
  return { ...board, name: cleanName, updated_at_ms: nowMs };
}

export function setBoardBackground(
  board: Moodboard,
  hex: string | null | undefined,
  nowMs: number = Date.now(),
): Moodboard {
  if (!hex) {
    if (board.background_hex === undefined) return board;
    const { background_hex: _, ...rest } = board;
    return { ...rest, updated_at_ms: nowMs };
  }
  const trimmed = hex.trim();
  if (!isValidHexColor(trimmed)) return board;
  return { ...board, background_hex: trimmed, updated_at_ms: nowMs };
}

export function setBoardViewport(board: Moodboard, vp: BoardViewport): Moodboard {
  return {
    ...board,
    viewport_x: clampBoardCoord(vp.x, board.viewport_x),
    viewport_y: clampBoardCoord(vp.y, board.viewport_y),
    viewport_zoom: clampViewportZoom(vp.zoom, board.viewport_zoom),
  };
}

export function moveBoardItem(
  board: Moodboard,
  placementId: string,
  x: number,
  y: number,
  snapGrid = 0,
  nowMs: number = Date.now(),
): Moodboard {
  const snap = (val: number) =>
    snapGrid > 0 && Number.isFinite(snapGrid) ? Math.round(val / snapGrid) * snapGrid : val;
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    const nextX = clampBoardCoord(snap(x), item.x);
    const nextY = clampBoardCoord(snap(y), item.y);
    if (nextX === item.x && nextY === item.y) return item;
    changed = true;
    return { ...item, x: nextX, y: nextY };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function resizeBoardItem(
  board: Moodboard,
  placementId: string,
  width: number,
  height: number,
  nowMs: number = Date.now(),
): Moodboard {
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    const nextW = clampBoardExtent(width, item.width);
    const nextH = clampBoardExtent(height, item.height);
    if (nextW === item.width && nextH === item.height) return item;
    changed = true;
    return { ...item, width: nextW, height: nextH };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function bringItemToFront(
  board: Moodboard,
  placementId: string,
  nowMs: number = Date.now(),
): Moodboard {
  const target = board.items.find((i) => i.id === placementId);
  if (!target) return board;
  const normalized = normalizeZOrder(board.items);
  const maxZ = normalized.reduce((acc, i) => Math.max(acc, i.z_index), 0);
  const updated = normalized.map((item) =>
    item.id === placementId ? { ...item, z_index: maxZ + 1 } : item,
  );
  return { ...board, items: normalizeZOrder(updated), updated_at_ms: nowMs };
}

export function sendItemToBack(
  board: Moodboard,
  placementId: string,
  nowMs: number = Date.now(),
): Moodboard {
  const target = board.items.find((i) => i.id === placementId);
  if (!target) return board;
  const normalized = normalizeZOrder(board.items);
  const updated = normalized.map((item) => (item.id === placementId ? { ...item, z_index: 0 } : item));
  return { ...board, items: normalizeZOrder(updated), updated_at_ms: nowMs };
}

export function addLibraryItemsToBoard(
  board: Moodboard,
  libraryItems: readonly Pick<PhoenixItem, "id" | "width" | "height">[],
  anchor?: { readonly x: number; readonly y: number },
  nowMs: number = Date.now(),
): Moodboard {
  if (libraryItems.length === 0) return board;
  const remaining = Math.max(0, MAX_ITEMS_PER_BOARD - board.items.length);
  if (remaining === 0) return board;

  const toAdd = libraryItems.slice(0, remaining);
  const existing = [...board.items];
  const baseZ = existing.reduce((acc, i) => Math.max(acc, i.z_index), 0);

  let startX = anchor ? clampBoardCoord(anchor.x, 0) : 0;
  let startY = anchor ? clampBoardCoord(anchor.y, 0) : 0;
  if (!anchor && existing.length > 0) {
    const maxRight = existing.reduce((acc, i) => Math.max(acc, i.x + i.width), 0);
    const minTop = existing.reduce((acc, i) => Math.min(acc, i.y), 0);
    startX = clampBoardCoord(maxRight + DEFAULT_GRID_GAP, 0);
    startY = clampBoardCoord(minTop, 0);
  }

  const nextItems: BoardItem[] = [...existing];
  let cursorX = startX;
  let cursorY = startY;
  const cols = Math.max(1, Math.ceil(Math.sqrt(toAdd.length)));

  toAdd.forEach((libItem, index) => {
    if (!isValidItemRef(libItem.id)) return;
    const aspect =
      libItem.width > 0 && libItem.height > 0
        ? Math.max(0.25, Math.min(4.0, libItem.width / libItem.height))
        : 1.0;
    const height = DEFAULT_ITEM_HEIGHT;
    const width = clampBoardExtent(Math.round(height * aspect), DEFAULT_ITEM_HEIGHT);
    const placementId = freshPlacementId(nextItems, nowMs, index);
    nextItems.push({
      id: placementId,
      item_id: libItem.id,
      x: clampBoardCoord(cursorX, 0),
      y: clampBoardCoord(cursorY, 0),
      width,
      height,
      z_index: baseZ + index + 1,
      flip_h: false,
      grayscale: false,
      rotation_deg: 0,
      opacity: 1.0,
    });
    if ((index + 1) % cols === 0) {
      cursorX = startX;
      cursorY = clampBoardCoord(cursorY + height + DEFAULT_GRID_GAP, cursorY);
    } else {
      cursorX = clampBoardCoord(cursorX + width + DEFAULT_GRID_GAP, cursorX);
    }
  });

  if (nextItems.length === board.items.length) return board;
  return { ...board, items: normalizeZOrder(nextItems), updated_at_ms: nowMs };
}

export function addStickyNoteToBoard(
  board: Moodboard,
  noteText: string,
  position?: { readonly x: number; readonly y: number },
  nowMs: number = Date.now(),
): Moodboard {
  if (board.items.length >= MAX_ITEMS_PER_BOARD) return board;
  const note = sanitizeBoardNote(noteText);
  if (!note) return board;

  const baseZ = board.items.reduce((acc, i) => Math.max(acc, i.z_index), 0);
  const placementId = freshPlacementId(board.items, nowMs);
  const x = position
    ? clampBoardCoord(position.x, 0)
    : clampBoardCoord(board.viewport_x + 40 + (board.items.length % 5) * 24, 0);
  const y = position
    ? clampBoardCoord(position.y, 0)
    : clampBoardCoord(board.viewport_y + 40 + (board.items.length % 5) * 24, 0);

  const sticky: BoardItem = {
    id: placementId,
    item_id: BOARD_NOTE_ITEM_ID,
    x,
    y,
    width: DEFAULT_NOTE_WIDTH,
    height: DEFAULT_NOTE_HEIGHT,
    z_index: baseZ + 1,
    flip_h: false,
    grayscale: false,
    rotation_deg: 0,
    opacity: 1.0,
    note,
  };
  return { ...board, items: normalizeZOrder([...board.items, sticky]), updated_at_ms: nowMs };
}

export function updateBoardItemNote(
  board: Moodboard,
  placementId: string,
  noteText: string | null | undefined,
  nowMs: number = Date.now(),
): Moodboard {
  const clean = sanitizeBoardNote(noteText);
  let changed = false;
  const items = board.items.flatMap((item): BoardItem[] => {
    if (item.id !== placementId) return [item];
    if (isStickyNoteItem(item) && clean === undefined) {
      // Clearing a standalone sticky note removes it.
      changed = true;
      return [];
    }
    if (item.note === clean) return [item];
    changed = true;
    if (clean === undefined) {
      const { note: _, ...rest } = item;
      return [rest];
    }
    return [{ ...item, note: clean }];
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function toggleBoardItemFlipH(
  board: Moodboard,
  placementId: string,
  nowMs: number = Date.now(),
): Moodboard {
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    changed = true;
    return { ...item, flip_h: !item.flip_h };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function toggleBoardItemGrayscale(
  board: Moodboard,
  placementId: string,
  nowMs: number = Date.now(),
): Moodboard {
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    changed = true;
    return { ...item, grayscale: !item.grayscale };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export const BOARD_OPACITY_STEPS: readonly number[] = [1.0, 0.75, 0.5, 0.25];

export function setBoardItemOpacity(
  board: Moodboard,
  placementId: string,
  opacity: number,
  nowMs: number = Date.now(),
): Moodboard {
  const clamped = clampOpacity(opacity, 1.0);
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    if (Math.abs(item.opacity - clamped) < 1e-6) return item;
    changed = true;
    return { ...item, opacity: clamped };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function nextBoardItemOpacity(current: number): number {
  const clamped = clampOpacity(current, 1.0);
  for (const step of BOARD_OPACITY_STEPS) {
    if (step < clamped - 0.01) return step;
  }
  return BOARD_OPACITY_STEPS[0]!;
}

export function rotateBoardItem90(
  board: Moodboard,
  placementId: string,
  deltaDeg = 90,
  nowMs: number = Date.now(),
): Moodboard {
  let changed = false;
  const items = board.items.map((item) => {
    if (item.id !== placementId) return item;
    changed = true;
    const next = ((item.rotation_deg + deltaDeg) % 360 + 360) % 360;
    return { ...item, rotation_deg: next };
  });
  return changed ? { ...board, items, updated_at_ms: nowMs } : board;
}

export function removeBoardItem(
  board: Moodboard,
  placementId: string,
  nowMs: number = Date.now(),
): Moodboard {
  const next = board.items.filter((item) => item.id !== placementId);
  if (next.length === board.items.length) return board;
  return { ...board, items: normalizeZOrder(next), updated_at_ms: nowMs };
}

/** Arranges all placements into a PureRef-style contact grid preserving aspect ratios. */
export function autoArrangeBoardGrid(
  board: Moodboard,
  targetRowHeight: number = DEFAULT_ITEM_HEIGHT,
  gap: number = DEFAULT_GRID_GAP,
  nowMs: number = Date.now(),
): Moodboard {
  if (board.items.length === 0) return board;
  const rowH = clampBoardExtent(targetRowHeight, DEFAULT_ITEM_HEIGHT);
  const safeGap = Math.max(0, Number.isFinite(gap) ? gap : DEFAULT_GRID_GAP);
  const cols = Math.max(1, Math.ceil(Math.sqrt(board.items.length)));
  const ordered = normalizeZOrder(board.items);

  const arranged: BoardItem[] = [];
  let y = 0;
  let z = 1;
  for (let rowStart = 0; rowStart < ordered.length; rowStart += cols) {
    let x = 0;
    const slice = ordered.slice(rowStart, rowStart + cols);
    for (const item of slice) {
      const aspect =
        item.width > 0 && item.height > 0 ? Math.max(0.15, Math.min(6.0, item.width / item.height)) : 1.0;
      const w = clampBoardExtent(Math.round(rowH * aspect), rowH);
      arranged.push({
        ...item,
        x: clampBoardCoord(x, 0),
        y: clampBoardCoord(y, 0),
        width: w,
        height: rowH,
        rotation_deg: 0,
        z_index: z++,
      });
      x += w + safeGap;
    }
    y += rowH + safeGap;
  }
  return { ...board, items: arranged, updated_at_ms: nowMs };
}

// ---------------------------------------------------------------------------
// Sync Helpers (with Read-Only 423 + Locked-Folder 403 + Offline Cache)
// ---------------------------------------------------------------------------

export function isBoardLockedFolderError(error: unknown): boolean {
  return error instanceof SuzakuApiError && error.status === 403;
}

export function isBoardConflictError(error: unknown): boolean {
  return error instanceof SuzakuApiError && error.status === 409;
}

function sameBoardCrop(a: BoardCropRect | undefined, b: BoardCropRect | undefined): boolean {
  if (a === undefined && b === undefined) return true;
  if (a === undefined || b === undefined) return false;
  return a.x === b.x && a.y === b.y && a.w === b.w && a.h === b.h;
}

function sameBoardItem(a: BoardItem, b: BoardItem): boolean {
  return (
    a.id === b.id &&
    a.item_id === b.item_id &&
    a.x === b.x &&
    a.y === b.y &&
    a.width === b.width &&
    a.height === b.height &&
    a.z_index === b.z_index &&
    a.flip_h === b.flip_h &&
    a.grayscale === b.grayscale &&
    a.rotation_deg === b.rotation_deg &&
    a.opacity === b.opacity &&
    (a.note ?? undefined) === (b.note ?? undefined) &&
    sameBoardCrop(a.crop, b.crop)
  );
}

function mergeBoardItemThreeWay(base: BoardItem, local: BoardItem, remote: BoardItem): BoardItem {
  const pick = <K extends keyof BoardItem>(key: K): BoardItem[K] =>
    local[key] !== base[key] ? local[key] : remote[key];
  const note = (local.note ?? undefined) !== (base.note ?? undefined) ? local.note : remote.note;
  const crop = !sameBoardCrop(local.crop, base.crop) ? local.crop : remote.crop;
  return {
    id: local.id,
    item_id: pick("item_id"),
    x: pick("x"),
    y: pick("y"),
    width: pick("width"),
    height: pick("height"),
    z_index: pick("z_index"),
    flip_h: pick("flip_h"),
    grayscale: pick("grayscale"),
    rotation_deg: pick("rotation_deg"),
    opacity: pick("opacity"),
    ...(note !== undefined ? { note } : {}),
    ...(crop !== undefined ? { crop } : {}),
  };
}

/**
 * Performs a 3-way merge of a moodboard on HTTP 409 conflict:
 * - Preserves concurrent remote additions and edits to items untouched locally.
 * - Applies local moves, edits, additions, and deletions on items changed locally.
 * - Merges board-level metadata (`name`, `background_hex`, viewport) by comparing `local` vs `base`.
 */
export function mergeMoodboardsThreeWay(
  base: Moodboard | undefined,
  local: Moodboard,
  remote: Moodboard,
): Moodboard {
  const baseById = new Map<string, BoardItem>((base?.items ?? []).map((item) => [item.id, item]));
  const localById = new Map<string, BoardItem>(local.items.map((item) => [item.id, item]));
  const remoteById = new Map<string, BoardItem>(remote.items.map((item) => [item.id, item]));

  const mergedItems: BoardItem[] = [];
  if (!base) {
    const seen = new Set<string>();
    for (const item of local.items) {
      mergedItems.push(item);
      seen.add(item.id);
    }
    for (const item of remote.items) {
      if (!seen.has(item.id)) {
        mergedItems.push(item);
        seen.add(item.id);
      }
    }
  } else {
    const orderedIds: string[] = [];
    const seen = new Set<string>();
    for (const item of remote.items) {
      if (!seen.has(item.id)) {
        seen.add(item.id);
        orderedIds.push(item.id);
      }
    }
    for (const item of local.items) {
      if (!seen.has(item.id)) {
        seen.add(item.id);
        orderedIds.push(item.id);
      }
    }
    for (const id of orderedIds) {
      const b = baseById.get(id);
      const l = localById.get(id);
      const r = remoteById.get(id);
      if (l && r) {
        if (!b) {
          mergedItems.push(l);
        } else if (sameBoardItem(l, b)) {
          mergedItems.push(r);
        } else if (sameBoardItem(r, b)) {
          mergedItems.push(l);
        } else {
          mergedItems.push(mergeBoardItemThreeWay(b, l, r));
        }
      } else if (l && !r) {
        if (!b || !sameBoardItem(l, b)) {
          // Locally added, or locally modified while deleted remotely -> preserve local work.
          mergedItems.push(l);
        }
      } else if (!l && r) {
        if (!b) {
          // Concurrently added on another device -> preserve remote addition.
          mergedItems.push(r);
        }
        // Otherwise deleted locally (present in base, removed in local) -> honor local delete.
      }
    }
  }

  const name = !base || local.name !== base.name ? local.name : remote.name;
  const backgroundHex =
    !base || (local.background_hex ?? undefined) !== (base.background_hex ?? undefined)
      ? local.background_hex
      : remote.background_hex;
  const viewportX = !base || local.viewport_x !== base.viewport_x ? local.viewport_x : remote.viewport_x;
  const viewportY = !base || local.viewport_y !== base.viewport_y ? local.viewport_y : remote.viewport_y;
  const viewportZoom =
    !base || local.viewport_zoom !== base.viewport_zoom ? local.viewport_zoom : remote.viewport_zoom;

  return {
    id: remote.id || local.id,
    name,
    created_at_ms: remote.created_at_ms || local.created_at_ms,
    updated_at_ms: Math.max(remote.updated_at_ms, local.updated_at_ms),
    viewport_x: viewportX,
    viewport_y: viewportY,
    viewport_zoom: viewportZoom,
    ...(backgroundHex !== undefined ? { background_hex: backgroundHex } : {}),
    items: mergedItems.slice(0, MAX_ITEMS_PER_BOARD),
  };
}

export interface BoardSaveQueue {
  /** Records server-confirmed boards from `/api/board/list` or `/api/board/save`. */
  noteServerBoards(boards: readonly Moodboard[]): void;
  noteServerBoard(board: Moodboard): void;
  /** Latest server-confirmed board snapshot for `boardId`, if known. */
  lastConfirmedBoard(boardId: string): Moodboard | undefined;
  /** Latest server-confirmed `updated_at_ms` for `boardId`, if known. */
  expectedUpdatedAtMs(boardId: string): number | undefined;
  /** True while a save for `boardId` is in flight or has a newer local edit queued behind it. */
  hasPending(boardId: string): boolean;
  /**
   * Serializes saves per board ID, coalescing rapid edits so the latest local draft is always
   * flushed in order. On HTTP 409 conflict, fetches the remote board, performs a 3-way merge
   * against the last server-confirmed base, and retries with the remote `updated_at_ms`.
   */
  enqueue(
    board: Moodboard,
    runner: (
      latestBoard: Moodboard,
      expectedUpdatedAtMs: number | undefined,
    ) => Promise<BoardWriteResult>,
    options?: {
      readonly refreshServerBoard?: (boardId: string) => Promise<Moodboard | undefined>;
      readonly refreshServerUpdatedAtMs?: (boardId: string) => Promise<number | undefined>;
      readonly onConflictMerged?: (mergedBoard: Moodboard) => void;
      readonly onSettled?: (
        result: BoardWriteResult,
        sentBoard: Moodboard,
        hasNewerLocalEdit: boolean,
      ) => void;
    },
  ): Promise<BoardWriteResult>;
  /**
   * Drops any queued saves for `boardId` and awaits any currently in-flight save for that board
   * so a subsequent delete can never be raced and recreated by a stale save.
   */
  cancelAndDrain(boardId: string): Promise<void>;
  /** Clears queued state and known server versions (e.g. on library switch). */
  reset(): void;
}

interface BoardQueueSlot {
  running: boolean;
  cancelled: boolean;
  generation: number;
  inFlightPromise: Promise<void> | null;
  pendingBoard: Moodboard | null;
  pendingRunner: ((latestBoard: Moodboard, expectedUpdatedAtMs: number | undefined) => Promise<BoardWriteResult>) | null;
  pendingRefreshBoard: ((boardId: string) => Promise<Moodboard | undefined>) | undefined;
  pendingRefreshUpdatedAt: ((boardId: string) => Promise<number | undefined>) | undefined;
  pendingOnConflictMerged: ((mergedBoard: Moodboard) => void) | undefined;
  pendingOnSettled:
    | ((result: BoardWriteResult, sentBoard: Moodboard, hasNewerLocalEdit: boolean) => void)
    | undefined;
  waiters: Array<(result: BoardWriteResult) => void>;
}

async function runSaveSafely(
  runner: (latestBoard: Moodboard, expectedUpdatedAtMs: number | undefined) => Promise<BoardWriteResult>,
  board: Moodboard,
  expected: number | undefined,
): Promise<BoardWriteResult> {
  try {
    return await runner(board, expected);
  } catch (error) {
    return {
      ok: false,
      synced: false,
      message: error instanceof Error && error.message.trim() ? error.message : tr("boards.save_failed"),
    };
  }
}

export function createBoardSaveQueue(): BoardSaveQueue {
  const slots = new Map<string, BoardQueueSlot>();
  const serverBoards = new Map<string, Moodboard>();
  const serverVersions = new Map<string, number>();
  let epoch = 0;

  const noteServerBoard = (board: Moodboard) => {
    if (board.id) {
      serverBoards.set(board.id, board);
      if (board.updated_at_ms > 0) {
        serverVersions.set(board.id, Math.trunc(board.updated_at_ms));
      }
    }
  };

  const noteServerBoards = (boards: readonly Moodboard[]) => {
    for (const board of boards) noteServerBoard(board);
  };

  const lastConfirmedBoard = (boardId: string): Moodboard | undefined => {
    if (!boardId) return undefined;
    return serverBoards.get(boardId);
  };

  const expectedUpdatedAtMs = (boardId: string): number | undefined => {
    if (!boardId) return undefined;
    const board = serverBoards.get(boardId);
    if (board && board.updated_at_ms > 0) return Math.trunc(board.updated_at_ms);
    return serverVersions.get(boardId);
  };

  const hasPending = (boardId: string): boolean => {
    const slot = slots.get(boardId || "__new__");
    return Boolean(slot && !slot.cancelled && (slot.running || slot.pendingBoard !== null));
  };

  const clearPendingSlot = (slot: BoardQueueSlot) => {
    slot.pendingBoard = null;
    slot.pendingRunner = null;
    slot.pendingRefreshBoard = undefined;
    slot.pendingRefreshUpdatedAt = undefined;
    slot.pendingOnConflictMerged = undefined;
    slot.pendingOnSettled = undefined;
  };

  const cancelAndDrain = async (boardId: string): Promise<void> => {
    if (!boardId) return;
    serverBoards.delete(boardId);
    serverVersions.delete(boardId);
    const slot = slots.get(boardId);
    if (!slot) return;
    slot.cancelled = true;
    clearPendingSlot(slot);
    const queuedWaiters = slot.waiters.splice(0, slot.waiters.length);
    for (const resolve of queuedWaiters) {
      resolve({ ok: false, synced: false });
    }
    if (slots.get(boardId) === slot) {
      slots.delete(boardId);
    }
    if (slot.inFlightPromise) {
      await slot.inFlightPromise;
    }
  };

  const reset = () => {
    epoch++;
    for (const slot of slots.values()) {
      slot.cancelled = true;
      clearPendingSlot(slot);
      const stale = slot.waiters.splice(0, slot.waiters.length);
      for (const resolve of stale) {
        resolve({ ok: false, synced: false });
      }
    }
    slots.clear();
    serverBoards.clear();
    serverVersions.clear();
  };

  const drain = async (key: string, slot: BoardQueueSlot, runEpoch: number) => {
    slot.running = true;
    try {
      while (slot.pendingBoard && slot.pendingRunner && epoch === runEpoch && !slot.cancelled) {
        const boardToSend = slot.pendingBoard;
        const runner = slot.pendingRunner;
        const refreshBoard = slot.pendingRefreshBoard;
        const refreshUpdatedAt = slot.pendingRefreshUpdatedAt;
        const onConflictMerged = slot.pendingOnConflictMerged;
        const onSettled = slot.pendingOnSettled;
        const batchWaiters = slot.waiters.splice(0, slot.waiters.length);
        const startGen = slot.generation;
        clearPendingSlot(slot);

        const boardId = boardToSend.id;
        const baseBoard = boardId ? serverBoards.get(boardId) : undefined;
        let expected = boardId
          ? (expectedUpdatedAtMs(boardId) ??
            (boardToSend.updated_at_ms > 0 ? Math.trunc(boardToSend.updated_at_ms) : undefined))
          : undefined;
        const result = await runSaveSafely(runner, boardToSend, expected);

        if (epoch !== runEpoch || slot.cancelled) {
          for (const resolve of batchWaiters) resolve(result);
          return;
        }

        // On 409 conflict, fetch the full remote board and perform a 3-way merge against our
        // last server-confirmed snapshot so concurrent edits from another device are preserved.
        if (!result.ok && result.conflict && boardId && (refreshBoard || refreshUpdatedAt)) {
          if (refreshBoard) {
            const remoteBoard = await refreshBoard(boardId).catch(() => undefined);
            if (epoch !== runEpoch || slot.cancelled) {
              for (const resolve of batchWaiters) resolve(result);
              return;
            }
            if (remoteBoard) {
              noteServerBoard(remoteBoard);
              const latestLocal = slot.pendingBoard ?? boardToSend;
              const retryGen = slot.generation;
              const extraWaiters = slot.pendingBoard ? slot.waiters.splice(0, slot.waiters.length) : [];
              if (slot.pendingBoard) {
                clearPendingSlot(slot);
              }
              const merged = mergeMoodboardsThreeWay(baseBoard, latestLocal, remoteBoard);
              onConflictMerged?.(merged);
              const remoteExpected =
                remoteBoard.updated_at_ms > 0 ? Math.trunc(remoteBoard.updated_at_ms) : undefined;
              const retried = await runSaveSafely(runner, merged, remoteExpected);
              if (epoch !== runEpoch || slot.cancelled) {
                for (const resolve of [...batchWaiters, ...extraWaiters]) resolve(retried);
                return;
              }
              if (retried.ok && retried.board) noteServerBoard(retried.board);
              const hasNewerAfterRetry = slot.generation !== retryGen || slot.pendingBoard !== null;
              onSettled?.(retried, merged, hasNewerAfterRetry);
              for (const resolve of [...batchWaiters, ...extraWaiters]) resolve(retried);
              continue;
            }
          } else if (refreshUpdatedAt) {
            const refreshed = await refreshUpdatedAt(boardId).catch(() => undefined);
            if (epoch !== runEpoch || slot.cancelled) {
              for (const resolve of batchWaiters) resolve(result);
              return;
            }
            if (refreshed !== undefined && refreshed > 0) {
              serverVersions.set(boardId, Math.trunc(refreshed));
              expected = Math.trunc(refreshed);
              const retryBoard = slot.pendingBoard ?? boardToSend;
              const retryGen = slot.generation;
              const extraWaiters = slot.pendingBoard ? slot.waiters.splice(0, slot.waiters.length) : [];
              if (slot.pendingBoard) {
                clearPendingSlot(slot);
              }
              const retried = await runSaveSafely(runner, retryBoard, expected);
              if (epoch !== runEpoch || slot.cancelled) {
                for (const resolve of [...batchWaiters, ...extraWaiters]) resolve(retried);
                return;
              }
              if (retried.ok && retried.board) noteServerBoard(retried.board);
              const hasNewerAfterRetry = slot.generation !== retryGen || slot.pendingBoard !== null;
              onSettled?.(retried, retryBoard, hasNewerAfterRetry);
              for (const resolve of [...batchWaiters, ...extraWaiters]) resolve(retried);
              continue;
            }
          }
        }

        if (result.ok && result.board) noteServerBoard(result.board);
        const hasNewerLocalEdit = slot.generation !== startGen || slot.pendingBoard !== null;
        onSettled?.(result, boardToSend, hasNewerLocalEdit);
        for (const resolve of batchWaiters) resolve(result);
      }
    } finally {
      slot.running = false;
      slot.inFlightPromise = null;
      if (!slot.pendingBoard && slot.waiters.length === 0 && slots.get(key) === slot) {
        slots.delete(key);
      }
    }
  };

  const enqueue: BoardSaveQueue["enqueue"] = (board, runner, options) => {
    const key = board.id || "__new__";
    const runEpoch = epoch;
    let slot = slots.get(key);
    if (!slot || slot.cancelled) {
      slot = {
        running: false,
        cancelled: false,
        generation: 0,
        inFlightPromise: null,
        pendingBoard: null,
        pendingRunner: null,
        pendingRefreshBoard: undefined,
        pendingRefreshUpdatedAt: undefined,
        pendingOnConflictMerged: undefined,
        pendingOnSettled: undefined,
        waiters: [],
      };
      slots.set(key, slot);
    }
    slot.generation++;
    slot.pendingBoard = board;
    slot.pendingRunner = runner;
    slot.pendingRefreshBoard = options?.refreshServerBoard;
    slot.pendingRefreshUpdatedAt = options?.refreshServerUpdatedAtMs;
    slot.pendingOnConflictMerged = options?.onConflictMerged;
    slot.pendingOnSettled = options?.onSettled;
    return new Promise<BoardWriteResult>((resolve) => {
      slot!.waiters.push(resolve);
      if (!slot!.running) {
        slot!.inFlightPromise = drain(key, slot!, runEpoch);
      }
    });
  };

  return {
    noteServerBoards,
    noteServerBoard,
    lastConfirmedBoard,
    expectedUpdatedAtMs,
    hasPending,
    enqueue,
    cancelAndDrain,
    reset,
  };
}

export async function syncLoadBoards(options: {
  readonly libraryKey: string;
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly client: Pick<BoardSyncClient, "boards"> | null;
  readonly isProtectedItemId?: (itemId: string) => boolean;
  readonly kv?: KeyValueStore;
  readonly demoItems?: readonly PhoenixItem[];
}): Promise<{ readonly boards: Moodboard[]; readonly fromCache: boolean; readonly error?: string }> {
  const { libraryKey, demoMode, online, client, isProtectedItemId, demoItems } = options;
  const kv = options.kv ?? storage;

  if (demoMode) {
    const cached = loadCachedBoards(libraryKey, kv);
    if (cached.length > 0) return { boards: cached, fromCache: true };
    return { boards: demoBoards(demoItems ?? []), fromCache: true };
  }

  if (!online || !client) {
    const cached = loadCachedBoards(libraryKey, kv);
    const safe = isProtectedItemId ? stripLockedItemsFromBoards(cached, isProtectedItemId) : cached;
    return { boards: safe, fromCache: true };
  }

  try {
    const remote = await client.boards();
    saveCachedBoards(libraryKey, remote, isProtectedItemId, kv);
    return { boards: remote, fromCache: false };
  } catch (error) {
    const cached = loadCachedBoards(libraryKey, kv);
    const safe = isProtectedItemId ? stripLockedItemsFromBoards(cached, isProtectedItemId) : cached;
    const message = error instanceof Error ? error.message : String(error);
    return { boards: safe, fromCache: true, error: message };
  }
}

export async function syncSaveBoard(options: {
  readonly board: Moodboard;
  readonly libraryKey: string;
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly readOnlyMode: boolean;
  readonly client: Pick<BoardSyncClient, "saveBoard"> | null;
  readonly expectedUpdatedAtMs?: number;
  readonly isProtectedItemId?: (itemId: string) => boolean;
  readonly kv?: KeyValueStore;
  readonly onReadOnly?: () => void;
}): Promise<BoardWriteResult> {
  const { board, libraryKey, demoMode, online, readOnlyMode, client, expectedUpdatedAtMs, isProtectedItemId, onReadOnly } = options;
  const kv = options.kv ?? storage;

  const cleanName = sanitizeBoardName(board.name);
  if (!cleanName) {
    return { ok: false, synced: false, message: tr("boards.name_required") };
  }

  if (demoMode) {
    const now = Date.now();
    const saved: Moodboard = {
      ...board,
      id: board.id && isValidBoardId(board.id) ? board.id : `board-demo-${now.toString(16)}`,
      name: cleanName,
      created_at_ms: board.created_at_ms || now,
      updated_at_ms: now,
    };
    upsertCachedBoard(libraryKey, saved, undefined, kv);
    return { ok: true, board: saved, synced: false };
  }

  if (readOnlyMode) {
    return {
      ok: false,
      synced: false,
      readOnly: true,
      message: readOnlyMessage(),
    };
  }

  if (!online || !client) {
    return {
      ok: false,
      synced: false,
      offline: true,
      message: tr("boards.connect_to_save"),
    };
  }

  try {
    const saved = await client.saveBoard(
      { ...board, name: cleanName },
      expectedUpdatedAtMs !== undefined ? { expectedUpdatedAtMs } : undefined,
    );
    upsertCachedBoard(libraryKey, saved, isProtectedItemId, kv);
    return { ok: true, board: saved, synced: true };
  } catch (error) {
    if (isReadOnlyError(error)) {
      onReadOnly?.();
      return {
        ok: false,
        synced: false,
        readOnly: true,
        message: readOnlyMessage(),
      };
    }
    if (isBoardLockedFolderError(error)) {
      return {
        ok: false,
        synced: false,
        lockedFolder: true,
        message: tr("boards.locked_save"),
      };
    }
    if (isBoardConflictError(error)) {
      return {
        ok: false,
        synced: false,
        conflict: true,
        message: error instanceof Error ? error.message : tr("boards.save_failed"),
      };
    }
    return {
      ok: false,
      synced: false,
      message: error instanceof Error ? error.message : tr("boards.save_failed"),
    };
  }
}

export async function syncDeleteBoard(options: {
  readonly boardId: string;
  readonly libraryKey: string;
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly readOnlyMode: boolean;
  readonly client: Pick<BoardSyncClient, "deleteBoard"> | null;
  readonly kv?: KeyValueStore;
  readonly onReadOnly?: () => void;
}): Promise<BoardDeleteResult> {
  const { boardId, libraryKey, demoMode, online, readOnlyMode, client, onReadOnly } = options;
  const kv = options.kv ?? storage;

  if (demoMode) {
    const existing = loadCachedBoards(libraryKey, kv);
    const removed = existing.find((b) => b.id === boardId) ?? null;
    removeCachedBoard(libraryKey, boardId, kv);
    return { ok: true, deleted: removed, synced: false };
  }

  if (readOnlyMode) {
    return {
      ok: false,
      synced: false,
      readOnly: true,
      message: readOnlyMessage(),
    };
  }

  if (!online || !client) {
    return {
      ok: false,
      synced: false,
      offline: true,
      message: tr("boards.connect_to_delete"),
    };
  }

  try {
    const reply = await client.deleteBoard(boardId);
    removeCachedBoard(libraryKey, boardId, kv);
    return { ok: true, deleted: reply.deleted, synced: true };
  } catch (error) {
    if (isReadOnlyError(error)) {
      onReadOnly?.();
      return {
        ok: false,
        synced: false,
        readOnly: true,
        message: readOnlyMessage(),
      };
    }
    if (isBoardLockedFolderError(error)) {
      return {
        ok: false,
        synced: false,
        lockedFolder: true,
        message: tr("boards.locked_delete"),
      };
    }
    return {
      ok: false,
      synced: false,
      message: error instanceof Error ? error.message : tr("boards.delete_failed"),
    };
  }
}

// ---------------------------------------------------------------------------
// Demo Mode Seed
// ---------------------------------------------------------------------------

export function demoBoards(items: readonly PhoenixItem[]): Moodboard[] {
  const images = items.filter((i) => !i.trashed && i.kind === "image").slice(0, 4);
  if (images.length === 0) return [];
  const now = Date.now();
  let board = createEmptyBoard("Lighting & Color Study", now, "board-demo-lighting");
  board = addLibraryItemsToBoard(board, images, { x: 0, y: 0 }, now);
  board = addStickyNoteToBoard(
    board,
    "Key warm rim-light references.\nTap any card to open in Viewer or drag to arrange.",
    { x: 0, y: -190 },
    now + 1,
  );
  return [board];
}
