import { tr, type TranslationKey } from "../i18n/core.ts";
import { errorText, failureText, localizedError, showText, storeFailure, type MessageText, type StoredFailure } from "./errorText.ts";
import { READ_ONLY_STATUS } from "./readOnly.ts";
import {resolveLists} from "./listDelta.ts";
import { TransferFailure, TransferSessionStalled, NetworkError, deleteCachedThumbnails, evictImageLoaders, isRecentThumbnail, mediaPath, type BatchUpdateResult, type ItemUpdate, type PendingUpload, type PhoenixClient } from "./api.ts";
import { compareItems, folderSubtreeIds, matchesBrowse, retainNewest, type BrowseOptions } from "./logic.ts";
import {
  assignedTagsSql,
  CATALOG_FORMAT,
  countCatalog,
  itemBodiesSql,
  itemCountSql,
  metaSql,
  setMeta,
  storedFieldsSql,
  writeItems,
  duplicateClustersSql,
  duplicateMembersSql,
  monthKeys,
  formatSql,
  randomImageIdSql,
  schema,
  searchCatalog,
  sidebarCountsSql,
  subtreeTagCountsSql,
  updateCatalog,
  type Statement,
} from "./catalog.ts";
import {
  hasTagHierarchy,
  normalizeTagParents,
  tagHierarchyIndex,
  type TagParentsMap,
} from "./tagHierarchy.ts";
import {
  collectionQueryKey,
  compileCollectionQuery,
  duplicateClustersFromItems,
  mergeTagSummaries,
  pickRandomImage,
  SIDEBAR_RECENT_CAP,
  sidebarCountsFromItems,
  tagSummariesFromItems,
} from "./collections/index.ts";
import type {
  CollectionPage,
  CollectionQuery,
  CollectionSort,
  DuplicateCluster,
  SidebarCounts,
  SmartFolderPreset,
  TagSummaryEntry,
} from "./studioContracts.ts";
import * as disk from "./nativeBridge.ts";
import { listPage, type PageClient } from "./listPaging.ts";
import { SuzakuApiError, originalUrl, thumbnailUrl, type DeltaItem, type PhoenixFolder, type PhoenixItem, type SyncDelta } from "./protocol.ts";
import { storage, type KeyValueStore } from "./storage.ts";

export type { PendingUpload, ItemUpdate };
export interface OfflineIndexSnapshot {
  serverUrl: string;
  serverEpoch: number;
  folders: readonly PhoenixFolder[];
  /** Bounded window of the index. search() visits every stored record. */
  items: PhoenixItem[];
  lastSyncedAt: number;
}
export interface PinProgress { folderId: string; done: number; total: number; bytes: number }
/** `resync` marks a full sync started by 410 Gone; it resumes from the cursor after a restart. */
interface Checkpoint { serverEpoch: number; since: number; afterId: number; lastSyncedAt: number; resync?: boolean }
const NO_CHECKPOINT: Checkpoint = { serverEpoch: 0, since: 0, afterId: 0, lastSyncedAt: 0 };
/** The layout before item bodies moved to SQLite: one MMKV key per item, a paged id directory
 * and a journal for interrupted batches. Read once to import an existing install. */
interface LegacyWrite {
  records: [string, PhoenixItem | null][];
  pages: [number, string[]][];
  count: number;
  checkpoint?: Checkpoint;
}
/** What a page merge needs of a stored body. */
type StoredFields = { modifiedAt?: number; url?: string | null; annotation?: string | null; commentCount?: number } | null | undefined;
/** `resync`: "start" forgets the ids seen so far, "page" records the page's ids, and "end"
 * also deletes every stored item the resync never received. */
interface SaveOptions { checkpoint?: Checkpoint; initial?: boolean; cache: boolean; resync?: "start" | "page" | "end"; files?: Cache }
/** Raw server bodies kept in memory while SQLite holds the library. */
const CACHE_LIMIT = 2 * 4096;
/** Newest bodies MMKV keeps so a cold start shows the library before SQLite answers. */
const FRONT_LIMIT = 120;
/** Ids per SQLite statement when reading bodies back. */
const LOAD_CHUNK = 500;
export type QueueEntry = ({ key: number; type: "edit"; id: string; update: ItemUpdate } |
  { key: number; type: "upload"; filename: string; sizeBytes?:number; payloadPath?: string; attempts?: number; confirmedBytes?: number; busyCount?: number; retryAt?: number }) & StoredFailure;
/** Upload metadata in MMKV. The base64 payload lives in the disk cache (`payloadPath`), inline only without native storage. */
type StoredUpload = Omit<PendingUpload, "dataBase64"> & { dataBase64?: string; payloadPath?: string };
type ReplayChanges = (changed: ReadonlySet<string>, entering: ReadonlySet<string>) => void;
type SyncClient = {
  syncDelta(
    since: number | undefined,
    limit?: number,
    afterId?: number,
    options?: { checkTombstones?: boolean; fullSync?: boolean },
  ): Promise<SyncDelta>;
};
type WriteClient = Pick<PhoenixClient, "updateItem" | "uploadItem"> & Partial<Pick<PhoenixClient, "updateItems" | "batchUpdateLimit">>;
type PinClient = Pick<PhoenixClient, "baseUrl" | "token" | "items"> & Partial<Pick<PhoenixClient, "itemsPage">>;
type Cache = Pick<typeof disk, "hasCacheFile" | "downloadToCache" | "deleteCacheFile">;
type Payloads = Pick<typeof disk, "writeCacheFile" | "readCacheFile" | "deleteCacheFile"> & { nativeAvailable?: () => boolean };
/** Lets background plugins keep sidecar data with a pinned video and drop it when the video is released. */
export const pinHooks: { pinned?: (item: PhoenixItem) => Promise<void>; released?: (id: string) => Promise<void> } = {};
// A rapid switch back to a library can overlap its previous instance. Only the
// instance with an uninterrupted sequence of writes can use local count deltas.
// A switch costs one recount in the next transaction. Never retain a library here.
let countOwner: symbol | undefined;
let pendingBodies = 0;

const CHUNK = 96 * 1024;
const PAGE = 256;
export const MAX_RESULT_ITEMS = 4096;
/** Parallel downloads or removals per folder, the items listed ahead of them, and how often the pin
 * writes its membership and byte estimate to MMKV. */
const PIN_WORKERS = 4;
const PIN_QUEUE = 240;
const PIN_PAGE = 120;
const PIN_CHECKPOINT_MS = 2000;
/** Consecutive no-progress failures before a queued upload is parked for a manual retry. */
export const MAX_UPLOAD_ATTEMPTS = 3;
/**
 * Old queue entries use the base64 fallback with its original 32 MiB limit.
 * Native transfers on both platforms use a file reference and a separate streaming limit.
 * Base64 grows 3 raw bytes to 4 characters, so the encoded cap is ~44.7 MiB, well under
 * phoenixd's 64 MiB request body limit.
 */
export const MAX_IMPORT_BYTES = 32 * 1024 * 1024;
export const MAX_UPLOAD_ENCODED_CHARS = Math.ceil(MAX_IMPORT_BYTES / 3) * 4;
/** Cap for scanning one folder's whole subtree in the offline index (browse results stay at MAX_RESULT_ITEMS). */
export const MAX_FOLDER_SCAN = 1_000_000;
export const FOLDER_PAGE_SIZE = 200;
export const UPLOAD_TIMED_OUT: TranslationKey = "error.upload_timed_out";
/**
 * Statuses that say "try again later" rather than "this entry is wrong". While Suzaku Desktop is
 * in Read-Only Mode (423) queued changes wait until it is turned off.
 */
const transient = (status: number) => status === READ_ONLY_STATUS || status === 401 || status === 403 || status === 408 || status === 429 || (status >= 500 && status !== 507);

// The header is the commit point. While the inactive bank is written, readers still
// see the last complete value. Small values live directly in their key.
class Records {
  readonly prefix: string;
  readonly kv: KeyValueStore;
  constructor(serverUrl: string, kv: KeyValueStore) {
    this.prefix = `suzaku/1/${encodeURIComponent(serverUrl)}/`;
    this.kv = kv;
  }
  read<T>(key: string, fallback: T): T {
    const raw = this.kv.getString(this.prefix + key);
    if (raw === undefined) return fallback;
    if (!raw.startsWith("@")) return JSON.parse(raw) as T;
    const [bank, count] = raw.slice(1).split(":");
    const chunks: string[] = [];
    for (let i = 0; i < Number(count); i++) {
      const chunk = this.kv.getString(`${this.prefix}${key}:${bank}:${i}`);
      if (chunk === undefined) throw localizedError("error.offline_record_incomplete");
      chunks.push(chunk);
    }
    return JSON.parse(chunks.join("")) as T;
  }
  write(key: string, value: unknown) {
    const raw = JSON.stringify(value);
    const path = this.prefix + key;
    const old = this.kv.getString(path);
    if (raw.length < CHUNK) this.kv.set(path, raw);
    else {
      const bank = old?.startsWith("@a:") ? "b" : "a";
      let count = 0;
      for (let start = 0; start < raw.length;) {
        let end = Math.min(start + CHUNK, raw.length);
        const last = raw.charCodeAt(end - 1);
        if (last >= 0xd800 && last <= 0xdbff && end < raw.length) end--;
        this.kv.set(`${path}:${bank}:${count++}`, raw.slice(start, end));
        start = end;
      }
      this.kv.set(path, `@${bank}:${count}`);
    }
    this.clean(path, old);
  }
  remove(key: string) {
    const path = this.prefix + key;
    const old = this.kv.getString(path);
    this.kv.remove(path);
    this.clean(path, old);
  }
  private clean(path: string, old?: string) {
    if (!old?.startsWith("@")) return;
    const [bank, count] = old.slice(1).split(":");
    for (let i = 0; i < Number(count); i++) this.kv.remove(`${path}:${bank}:${i}`);
  }
}

// Adjacent uniform edits share a payload on disk. Each logical entry retains
// its own key, acknowledgement and failure state. Legacy entries read as-is.
let queueRevision=0;
type Run = {type:"run"; key:number; ids:string[]; update:ItemUpdate};
function expandQueue(records:(Run|QueueEntry)[]) {
  const queue:QueueEntry[]=[];
  for(const r of records) {
    if(r.type!=="run") queue.push(r);
    else r.ids.forEach((id,i)=>{ queue.push({type:"edit",id,key:r.key+i,update:r.update}); });
  }
  return queue;
}

const transferServers = "suzaku/transferServers";
// All paired libraries share the same native background session.
const transferResumeAt = "suzaku/transferResumeAt";
const SESSION_BACKOFF_MS = 60_000;
export function recoverTransfers() {
  if (!disk.nativeAvailable()) return;
  const servers: string[] = JSON.parse(storage.getString(transferServers) ?? "[]");
  const paths = servers.flatMap(url => new Records(url, storage).read<QueueEntry[]>("queue", [])
    .flatMap(e => e.type === "upload" && disk.validTransfer(e.payloadPath) ? [e.payloadPath] : []));
  void disk.recoverTransfers(paths);
}

function itemKey(id: string) { return "item/" + encodeURIComponent(id); }

/** A stored record with the shape every reader relies on, or null. */
function validItem(item: unknown): PhoenixItem | null {
  const i = item as PhoenixItem | null;
  if (!i || typeof i.name !== "string" || !Array.isArray(i.tags) || !Array.isArray(i.folders) || !Array.isArray(i.palettes)) return null;
  return i;
}

/** Applies a delta page to what is stored: a row strictly older than the stored one is
 * skipped, and a delta that omits `url` / `annotation` keeps the stored value. */
function mergeRows(items: readonly (PhoenixItem | DeltaItem)[], deletedIds: readonly string[], stored: (id: string) => StoredFields) {
  const changes = new Map<string, PhoenixItem | null>();
  for (const item of items) {
    const old = stored(item.id);
    if (old?.modifiedAt !== undefined && item.modifiedAt !== undefined && old.modifiedAt > item.modifiedAt) continue;
    const commentCount = item.commentCount ?? old?.commentCount;
    changes.set(item.id, {
      ...item,
      ...(commentCount !== undefined ? { commentCount } : {}),
      url: item.url ?? old?.url ?? "",
      annotation: item.annotation ?? old?.annotation ?? "",
    });
  }
  for (const id of deletedIds) changes.set(id, null);
  return changes;
}

/**
 * Identifies existing items whose `modifiedAt` advanced on the server so their cached thumbnail
 * (disk + in-memory `ImageLoader`) is invalidated without touching pinned originals.
 */
function collectUpdatedThumbnailIds(
  items: readonly (PhoenixItem | DeltaItem)[],
  changes: ReadonlyMap<string, PhoenixItem | null>,
  stored: (id: string) => StoredFields,
): string[] {
  const stale = new Set<string>();
  for (const item of items) {
    if (!changes.has(item.id)) continue;
    const old = stored(item.id);
    if (
      old != null &&
      item.modifiedAt !== undefined &&
      (old.modifiedAt === undefined || item.modifiedAt > old.modifiedAt)
    ) {
      stale.add(item.id);
    }
  }
  return [...stale];
}

// Folder snapshots are immutable. Comparing their scalar fields once on reconnect
// avoids re-encoding MB of unchanged JSON and rebuilding every directory index.
function sameFolder(a: PhoenixFolder, b: PhoenixFolder) {
  return a === b || (a.id === b.id && a.name === b.name && a.parentId === b.parentId && a.parent === b.parent
    && a.childCount === b.childCount && a.itemCount === b.itemCount && a.recursiveItemCount === b.recursiveItemCount
    && a.unseenCount === b.unseenCount && a.modifiedAt === b.modifiedAt && a.coverItemId === b.coverItemId
    && a.pinned === b.pinned && a.color === b.color && a.numericId === b.numericId && a.description === b.description
    && a.isLocked === b.isLocked && a.isPasswordProtected === b.isPasswordProtected && a.passwordTips === b.passwordTips);
}

export function protectedFolderSubtreeIds(folders: readonly PhoenixFolder[]): Set<string> {
  const byId = new Map<string, PhoenixFolder>();
  for (const folder of folders) byId.set(folder.id, folder);
  // 1 = visiting (cycle guard), 2 = unprotected, 3 = protected
  const state = new Map<string, 1 | 2 | 3>();
  const out = new Set<string>();
  const check = (id: string): boolean => {
    const memo = state.get(id);
    if (memo === 3) return true;
    if (memo === 2 || memo === 1) return false;
    const folder = byId.get(id);
    if (!folder) return false;
    if (folder.isLocked || folder.isPasswordProtected) {
      state.set(id, 3);
      out.add(id);
      return true;
    }
    state.set(id, 1);
    const ancestorProtected = folder.parentId ? check(folder.parentId) : false;
    state.set(id, ancestorProtected ? 3 : 2);
    if (ancestorProtected) out.add(id);
    return ancestorProtected;
  };
  for (const folder of folders) check(folder.id);
  return out;
}

function sanitizeFoldersForOfflineDisk(folders: readonly PhoenixFolder[], protectedIds: ReadonlySet<string>): readonly PhoenixFolder[] {
  if (protectedIds.size === 0) return folders;
  return folders.map((folder) => {
    if (!protectedIds.has(folder.id)) return folder;
    return {
      ...folder,
      isLocked: true,
      isPasswordProtected: true,
      itemCount: 0,
      recursiveItemCount: 0,
      ...(folder.unseenCount !== undefined ? { unseenCount: 0 } : {}),
      coverItemId: undefined,
    };
  });
}

export function applyItemUpdate(item: PhoenixItem, update: ItemUpdate): PhoenixItem {
  const { trash, annotation, url, ...fields } = update.addTags||update.removeTags||update.addFolders||update.removeFolders?resolveLists(item,update):update;
  return { ...item, ...fields, annotation: annotation === undefined ? item.annotation : annotation ?? "",
    url: url === undefined ? item.url : url ?? "", trashed: trash ?? item.trashed };
}

export class OfflineLibrary {
  readonly serverUrl: string;
  private readonly records: Records;
  private readonly kv: KeyValueStore;
  private indexed?: Promise<boolean>;
  private rebuilding = false;
  private retryAfter = 0;
  private failures = 0;
  private generation = 0;
  // Aggregate reads (sidebar counts, tag counts, duplicate pages) are memoized until the
  // next write batch. Every catalog write bumps `writes`, so optimistic edits that never
  // change the sync revision still invalidate. Memory only; never caches a failed read.
  private writes = 0;
  private readonly reads = new Map<string, Promise<string[] | null>>();
  private parsedTags?: {
    rows: string[];
    subtreeRows: string[] | null;
    tagParents: TagParentsMap;
    assigned: Map<string, { name: string; count: number }>;
  };
  private cachedTagParents?: TagParentsMap;
  private async write(statements: Statement[], rebuild = false) {
    this.writes++;
    this.reads.clear();
    try { return await disk.catalog(this.serverUrl, statements, rebuild); }
    finally { this.writes++; this.reads.clear(); }
  }
  private cachedRead(statement: Statement): Promise<string[] | null> {
    const key = JSON.stringify(statement);
    const hit = this.reads.get(key);
    if (hit) return hit;
    const writes = this.writes, generation = this.generation;
    const read = disk.catalog(this.serverUrl, [statement]).then(rows => {
      if (!rows || writes !== this.writes || generation !== this.generation) this.reads.delete(key);
      return rows;
    }, error => { this.reads.delete(key); throw error; });
    if (this.reads.size >= 64) this.reads.clear();
    this.reads.set(key, read);
    return read;
  }
  private indexNote: MessageText | null = null;
  /** Why offline search is limited right now; empty once the whole index is ready. */
  get indexStatus(): string { return this.indexNote ? showText(this.indexNote) : ""; }
  /** SQLite holds the library. Without the native module (tests, a JS-only runtime) the
   * library lives in memory for the life of this object. */
  private readonly persistent: boolean;
  /** Raw server bodies by id; null is a known deletion. Complete in memory mode, a bounded
   * cache of what was shown or loaded when SQLite holds the library. */
  private readonly bodies = new Map<string, PhoenixItem | null>();
  /** Count, checkpoint and initial-sync flag: loaded from SQLite (`loaded`) or kept here. */
  private stored = { count: 0, checkpoint: NO_CHECKPOINT, initial: false };
  /** Memory mode's ids received by a running resync (SQLite keeps them in `resync_seen`). */
  private resyncSeen = new Set<string>();
  private loaded = false;
  private importing = false;
  /** Readers wait while SQLite opens. While it is unavailable, or still importing an older
   * install, they see only the bodies in memory. */
  private get fallback() { return this.persistent && (this.importing || (!this.rebuilding && !!this.indexNote)); }
  /** True while reads see only the bodies in memory. */
  get indexRebuilding(): boolean { return this.fallback; }
  private tree?: readonly PhoenixFolder[];
  private readonly owner = Symbol();
  private front: (PhoenixItem | string)[] | null = null;
  private syncTask?: Promise<SyncResult>;
  private readonly pendingWindowChangeIds = new Set<string>();
  private pendingWindowChangeCount = 0;
  private needsFullWindowReconcile = false;
  private pendingWindowRevision = 0;
  private flushTask?: Promise<void>;
  private retryDuringFlush = false;
  private pinTask: Promise<unknown> = Promise.resolve();
  private readonly pinRequests = new Map<string, Promise<void>>();
  get downloadingPins() { return this.pinRequests.size > 0; }
  private readonly payloads: Payloads;

  constructor(serverUrl: string, kv: KeyValueStore = storage, payloads: Payloads = disk) {
    this.serverUrl = serverUrl;
    this.payloads = payloads;
    this.kv = kv;
    this.records = new Records(serverUrl, kv);
    this.persistent = disk.catalogAvailable();
    try {
      const cached = this.records.read<unknown>("front", null);
      if (Array.isArray(cached)) {
        this.front = cached.slice(0, FRONT_LIMIT).filter(e => typeof e === "string" || validItem(e));
        for (const e of this.front) if (typeof e !== "string") this.bodies.set(e.id, e);
      }
    } catch { /* an unreadable cold-start cache only costs the first paint */ }
    if (this.persistent) this.rebuild();
  }

  // Only the derived rows carry optimistic changes. The stored server bodies are retained for
  // discard/rejection. A tiny dirty-ID table also reconciles an interrupted acknowledgement.
  private projectedQueue?:QueueEntry[];
  private projected=new Map<string,ItemUpdate[]>();
  private updatesById(){
    if(this.projectedQueue===this.queue)return this.projected;
    const updates = new Map<string,ItemUpdate[]>();
    for (const entry of this.queue) if (entry.type === "edit" && !entry.error) {
      const list = updates.get(entry.id) ?? [];
      list.push(entry.update);
      updates.set(entry.id, list);
    }
    this.projectedQueue=this.queue;
    this.projected=updates;
    return updates;
  }
  private async project(ids: string[]) {
    const generation = this.generation;
    const updates=this.updatesById();
    // Never serialize thousands of FTS bodies in one JS frame.
    for (let offset=0; offset<ids.length; offset+=128) {
      if (offset) await new Promise<void>(resolve => setTimeout(resolve,0));
      if (generation !== this.generation) return null;
      const page = ids.slice(offset,offset+128);
      const bodies = await this.load(page);
      if (!bodies) return null;
      const result = await this.write([
        ...updateCatalog(page.map(id => {
          const raw = bodies.get(id) ?? null;
          return [id, raw && (updates.get(id)?.reduce(applyItemUpdate,raw) ?? raw)] as const;
        })),
        ["DELETE FROM dirty WHERE id=?", page.map(id=>[id])],
        ["INSERT OR IGNORE INTO dirty VALUES(?)",page.filter(id=>updates.has(id)).map(id=>[id])],
      ]);
      if (!result) return null;
    }
    return [];
  }

  private failed() {
    this.rebuilding = false;
    this.failures++;
    const paused = this.failures >= 6;
    this.indexNote = { key: paused ? "store.search_limited_space" : "store.search_limited_retrying" };
    this.retryAfter = paused ? Infinity : Date.now() + 5000 * 2 ** (this.failures - 1);
    return false;
  }
  rebuild() {
    this.markFullWindowReconcile();
    const generation = ++this.generation;
    this.reads.clear();
    this.rebuilding = true;
    this.indexNote = { key: "store.checking_offline_search" };
    // Queued page writes finish first, so no two catalog tasks ever interleave.
    const previous = Promise.resolve(this.indexed).catch(() => false);
    this.indexed = previous.then(() => this.restoreIndex(generation)).then(ok => {
      if (generation !== this.generation) return ok;
      if (!ok) return this.failed();
      this.rebuilding = false;
      this.indexNote = null;
      this.retryAfter = 0;
      this.failures = 0;
      return ok;
    }).catch(() => generation === this.generation ? this.failed() : false);
    return this.indexed;
  }
  retryIndex() {
    if (!this.rebuilding && this.retryAfter && Date.now() >= this.retryAfter) void this.rebuild();
  }
  private async restoreIndex(generation: number) {
    // An index written in an older layout is dropped before any current DDL runs against it.
    const format = await this.write(formatSql);
    if (!format || generation !== this.generation) return false;
    // An empty file gets the current layout, with no reserve-space check.
    const current = format[0] === String(CATALOG_FORMAT) || format[0] === "-1";
    const created = await this.write([...schema, ...updateCatalog([], 0)], !current);
    if (!created || generation !== this.generation) return false;
    let meta = await this.readMeta();
    if (!meta || generation !== this.generation) return false;
    if (this.records.read<{count:number}|null>("directory", null) && !meta.imported) {
      this.importing = true;
      try { if (!await this.importLegacy(generation)) return false; }
      finally { this.importing = false; }
      meta = await this.readMeta();
      if (!meta || generation !== this.generation) return false;
    }
    this.stored = { count: meta.count, checkpoint: meta.checkpoint, initial: meta.initial };
    this.loaded = true;
    // Upgrade / reopen sweep: purge any already-cached SQLite items whose folders are protected.
    const protectedOnOpen = this.protectedIds();
    if (protectedOnOpen.size > 0) {
      await this.purgeProtectedItemsInDb(protectedOnOpen, disk);
    }
    this.mirror();
    // The MMKV cold-start bodies give way to what SQLite holds; an id-only front gets bodies.
    const frontIds = this.frontIds();
    const front = await this.load(frontIds, true);
    if (!front) return false;
    if (this.front?.some(e => typeof e === "string")) {
      this.saveFront(frontIds.flatMap(id => front.get(id) ?? []));
    }
    // Derived rows of an interrupted acknowledgement, and every queued edit, are reprojected.
    const dirty = new Set(await disk.catalog(this.serverUrl,[["SELECT id FROM dirty"]]));
    for (const e of this.queue) if (e.type === "edit") dirty.add(e.id);
    if (dirty.size && !await this.project([...dirty])) return false;
    if (meta.imported) await this.dropLegacy();
    await this.fillFront();
    return true;
  }
  /** A library that only syncs, with no server front page yet, keeps its own newest page as the
   * cold-start cache; `frontFilled` marks it so later syncs and starts replace it. */
  private async fillFront() {
    if (!this.persistent || !this.stored.count || (this.frontIds().length && !this.records.read("frontFilled", false))) return;
    const ids = await searchCatalog({ sort: "newest" }, FRONT_LIMIT, 0, false, undefined, stmt => disk.catalog(this.serverUrl, [stmt]));
    const bodies = ids && await this.load(ids);
    if (!ids || !bodies) return;
    this.saveFront(ids.flatMap(id => bodies.get(id) ?? []));
    this.records.write("frontFilled", true);
  }
  private async readMeta() {
    countOwner = pendingBodies ? undefined : this.owner;
    const rows = await this.write([metaSql]);
    if (!rows?.[0]) return null;
    const parsed = JSON.parse(rows[0]) as { count: number; values: Record<string, string> | string | null };
    let values: Record<string, string> = {};
    if (typeof parsed.values === "string") {
      try { values = JSON.parse(parsed.values) as Record<string, string>; } catch { values = {}; }
    } else if (parsed.values && typeof parsed.values === "object") {
      values = parsed.values;
    }
    const value = <T>(key: string, fallback: T): T => {
      try { return values[key] === undefined ? fallback : JSON.parse(values[key]!) as T; } catch { return fallback; }
    };
    return { count: Number(parsed.count) || 0, checkpoint: value("checkpoint", NO_CHECKPOINT),
      initial: value("initialSyncComplete", false), imported: value("imported", false) };
  }
  /** Copies an install's MMKV item store into SQLite, page by page. The checkpoint and the
   * import marker are written last, so an interrupted import starts again from the top. An
   * incomplete MMKV store (a missing body) imports without its checkpoint: a full sync follows. */
  private async importLegacy(generation: number) {
    const journal = this.records.read<LegacyWrite | null>("journal", null);
    const count = journal?.count ?? this.records.read<{count:number}>("directory", { count: 0 }).count;
    const pages = new Map(journal?.pages ?? []);
    const overrides = new Map(journal?.records ?? []);
    const updates = this.updatesById();
    let complete = true;
    let batch: [string, PhoenixItem | null][] = [];
    const flush = async () => {
      if (!batch.length) return true;
      const records = batch;
      batch = [];
      await new Promise<void>(resolve => setTimeout(resolve, 0));
      if (generation !== this.generation) return false;
      countOwner = undefined;
      return !!await this.write([
        ...writeItems(records),
        ...updateCatalog(records.map(([id, raw]) => [id, raw && (updates.get(id)?.reduce(applyItemUpdate, raw) ?? raw)] as const)),
        ["INSERT OR IGNORE INTO dirty VALUES(?)", records.filter(([id]) => updates.has(id)).map(([id]) => [id])],
      ]);
    };
    for (let page = 0; page * PAGE < count; page++) {
      this.indexNote = { key: "store.moving_offline_library", params: { percent: Math.floor(100 * page * PAGE / count) } };
      const ids = pages.get(page) ?? this.records.read<string[] | null>("ids/" + page, null);
      // A page or body that is gone (or unreadable) means the import is incomplete.
      if (!ids) { complete = false; continue; }
      for (const id of ids) {
        let raw: PhoenixItem | null;
        if (overrides.has(id)) raw = overrides.get(id) ?? null;
        else {
          try {
            const stored = this.records.read<PhoenixItem | null | undefined>(itemKey(id), undefined);
            raw = stored === null ? null : validItem(stored);
            if (stored === undefined || (stored !== null && !raw)) { complete = false; continue; }
          } catch { complete = false; continue; }
        }
        batch.push([id, raw]);
        if (batch.length >= 500 && !await flush()) return false;
      }
    }
    if (!await flush()) return false;
    const checkpoint = journal?.checkpoint ?? this.records.read<Checkpoint>("checkpoint", NO_CHECKPOINT);
    return !!await this.write([
      ...(complete ? [setMeta("checkpoint", checkpoint), setMeta("initialSyncComplete", this.records.read("initialSyncComplete", false))] : []),
      setMeta("imported", true),
    ]);
  }
  /** Removes the MMKV item store once SQLite holds it. The checkpoints go first, so a partly
   * removed store can never be imported as complete; the directory goes last, so an interrupted
   * cleanup runs again on the next start. */
  private async dropLegacy() {
    const directory = this.records.read<{count:number}|null>("directory", null);
    if (!directory) return;
    for (const id of this.records.read<LegacyWrite | null>("journal", null)?.records.map(([id]) => id) ?? []) this.records.remove(itemKey(id));
    for (const key of ["checkpoint", "journal", "revision"]) this.records.remove(key);
    for (let page = 0; page * PAGE < directory.count; page++) {
      for (const id of this.records.read<string[]>("ids/" + page, [])) this.records.remove(itemKey(id));
      this.records.remove("ids/" + page);
      await new Promise<void>(resolve => setTimeout(resolve, 0));
    }
    this.records.remove("directory");
  }
  /** Small values a cold start shows before SQLite answers. */
  private mirror() {
    if (!this.persistent) return;
    const { serverEpoch, lastSyncedAt } = this.stored.checkpoint;
    this.records.write("syncInfo", { serverEpoch, lastSyncedAt, count: this.stored.count });
    this.records.write("initialSyncComplete", this.stored.initial);
  }
  private updateIndex(ids:string[]) {
    if (!this.persistent) return;
    this.retryIndex();
    if (!this.indexed) this.rebuild();
    const generation = this.generation;
    // A rebuild reprojects every queued edit, so an unready index can skip this one.
    this.indexed = Promise.resolve(this.indexed).then(async ready => {
      if (!ready || generation !== this.generation) return false;
      return !!await this.project(ids) || (generation === this.generation && this.failed());
    }).catch(() => generation === this.generation ? this.failed() : false);
  }
  /** The stored body of every id in `ids` (null: not in the library), from memory or SQLite.
   * Callers read the returned map, never the cache again: a large page can evict its own
   * first ids. Runs inside or outside the index chain; callers outside it use `ensure`. */
  private async load(ids: readonly string[], refresh = false): Promise<Map<string, PhoenixItem | null> | null> {
    const result = new Map<string, PhoenixItem | null>();
    const missing: string[] = [];
    for (const id of new Set(ids)) {
      const cached = this.bodies.get(id);
      if (!this.persistent) result.set(id, cached ?? null);
      else if (cached !== undefined && !refresh) { result.set(id, cached); this.remember(id, cached); }
      else missing.push(id);
    }
    for (let start = 0; start < missing.length; start += LOAD_CHUNK) {
      const chunk = missing.slice(start, start + LOAD_CHUNK);
      const rows = await disk.catalog(this.serverUrl, [itemBodiesSql(chunk)]);
      if (!rows) return null;
      for (const id of chunk) result.set(id, null);
      for (const row of rows) {
        let item: PhoenixItem | null = null;
        try { item = validItem(JSON.parse(row)); } catch { /* a malformed row reads as missing */ }
        if (item && result.has(item.id)) result.set(item.id, item);
      }
      for (const id of chunk) this.remember(id, result.get(id)!);
    }
    return result;
  }
  /** Raw stored bodies of the `ids` that exist, loading what is not in memory; null while
   * SQLite is unavailable. */
  async ensure(ids: readonly string[]): Promise<Map<string, PhoenixItem> | null> {
    if (this.persistent && ids.some(id => !this.bodies.has(id))) {
      if (!this.indexed) this.rebuild();
      if (!await this.indexed) return null;
    }
    const bodies = await this.load(ids).catch(() => null);
    if (!bodies) return null;
    const found = new Map<string, PhoenixItem>();
    for (const [id, item] of bodies) if (item) found.set(id, item);
    return found;
  }
  /** A raw body with the queued edits applied. */
  projectQueued(item: PhoenixItem): PhoenixItem {
    return this.updatesById().get(item.id)?.reduce(applyItemUpdate, item) ?? item;
  }
  private remember(id: string, item: PhoenixItem | null) {
    this.bodies.delete(id);
    this.bodies.set(id, item);
    if (this.persistent && this.bodies.size > CACHE_LIMIT) this.bodies.delete(this.bodies.keys().next().value!);
  }

  async archiveMonths() {
    if (this.fallback || !await this.indexed) return [];
    return (await disk.catalog(this.serverUrl, [monthKeys]) ?? []).map(Number);
  }
  async indexedPage(options: BrowseOptions, limit: number, offset: number, current: () => boolean, trash = false) {
    this.retryIndex();
    if (this.fallback || !this.indexed || !await this.indexed || options.matches && !options.constraints) return null;
    if (!current()) return [];
    const effectiveOptions: BrowseOptions =
      options.tagParents !== undefined || !hasTagHierarchy(this.tagParents)
        ? options
        : { ...options, tagParents: this.tagParents };
    const scope = effectiveOptions.includeSubfolders && effectiveOptions.folderId
      ? folderSubtreeIds(this.folders, effectiveOptions.folderId) : undefined;
    const ids = await searchCatalog(effectiveOptions,limit,offset,trash,scope,stmt=>disk.catalog(this.serverUrl,[stmt]))
      .catch(() => { this.failed(); return null; });
    const bodies = ids && await this.load(ids).catch(() => null);
    if (!ids || !bodies) return null;
    if (!current()) return [];
    const found: PhoenixItem[] = [];
    const edits = this.updatesById();
    for (const id of ids) {
      const stored = bodies.get(id);
      if (!stored) continue;
      const item = edits.get(id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (trash ? item.trashed : matchesBrowse(item, effectiveOptions, scope)) found.push(item);
    }
    return found;
  }

  async unseenCounts(): Promise<Map<string,number>> {
    if (this.fallback || !await this.indexed) return new Map();
    const rows = await disk.catalog(this.serverUrl, [["SELECT json_array(folder,count(*)) FROM paths WHERE unseen=1 GROUP BY folder"]]);
    return new Map((rows ?? []).map(row => JSON.parse(row) as [string,number]));
  }

  /** Persisted only after the terminal sync delta page (`!page.hasMore`) AND projection commit. */
  get initialSyncComplete(): boolean {
    return !this.persistent || this.loaded ? this.stored.initial : this.records.read<boolean>("initialSyncComplete", false);
  }

  /** Single scalar JSON query for sidebar counts (or local scan fallback when unindexed). */
  async readCounts(
    tagGroups: readonly import("./protocol.ts").TagGroup[] = this.tagGroups,
    tagParents: TagParentsMap = this.tagParents,
  ): Promise<SidebarCounts> {
    this.retryIndex();
    if (!this.fallback && this.indexed && await this.indexed) {
      const rows = await this.cachedRead(sidebarCountsSql).catch(() => null);
      if (rows?.[0]) {
        try {
          const parsed = JSON.parse(rows[0]) as Record<string, number>;
          const all = Math.max(0, Number(parsed.all) || 0);
          const knownNames = new Set(tagGroups.flatMap((g) => g.tags.map((t) => t.toLowerCase())));
          for (const name of tagHierarchyIndex(tagParents).allNames) knownNames.add(name.toLowerCase());
          const assignedTags = Math.max(0, Number(parsed.tags) || 0);
          return {
            all,
            recent: Math.min(all, SIDEBAR_RECENT_CAP),
            unsorted: Math.max(0, Number(parsed.unsorted) || 0),
            favorites: Math.max(0, Number(parsed.favorites) || 0),
            tags: Math.max(assignedTags, knownNames.size),
            untagged: Math.max(0, Number(parsed.untagged) || 0),
            duplicates: Math.max(0, Number(parsed.duplicates) || 0),
            trash: Math.max(0, Number(parsed.trash) || 0),
          };
        } catch { /* fall through to scan */ }
      }
    }
    const active: PhoenixItem[] = [];
    const trashed: PhoenixItem[] = [];
    const edits = this.updatesById();
    for (const stored of this.allItems()) {
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (item.trashed) trashed.push(item);
      else active.push(item);
    }
    return sidebarCountsFromItems(active, trashed, tagGroups, tagParents);
  }

  /**
   * Paged grouped tag summaries merging `tagGroups`, `tagParents`, and SQLite assigned/subtree
   * tag counts. Uses `json_array(tag, count)` column-0 scalar returns with deduplicated parent
   * subtree rollups when a tag hierarchy is present.
   */
  async readTagPage(
    term = "",
    offset = 0,
    limit = 200,
    tagGroups: readonly import("./protocol.ts").TagGroup[] = this.tagGroups,
    tagParents: TagParentsMap = this.tagParents,
  ): Promise<{ readonly entries: readonly TagSummaryEntry[]; readonly nextCursor: string | null }> {
    this.retryIndex();
    if (!this.fallback && this.indexed && await this.indexed) {
      // Every assigned tag in one scan, reused for every page and filter keystroke until the next write.
      const subtreeStmt = subtreeTagCountsSql(tagParents);
      const [rows, subtreeRows] = await Promise.all([
        this.cachedRead(assignedTagsSql).catch(() => null),
        subtreeStmt ? this.cachedRead(subtreeStmt).catch(() => null) : Promise.resolve(null),
      ]);
      if (rows) {
        // The memoized read returns the same array until the next write; parse it once.
        let assigned =
          this.parsedTags?.rows === rows &&
          this.parsedTags.subtreeRows === subtreeRows &&
          this.parsedTags.tagParents === tagParents
            ? this.parsedTags.assigned
            : undefined;
        if (!assigned) {
          assigned = new Map<string, { name: string; count: number }>();
          for (const raw of rows) {
            try {
              const [tag, count] = JSON.parse(raw) as [string, number];
              if (typeof tag === "string" && tag) {
                assigned.set(tag.toLowerCase(), { name: tag, count: Number(count) || 0 });
              }
            } catch { /* skip malformed row */ }
          }
          if (subtreeRows) {
            const hierarchy = tagHierarchyIndex(tagParents);
            for (const raw of subtreeRows) {
              try {
                const [tag, count] = JSON.parse(raw) as [string, number];
                if (typeof tag === "string" && tag) {
                  const lower = tag.toLowerCase();
                  const existing = assigned.get(lower);
                  const displayName = hierarchy.canonicalName.get(lower) ?? existing?.name ?? tag;
                  assigned.set(lower, { name: displayName, count: Number(count) || 0 });
                }
              } catch { /* skip malformed row */ }
            }
          }
          this.parsedTags = { rows, subtreeRows, tagParents, assigned };
        }
        const merged = mergeTagSummaries(assigned, tagGroups, term, tagParents);
        const page = merged.slice(offset, offset + limit);
        return {
          entries: page,
          nextCursor: offset + page.length < merged.length ? String(offset + page.length) : null,
        };
      }
    }
    const items: PhoenixItem[] = [];
    const edits = this.updatesById();
    for (const stored of this.allItems()) {
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (!item.trashed) items.push(item);
    }
    const merged = tagSummariesFromItems(items, tagGroups, term, tagParents);
    const page = merged.slice(offset, offset + limit);
    return {
      entries: page,
      nextCursor: offset + page.length < merged.length ? String(offset + page.length) : null,
    };
  }

  /**
   * Paged exact BLAKE3 duplicate clusters (`GROUP BY digest HAVING count(*) > 1`).
   * Uses `json_array(digest, count)` column-0 scalar returns + bound member ID hydration.
   */
  async readDuplicatePage(
    offset = 0,
    limit = 50,
  ): Promise<{ readonly clusters: readonly DuplicateCluster[]; readonly nextCursor: string | null }> {
    this.retryIndex();
    if (!this.fallback && this.indexed && await this.indexed) {
      const rows = await this.cachedRead(duplicateClustersSql(limit + 1, offset)).catch(() => null);
      if (rows) {
        const hasMore = rows.length > limit;
        const slice = rows.slice(0, limit);
        const digests: string[] = [];
        for (const raw of slice) {
          try {
            const [digest] = JSON.parse(raw) as [string, number];
            if (typeof digest === "string" && digest.length === 64) digests.push(digest.toLowerCase());
          } catch { /* skip malformed */ }
        }
        if (digests.length === 0) return { clusters: [], nextCursor: null };
        const memberIds = await disk.catalog(this.serverUrl, [duplicateMembersSql(digests)]).catch(() => null);
        const bodies = memberIds && await this.load(memberIds).catch(() => null);
        if (memberIds && bodies) {
          const edits = this.updatesById();
          const grouped = new Map<string, PhoenixItem[]>();
          for (const id of memberIds) {
            const stored = bodies.get(id);
            if (!stored) continue;
            const item = edits.get(id)?.reduce(applyItemUpdate, stored) ?? stored;
            if (item.trashed || !item.blake3) continue;
            const d = item.blake3.toLowerCase();
            const bucket = grouped.get(d);
            if (bucket) bucket.push(item);
            else grouped.set(d, [item]);
          }
          const clusters: DuplicateCluster[] = [];
          for (const digest of digests) {
            const members = grouped.get(digest);
            if (members && members.length > 1) {
              clusters.push({ digest, count: members.length, items: members });
            }
          }
          return {
            clusters,
            nextCursor: hasMore ? String(offset + limit) : null,
          };
        }
      }
    }
    const items: PhoenixItem[] = [];
    const edits = this.updatesById();
    for (const stored of this.allItems()) {
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (!item.trashed) items.push(item);
    }
    const all = duplicateClustersFromItems(items);
    const page = all.slice(offset, offset + limit);
    return {
      clusters: page,
      nextCursor: offset + page.length < all.length ? String(offset + page.length) : null,
    };
  }

  /** Picks one random active image from the SQLite index (or local items fallback). */
  async randomImage(excludeId?: string | null, rng: () => number = Math.random): Promise<PhoenixItem | null> {
    this.retryIndex();
    if (!this.fallback && this.indexed && await this.indexed) {
      const target = Math.floor(rng() * 0xffffffff);
      const ids = await disk.catalog(this.serverUrl, [randomImageIdSql(target, excludeId)]).catch(() => null);
      let pickedId = ids?.[0];
      if (!pickedId && excludeId) {
        const retry = await disk.catalog(this.serverUrl, [randomImageIdSql(target)]).catch(() => null);
        pickedId = retry?.[0];
      }
      const raw = pickedId ? (await this.load([pickedId]).catch(() => null))?.get(pickedId) : null;
      const item = raw && this.projectQueued(raw);
      if (item && !item.trashed) return item;
    }
    const items: PhoenixItem[] = [];
    const edits = this.updatesById();
    for (const stored of this.allItems()) {
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (!item.trashed) items.push(item);
    }
    return pickRandomImage(items, excludeId, rng);
  }

  /** Evaluates any `CollectionQuery` against SQLite (or local scan fallback) with exact total and cursors. */
  async readCollectionPage(
    query: CollectionQuery,
    offset: number,
    limit: number,
    current: () => boolean,
    presets: readonly SmartFolderPreset[] = [],
    skipCount = offset > 0,
    tagParents: TagParentsMap = this.tagParents,
  ): Promise<CollectionPage> {
    const key = collectionQueryKey(this.serverUrl, query);
    const compiled = compileCollectionQuery(query, this.folders, presets, Date.now(), tagParents);
    if (!compiled.supported) {
      return {
        key,
        items: [],
        previousCursor: null,
        nextCursor: null,
        total: 0,
        source: "index",
        loading: false,
        error: compiled.unsupportedReason ?? tr("error.open_on_desktop"),
      };
    }
    if (compiled.empty) {
      return {
        key,
        items: [],
        previousCursor: null,
        nextCursor: null,
        total: 0,
        source: "index",
        loading: false,
        error: null,
      };
    }
    const browse = compiled.toBrowseOptions();
    this.retryIndex();
    if (!this.fallback && this.indexed && await this.indexed) {
      if (!current()) {
        return { key, items: [], previousCursor: null, nextCursor: null, total: null, source: "index", loading: false, error: null };
      }
      const [ids, countRows] = await Promise.all([
        searchCatalog(browse, limit + 1, offset, compiled.trash, compiled.folderScope, (stmt) =>
          disk.catalog(this.serverUrl, [stmt]),
        ).catch(() => null),
        skipCount
          ? Promise.resolve(null)
          : disk.catalog(this.serverUrl, [countCatalog(browse, compiled.trash, compiled.folderScope)]).catch(() => null),
      ]);
      if (!current()) {
        return { key, items: [], previousCursor: null, nextCursor: null, total: null, source: "index", loading: false, error: null };
      }
      const bodies = ids && await this.load(ids.slice(0, limit)).catch(() => null);
      if (ids && bodies) {
        const edits = this.updatesById();
        const items: PhoenixItem[] = [];
        for (const id of ids.slice(0, limit)) {
          const stored = bodies.get(id);
          if (!stored) continue;
          const item = edits.get(id)?.reduce(applyItemUpdate, stored) ?? stored;
          if (compiled.matches(item)) items.push(item);
        }
        const total = countRows?.[0] !== undefined ? Number(countRows[0]) : null;
        const hasMore = ids.length > limit;
        return {
          key,
          items,
          previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
          nextCursor: hasMore ? String(offset + limit) : null,
          total: Number.isFinite(total) ? total : null,
          source: this.initialSyncComplete ? "index" : "partial",
          loading: false,
          error: null,
        };
      }
    }
    // Scan fallback when SQLite is unavailable or rebuilding.
    const edits = this.updatesById();
    const matched: PhoenixItem[] = [];
    for (const stored of this.allItems()) {
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (compiled.matches(item)) matched.push(item);
    }
    matched.sort(compiled.compare);
    const slice = matched.slice(offset, offset + limit);
    return {
      key,
      items: slice,
      previousCursor: offset > 0 ? String(Math.max(0, offset - limit)) : null,
      nextCursor: offset + limit < matched.length ? String(offset + limit) : null,
      total: matched.length,
      source: this.initialSyncComplete ? "index" : "partial",
      loading: false,
      error: null,
    };
  }

  async folderPage(folderId: string, options: FolderPageOptions, current: () => boolean) {
    const limit = options.limit ?? FOLDER_PAGE_SIZE;
    const browse: BrowseOptions = {
      folderId,
      includeSubfolders: options.includeSubfolders,
      sort: "newest" as const,
      ...(options.sort ? { sortSpec: options.sort } : {}),
    };
    const indexed = await this.indexedPage(browse,limit+1,options.offset,current);
    const found = indexed ?? (await this.searchAsync(browse,options.offset + limit + 1,current,MAX_FOLDER_SCAN)).slice(options.offset);
    return { items: found.slice(0,limit), hasMore: found.length > limit, fromIndex: true };
  }
  private checkpoint(): Checkpoint {
    if (!this.persistent || this.loaded) return this.stored.checkpoint;
    // Before SQLite answers: the mirrored summary, or an older install's MMKV checkpoint.
    const info = this.records.read<Partial<Checkpoint> | null>("syncInfo", null);
    return info ? { ...NO_CHECKPOINT, serverEpoch: info.serverEpoch ?? 0, lastSyncedAt: info.lastSyncedAt ?? 0 }
      : this.records.read("checkpoint", NO_CHECKPOINT);
  }
  get lastSyncedAt(): number {
    return this.checkpoint().lastSyncedAt;
  }
  get summary() { return this.records.read<Omit<import("./protocol.ts").LibraryStats,"tagGroups"|"tagGroupCount"|"folderCount"> | null>("summary", null); }
  setSummary({name,totalItems,totalTags,similarVersion,extendedImageEdits,imageEditVersion,actions,smartFolders,mobileSearchVersion,batchStatusVersion,listDeltaVersion,imageCopyFormats,removeLocation,discoveryName,readOnlyMode}: import("./protocol.ts").LibraryStats) {
    this.records.write("summary", {name,totalItems,totalTags,similarVersion,extendedImageEdits,imageEditVersion,actions,smartFolders,mobileSearchVersion,batchStatusVersion,listDeltaVersion,imageCopyFormats,removeLocation,discoveryName,readOnlyMode});
  }
  get tagGroups() { return this.records.read<import("./protocol.ts").TagGroup[]>("tagGroups", []); }
  setTagGroups(groups: readonly import("./protocol.ts").TagGroup[]) { this.records.write("tagGroups", groups); }
  get tagParents(): TagParentsMap {
    this.cachedTagParents ??= normalizeTagParents(this.records.read<Record<string, string>>("tagParents", {}));
    return this.cachedTagParents;
  }
  setTagParents(parents: TagParentsMap) {
    const normalized = normalizeTagParents(parents);
    const prev = this.cachedTagParents;
    if (prev) {
      const prevKeys = Object.keys(prev);
      const nextKeys = Object.keys(normalized);
      if (prevKeys.length === nextKeys.length && nextKeys.every((k) => prev[k] === normalized[k])) {
        return;
      }
    }
    this.cachedTagParents = normalized;
    this.parsedTags = undefined;
    this.records.write("tagParents", normalized);
  }
  clearTagParents() {
    this.cachedTagParents = {};
    this.parsedTags = undefined;
    this.records.remove("tagParents");
  }
  private protectedIdsCache: ReadonlySet<string> | null = null;
  private protectedIds(): ReadonlySet<string> {
    this.protectedIdsCache ??= protectedFolderSubtreeIds(this.folders);
    return this.protectedIdsCache;
  }
  isFolderPasswordProtected(folderId: string): boolean {
    return this.protectedIds().has(folderId);
  }
  private filterPersistableItems<T extends PhoenixItem | DeltaItem>(items: readonly T[]): readonly T[] {
    const protectedIds = this.protectedIds();
    if (protectedIds.size === 0 || items.length === 0) return items;
    return items.filter((item) => !item.folders?.some((fid) => protectedIds.has(fid)));
  }
  get folders() {
    this.tree ??= this.records.read<PhoenixFolder[]>("folders", []);
    return this.tree;
  }
  setFolders(folders: readonly PhoenixFolder[], files: Cache = disk) {
    const old = this.tree;
    if (old && old.length === folders.length && old.every((folder, i) => sameFolder(folder, folders[i]!))) return old;
    if (this.lockGeneration !== null && this.syncedProtectedFolderIds === null) {
      this.records.write("syncedProtectedFolderIds", [...protectedFolderSubtreeIds(this.folders)].sort());
    }
    const protectedIds = protectedFolderSubtreeIds(folders);
    this.protectedIdsCache = protectedIds;
    this.records.write("folders", sanitizeFoldersForOfflineDisk(folders, protectedIds));
    this.tree = folders;
    if (protectedIds.size > 0) {
      void this.purgeProtectedItems(protectedIds, files);
      void this.pruneProtectedPins(protectedIds, files);
    }
    return folders;
  }
  get lockGeneration(): string | null {
    return this.records.read<string | null>("lockGeneration", null);
  }
  get syncedProtectedFolderIds(): string[] | null {
    return this.records.read<string[] | null>("syncedProtectedFolderIds", null);
  }
  /**
   * Reconciles a server `lockGeneration` and (when available) protected folder set against what
   * was previously synced.
   *
   * - Unchanged `lockGeneration` (including password rotation or temporary session unlocks): no-op.
   * - Protected-only expansion (a folder became newly password-protected): purges the newly
   *   protected subtree locally (catalog, pins, disk thumbnails, in-memory loaders) WITHOUT
   *   resetting the sync cursor to 0.
   * - Protection removal (a folder transitioned from protected → unprotected, or legacy servers
   *   that omit `protectedFolderIds`): purges any protected items and returns `true` so the caller
   *   re-syncs newly unprotected items back into the catalog.
   */
  private async reconcileLockTopology(
    nextGen: string | undefined,
    nextProtectedIds?: ReadonlySet<string>,
    files: Cache = disk,
  ): Promise<boolean> {
    if (!nextGen) return false;
    const prevGen = this.lockGeneration;
    if (prevGen === nextGen) {
      if (this.syncedProtectedFolderIds === null && nextProtectedIds !== undefined) {
        this.records.write("syncedProtectedFolderIds", [...nextProtectedIds].sort());
      }
      return false;
    }
    const prevProtected =
      this.syncedProtectedFolderIds ??
      (prevGen !== null && this.folders.length > 0 ? [...this.protectedIds()] : null);
    this.records.write("lockGeneration", nextGen);
    if (nextProtectedIds !== undefined) {
      this.records.write("syncedProtectedFolderIds", [...nextProtectedIds].sort());
    }
    const purgeScope = nextProtectedIds ?? this.protectedIds();
    await this.purgeProtectedItems(purgeScope, files);
    if (purgeScope.size > 0) {
      await this.pruneProtectedPins(purgeScope, files);
    }
    if (prevGen === null) {
      return false;
    }
    if (prevProtected !== null && nextProtectedIds !== undefined) {
      return prevProtected.some(id => !nextProtectedIds.has(id));
    }
    return true;
  }
  /**
   * Records the server's `lockGeneration` digest. On upgrade (first time observed) or when
   * folders are only newly protected, affected items are purged locally without resetting the
   * sync cursor. Only when a folder transitions from protected → unprotected (or when an older
   * server omits protected folder IDs) does the cursor reset into a full resync so newly
   * unprotected items come back. Returns `true` when the caller should trigger a sync.
   */
  async noteLockGeneration(
    nextGen: string | undefined,
    filesOrProtected?: Cache | ReadonlySet<string>,
    filesArg?: Cache,
  ): Promise<boolean> {
    const isProtectedSet = (value: Cache | ReadonlySet<string> | undefined): value is ReadonlySet<string> =>
      value instanceof Set || (typeof value === "object" && value !== null && !("deleteCacheFile" in value));
    const nextProtectedIds = isProtectedSet(filesOrProtected) ? filesOrProtected : undefined;
    const files: Cache = isProtectedSet(filesOrProtected) ? (filesArg ?? disk) : (filesOrProtected ?? disk);
    const needsFullResync = await this.reconcileLockTopology(nextGen, nextProtectedIds, files);
    if (!needsFullResync) return false;
    await this.resetForFullResync();
    return true;
  }
  /** Resets the sync checkpoint into a full resync (same mechanism as 410 Gone). */
  private async resetForFullResync(): Promise<void> {
    const restart: Checkpoint = { ...this.checkpoint(), since: 0, afterId: 0, resync: true };
    await this.save([], [], { cache: false, checkpoint: restart, resync: "start" }).done;
  }
  private purgeProtectedItemsInMemory(protectedIds: ReadonlySet<string>): string[] {
    if (protectedIds.size === 0) return [];
    const removed: string[] = [];
    for (const [id, item] of [...this.bodies]) {
      if (item && item.folders.some(fid => protectedIds.has(fid))) {
        removed.push(id);
        this.bodies.delete(id);
        if (!this.persistent && this.stored.count > 0) this.stored.count--;
      }
    }
    const removedSet = new Set(removed);
    if (this.front) {
      const nextFront = this.front.filter(e => {
        if (typeof e === "string") return !removedSet.has(e);
        if (removedSet.has(e.id) || e.folders.some(fid => protectedIds.has(fid))) {
          removedSet.add(e.id);
          return false;
        }
        return true;
      });
      if (nextFront.length !== this.front.length) this.saveFront(nextFront);
    }
    const allRemoved = [...removedSet];
    if (allRemoved.length > 0) this.markFullWindowReconcile();
    return allRemoved;
  }
  private async purgeProtectedItemsInDb(protectedIds: ReadonlySet<string>, files: Cache = disk): Promise<string[]> {
    if (!this.persistent || protectedIds.size === 0) return [];
    const folderList = JSON.stringify([...protectedIds]);
    const matching = await disk.catalog(this.serverUrl, [
      ["SELECT DISTINCT item FROM paths WHERE folder IN (SELECT value FROM json_each(?))", [[folderList]]],
    ]);
    if (!matching || matching.length === 0) return [];
    const idRows = matching.map(id => [id]);
    const rows = await this.write([
      ["DELETE FROM item WHERE id=?", idRows],
      ["DELETE FROM media WHERE id=?", idRows],
      ["DELETE FROM dirty WHERE id=?", idRows],
      ["DELETE FROM resync_seen WHERE id=?", idRows],
      itemCountSql,
    ]);
    if (!rows) return [];
    this.stored.count = Number(rows.at(-1)) || 0;
    const purgedSet = new Set(matching);
    for (const id of matching) this.bodies.delete(id);
    if (this.front) {
      const nextFront = this.front.filter(e => !purgedSet.has(typeof e === "string" ? e : e.id));
      if (nextFront.length !== this.front.length) this.saveFront(nextFront);
    }
    this.markFullWindowReconcile();
    this.mirror();
    await this.purgeOfflineMediaForItems(matching, files);
    return matching;
  }
  /**
   * Purges all locally cached media for removed/tombstoned/protected items: in-memory
   * `ImageLoader` entries, disk thumbnails, cached `original` files, `pinHooks` sidecars, and
   * `pin/<folderId>` membership entries so full-resolution offline copies never survive locking
   * or tombstoning.
   */
  private async purgeOfflineMediaForItems(ids: readonly string[], files: Cache = disk): Promise<void> {
    if (ids.length === 0) return;
    const uniqueIds = [...new Set(ids)];
    const idSet = new Set(uniqueIds);
    for (const fid of new Set([...this.pinnedFolderIds, ...this.pendingPins])) {
      const key = this.pinKey(fid);
      const members = this.records.read<string[]>(key, []);
      if (members.length === 0) continue;
      const next = members.filter(id => !idSet.has(id));
      if (next.length !== members.length) this.records.write(key, next);
    }
    evictImageLoaders(uniqueIds, this.serverUrl);
    await Promise.allSettled([
      deleteCachedThumbnails(this.serverUrl, uniqueIds, this.kv, files),
      ...uniqueIds.map(id => Promise.resolve().then(() => pinHooks.released?.(id)).catch(() => {})),
      ...uniqueIds.map(id => files.deleteCacheFile(mediaPath(this.serverUrl, id, "original"))),
    ]);
  }
  /**
   * Purges any already-cached items (in memory, MMKV cold-start front, SQLite catalog, disk
   * thumbnail/original caches, pin hooks, and pin membership) whose folders intersect `protectedIds`.
   */
  async purgeProtectedItems(protectedIds?: ReadonlySet<string>, files: Cache = disk): Promise<string[]> {
    const ids = protectedIds ?? this.protectedIds();
    if (ids.size === 0) return [];
    const memoryRemoved = this.purgeProtectedItemsInMemory(ids);
    if (memoryRemoved.length > 0) {
      evictImageLoaders(memoryRemoved, this.serverUrl);
    }
    if (!this.persistent) {
      if (memoryRemoved.length > 0) {
        await this.purgeOfflineMediaForItems(memoryRemoved, files);
      }
      return memoryRemoved;
    }
    this.retryIndex();
    if (!this.indexed) this.rebuild();
    const generation = this.generation;
    let dbRemoved: string[] = [];
    const done = Promise.resolve(this.indexed).then(async ready => {
      if (!ready || generation !== this.generation) return false;
      dbRemoved = await this.purgeProtectedItemsInDb(ids, files);
      return true;
    });
    this.indexed = done.catch(() => generation === this.generation ? this.failed() : false);
    await done.catch(() => false);
    const dbRemovedSet = new Set(dbRemoved);
    const memoryOnly = memoryRemoved.filter(id => !dbRemovedSet.has(id));
    if (memoryOnly.length > 0) {
      await this.purgeOfflineMediaForItems(memoryOnly, files);
    }
    return [...new Set([...memoryRemoved, ...dbRemoved])];
  }
  /**
   * Automatically cancels and unpins any pinned or pending folder that entered the password-
   * protected set, removing its offline cached files so `requeuePins` never retries it forever.
   */
  async pruneProtectedPins(protectedIds?: ReadonlySet<string>, files: Cache = disk): Promise<string[]> {
    const ids = protectedIds ?? this.protectedIds();
    if (ids.size === 0) return [];
    const affected = [...new Set([...this.pinnedFolderIds, ...this.pendingPins])].filter(fid => ids.has(fid));
    if (affected.length === 0) return [];
    // Immediately strip from pending jobs & cancel in-flight workers synchronously.
    this.records.write("pinJobs", this.pendingPins.filter(fid => !ids.has(fid)));
    for (const fid of affected) this.cancelPinFolder(fid);
    await Promise.allSettled(affected.map(fid => this.unpinFolderOffline(fid, files)));
    return affected;
  }
  /** Items in the offline library. */
  get count() {
    if (!this.persistent || this.loaded) return this.stored.count;
    return this.records.read<{ count?: number } | null>("syncInfo", null)?.count
      ?? this.records.read<{ count: number }>("directory", { count: 0 }).count;
  }
  private readRawItem(id: string): PhoenixItem | null {
    const cached = this.bodies.get(id);
    if (cached !== undefined) return cached;
    if (!this.persistent || this.loaded) return null;
    // Until SQLite answers, an install that still has the MMKV item store reads from it.
    try { return validItem(this.records.read(itemKey(id), null)); } catch { return null; }
  }
  /** A body that is on screen: it stays in the cache, so window updates can see it. */
  private displayItem(id: string) {
    const item = this.readRawItem(id);
    if (item && this.persistent) this.remember(id, item);
    return item;
  }
  /** False when SQLite holds the library and this body is not in memory, so a synchronous
   * read cannot tell a missing item from one it has not loaded. */
  knows(id: string) {
    return !this.persistent || this.bodies.has(id) || !!this.readRawItem(id);
  }
  projectedItem(id: string) {
    const item = this.projectedItemIncludingTrashed(id);
    return item?.trashed ? undefined : item;
  }
  /** Projected record including trashed items (needed when restoring items beyond the 500-item Trash cache). */
  projectedItemIncludingTrashed(id: string) {
    const raw = this.displayItem(id);
    if (!raw) return;
    return this.updatesById().get(id)?.reduce(applyItemUpdate, raw) ?? raw;
  }
  /** Reconcile one durable checkpoint, including uploads and rejected trash edits. */
  reconcileWindow(rows: readonly PhoenixItem[], changed: ReadonlySet<string>, entering: ReadonlySet<string>) {
    const missing = new Set(entering);
    const next: PhoenixItem[] = [];
    let updated = false;
    for (const row of rows) {
      missing.delete(row.id);
      if (!changed.has(row.id) || !this.knows(row.id)) { next.push(row); continue; }
      const current = this.projectedItem(row.id);
      if (current) next.push(current);
      updated ||= current !== row;
    }
    const added: PhoenixItem[] = [];
    for (const id of missing) {
      const current = this.projectedItem(id);
      if (current) added.push(current);
    }
    if (added.length) return retainNewest([...added.reverse(), ...next], MAX_RESULT_ITEMS);
    return updated ? next : rows;
  }
  getItem(id: string) {
    const item = this.readRawItem(id);
    return item?.trashed ? null : item;
  }
  setFrontPage(items: readonly PhoenixItem[]) {
    const safeItems = this.filterPersistableItems(items);
    const prev = this.frontIds();
    const nextIds = safeItems.map(i => i.id);
    this.upsert(safeItems);
    const front = safeItems.slice(0, FRONT_LIMIT);
    this.saveFront(front.map(i => this.readRawItem(i.id) ?? i));
    this.records.remove("frontFilled");
    if (prev.length !== front.length || prev.some((id, i) => id !== front[i]!.id)) {
      this.recordPendingWindowChanges(nextIds);
    }
  }
  /** Ids of the cold-start cache, newest first; an older install stored ids only. */
  private frontIds(): string[] {
    return (this.front ?? []).map(e => typeof e === "string" ? e : e.id);
  }
  private saveFront(entries: (PhoenixItem | string)[]) {
    this.records.write("front", entries);
    this.front = entries;
  }
  /** Keeps the cold-start bodies in step with the library. */
  private refreshFront(changes: ReadonlyMap<string, PhoenixItem | null>) {
    const front = this.front;
    if (!front) return;
    const id = (e: PhoenixItem | string) => typeof e === "string" ? e : e.id;
    if (!front.some(e => changes.has(id(e)))) return;
    this.saveFront(front.flatMap(e => {
      if (!changes.has(id(e))) return [e];
      const item = changes.get(id(e));
      return item ? [item] : [];
    }));
  }
  private recordPendingWindowChanges(ids: readonly string[]) {
    if (ids.length === 0) return;
    this.pendingWindowRevision++;
    if (this.needsFullWindowReconcile) {
      this.pendingWindowChangeCount += ids.length;
      return;
    }
    for (const id of ids) {
      if (this.pendingWindowChangeIds.has(id)) continue;
      this.pendingWindowChangeIds.add(id);
      this.pendingWindowChangeCount++;
      if (this.pendingWindowChangeIds.size > MAX_RESULT_ITEMS) {
        this.needsFullWindowReconcile = true;
        this.pendingWindowChangeIds.clear();
        return;
      }
    }
  }
  private markFullWindowReconcile() {
    this.pendingWindowRevision++;
    this.needsFullWindowReconcile = true;
    this.pendingWindowChangeIds.clear();
  }
  peekPendingWindowChanges(): PendingWindowChanges {
    const fullReconcile = this.needsFullWindowReconcile;
    if (!fullReconcile && this.pendingWindowChangeIds.size === 0) {
      return {
        applied: 0,
        changedIds: EMPTY_CHANGED_IDS,
        fullReconcile: false,
        revision: this.pendingWindowRevision,
      };
    }
    return {
      applied: fullReconcile ? this.pendingWindowChangeCount : this.pendingWindowChangeIds.size,
      changedIds: fullReconcile ? EMPTY_CHANGED_IDS : new Set(this.pendingWindowChangeIds),
      fullReconcile,
      revision: this.pendingWindowRevision,
    };
  }
  ackPendingWindowChanges(revision?: number) {
    if (revision !== undefined && revision !== this.pendingWindowRevision) return;
    if (!this.needsFullWindowReconcile && this.pendingWindowChangeIds.size === 0 && this.pendingWindowChangeCount === 0) return;
    this.pendingWindowChangeIds.clear();
    this.pendingWindowChangeCount = 0;
    this.needsFullWindowReconcile = false;
  }
  consumePendingWindowChanges(): PendingWindowChanges {
    const pending = this.peekPendingWindowChanges();
    this.ackPendingWindowChanges(pending.revision);
    return pending;
  }
  /** Applies server rows: a row older than the stored one is skipped. Rows in memory change at
   * once; the SQLite transaction runs in order with every other catalog write. */
  upsert(items: readonly (PhoenixItem | DeltaItem)[], deletedIds: readonly string[] = []): readonly string[] {
    return this.save(items, deletedIds, { cache: true }).ids;
  }
  /** `ids` is what changes in memory now; `done` gives the ids the stored library changed, or
   * null when SQLite could not take the page. */
  private save(rawItems: readonly (PhoenixItem | DeltaItem)[], deletedIds: readonly string[], options: SaveOptions): { ids: string[]; done: Promise<string[] | null> } {
    const protectedIds = this.protectedIds();
    let items: readonly (PhoenixItem | DeltaItem)[];
    let effectiveDeletedIds = deletedIds;
    if (protectedIds.size === 0 || rawItems.length === 0) {
      items = rawItems;
    } else {
      const persistable: (PhoenixItem | DeltaItem)[] = [];
      const newlyProtected: string[] = [];
      for (const item of rawItems) {
        if (item.folders?.some((fid) => protectedIds.has(fid))) {
          newlyProtected.push(item.id);
        } else {
          persistable.push(item);
        }
      }
      items = persistable;
      if (newlyProtected.length > 0) {
        effectiveDeletedIds = [...new Set([...deletedIds, ...newlyProtected])];
      }
    }
    // The last resync page may delete any row of the open window.
    if (options.resync === "end") this.markFullWindowReconcile();
    if (!this.persistent) {
      if (options.resync === "start") this.resyncSeen = new Set();
      for (const item of this.marksSeen(options) ? items : []) this.resyncSeen.add(item.id);
      const received = new Set(items.map(i => i.id));
      const ghosts = options.resync === "end" ? [...this.bodies].flatMap(([id, item]) => item && !this.resyncSeen.has(id) && !received.has(id) ? [id] : []) : [];
      if (options.resync === "end") this.resyncSeen = new Set();
      const allDeleted = [...effectiveDeletedIds, ...ghosts];
      const changes = mergeRows(items, allDeleted, id => this.bodies.get(id));
      const updatedThumbs = collectUpdatedThumbnailIds(items, changes, id => this.bodies.get(id));
      for (const [id, item] of changes) {
        if (!!this.bodies.get(id) !== !!item) this.stored.count += item ? 1 : -1;
        this.bodies.set(id, item);
      }
      if (options.checkpoint) this.stored.checkpoint = options.checkpoint;
      if (options.initial) this.stored.initial = true;
      this.refreshFront(changes);
      const ids = [...changes.keys()];
      this.recordPendingWindowChanges(ids);
      const files = options.files ?? disk;
      const cleanupTasks: Promise<unknown>[] = [];
      if (allDeleted.length > 0) {
        cleanupTasks.push(this.purgeOfflineMediaForItems(allDeleted, files));
      }
      if (updatedThumbs.length > 0) {
        evictImageLoaders(updatedThumbs, this.serverUrl);
        cleanupTasks.push(deleteCachedThumbnails(this.serverUrl, updatedThumbs, this.kv, files));
      }
      const done = cleanupTasks.length > 0
        ? Promise.all(cleanupTasks).then(() => ids)
        : Promise.resolve(ids);
      return { ids, done };
    }
    // Only rows in memory can be merged exactly now; the transaction merges the rest.
    const tentative = mergeRows(items, effectiveDeletedIds, id => this.bodies.get(id));
    const tentativeStale = [
      ...effectiveDeletedIds,
      ...collectUpdatedThumbnailIds(items, tentative, id => this.bodies.get(id)),
    ];
    if (tentativeStale.length > 0) evictImageLoaders(tentativeStale, this.serverUrl);
    // A deletion is remembered even when the body was not in memory, so the window drops it.
    for (const [id, item] of tentative) if (options.cache || !item || this.bodies.has(id)) this.remember(id, item);
    const ids = [...tentative.keys()];
    this.recordPendingWindowChanges(ids);
    this.retryIndex();
    if (!this.indexed) this.rebuild();
    const generation = this.generation;
    let ran = false;
    const done = Promise.resolve(this.indexed).then(ready => {
      if (!ready) return null;
      ran = true;
      return this.applyPage(items, effectiveDeletedIds, options);
    });
    this.indexed = done.then(applied => !!applied || (ran && generation === this.generation && this.failed()),
      () => generation === this.generation ? this.failed() : false);
    return { ids, done: done.catch(() => null) };
  }
  /** A resync page's items, and items fetched while a resync runs, are on the server. */
  private marksSeen(options: SaveOptions) {
    return options.resync === "page" || (!options.resync && !!this.stored.checkpoint.resync);
  }
  /** One page in one transaction: bodies, derived rows, checkpoint and count. */
  private async applyPage(items: readonly (PhoenixItem | DeltaItem)[], deletedIds: readonly string[], options: SaveOptions) {
    let ghosts: string[] = [];
    if (options.resync === "end") {
      // Stored items the resync never received were deleted while their tombstones were pruned.
      const unseen = await disk.catalog(this.serverUrl, [["SELECT id FROM item WHERE id NOT IN (SELECT id FROM resync_seen)"]]);
      if (!unseen) return null;
      const received = new Set(items.map(i => i.id));
      ghosts = unseen.filter(id => !received.has(id));
      deletedIds = [...deletedIds, ...ghosts];
    }
    const ids = [...new Set([...items.map(i => i.id), ...deletedIds])];
    const stored = new Map<string, StoredFields>();
    const includeText = items.some(i => i.url == null || i.annotation == null);
    for (let start = 0; start < ids.length; start += LOAD_CHUNK) {
      const rows = await disk.catalog(this.serverUrl, [storedFieldsSql(ids.slice(start, start + LOAD_CHUNK), includeText)]);
      if (!rows) return null;
      for (const row of rows) {
        const [id, modified, url, annotation] = JSON.parse(row) as [string, number | null, (string | null)?, (string | null)?];
        stored.set(id, { modifiedAt: modified === null || modified < 0 ? undefined : modified, url, annotation });
      }
    }
    const changes = mergeRows(items, deletedIds, id => stored.get(id));
    const updatedThumbs = collectUpdatedThumbnailIds(items, changes, id => stored.get(id));
    const records = [...changes];
    const updates = this.updatesById();
    let count = this.stored.count;
    const batches = new Map<string, NonNullable<Statement[1]>>();
    // Yield between projections, but prepare each SQL statement once and keep
    // server bodies, the optimistic projection and the cursor in one transaction.
    for (let start = 0; start < records.length; start += 128) {
      if (start > 0) await new Promise<void>(resolve => setTimeout(resolve, 0));
      const part = records.slice(start, start + 128);
      const projected = part.map(([id, body]) => {
        count += Number(body !== null) - Number(stored.has(id));
        return [id, body && (updates.get(id)?.reduce(applyItemUpdate, body) ?? body)] as const;
      });
      for (const [sql, values] of [...writeItems(part), ...updateCatalog(projected)]) {
        if (!values?.length) continue;
        const batch = batches.get(sql);
        if (batch) {
          for (const row of values) batch.push(row);
        } else batches.set(sql, values);
      }
    }
    const recount = pendingBodies > 0 || countOwner !== this.owner;
    countOwner = pendingBodies ? undefined : this.owner;
    pendingBodies++;
    const rows = await this.write([
      ...batches,
      ["DELETE FROM dirty WHERE id=?", records.map(([id]) => [id])],
      ["INSERT OR IGNORE INTO dirty VALUES(?)", records.filter(([id]) => updates.has(id)).map(([id]) => [id])],
      ...(options.resync === "start" || options.resync === "end" ? [["DELETE FROM resync_seen"] as Statement] : []),
      ...(this.marksSeen(options) ? [["INSERT OR IGNORE INTO resync_seen VALUES(?)", items.map(i => [i.id])] as Statement] : []),
      ...(options.checkpoint ? [setMeta("checkpoint", options.checkpoint)] : []),
      ...(options.initial && !this.stored.initial ? [setMeta("initialSyncComplete", true)] : []),
      ...(recount ? [itemCountSql] : []),
    ]).finally(() => { pendingBodies--; });
    if (!rows) return null;
    // Again once the ghosts are gone, in case a reconcile ran while the page was writing.
    if (options.resync === "end") this.markFullWindowReconcile();
    this.stored.count = recount ? Number(rows.at(-1)) || 0 : count;
    if (options.checkpoint) this.stored.checkpoint = options.checkpoint;
    if (options.initial) this.stored.initial = true;
    // A stored row newer than the page wins; drop any tentative copy so it reloads.
    for (const item of items) if (!changes.has(item.id)) this.bodies.delete(item.id);
    for (const [id, item] of changes) if (!item || this.bodies.has(id)) this.remember(id, item);
    this.refreshFront(changes);
    const files = options.files ?? disk;
    if (deletedIds.length > 0) {
      await this.purgeOfflineMediaForItems(deletedIds, files);
    }
    if (updatedThumbs.length > 0) {
      evictImageLoaders(updatedThumbs, this.serverUrl);
      await deleteCachedThumbnails(this.serverUrl, updatedThumbs, this.kv, files);
    }
    if (!options.checkpoint) this.mirror();
    return [...changes.keys()];
  }

  private *allItems(): Generator<PhoenixItem | null> {
    // With SQLite unavailable or still opening, the bodies in memory are readable, and so is
    // an older install's MMKV item store until SQLite holds it (newest pages, bounded).
    const seen = new Set<string>();
    for (const [id, item] of [...this.bodies]) { seen.add(id); yield item; }
    if (!this.persistent || this.loaded) return;
    let directory: { count: number } | null;
    try { directory = this.records.read<{ count: number } | null>("directory", null); } catch { return; }
    let legacy = 0;
    for (let page = Math.ceil((directory?.count ?? 0) / PAGE) - 1; page >= 0 && legacy < MAX_RESULT_ITEMS; page--) {
      let ids: string[];
      try { ids = this.records.read<string[]>("ids/" + page, []); } catch { continue; }
      for (const id of ids) if (!seen.has(id) && legacy++ < MAX_RESULT_ITEMS) yield this.readRawItem(id);
    }
  }
  private *scan(options: BrowseOptions, limit: number, ceiling = MAX_RESULT_ITEMS): Generator<void, PhoenixItem[]> {
    const cap = Number.isFinite(limit) ? Math.max(0, Math.min(Math.floor(limit), ceiling)) : ceiling;
    if (!cap) return [];
    const effectiveOptions: BrowseOptions =
      options.tagParents !== undefined || !hasTagHierarchy(this.tagParents)
        ? options
        : { ...options, tagParents: this.tagParents };
    let results: PhoenixItem[] = [];
    const scope = effectiveOptions.folderId && effectiveOptions.includeSubfolders ? folderSubtreeIds(this.folders, effectiveOptions.folderId) : undefined;
    const compare = (a: PhoenixItem, b: PhoenixItem) => compareItems(a, b, effectiveOptions.sort ?? "newest") || a.id.localeCompare(b.id);
    const edits = new Map<string, ItemUpdate[]>();
    for (const entry of this.queue) {
      if (entry.type !== "edit" || entry.error) continue;
      const group = edits.get(entry.id) ?? [];
      group.push(entry.update);
      edits.set(entry.id, group);
    }
    let visited = 0;
    for (const stored of this.allItems()) {
      if (++visited % PAGE === 0) yield;
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (!item.trashed && matchesBrowse(item, effectiveOptions, scope)) results.push(item);
      if (results.length >= cap + PAGE) results = results.sort(compare).slice(0, cap);
    }
    return results.sort(compare).slice(0, cap);
  }
  /**
   * Trashed items in the index, newest first, with pending edits applied (so a queued restore
   * drops out and a queued trash shows up). `getItem` hides trashed records; this reads them raw.
   * The sync delta carries trashed rows, so after a sync this is the whole desktop Trash.
   */
  trashedItems(limit = 500): PhoenixItem[] {
    const scan = this.trashScan(limit);
    let step = scan.next();
    while (!step.done) step = scan.next();
    return step.value;
  }
  /** `trashedItems`, yielding to the event loop between index pages. */
  async trashedItemsAsync(limit = 500, current = () => true): Promise<PhoenixItem[]> {
    const indexed = await this.indexedPage({},limit,0,current,true);
    if (indexed) return indexed;
    const scan = this.trashScan(limit);
    for (let step = scan.next();; step = scan.next()) {
      if (!current()) return [];
      if (step.done) return step.value;
      await new Promise<void>(resolve => setTimeout(resolve, 0));
    }
  }
  private *trashScan(limit: number): Generator<void, PhoenixItem[]> {
    const edits = new Map<string, ItemUpdate[]>();
    for (const entry of this.queue) {
      if (entry.type !== "edit" || entry.error) continue;
      const group = edits.get(entry.id) ?? [];
      group.push(entry.update);
      edits.set(entry.id, group);
    }
    const found: PhoenixItem[] = [];
    let visited=0;
    for (const stored of this.allItems()) {
      if (++visited % PAGE === 0) yield;
      if (!stored) continue;
      const item = edits.get(stored.id)?.reduce(applyItemUpdate, stored) ?? stored;
      if (item.trashed) found.push(item);
    }
    return found.sort((a, b) => compareItems(a, b, "newest") || a.id.localeCompare(b.id)).slice(0, Math.max(0, limit));
  }
  search(options: BrowseOptions = {}, limit = MAX_RESULT_ITEMS): PhoenixItem[] {
    const scan = this.scan(options, limit);
    let step = scan.next();
    while (!step.done) step = scan.next();
    return step.value;
  }
  async searchAsync(options: BrowseOptions = {}, limit = MAX_RESULT_ITEMS, current = () => true, ceiling = MAX_RESULT_ITEMS): Promise<PhoenixItem[]> {
    const cap = Math.min(ceiling,Math.max(0,Number.isFinite(limit) ? Math.floor(limit) : ceiling));
    const indexed = await this.indexedPage(options,cap,0,current);
    if (indexed) return indexed;
    const scan = this.scan(options, limit, ceiling);
    for (let step = scan.next();; step = scan.next()) {
      if (!current()) return [];
      if (step.done) return step.value;
      await new Promise<void>(resolve => setTimeout(resolve, 0));
    }
  }
  snapshot(limit = FRONT_LIMIT): OfflineIndexSnapshot {
    const { serverEpoch, lastSyncedAt } = this.checkpoint();
    const front = this.front;
    // Read raw records first so an offline restore (`{ trash: false }` queued on a stored trashed
    // item) survives cold restart before filtering `!i.trashed`.
    const items = front
      ? front.slice(0, limit).map(e => typeof e === "string" ? this.readRawItem(e) : this.readRawItem(e.id) ?? validItem(e))
        .filter((i): i is PhoenixItem => !!i)
      : this.search({}, limit);
    const hydrated = new Map(items.map(i => [i.id, i]));
    for (const entry of this.queue) {
      if (entry.type !== "edit" || entry.error) continue;
      const existing = hydrated.get(entry.id) ?? (entry.update.trash === false ? this.readRawItem(entry.id) : null);
      if (existing) hydrated.set(entry.id, applyItemUpdate(existing, entry.update));
    }
    return { serverUrl: this.serverUrl, serverEpoch, lastSyncedAt, folders: this.folders, items: [...hydrated.values()].filter(i => !i.trashed) };
  }
  sync(client: SyncClient, current: () => boolean = () => true, files: Cache = disk): Promise<SyncResult> {
    if (this.syncTask) return this.syncTask;
    const run = async (): Promise<SyncResult> => {
      if (this.persistent) {
        this.retryIndex();
        if (!this.indexed) this.rebuild();
        if (!await this.indexed) throw localizedError("error.offline_storage_reopen");
      }
      const saved = this.checkpoint();
      let { since, afterId } = saved;
      let resync = !!saved.resync;
      let firstPage = saved.lastSyncedAt === 0 || (resync && since === 0 && afterId === 0);
      let fullSyncSession = firstPage || resync || !this.initialSyncComplete;
      const changedIds = new Set<string>();
      let appliedTotal = 0;
      // A resync may delete anything, so the window reloads whole.
      let fullReconcile = resync;
      const result = (): SyncResult => ({
        applied: fullReconcile ? appliedTotal : changedIds.size,
        changedIds: fullReconcile ? EMPTY_CHANGED_IDS : changedIds,
        fullReconcile,
      });
      let continuation: Promise<SyncDelta> | undefined;
      let restartedForLockGen: string | undefined;
      while (current()) {
        // Only incremental requests use the tombstone check. Full syncs and resyncs send
        // `fullSync=1` on every page (page 1+) so protected vault items stay excluded without
        // emitting tombstones on page 2+ and the final page advances the cursor past them.
        const fullSync = fullSyncSession || firstPage || resync || !this.initialSyncComplete;
        const checkTombstones = !fullSync;
        const flags = checkTombstones ? { checkTombstones: true } : { fullSync: true };
        let page: SyncDelta;
        try {
          page = await (continuation ?? client.syncDelta(firstPage ? undefined : since, 500,
            firstPage ? undefined : afterId, flags));
          continuation = undefined;
        } catch (error) {
          continuation = undefined;
          if (!checkTombstones || !(error instanceof SuzakuApiError) || error.status !== 410) throw error;
          if (!current()) return result();
          // Deletions since the checkpoint were pruned: sync everything again, then delete what
          // did not come back. Queued edits stay queued; the server rejects those for deleted items.
          const restart: Checkpoint = { ...this.checkpoint(), since: 0, afterId: 0, resync: true };
          if (!await this.save([], [], { cache: false, checkpoint: restart, resync: "start" }).done) {
            throw localizedError("error.save_synced_library");
          }
          resync = fullReconcile = firstPage = fullSyncSession = true;
          changedIds.clear();
          since = afterId = 0;
          continue;
        }
        if (!current()) return result();
        if (page.lockGeneration && restartedForLockGen !== page.lockGeneration) {
          const nextProtected = page.protectedFolderIds !== undefined ? new Set(page.protectedFolderIds) : undefined;
          const needsFullResync = await this.reconcileLockTopology(page.lockGeneration, nextProtected, files);
          if (needsFullResync) {
            restartedForLockGen = page.lockGeneration;
            const restart: Checkpoint = { ...this.checkpoint(), since: 0, afterId: 0, resync: true };
            if (!await this.save([], [], { cache: false, checkpoint: restart, resync: "start", files }).done) {
              throw localizedError("error.save_synced_library");
            }
            resync = fullReconcile = firstPage = fullSyncSession = true;
            changedIds.clear();
            since = afterId = 0;
            continue;
          }
        }
        if (!firstPage && page.hasMore && (page.nextSince < since || (page.nextSince === since && page.nextAfterId <= afterId))) {
          throw localizedError("error.sync_stuck");
        }
        const checkpoint: Checkpoint = { since: page.nextSince, afterId: page.nextAfterId, serverEpoch: page.serverEpoch, lastSyncedAt: Date.now() };
        if (resync && page.hasMore) checkpoint.resync = true;
        if (this.persistent && page.hasMore) {
          // Overlap just the next read. Even a synchronous client error must
          // wait for this commit. Cancellation can abandon the promise.
          continuation = Promise.resolve().then(() => client.syncDelta(page.nextSince, 500, page.nextAfterId, flags));
          void continuation.catch(() => {});
        }
        const applied = await this.save(page.items, page.deletedIds, { cache: false, initial: !page.hasMore, checkpoint, files,
          ...(resync ? { resync: page.hasMore ? "page" : "end" } as const : {}) }).done;
        if (!applied) throw localizedError("error.save_synced_library");
        if (fullReconcile) {
          appliedTotal += applied.length;
        } else {
          for (const id of applied) {
            if (changedIds.has(id)) continue;
            changedIds.add(id);
            appliedTotal++;
            if (changedIds.size > MAX_RESULT_ITEMS) {
              fullReconcile = true;
              changedIds.clear();
              break;
            }
          }
        }
        if (!page.hasMore) {
          if (appliedTotal) await this.fillFront().catch(() => {});
          return result();
        }
        firstPage = false;
        since = page.nextSince;
        afterId = page.nextAfterId;
      }
      return result();
    };
    this.syncTask = run().finally(() => {
      this.syncTask = undefined;
      // SQLite is authoritative even if the cold-start mirror is unavailable.
      if (this.loaded) {
        try { this.mirror(); } catch { /* restoreIndex refreshes this cache on open */ }
      }
    });
    return this.syncTask;
  }

  private pending?: QueueEntry[];
  private encoded:(Run|QueueEntry)[]=[];
  private pendingRevision=-1;
  get queue() {
    if (!this.pending || this.pendingRevision!==queueRevision) {
      this.encoded = this.records.read("queue", []);
      this.pending = expandQueue(this.encoded);
      this.pendingRevision = queueRevision;
    }
    return this.pending;
  }

  private writeQueue(queue:QueueEntry[], appendFrom=0) {
    const records:(Run|QueueEntry)[]=appendFrom ? this.encoded.slice() : [];
    let run:Run|undefined;
    for(let i=appendFrom; i<queue.length; i++) {
      const entry = queue[i]!;
      if(entry.type!=="edit" || entry.error) { run=undefined; records.push(entry); continue; }
      if(run && run.key+run.ids.length===entry.key && (run.update===entry.update || JSON.stringify(run.update)===JSON.stringify(entry.update))) run.ids.push(entry.id);
      else {
        run={type:"run",key:entry.key,ids:[entry.id],update:entry.update};
        records.push(run);
      }
    }
    this.records.write("queue",records);
    this.encoded=records;
    this.pending=queue;
    this.pendingRevision=++queueRevision;
  }
  private nextKey() {
    const key = this.records.read("serial", 0) + 1;
    this.records.write("serial", key);
    return key;
  }
  enqueueEdits(edits: readonly {id:string; update:ItemUpdate}[]) {
    const queue = this.queue.slice();
    if (!edits.length) return queue;
    let key = this.records.read("serial",0);
    for (const {id,update} of edits) queue.push({type:"edit",key:++key,id,update});
    this.records.write("serial", key);
    this.writeQueue(queue, queue.length-edits.length);
    this.updateIndex(edits.map(e=>e.id));
    return queue;
  }
  enqueueEdit(id: string, update: ItemUpdate) {
    return this.enqueueEdits([{id,update}]).at(-1)!.key;
  }
  async enqueueUpload(upload: PendingUpload) {
    if (upload.dataBase64.length > MAX_UPLOAD_ENCODED_CHARS) {
      throw localizedError("error.upload_file_too_large", { limit: MAX_IMPORT_BYTES / 1024 / 1024 });
    }
    const key = this.nextKey();
    const { dataBase64, ...meta } = upload;
    if(upload.transferPath && !disk.validTransfer(upload.transferPath)) throw localizedError("error.invalid_queued_file");
    const payloadPath = upload.transferPath ?? `uploads/${encodeURIComponent(this.serverUrl)}-${key}.b64`;
    const onDisk = !!upload.transferPath || await this.payloads.writeCacheFile(payloadPath, dataBase64);
    // With native storage present, a failed write must not push the payload into MMKV.
    if (!onDisk && this.payloads.nativeAvailable?.()) throw localizedError("error.store_upload_file");
    const stored: StoredUpload = onDisk ? { ...meta, payloadPath } : { ...meta, dataBase64 };
    if (upload.transferPath) {
      const servers: string[] = JSON.parse(this.kv.getString(transferServers) ?? "[]");
      if (!servers.includes(this.serverUrl)) this.kv.set(transferServers, JSON.stringify([...servers, this.serverUrl]));
    }
    this.records.write(`upload/${key}`, stored);
    this.writeQueue([...this.queue, { key, type: "upload", filename: upload.filename, ...(upload.sizeBytes ? {sizeBytes:upload.sizeBytes}:{}), ...(onDisk ? { payloadPath } : {}) }]);
    return key;
  }
  /** Where an enqueued upload stands: gone from the queue = the server has it. */
  uploadStatus(key: number): { status: "uploaded" | "queued" | "failed"; error?: string } {
    const entry = this.queue.find(e => e.key === key);
    if (!entry) return { status: "uploaded" };
    return entry.error ? { status: "failed", error: failureText(entry) } : { status: "queued" };
  }
  private acknowledge(entry: QueueEntry): Promise<unknown> {
    this.writeQueue(this.queue.filter(e => e.key !== entry.key));
    if (entry.type !== "upload") { this.updateIndex([entry.id]); return Promise.resolve(); }
    this.records.remove(`upload/${entry.key}`);
    return entry.payloadPath ? this.payloads.deleteCacheFile(entry.payloadPath).catch(() => false) : Promise.resolve();
  }
  discard(key: number) {
    if (this.flushTask) throw localizedError("error.replay_running");
    const entry = this.queue.find(e => e.key === key);
    if (entry) void this.acknowledge(entry);
  }
  async retry(key: number) {
    // Parked rows are skipped by replay. Requeue them immediately even while
    // another file is uploading. An active row must first commit its outcome.
    if (this.flushTask && !this.queue.some(e=>e.key===key && e.error)) await this.flushTask.catch(() => {});
    const entry = this.queue.find(e=>e.key===key);
    if (!entry) return;
    if (entry.type === "upload") this.kv.remove(transferResumeAt);
    if (this.flushTask) this.retryDuringFlush = true;
    this.writeQueue(this.queue.map(e => e.key === key ? { ...e, error: undefined, errorText: undefined, ...(e.type === "upload" ? { attempts: 0, busyCount: undefined, retryAt: undefined } : {}) } : e));
    if (entry.type === "edit") this.updateIndex([entry.id]);
  }
  private async sendUpload(client:WriteClient, key:number, confirmed:(bytes:number)=>void) {
    const stored=this.records.read<StoredUpload|null>("upload/"+key,null);
    if(!stored)throw localizedError("error.missing_queued_upload");
    const {payloadPath,dataBase64:inline,...meta}=stored;
    const dataBase64=meta.transferPath?"":inline??(payloadPath?await this.payloads.readCacheFile(payloadPath):"");
    if(!meta.transferPath&&!dataBase64)throw localizedError("error.queued_file_gone");
    return client.uploadItem({...meta,dataBase64},confirmed);
  }

  /** Checkpoint acknowledged edits by page and by elapsed time, including
   * while a request is pending. A daemon with `POST /api/item/batch-update` takes
   * a run of contiguous identical edits (distinct ids) in one call and one
   * transaction, and each such chunk is checkpointed on its own. Otherwise keep a
   * small number of single-id requests in flight. Barriers at uploads and
   * repeated IDs. Never replace the exact selection with a live search. */
  flush(client:WriteClient,current:()=>boolean=()=>true,onReplay?:ReplayChanges):Promise<void>{
    if(this.flushTask){
      if(!this.retryDuringFlush)return this.flushTask;
      // The active cursor may already have skipped the requeued row. Wait
      // for its checkpoint, then start a pass from the front even on failure.
      const replay=()=>this.flush(client,current,onReplay);
      return this.flushTask.then(replay,replay);
    }
    const run=async()=>{
      const remaining=Number(this.kv.getString(transferResumeAt))-Date.now();
      let skipUploads=remaining>0 && remaining<=SESSION_BACKOFF_MS;
      // Uniform edits per call; 0 or 1 sends single updates (an older daemon).
      let batchMax=client.updateItems ? Math.min(PAGE, client.batchUpdateLimit?.() ?? 0) : 0;
      const held=new Set<string>();
      const outcomes=new Map<number,QueueEntry|null>();
      let touched=new Set<string>();
      let entering=new Set<string>();
      let cursor=0;
      let first=true;
      let timer:ReturnType<typeof setTimeout>|undefined;
      const checkpoint=()=>{
        clearTimeout(timer);
        timer=undefined;
        if(!outcomes.size)return;
        const rest:QueueEntry[]=[];
        for(const entry of this.queue){
          const result=outcomes.get(entry.key);
          if(result!==null)rest.push(result??entry);
        }
        const removed=this.queue.length-rest.length;
        this.writeQueue(rest);
        cursor-=removed; // every acknowledged entry precedes the read cursor
        outcomes.clear();
        if(touched.size)this.updateIndex([...touched]);
        if (current() && (touched.size || entering.size)) onReplay?.(touched, entering);
        touched = new Set();
        entering = new Set();
      };
      let nextYield=Date.now()+5;
      try{
        while(current() && cursor<this.queue.length){
          const window:QueueEntry[]=[];
          const ids=new Set<string>();
          // Probe authentication and availability before fanning out.
          let limit=first?1:Math.min(4,PAGE-outcomes.size);
          // The update every entry of a batch window shares.
          let uniform:ItemUpdate|undefined;
          let uniformKey="";
          while(cursor<this.queue.length && window.length<limit){
            const e=this.queue[cursor]!;
            if(e.type==="edit"){
              if(e.error)held.add(e.id);
              if(held.has(e.id)){cursor++;continue;}
              if(ids.has(e.id))break;
              if(uniform && e.update!==uniform && JSON.stringify(e.update)!==uniformKey)break;
              // Batch only when the next edit repeats the first one; mixed edits keep
              // several single requests in flight.
              const head=window.length===1 ? window[0] : undefined;
              if(head?.type==="edit" && !uniform && limit>1 && batchMax>1 && !head.update.imageEdit
                && (head.update===e.update || JSON.stringify(head.update)===JSON.stringify(e.update))){
                uniform=head.update;
                uniformKey=JSON.stringify(head.update);
                limit=batchMax; // checkpointed right after the reply
              }
              ids.add(e.id);
            }else{
              if(skipUploads || e.error || disk.waitingForWifi() || (e.retryAt??0)>Date.now()){cursor++;continue;}
              if(window.length)break;
            }
            cursor++;
            window.push(e);
            if(e.type==="upload")break;
          }
          if(!window.length)break;
          first=false;
          let confirmedBytes=0;
          let replies:PromiseSettledResult<PhoenixItem|null>[]=[];
          const stamped=new Map<string,number>();
          const batch=uniform && window.length>1 ? uniform : undefined;
          if(batch){
            let results:BatchUpdateResult[]|null|undefined;
            try{results=await client.updateItems!(window.map(e=>(e as {id:string}).id),batch);}
            catch(reason){
              if(reason instanceof NetworkError || (reason instanceof SuzakuApiError && transient(reason.status)))
                replies=window.map(()=>({status:"rejected",reason}));
              // Any other whole-call failure must not park the chunk: retry it one by one.
              else results=null;
            }
            if(results===null){
              // The daemon cannot batch this edit: resend the window as single updates.
              // A timed checkpoint may have shifted the queue during the call, so find
              // the window's first entry again; none of the window was acknowledged.
              batchMax=0;
              cursor=Math.max(0,this.queue.findIndex(q=>q.key===window[0]!.key));
              continue;
            }
            if(results)replies=results.map(r=>{
              if(!r.ok)return {status:"rejected",reason:new SuzakuApiError(r.error,r.status)};
              if(r.modifiedAt!==undefined)stamped.set(r.id,r.modifiedAt);
              return {status:"fulfilled",value:null};
            });
          }else replies=await Promise.allSettled(window.map(async e=>
            e.type==="upload"?this.sendUpload(client,e.key,n=>{confirmedBytes=Math.max(confirmedBytes,n);}):client.updateItem(e.id,e.update)
          ));
          // A reply without a body applies the edit to the stored one; load it first.
          const unloaded=window.flatMap((e,i)=>e.type==="edit"&&replies[i]?.status==="fulfilled"&&!(replies[i] as PromiseFulfilledResult<PhoenixItem|null>).value?[e.id]:[]);
          const loaded=unloaded.length?await this.ensure(unloaded):new Map<string,PhoenixItem>();
          // Keep the entries (the server applies them again) until their bodies can be stored.
          if(!loaded)throw localizedError("error.offline_storage_retry");
          const items:PhoenixItem[]=[];
          let stop:unknown;
          for(const [i,e] of window.entries()){
            const result=replies[i]!;
            if (e.type === "edit") {
              touched.add(e.id);
              if (e.update.trash !== undefined) entering.add(e.id);
            }
            if(result.status==="fulfilled"){
              let item=result.value;
              if(!item&&e.type==="edit"){
                const before=loaded.get(e.id)??this.readRawItem(e.id);
                if(before)item=applyItemUpdate(before,e.update);
                const modifiedAt=stamped.get(e.id);
                if(item&&modifiedAt!==undefined)item={...item,modifiedAt};
              }
              if(item)items.push(item);
              continue;
            }
            const err=result.reason;
            if(e.type==="upload" && err instanceof TransferSessionStalled){
              // Keep syncing metadata while the shared upload session recovers.
              skipUploads=true;
              this.kv.set(transferResumeAt,String(Date.now()+SESSION_BACKOFF_MS));
              outcomes.set(e.key,{...e,...storeFailure(errorText(err))});
              continue;
            }
            const advanced=e.type==="upload" && confirmedBytes>(e.confirmedBytes??0);
            if(advanced)outcomes.set(e.key,{...e,confirmedBytes,attempts:0});
            if(e.type==="upload"&&err instanceof SuzakuApiError&&err.status===429){
              const busyCount=(e.busyCount??0)+1;
              const retryAt=Date.now()+Math.min(300000,5000*2**Math.min(6,busyCount-1));
              outcomes.set(e.key,{...e,...(advanced?{confirmedBytes,attempts:0}:{}),busyCount,retryAt});
            }else if(e.type==="upload"&&err instanceof NetworkError){
              // Both platforms can reconnect a native transfer without spending an attempt.
              // Other failures count only if the desktop confirmed no new bytes.
              if(advanced || (disk.validTransfer(e.payloadPath)&&!(err instanceof TransferFailure))){stop=err;continue;}
              const attempts=(e.attempts??0)+1;
              if(attempts<MAX_UPLOAD_ATTEMPTS){
                outcomes.set(e.key,{...e,attempts});
                stop=err;
              }else outcomes.set(e.key,{...e,attempts,...storeFailure({key:err instanceof TransferFailure?err.recovery:UPLOAD_TIMED_OUT})});
            }else if(err instanceof NetworkError || (err instanceof SuzakuApiError && transient(err.status))){
              stop=err;
            }else{
              if(e.type==="edit")held.add(e.id);
              outcomes.set(e.key,{...e,...storeFailure(errorText(err))});
            }
          }
          // The new bodies are stored before the queue entries go.
          if(items.length&&!await this.save(items,[],{cache:true}).done)throw localizedError("error.save_edited_items");
          for(const [i,e] of window.entries())if(replies[i]!.status==="fulfilled")outcomes.set(e.key,null);
          if(window[0]?.type==="upload"&&items.length){
            const item=items[0]!;
            const id=item.id;
            entering.add(id);
            touched.add(id);
            const front = this.front ?? [];
            this.saveFront([this.readRawItem(id)??item,...front.filter(v=>(typeof v==="string"?v:v.id)!==id)].slice(0,FRONT_LIMIT));
          }
          if(stop)throw stop;
          const file=window[0];
          if(file?.type==="upload"){
            // The receipt and original must outlive the durable acknowledgment.
            checkpoint();
            if(replies[0]?.status==="fulfilled"){
              this.records.remove("upload/"+file.key);
              if(file.payloadPath)await this.payloads.deleteCacheFile(file.payloadPath).catch(()=>false);
            }
          }else if(batch || outcomes.size>=PAGE)checkpoint();
          else if(outcomes.size && !timer)timer=setTimeout(checkpoint,2000);
          if(cursor<this.queue.length && Date.now()>=nextYield){
            await new Promise<void>(resolve=>setTimeout(resolve,0));
            nextYield=Date.now()+5;
          }
        }
      }finally{
        checkpoint();
      }
    };
    this.flushTask=run().finally(()=>{
      this.retryDuringFlush=false;
      this.flushTask=undefined;
    });
    return this.flushTask;
  }

  /** Queues every non-protected pinned folder for a re-check, e.g. after the disk cache was cleared. */
  requeuePins() {
    const protectedIds = this.protectedIds();
    const jobs = new Set(
      [...this.pendingPins, ...this.pinnedFolderIds].filter(id => !protectedIds.has(id)),
    );
    this.records.write("pinJobs", [...jobs]);
    if (protectedIds.size > 0) void this.pruneProtectedPins(protectedIds);
  }

  pinnedBytes(id:string){return this.records.read<number>("pinBytes/"+encodeURIComponent(id),0);}
  get pendingPins() { return this.records.read<string[]>("pinJobs", []); }
  get pinnedFolderIds() { return this.records.read<string[]>("pins", []); }
  private readonly cancelledPins = new Set<string>();
  private readonly pinWakeups = new Map<string, () => void>();
  private pinKey(id: string) { return "pin/" + encodeURIComponent(id); }
  private serializePin<T>(action: () => Promise<T>): Promise<T> {
    const task = this.pinTask.then(action);
    this.pinTask = task.catch(() => {});
    return task;
  }
  cancelPinFolder(folderId: string): void {
    this.cancelledPins.add(folderId);
    this.pinWakeups.get(folderId)?.();
  }
  pinFolderOffline(folderId: string, client: PinClient, progress?: (p: PinProgress) => void, files: Cache = disk, current = () => true): Promise<void> {
    if (this.isFolderPasswordProtected(folderId)) {
      return Promise.reject(localizedError("error.locked_folder_online_only"));
    }
    this.cancelledPins.delete(folderId);
    const pending = this.pinRequests.get(folderId);
    if (pending) return pending;
    const job = this.serializePin(async () => {
      if (!current() || this.cancelledPins.has(folderId)) return;
      const key = this.pinKey(folderId);
      const members = new Set(this.records.read<string[]>(key, []));
      const newMembers = new Set<string>();
      let done = 0, bytes = 0, reserved = 0, originalBytes = 0;
      const budget=Number(this.kv.getString("cache/limitGiB")??0)*1024**3;
      const used=budget>0 ? await disk.getCacheSizeBytes() : 0;
      let total = this.folders.find(f => f.id === folderId)?.recursiveItemCount ?? 0;
      if (!this.pendingPins.includes(folderId)) this.records.write("pinJobs", [...this.pendingPins, folderId]);

      // MMKV checkpoints. Membership is written before a download starts for an item it does not
      // record yet (once per listed page on a first pin, never on a resume of cached files), so an
      // interrupted pin can be resumed or removed without leaking files. The byte estimate rides
      // along and is otherwise refreshed at most every two seconds; a pin that stops before
      // finishing anything leaves the stored estimate alone.
      const unwritten = new Set<string>();
      let bytesWritten = this.pinnedBytes(folderId), lastCheckpoint = Date.now();
      const checkpoint = (finished = false) => {
        if (unwritten.size) this.records.write(key, [...members]);
        unwritten.clear();
        if ((done > 0 || finished) && originalBytes !== bytesWritten) this.records.write("pinBytes/"+encodeURIComponent(folderId), originalBytes);
        bytesWritten = originalBytes;
        lastCheckpoint = Date.now();
      };

      // One lister pages the folder up to PIN_QUEUE items ahead of PIN_WORKERS downloaders. A
      // failed listing, save or download, the storage limit, the session ending or waiting for
      // Wi-Fi stops everyone after their current file.
      const queue: PhoenixItem[] = [];
      let listed = false, stopped = false, failure: { error: unknown } | undefined;
      let wake = () => {};
      let changed = new Promise<void>(resolve => { wake = resolve; });
      const notify = () => {
        const resolve = wake;
        changed = new Promise<void>(next => { wake = next; });
        resolve();
      };
      this.pinWakeups.set(folderId, notify);
      const isCurrent = () => current() && !this.cancelledPins.has(folderId);
      const halted = () => {
        if (!stopped && (failure || !isCurrent() || disk.waitingForWifi())) stopped = true;
        return stopped;
      };
      const fail = (error: unknown) => { failure ??= { error }; stopped = true; notify(); };
      const lister = async () => {
        let offset = 0;
        try {
          for (;;) {
            while (queue.length + PIN_PAGE > PIN_QUEUE && !halted()) await changed;
            if (halted()) return;
            const { items: page, hasMore } = await listPage(client, { folderId, includeSubfolders: true, offset, limit: PIN_PAGE, orderBy: "CREATED" });
            if (halted()) return;
            await this.save(page, [], { cache: false }).done;
            if (halted()) return;
            for (const item of page) {
              if (!members.has(item.id)) { members.add(item.id); unwritten.add(item.id); }
              if (newMembers.has(item.id)) continue;
              newMembers.add(item.id);
              queue.push(item);
            }
            offset += page.length;
            notify();
            if (!hasMore) return;
          }
        } catch (error) {
          fail(error);
        } finally {
          listed = true;
          notify();
        }
      };
      const pinItem = async (item: PhoenixItem) => {
        for (const kind of ["original", "thumbnail"] as const) {
          if (halted()) return false;
          const path = mediaPath(this.serverUrl, item.id, kind);
          if (await files.hasCacheFile(path)) continue;
          if (halted()) return false;
          if (unwritten.has(item.id)) checkpoint();
          // Reserved before the download starts, so parallel downloads cannot overrun the limit.
          const size = kind === "original" ? item.size : 0;
          if (budget>0 && used+bytes+reserved+size>budget) throw localizedError("error.offline_limit_reached");
          reserved += size;
          let n: number;
          try {
            const url = kind === "original"
              ? originalUrl(client.baseUrl, item.id)
              : thumbnailUrl(client.baseUrl, item.id, item.modifiedAt);
            n = await files.downloadToCache(url, client.token, path);
          } finally {
            reserved -= size;
          }
          if (n <= 0) throw localizedError(kind === "original" ? "error.cache_original" : "error.cache_thumbnail", { name: item.name });
          bytes += n;
        }
        if (item.kind === "video") await Promise.resolve().then(() => pinHooks.pinned?.(item)).catch(() => {});
        return true;
      };
      const worker = async () => {
        try {
          for (;;) {
            while (!queue.length && !listed && !halted()) await changed;
            if (halted() || !queue.length) return;
            const item = queue.shift()!;
            notify();
            if (!await pinItem(item)) return;
            originalBytes += item.size;
            done++;
            total = Math.max(done, total);
            progress?.({ folderId, done, total, bytes });
            if (Date.now() - lastCheckpoint >= PIN_CHECKPOINT_MS) checkpoint();
          }
        } catch (error) {
          fail(error);
        } finally {
          notify();
        }
      };
      await Promise.all([lister(), ...Array.from({ length: PIN_WORKERS }, worker)]);
      if (failure || stopped) {
        // A failed checkpoint must not hide the failure that stopped the pin.
        try { checkpoint(); } catch (error) { failure ??= { error }; }
        if (failure) throw failure.error;
        return;
      }
      // Cached additions may have skipped every download checkpoint. Persist them with the
      // old members so a cancelled or failed cleanup leaves both sets owned until retry.
      checkpoint(true);
      await this.releaseOriginals(folderId, [...members].filter(id => !newMembers.has(id)), files, isCurrent);
      if (!isCurrent()) return;
      this.records.write(key, [...newMembers]);
      if (!this.pinnedFolderIds.includes(folderId)) this.records.write("pins", [...this.pinnedFolderIds, folderId]);
      this.records.write("pinJobs", this.pendingPins.filter(id => id !== folderId));
      progress?.({ folderId, done, total: done, bytes });
    }).finally(() => {
      this.pinWakeups.delete(folderId);
      this.pinRequests.delete(folderId);
    });
    this.pinRequests.set(folderId, job);
    return job;
  }
  private async releaseOriginals(folderId: string, ids: readonly string[], files: Cache, current = () => true) {
    if (!ids.length) return;
    const retained = new Set<string>();
    for (const pin of new Set([...this.pinnedFolderIds, ...this.pendingPins])) if (pin !== folderId) {
      for (const id of this.records.read<string[]>(this.pinKey(pin), [])) retained.add(id);
    }
    // Claim one item at a time. Keep its hook and files ordered, and drain every worker
    // before the next folder operation can start or membership can be replaced.
    let next = 0, failure: { error: unknown } | undefined;
    const halted = () => failure !== undefined || !current();
    const worker = async () => {
      try {
        while (next < ids.length && !halted()) {
          const id = ids[next++]!;
          if (retained.has(id)) continue;
          await pinHooks.released?.(id).catch(() => {});
          for (const kind of ["original", "thumbnail"] as const) {
            if (halted()) return;
            const path = mediaPath(this.serverUrl, id, kind);
            if (kind === "thumbnail" && isRecentThumbnail(path, this.kv)) continue;
            if (!await files.hasCacheFile(path)) continue;
            // The thumbnail may have become recent during the native lookup.
            if (halted()) return;
            if (kind === "thumbnail" && isRecentThumbnail(path, this.kv)) continue;
            if (!await files.deleteCacheFile(path)) throw localizedError(kind === "original" ? "error.remove_cached_original" : "error.remove_cached_thumbnail");
          }
        }
      } catch (error) {
        failure ??= { error };
      }
    };
    await Promise.all(Array.from({ length: Math.min(PIN_WORKERS, ids.length) }, worker));
    if (failure) throw failure.error;
  }
  unpinFolderOffline(folderId: string, files: Cache = disk): Promise<void> {
    this.cancelPinFolder(folderId);
    return this.serializePin(async () => {
      try {
        const key = this.pinKey(folderId);
        await this.releaseOriginals(folderId, this.records.read<string[]>(key, []), files);
        this.records.write("pins", this.pinnedFolderIds.filter(id => id !== folderId));
        this.records.write("pinJobs", this.pendingPins.filter(id => id !== folderId));
        this.records.remove(key);
        this.records.remove("pinBytes/"+encodeURIComponent(folderId));
      } finally {
        this.cancelledPins.delete(folderId);
      }
    });
  }
}

const EMPTY_CHANGED_IDS: ReadonlySet<string> = new Set();

export interface SyncResult {
  readonly applied: number;
  readonly changedIds: ReadonlySet<string>;
  readonly fullReconcile?: boolean;
}

export interface PendingWindowChanges extends SyncResult {
  readonly fullReconcile: boolean;
  readonly revision: number;
}

/**
 * Reconciles the in-memory item window after `sync()` completes.
 * Returns `null` when nothing in the window changed and no front-page merge is needed
 * (skipping O(N) re-projection and full `retainNewest` re-sorting on 0-change syncs).
 */
export function reconcileSyncWindow(
  base: readonly PhoenixItem[],
  baseIds: { has(id: string): boolean },
  delta: SyncResult,
  snapshotItems: () => readonly PhoenixItem[],
  projectItem: (id: string) => PhoenixItem | undefined,
  /** False for an id whose body is not in memory: its row stays as it is. */
  known: (id: string) => boolean = () => true,
): { readonly window: readonly PhoenixItem[]; readonly front: readonly PhoenixItem[] } | null {
  const fullReconcile = delta.fullReconcile === true;
  if (!fullReconcile && delta.applied === 0 && delta.changedIds.size === 0) {
    if (base.length > 0) return null;
    const front = snapshotItems();
    return front.length > 0 ? { window: base, front } : null;
  }
  let windowChanged = false;
  const window: PhoenixItem[] = [];
  for (const item of base) {
    if ((!fullReconcile && !delta.changedIds.has(item.id)) || !known(item.id)) {
      window.push(item);
      continue;
    }
    const projected = projectItem(item.id);
    if (projected) window.push(projected);
    if (projected !== item) windowChanged = true;
  }
  const front = snapshotItems();
  const frontNeedsMerge =
    windowChanged ||
    (fullReconcile && front.length > 0) ||
    front.some((item) => delta.changedIds.has(item.id) || !baseIds.has(item.id));
  if (!frontNeedsMerge) return null;
  return { window, front };
}

export interface FolderPage { items: PhoenixItem[]; hasMore: boolean; fromIndex: boolean }
export interface FolderPageOptions { includeSubfolders: boolean; offset: number; limit?: number; sort?: CollectionSort }

/** Page of a folder from an in-memory list (demo mode), newest first (or requested sort). */
export function folderPageFromItems(items: readonly PhoenixItem[], folders: readonly PhoenixFolder[], folderId: string, options: FolderPageOptions): FolderPage {
  const limit = options.limit ?? FOLDER_PAGE_SIZE;
  const scope = options.includeSubfolders ? folderSubtreeIds(folders, folderId) : new Set([folderId]);
  const sortSpec = options.sort;
  const compiled = sortSpec
    ? compileCollectionQuery({ base: { kind: "folder", folderId, recursive: options.includeSubfolders }, sort: sortSpec }, folders)
    : null;
  const all = items
    .filter(i => matchesBrowse(i, { folderId }, scope))
    .sort((a, b) => compiled ? compiled.compare(a, b) : (compareItems(a, b, "newest") || a.id.localeCompare(b.id)));
  return { items: all.slice(options.offset, options.offset + limit), hasMore: all.length > options.offset + limit, fromIndex: true };
}

/**
 * One page of a folder, scoped to the folder itself (never the newest-4096 library window).
 * With a client it asks the server and caches the page in the index; otherwise it pages the offline index. Pending edits are applied, including trash: callers drop trashed items
 * after resolving, so `offset` always advances by `items.length`.
 */
export async function loadFolderPage(index: OfflineLibrary, client: PageClient | null, folderId: string,
  options: FolderPageOptions, current: () => boolean = () => true): Promise<FolderPage> {
  const limit = options.limit ?? FOLDER_PAGE_SIZE;
  if (client) {
    const sortSpec = options.sort ?? { key: "created", direction: "desc" as const };
    const orderBy = sortSpec.key === "random"
      ? "RANDOM"
      : (sortSpec.direction === "desc" ? "-" : "") +
        ({ manual: "MANUAL", created: "CREATED", modified: "MODIFIED", name: "NAME", size: "FILESIZE", rating: "RATING" }[sortSpec.key]);
    const { items: page, hasMore } = await listPage(client, {
      folderId,
      includeSubfolders: options.includeSubfolders,
      limit,
      offset: options.offset,
      orderBy,
      ...(sortSpec.key === "random" && sortSpec.seed !== undefined ? { seed: sortSpec.seed } : {}),
    });
    if (!current()) return { items: [], hasMore: false, fromIndex: false };
    index.upsert(page);
    const edits = new Map<string, ItemUpdate[]>();
    for (const entry of index.queue) if (entry.type === "edit" && !entry.error) edits.set(entry.id, [...(edits.get(entry.id) ?? []), entry.update]);
    return { items: page.map(i => edits.get(i.id)?.reduce(applyItemUpdate, i) ?? i), hasMore, fromIndex: false };
  }
  return index.folderPage(folderId,options,current);
}

/** Removes persisted `tagParents` and `tagGroups` for a forgotten or replaced desktop library. */
export function purgePersistedTagMetadata(serverUrl: string, kv: KeyValueStore = storage): void {
  if (!serverUrl) return;
  const prefix = `suzaku/1/${encodeURIComponent(serverUrl)}/`;
  kv.remove(`${prefix}tagParents`);
  kv.remove(`${prefix}tagGroups`);
}
