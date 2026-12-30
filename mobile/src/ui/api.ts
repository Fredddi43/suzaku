import { resolveLists,type ListDelta } from "./listDelta.ts";
// phoenixd HTTP client on NitroUI's native `fetch` (URLSession on iOS, Cronet on Android).
// Protocol helpers live in `protocol.ts` and the demo catalogue in `demo.ts` (both pure and
// unit-tested); they are re-exported here.

import type { ImageLoader } from "nitro-ui-renderer/hybrids";
import { tr, type TranslationKey } from "../i18n/core.ts";
import { localizedError, showText, type MessageText } from "./errorText.ts";
import {
  SuzakuApiError,
  apiError,
  authHeaders,
  buildApiUrl,
  itemListUrl,
  normalizeFolders,
  normalizeHealth,
  normalizeItem,
  normalizeItems,
  normalizeItemListPage,
  normalizeLibraryInfo,
  normalizeTagList,
  originalUrl, pdfInfoUrl, pdfPageUrl, syncDeltaUrl, uploadUrl, assistantChatUrl, changesetApplyUrl, changesetUndoUrl,
  changesetStatusUrl, changesetHistoryUrl, normalizeChangeSetStatus,
  normalizeDelta, normalizeAssistant,
  type ChangeSetStatus,
  thumbnailUrl,
  unwrapEnvelope,
  type HealthInfo,
  type ItemListQuery,
  type ItemListPage,
  type LibraryStats,
  type PhoenixFolder,
  type PhoenixItem,
  type PhoenixPlugin,
} from "./protocol.ts";

import {
  batchActionName, findLostEdit, isBatchId, pollChangeSet, undoSettled,
  type PollOptions,
} from "./changeset.ts";

export * from "./demo.ts";
export * from "./protocol.ts";
import { anchorFields, normalizeComments, normalizeCommentWrite } from "./comments.ts";
import {
  normalizeBoardDeleteReply,
  normalizeBoardSaveReply,
  normalizeBoards,
  serializeBoardForSave,
  type Moodboard,
} from "./boards.ts";

import * as disk from "./nativeBridge.ts";
import { deviceIdentityHeaders } from "./deviceIdentity.ts";
import { listPage } from "./listPaging.ts";
import { storage, type KeyValueStore } from "./storage.ts";
import { buildCaptureFramePayload, scrubPreviewUrl as buildScrubPreviewUrl, type CaptureFrameMode } from "./videoPowerTools.ts";
import { tagParentsFromTagList, type TagListEntry } from "./tagHierarchy.ts";
declare function require(name: string): typeof import("nitro-ui-renderer/hybrids");

export interface PendingUpload {
  filename: string;
  mimeType: string;
  folderId?: string | null;
  tags?: readonly string[];
  annotation?: string;
  dataBase64: string;
  transferPath?:string;
  sizeBytes?:number;
}

export class NetworkError extends SuzakuApiError {
  constructor(message: string, status = 0) {
    super(message, status);
    this.name = "NetworkError";
  }
}

// URLSession reports failures as "Error Domain=NSURLErrorDomain Code=-1004 …". People need the
// cause in words, not the raw NSError dump.
const URL_ERRORS: Readonly<Record<string, TranslationKey>> = {
  "-1001": "error.network_timeout",
  "-1003": "error.network_host_not_found",
  "-1004": "error.network_refused",
  "-1005": "error.network_dropped",
  "-1009": "error.network_offline",
  "-1022": "error.network_http_blocked",
  "-1200": "error.network_secure_failed",
};

// Android's Cronet names the same failures `net::ERR_…`; map them onto the URLSession codes above.
const CRONET_ERRORS: Readonly<Record<string, string>> = {
  CONNECTION_TIMED_OUT: "-1001", TIMED_OUT: "-1001", NAME_NOT_RESOLVED: "-1003", CONNECTION_REFUSED: "-1004",
  ADDRESS_UNREACHABLE: "-1004", CONNECTION_RESET: "-1005", CONNECTION_CLOSED: "-1005", CONNECTION_ABORTED: "-1005",
  INTERNET_DISCONNECTED: "-1009", NETWORK_CHANGED: "-1005", CLEARTEXT_NOT_PERMITTED: "-1022",
  SSL_PROTOCOL_ERROR: "-1200", CERT_COMMON_NAME_INVALID: "-1200",
};

function networkFailure(detail: string): MessageText {
  const cronet = /ERR_([A-Z_]+)/.exec(detail)?.[1];
  const code = /Code=(-?\d+)/.exec(detail)?.[1] ?? (cronet === undefined ? undefined : CRONET_ERRORS[cronet]);
  const reason = code === undefined ? undefined : URL_ERRORS[code];
  if (reason !== undefined) return { key: reason };
  if (code !== undefined) return { key: "error.network_code", params: { code } };
  return { key: "error.network_detail", params: { detail } };
}
export const describeNetworkFailure = (detail: string): string => showText(networkFailure(detail));
export class TransferFailure extends NetworkError {
  /** Shown once the automatic attempts are used up. */
  readonly recovery: TranslationKey;
  constructor(message: string, recovery: TranslationKey = "error.upload_stopped") {
    super(message);
    this.recovery = recovery;
  }
}
export class TransferSessionStalled extends Error {}
const transferFailure = (key: TranslationKey, recovery?: TranslationKey) =>
  localizedError(key, undefined, message => new TransferFailure(message, recovery));

// Only URL loading failures that can clear on reconnect bypass the attempt limit.
const offlineTransferCodes = new Set([-1001, -1003, -1004, -1005, -1009, -1018, -1020]);

const REQUEST_TIMEOUT_MS = 20_000;
/** Uploads carry up to ~60 MiB of base64 over mobile data: they need far longer than a metadata call. */
export const UPLOAD_TIMEOUT_MS = 180_000;

/** The `POST /api/item/update` body fields phoenixd accepts. */
export type CopyOptions={format?:string;removeLocation?:boolean};
export interface ItemUpdate extends ListDelta {
  readonly imageEdit?:import("./imageEdit.ts").ItemEdit;
  readonly tags?: readonly string[];
  readonly annotation?: string | null;
  readonly url?: string | null;
  readonly star?: number;
  readonly favourite?: boolean;
  readonly seen?: boolean;
  readonly name?: string;
  readonly folders?: readonly string[];
  readonly trash?: boolean;
}

/** One id of a `POST /api/item/batch-update` reply. */
export type BatchUpdateResult =
  | { readonly id: string; readonly ok: true; readonly updated: boolean; readonly modifiedAt?: number }
  | { readonly id: string; readonly ok: false; readonly status: number; readonly error: string };

/** Validates a `POST /api/smartFolder/create|update` JSend `data` payload. */
function normalizeSmartFolderWrite(
  data: unknown,
): { readonly smartFolder: Record<string, unknown>; readonly droppedRules: readonly string[] } {
  if (!data || typeof data !== "object" || Array.isArray(data)) {
    throw apiError("error.invalid_response");
  }
  const record = data as Record<string, unknown>;
  const folder = record["smartFolder"];
  if (!folder || typeof folder !== "object" || Array.isArray(folder)) {
    throw apiError("error.invalid_response");
  }
  const dropped = Array.isArray(record["droppedRules"])
    ? record["droppedRules"].filter((entry): entry is string => typeof entry === "string")
    : [];
  return { smartFolder: folder as Record<string, unknown>, droppedRules: dropped };
}

/** The per-id results of a batch reply, checked against the ids that were sent. */
export function normalizeBatchUpdate(data: unknown, ids: readonly string[]): BatchUpdateResult[] {
  const results = (data as { results?: unknown } | null)?.results;
  if (!Array.isArray(results) || results.length !== ids.length) throw apiError("error.invalid_response");
  return results.map((raw, i): BatchUpdateResult => {
    const row = (raw ?? {}) as Record<string, unknown>;
    const id = ids[i]!;
    if (row["id"] !== id) throw apiError("error.invalid_response");
    if (typeof row["error"] === "string") {
      const status = typeof row["status"] === "number" ? row["status"] : 400;
      return { id, ok: false, status, error: row["error"] };
    }
    const modifiedAt = row["modifiedAt"];
    return { id, ok: true, updated: row["updated"] !== false,
      ...(typeof modifiedAt === "number" && Number.isSafeInteger(modifiedAt) ? { modifiedAt } : {}) };
  });
}

export interface CaptureFrameResult {
  readonly mode: CaptureFrameMode;
  readonly positionMs: number;
  readonly item: PhoenixItem | null;
  readonly thumbnailRewritten?: boolean;
  readonly modifiedAtMs?: number;
  readonly sourceId?: string;
}

export interface ResetThumbnailResult {
  readonly id: string;
  readonly palettes: readonly string[];
  readonly width?: number;
  readonly height?: number;
  readonly customThumbnailRemoved: boolean;
  readonly thumbnailRegenerated: boolean;
  readonly thumbnailPath: string | null;
  readonly modifiedAtMs?: number;
}

export type ResetThumbnailAvailability =
  | { readonly visible: false; readonly enabled: false; readonly reason: "demo" | "trashed" }
  | { readonly visible: true; readonly enabled: false; readonly reason: "offline" | "readOnly" }
  | { readonly visible: true; readonly enabled: true; readonly reason: "ready" };

/** Computes UI visibility and availability for resetting a custom thumbnail or video cover. */
export function resetThumbnailAvailability(state: {
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly readOnlyMode: boolean;
  readonly trashed?: boolean;
}): ResetThumbnailAvailability {
  if (state.demoMode) return { visible: false, enabled: false, reason: "demo" };
  if (state.trashed) return { visible: false, enabled: false, reason: "trashed" };
  if (!state.online) return { visible: true, enabled: false, reason: "offline" };
  if (state.readOnlyMode) return { visible: true, enabled: false, reason: "readOnly" };
  return { visible: true, enabled: true, reason: "ready" };
}

export interface Snapshot {
  readonly health: HealthInfo;
  readonly stats: LibraryStats;
  readonly folders: PhoenixFolder[];
  readonly items: PhoenixItem[];
  readonly plugins: PhoenixPlugin[];
}

type HttpResponse = Awaited<ReturnType<typeof fetch>>;
const readJson = (response: HttpResponse): Promise<unknown> => response.json();

function readHeader(response: HttpResponse, name: string): string | null {
  const headers = response.headers as
    | { get?: (key: string) => string | null }
    | Readonly<Record<string, string>>
    | undefined;
  if (!headers) return null;
  if (typeof headers.get === "function") return headers.get(name);
  const lower = name.toLowerCase();
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() === lower && typeof value === "string") return value;
  }
  return null;
}

async function send<T>(
  url: string,
  token: string,
  read: (response: HttpResponse) => Promise<T>,
  init: {
    method?: "GET" | "HEAD" | "POST";
    body?: string;
    headers?: Readonly<Record<string, string>>;
    allowNotModified?: boolean;
    timeoutMs?: number;
    controller?: AbortController;
    signal?: AbortSignal;
  } = {},
): Promise<T> {
  const controller = init.controller ?? new AbortController();
  const onExternalAbort = () => controller.abort();
  if (init.signal) {
    if (init.signal.aborted) controller.abort();
    else init.signal.addEventListener("abort", onExternalAbort, { once: true });
  }
  const timer = setTimeout(() => controller.abort(), init.timeoutMs ?? REQUEST_TIMEOUT_MS);
  try {
    const extra: Record<string, string> = {
      ...deviceIdentityHeaders(token),
      ...init.headers,
    };
    if (init.body !== undefined) extra["Content-Type"] = "application/json";
    const headers = authHeaders(token, extra);
    const response = await fetch(url, {
      method: init.method ?? "GET",
      headers,
      body: init.body,
      signal: controller.signal,
    });
    if (response.ok === false && !(init.allowNotModified && response.status === 304)) {
      let detail = "";
      try {
        const body: unknown = await response.json();
        if (body && typeof body === "object" && "error" in body && typeof body.error === "string" && body.error.trim()) {
          detail = body.error;
        }
      } catch { /* Some proxies return empty or non-JSON error pages. */ }
      if (!detail && response.status === 401) throw apiError("error.unauthorized", undefined, 401);
      if (!detail && response.status === 403) throw apiError("error.forbidden", undefined, 403);
      if (!detail && response.status === 423) throw apiError("error.read_only_mode_on", undefined, 423);
      throw new SuzakuApiError(detail || `HTTP ${response.status}`, response.status);
    }
    return await read(response);
  } catch (error) {
    if (error instanceof SyntaxError) throw apiError("error.invalid_response");
    if (error instanceof SuzakuApiError) throw error;
    const detail = error instanceof Error ? error.message : String(error);
    const { key, params } = networkFailure(detail);
    throw localizedError(key, params, message => new NetworkError(message));
  } finally {
    clearTimeout(timer);
    if (init.signal) init.signal.removeEventListener("abort", onExternalAbort);
  }
}

/** Optional persistent key-value backing for conditional GET (ETag) entries across cold starts. */
export interface EtagStore {
  getString(key: string): string | undefined;
  set(key: string, value: string): void;
  remove?(key: string): void;
}

/**
 * Upper byte cap for persisting raw conditional-GET payloads into synchronous KV storage (MMKV).
 * Large directories (tens of thousands of folders) are already persisted by `OfflineLibrary` and
 * stay cached in memory without stalling the JS UI thread on a multi-MB `JSON.stringify` + MMKV write.
 */
export const MAX_PERSISTED_ETAG_BYTES = 2 * 1024 * 1024;
const MAX_PERSISTED_ETAG_FOLDERS = 4_000;
const MAX_BATCH_INFO_ITEMS = 64;

/** Client for one server + token pair. Cheap to create; holds no connection state. */
export class PhoenixClient {
  readonly baseUrl: string;
  readonly token: string;
  private resumable = false;
  private batchStatus = false;
  private batchUpdateMax = 0;
  private batchItemInfoSupported = true;
  private tagListSupported = true;
  private tagListFallback?: { readonly etag: string | null; readonly tagParents: Record<string, string> };
  private copyFormats: readonly string[] = [];
  private stripLocation = false;
  private readonly etagStore?: EtagStore;
  private readonly etagCache = new Map<string, { readonly etag: string; readonly value: unknown }>();
  private readonly commentEtags = new Map<string, { readonly etag: string; readonly comments: import("./comments.ts").ItemComment[] }>();

  constructor(baseUrl: string, token: string, etagStore?: EtagStore) {
    this.baseUrl = baseUrl;
    this.token = token;
    this.etagStore = etagStore;
  }

  private etagStorageKey(cacheKey: string): string {
    return `etag/${encodeURIComponent(this.baseUrl)}/${encodeURIComponent(cacheKey)}`;
  }

  private loadCachedEtag<T>(cacheKey: string): { readonly etag: string; readonly value: T } | undefined {
    const mem = this.etagCache.get(cacheKey);
    if (mem) return mem as { readonly etag: string; readonly value: T };
    if (!this.etagStore) return undefined;
    const storageKey = this.etagStorageKey(cacheKey);
    try {
      const raw = this.etagStore.getString(storageKey);
      if (!raw) return undefined;
      if (raw.length > MAX_PERSISTED_ETAG_BYTES) {
        // Purge oversized legacy KV blobs immediately before JSON.parse so upgrading users never
        // stall the JS UI thread on cold start.
        try {
          this.etagStore.remove?.(storageKey);
        } catch {
          // Ignore storage errors.
        }
        return undefined;
      }
      const parsed = JSON.parse(raw) as { etag?: unknown; value?: unknown } | null;
      if (!parsed || typeof parsed.etag !== "string" || !parsed.etag || !("value" in parsed)) return undefined;
      const entry = { etag: parsed.etag, value: parsed.value as T };
      this.etagCache.set(cacheKey, entry);
      return entry;
    } catch {
      return undefined;
    }
  }

  private async getJson(
    path: string,
    params: Record<string, string | number> = {},
    init: { readonly timeoutMs?: number; readonly signal?: AbortSignal } = {},
  ): Promise<unknown> {
    return send(buildApiUrl(this.baseUrl, path, params), this.token, readJson, init);
  }

  private async getConditional<T>(
    url: string,
    cacheKey: string,
    parse: (payload: unknown) => T,
    timeoutMs?: number,
    options: {
      readonly shouldPersist?: (value: T) => boolean;
      readonly maxPersistBytes?: number;
      readonly signal?: AbortSignal;
    } = {},
  ): Promise<T> {
    const cached = this.loadCachedEtag<T>(cacheKey);
    const result = await send(
      url,
      this.token,
      async (response): Promise<{ readonly value: T; readonly etag: string | null; readonly fromCache: boolean }> => {
        const etag = readHeader(response, "etag")?.trim() || null;
        if (response.status === 304) {
          if (!cached) throw new SuzakuApiError("HTTP 304", 304);
          return { value: cached.value, etag: etag ?? cached.etag, fromCache: true };
        }
        const payload = await response.json();
        return { value: parse(payload), etag, fromCache: false };
      },
      {
        headers: cached ? { "If-None-Match": cached.etag } : undefined,
        allowNotModified: cached !== undefined,
        timeoutMs,
        signal: options.signal,
      },
    );
    const storageKey = this.etagStorageKey(cacheKey);
    if (result.etag) {
      this.etagCache.set(cacheKey, { etag: result.etag, value: result.value });
      if (this.etagStore) {
        const allowPersist = options.shouldPersist ? options.shouldPersist(result.value) : true;
        if (!allowPersist) {
          // Always purge non-persistable entries (including on 304 Not Modified) so an existing
          // oversized KV entry from an earlier app version cannot linger across launches.
          try {
            this.etagStore.remove?.(storageKey);
          } catch {
            // Ignore storage errors.
          }
        } else if (!result.fromCache || result.etag !== cached?.etag) {
          try {
            const serialized = JSON.stringify({ etag: result.etag, value: result.value });
            const limit = options.maxPersistBytes ?? MAX_PERSISTED_ETAG_BYTES;
            if (serialized.length <= limit) {
              this.etagStore.set(storageKey, serialized);
            } else {
              this.etagStore.remove?.(storageKey);
            }
          } catch {
            // Ignore storage quota errors; in-memory cache still holds the entry.
          }
        }
      }
    } else {
      this.etagCache.delete(cacheKey);
      try {
        this.etagStore?.remove?.(storageKey);
      } catch {
        // Ignore storage errors.
      }
    }
    return result.value;
  }

  /** `GET /health` (plain JSON, no envelope). */
  async health(timeoutMs?: number, signal?: AbortSignal): Promise<HealthInfo> {
    return normalizeHealth(await this.getJson("/health", {}, { timeoutMs, signal }));
  }

  /** `GET /api/application/info`. */
  async applicationInfo(): Promise<{ app: string; version: string }> {
    const data = unwrapEnvelope(await this.getJson("/api/application/info"));
    const record = (typeof data === "object" && data !== null ? data : {}) as Record<string, unknown>;
    return { app: String(record["app"] ?? ""), version: String(record["version"] ?? "") };
  }

  /** `GET /api/library/info`. */
  async libraryInfo(): Promise<LibraryStats> {
    return this.getConditional(
      buildApiUrl(this.baseUrl, "/api/library/info"),
      "library:basic",
      (payload) => normalizeLibraryInfo(unwrapEnvelope(payload)),
    );
  }

  /** `GET /api/folder/list`. */
  async folders(signal?: AbortSignal): Promise<PhoenixFolder[]> {
    return this.getConditional(
      buildApiUrl(this.baseUrl, "/api/folder/list"),
      "folders",
      (payload) => normalizeFolders(unwrapEnvelope(payload)),
      undefined,
      {
        shouldPersist: (list) => list.length <= MAX_PERSISTED_ETAG_FOLDERS,
        signal,
      },
    );
  }

  private clearDirectoryEtags(): void {
    this.tagListFallback = undefined;
    for (const key of ["folders", "library:basic", "library:mobile"]) {
      this.etagCache.delete(key);
      try {
        this.etagStore?.remove?.(this.etagStorageKey(key));
      } catch {
        // Ignore storage errors.
      }
    }
  }

  /** `GET /api/smartFolder/list`: the library's Smart Folder presets as Suzaku stores them. */
  async smartFolders(): Promise<unknown[]> {
    const data = unwrapEnvelope(await this.getJson("/api/smartFolder/list"));
    if (!Array.isArray(data)) throw apiError("error.invalid_response");
    return data;
  }

  /** `POST /api/smartFolder/create`: creates a Smart Folder from a native Suzaku preset or Eagle conditions. */
  async createSmartFolder(
    body: Readonly<Record<string, unknown>>,
  ): Promise<{ readonly smartFolder: Record<string, unknown>; readonly droppedRules: readonly string[] }> {
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/smartFolder/create"), body);
    this.clearDirectoryEtags();
    return normalizeSmartFolderWrite(data);
  }

  /** `POST /api/smartFolder/update`: renames or replaces a Smart Folder's rules on the server. */
  async updateSmartFolder(
    id: string,
    body: Readonly<Record<string, unknown>>,
  ): Promise<{ readonly smartFolder: Record<string, unknown>; readonly droppedRules: readonly string[] }> {
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/smartFolder/update"), { id, ...body });
    this.clearDirectoryEtags();
    return normalizeSmartFolderWrite(data);
  }

  /** `POST /api/smartFolder/delete`: removes a Smart Folder on the server. */
  async deleteSmartFolder(
    id: string,
  ): Promise<{ readonly deleted: Record<string, unknown> | null; readonly undoable: boolean }> {
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/smartFolder/delete"), { id });
    this.clearDirectoryEtags();
    const record = (data && typeof data === "object" && !Array.isArray(data) ? data : {}) as Record<string, unknown>;
    const deleted = record["deleted"];
    return {
      deleted: deleted && typeof deleted === "object" && !Array.isArray(deleted)
        ? (deleted as Record<string, unknown>)
        : null,
      undoable: record["undoable"] === true,
    };
  }

  /** `POST /api/folder/unlock`: unlocks a password-protected Eagle folder for this session. */
  async unlockFolder(folderId: string, password: string): Promise<void> {
    await this.post(buildApiUrl(this.baseUrl, "/api/folder/unlock"), { folderId, password });
    this.clearDirectoryEtags();
  }

  /** `POST /api/folder/lock`: re-locks a previously unlocked folder for this session. */
  async lockFolder(folderId: string): Promise<void> {
    await this.post(buildApiUrl(this.baseUrl, "/api/folder/lock"), { folderId });
    this.clearDirectoryEtags();
  }

  /** `GET /api/board/list`: returns all moodboards (daemon redacts locked-folder items). */
  async boards(): Promise<Moodboard[]> {
    const data = unwrapEnvelope(await this.getJson("/api/board/list"));
    return normalizeBoards(data);
  }

  /** `POST /api/board/save`: creates or updates a moodboard atomically (respects 423 Read-Only Mode & optimistic concurrency). */
  async saveBoard(
    board: Moodboard,
    options?: { readonly expectedUpdatedAtMs?: number },
  ): Promise<Moodboard> {
    const expected = options?.expectedUpdatedAtMs;
    const payload: Record<string, unknown> = {
      board: serializeBoardForSave(board),
    };
    if (expected !== undefined && Number.isFinite(expected) && expected > 0) {
      payload.expectedUpdatedAtMs = Math.trunc(expected);
    }
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/board/save"), payload);
    return normalizeBoardSaveReply(data);
  }

  /** `POST /api/board/delete`: deletes a moodboard by id (respects 423 Read-Only Mode and 403 locked-folder guard). */
  async deleteBoard(
    id: string,
  ): Promise<{ readonly deleted: Moodboard | null; readonly undoable: boolean }> {
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/board/delete"), { id });
    return normalizeBoardDeleteReply(data);
  }

  /**
   * `POST /api/item/update-matching`. A preview answers `{count, changed}`. On a desktop that
   * advertises `batchStatusVersion` a real edit answers at once with `status: "running"` and
   * the change set to follow (`awaitChangeSet`); an older desktop applies the edit before it
   * answers and the reply already holds `changed` and `changeSetId`.
   */
  async updateMatching(query: import("./batch.ts").BatchRequest): Promise<import("./batch.ts").BatchResult> {
    const startedAt = Date.now();
    const edit = this.batchStatus && !query.preview && !!query.action && query.expected !== undefined;
    let reply: unknown;
    try {
      reply = await this.post(buildApiUrl(this.baseUrl, "/api/item/update-matching"), query, 120_000);
    } catch (error) {
      // The request may have reached the desktop even though the answer did not come back.
      if (!edit || !(error instanceof NetworkError)) throw error;
      const found = await this.findLostEdit({
        action: batchActionName(query.action, query.stars),
        changed: query.expectedChanges,
        startedAt,
      });
      if (!found) throw error;
      reply = { count: query.expected, changed: found.changed || found.total, changeSetId: found.changeSetId, status: found.status, total: found.total, done: found.done };
    }
    const value = reply as import("./batch.ts").BatchResult;
    if (!Number.isSafeInteger(value?.count) || value.count < 0) throw apiError("error.invalid_response");
    if (!this.batchStatus) return value;
    const status = typeof value.changeSetId === "string" ? normalizeChangeSetStatus({ ...value, action: "" }) : null;
    return status ? { ...value, status: status.status, total: status.total, done: status.done } : value;
  }
  /** `GET /api/changeset/status`; null when the desktop no longer knows the change set (404). */
  async changeSetStatus(changeSetId: string): Promise<ChangeSetStatus | null> {
    try {
      return normalizeChangeSetStatus(unwrapEnvelope(await send(changesetStatusUrl(this.baseUrl, changeSetId), this.token, readJson)));
    } catch (error) {
      if (error instanceof SuzakuApiError && error.status === 404) return null;
      throw error;
    }
  }
  /** `GET /api/changeset/history`: the newest batches first. */
  async changeSetHistory(limit = 20): Promise<ChangeSetStatus[]> {
    const data = unwrapEnvelope(await send(changesetHistoryUrl(this.baseUrl, limit), this.token, readJson));
    if (!Array.isArray(data)) throw apiError("error.invalid_response");
    return data.flatMap((row) => normalizeChangeSetStatus(row) ?? []);
  }
  private async findLostEdit(lost: Parameters<typeof findLostEdit>[1]) {
    try {
      return findLostEdit(await this.changeSetHistory(20), lost);
    } catch {
      return null;
    }
  }
  /** Follows a running batch edit until it is no longer running (`complete`, `failed` or `partial`). */
  awaitChangeSet(changeSetId: string, onProgress?: (status: ChangeSetStatus) => void, options?: PollOptions, first?: ChangeSetStatus) {
    return pollChangeSet((id) => this.changeSetStatus(id), changeSetId, (s) => s.status !== "running", onProgress, options, first);
  }
  async items(query: ItemListQuery = {}): Promise<PhoenixItem[]> {
    const data = await send(itemListUrl(this.baseUrl, query), this.token, readJson, {timeoutMs:60_000});
    return normalizeItems(unwrapEnvelope(data));
  }
  /** A keyset page (`query.cursor`, "" for the first); an older phoenixd answers a bare array
   * from offset 0, marked `keyset: false`. Pagers go through `listPage` in listPaging.ts. */
  async itemsPage(query: ItemListQuery & { cursor: string }): Promise<ItemListPage> {
    const data = await send(itemListUrl(this.baseUrl, query), this.token, readJson, {timeoutMs:60_000});
    return normalizeItemListPage(unwrapEnvelope(data));
  }

  async similar(id: string, controller: AbortController, limit?: number): Promise<PhoenixItem[]> {
    const payload = limit !== undefined ? { id, limit } : { id };
    const data = unwrapEnvelope(await send(buildApiUrl(this.baseUrl, "/api/item/similar"), this.token, readJson, {
      method: "POST", body: JSON.stringify(payload), controller, timeoutMs: 28_000,
    }));
    if (!Array.isArray(data) || data.length > 240) throw apiError("error.invalid_response");
    const rows = normalizeItems(data);
    if (rows.length !== data.length) throw apiError("error.invalid_response");
    return rows;
  }

  /** `GET /api/item/info`. */
  async item(id: string, signal?: AbortSignal): Promise<PhoenixItem | null> {
    return normalizeItem(unwrapEnvelope(await this.getJson("/api/item/info", { id }, { signal })));
  }

  /**
   * `POST /api/item/infos`: fetches metadata for multiple item IDs in a single round-trip
   * (chunked to 64 IDs per request with deduplication). Falls back gracefully to parallel
   * `GET /api/item/info` lookups via `Promise.allSettled` when talking to an older `phoenixd`
   * that answers `404` or `405` on the batch route.
   */
  async itemInfos(ids: readonly string[], signal?: AbortSignal): Promise<PhoenixItem[]> {
    const unique: string[] = [];
    const seen = new Set<string>();
    for (const raw of ids) {
      const trimmed = raw.trim();
      if (!trimmed || seen.has(trimmed)) continue;
      seen.add(trimmed);
      unique.push(trimmed);
    }
    if (unique.length === 0) return [];

    const fetchParallel = async (chunk: readonly string[]): Promise<PhoenixItem[]> => {
      const settled = await Promise.allSettled(chunk.map((id) => this.item(id, signal)));
      const found: PhoenixItem[] = [];
      for (const entry of settled) {
        if (entry.status === "fulfilled" && entry.value) {
          found.push(entry.value);
        }
      }
      return found;
    };

    const out: PhoenixItem[] = [];
    for (let offset = 0; offset < unique.length; offset += MAX_BATCH_INFO_ITEMS) {
      const chunk = unique.slice(offset, offset + MAX_BATCH_INFO_ITEMS);
      if (!this.batchItemInfoSupported) {
        out.push(...await fetchParallel(chunk));
        continue;
      }
      try {
        const data = unwrapEnvelope(
          await send(buildApiUrl(this.baseUrl, "/api/item/infos"), this.token, readJson, {
            method: "POST",
            body: JSON.stringify({ ids: chunk }),
            signal,
          }),
        );
        out.push(...normalizeItems(data));
      } catch (error) {
        if (
          error instanceof SuzakuApiError &&
          !(error instanceof NetworkError) &&
          (error.status === 404 || error.status === 405)
        ) {
          this.batchItemInfoSupported = false;
          out.push(...await fetchParallel(chunk));
          continue;
        }
        throw error;
      }
    }
    return out;
  }

  /** `GET /api/item/thumbnail` URL for an item. */
  thumbnailUrl(id: string, revision?: number): string {
    return thumbnailUrl(this.baseUrl, id, revision);
  }

  /** `GET /api/item/scrubPreview?id=<id>&atMs=<ms>` URL for a quantized video scrub preview frame. */
  scrubPreviewUrl(id: string, atMs: number): string {
    return buildScrubPreviewUrl(this.baseUrl, id, atMs);
  }

  /**
   * Fetches a compact JPEG scrub-preview frame strictly in memory (never written to disk).
   * Aborts promptly when `signal` cancels so phoenixd terminates any in-flight ffmpeg decode.
   */
  async scrubPreviewBytes(id: string, atMs: number, signal?: AbortSignal): Promise<ArrayBuffer> {
    return send(
      this.scrubPreviewUrl(id, atMs),
      this.token,
      (response) => response.arrayBuffer(),
      { timeoutMs: 8_000, signal },
    );
  }

  /**
   * `POST /api/item/captureFrame` `{ id, positionMs, mode: "thumbnail" | "newItem" }`.
   * Captures a full-quality PNG frame from a video as either a custom video poster (`"thumbnail"`)
   * or a new PNG image item (`"newItem"`). Throws `SuzakuApiError` with `status === 423` when
   * Suzaku Desktop Read-Only Mode is active.
   */
  async captureVideoFrame(id: string, positionMs: number, mode: CaptureFrameMode): Promise<CaptureFrameResult> {
    const payload = buildCaptureFramePayload(id, positionMs, mode);
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/item/captureFrame"), payload, 30_000);
    const record = data && typeof data === "object" ? (data as Record<string, unknown>) : {};
    const resolvedMode: CaptureFrameMode = record.mode === "newItem" ? "newItem" : mode;
    const resolvedPos =
      typeof record.positionMs === "number" && Number.isFinite(record.positionMs)
        ? Math.max(0, Math.round(record.positionMs))
        : payload.positionMs;
    const item = resolvedMode === "newItem" ? normalizeItem(data) : null;
    return {
      mode: resolvedMode,
      positionMs: resolvedPos,
      item,
      ...(typeof record.thumbnailRewritten === "boolean" ? { thumbnailRewritten: record.thumbnailRewritten } : {}),
      ...(typeof record.modifiedAtMs === "number" && Number.isFinite(record.modifiedAtMs) ? { modifiedAtMs: record.modifiedAtMs } : {}),
      ...(typeof record.sourceId === "string" && record.sourceId ? { sourceId: record.sourceId } : {}),
    };
  }

  /**
   * `POST /api/item/resetThumbnail` `{ id }`.
   * Removes any custom thumbnail or video-cover override and restores the default generated
   * thumbnail or original cover. Throws `SuzakuApiError` with `status === 423` when Suzaku
   * Desktop Read-Only Mode is active or `403` when the item is in a locked folder.
   */
  async resetThumbnail(id: string): Promise<ResetThumbnailResult> {
    const trimmed = id.trim();
    if (!trimmed) throw new Error("Missing item id.");
    const data = await this.post(buildApiUrl(this.baseUrl, "/api/item/resetThumbnail"), { id: trimmed }, 30_000);
    const record = data && typeof data === "object" ? (data as Record<string, unknown>) : {};
    const palettes = Array.isArray(record.palettes)
      ? record.palettes.filter((value): value is string => typeof value === "string")
      : [];
    return {
      id: typeof record.id === "string" && record.id ? record.id : trimmed,
      palettes,
      ...(typeof record.width === "number" && Number.isFinite(record.width) ? { width: record.width } : {}),
      ...(typeof record.height === "number" && Number.isFinite(record.height) ? { height: record.height } : {}),
      customThumbnailRemoved: record.customThumbnailRemoved === true,
      thumbnailRegenerated: record.thumbnailRegenerated === true,
      thumbnailPath: typeof record.thumbnailPath === "string" ? record.thumbnailPath : null,
      ...(typeof record.modifiedAtMs === "number" && Number.isFinite(record.modifiedAtMs) ? { modifiedAtMs: record.modifiedAtMs } : {}),
    };
  }

  /** `POST /api/item/update`: phoenixd replaces `tags` wholesale and clamps `star` to 0..=5. */
  private listDelta=false;
  async updateItem(id: string, update: ItemUpdate): Promise<PhoenixItem | null> {
    if(!this.listDelta&&(update.addTags||update.removeTags||update.addFolders||update.removeFolders)){
      const latest=await this.item(id);
      if(!latest)throw localizedError("error.file_not_available");
      update=resolveLists(latest,update);
    }
    const path=update.imageEdit?"/api/item/image-edit":"/api/item/update";
    return normalizeItem(await this.post(buildApiUrl(this.baseUrl,path), { id, ...update }));
  }
  /** How many uniform edits one `updateItems` call may carry; 0 when the daemon has no batch route. */
  batchUpdateLimit(): number {
    return this.batchUpdateMax;
  }
  /**
   * `POST /api/item/batch-update`: one uniform edit for many ids in one daemon transaction.
   * Answers one result per id, in order, or `null` when the daemon cannot batch this edit
   * (an older daemon, an image edit, or list deltas the daemon cannot apply itself), so the
   * caller sends single updates instead.
   */
  async updateItems(ids: readonly string[], update: ItemUpdate): Promise<BatchUpdateResult[] | null> {
    if (this.batchUpdateMax < 2 || !ids.length || ids.length > this.batchUpdateMax || update.imageEdit) return null;
    if (!this.listDelta && (update.addTags || update.removeTags || update.addFolders || update.removeFolders)) return null;
    let data: unknown;
    try {
      data = await this.post(buildApiUrl(this.baseUrl, "/api/item/batch-update"), { ids, update }, 60_000);
    } catch (error) {
      // The route answers per-id results, never a whole-call 404: the daemon was downgraded
      // since it advertised the route.
      if (error instanceof SuzakuApiError && !(error instanceof NetworkError) && (error.status === 404 || error.status === 405)) {
        this.batchUpdateMax = 0;
        return null;
      }
      throw error;
    }
    return normalizeBatchUpdate(data, ids);
  }
  async saveCopy(id:string,imageEdit:import("./imageEdit.ts").ItemEdit,options?:CopyOptions) {
    // Format and location choices are sent only to a desktop that advertised them; an older one keeps its own default.
    const sent:CopyOptions={
      ...(options?.format&&this.copyFormats.includes(options.format)?{format:options.format}:{}),
      ...(options?.removeLocation!==undefined&&this.stripLocation?{removeLocation:options.removeLocation}:{}),
    };
    const data=await this.post(buildApiUrl(this.baseUrl,"/api/item/image-edit"),{id,imageEdit,copy:true,...sent},120_000);
    const item=normalizeItem(data);
    if(!item)throw apiError("error.invalid_response");
    return {item,duplicate:!!(data as {duplicate?:boolean}).duplicate};
  }

  originalUrl(id: string, removeLocation = false) { return originalUrl(this.baseUrl, id, removeLocation); }
  originalLoader(id: string) {
    return imageLoaderFor(this.originalUrl(id), this.token, mediaPath(this.baseUrl, id, "original"), false, "original", id);
  }
  /** Probes `HEAD /api/item/original?id=...&removeLocation=1` (falling back to a 1-byte `GET` Range only on `405`) so unsupported formats (e.g. APNG) fail closed without rendering the full image twice. */
  async probeOriginalRemoveLocation(
    id: string,
  ): Promise<{ readonly ok: true } | { readonly ok: false; readonly status: number; readonly message: string }> {
    const url = this.originalUrl(id, true);
    try {
      await send(url, this.token, async () => undefined, {
        method: "HEAD",
        timeoutMs: 15_000,
      });
      return { ok: true };
    } catch (error) {
      if (error instanceof SuzakuApiError && !(error instanceof NetworkError) && error.status === 405) {
        try {
          await send(url, this.token, async () => undefined, {
            method: "GET",
            headers: { Range: "bytes=0-0" },
            timeoutMs: 15_000,
          });
          return { ok: true };
        } catch (fallbackError) {
          if (fallbackError instanceof NetworkError) {
            return { ok: false, status: 0, message: fallbackError.message };
          }
          if (fallbackError instanceof SuzakuApiError) {
            const msg = /^HTTP \d{3}$/.test(fallbackError.message) ? "" : fallbackError.message;
            return { ok: false, status: fallbackError.status, message: msg };
          }
          return { ok: false, status: 0, message: fallbackError instanceof Error ? fallbackError.message : String(fallbackError) };
        }
      }
      if (error instanceof NetworkError) {
        return { ok: false, status: 0, message: error.message };
      }
      if (error instanceof SuzakuApiError) {
        const msg = /^HTTP \d{3}$/.test(error.message) ? "" : error.message;
        return { ok: false, status: error.status, message: msg };
      }
      return { ok: false, status: 0, message: error instanceof Error ? error.message : String(error) };
    }
  }
  /** `GET /api/tag/list`: returns every visible tag with its `id`, `name`, `group`, `groupId`, and `parentId`. */
  async tagList(signal?: AbortSignal): Promise<TagListEntry[]> {
    const data = unwrapEnvelope(await this.getJson("/api/tag/list", {}, { signal }));
    return normalizeTagList(data);
  }
  /** `POST /api/tag/parent`: sets or clears a tag's parent (`null` promotes to root). */
  async setTagParent(name: string, parent: string | null): Promise<void> {
    await this.post(buildApiUrl(this.baseUrl, "/api/tag/parent"), {
      name,
      parentId: parent,
    });
    this.clearDirectoryEtags();
  }
  thumbnailLoader(id: string, cache = true, revision?: number) {
    return imageLoaderFor(
      this.thumbnailUrl(id, revision),
      this.token,
      cache ? mediaPath(this.baseUrl, id, "thumbnail") : undefined,
      cache,
      "thumbnail",
      id,
    );
  }
  pdfPageLoader(id: string, page: number, cache = true) {
    const p = Math.max(1, Math.trunc(page));
    return imageLoaderFor(
      pdfPageUrl(this.baseUrl, id, p),
      this.token,
      cache ? pdfPageMediaPath(this.baseUrl, id, p) : undefined,
      cache,
      "thumbnail",
      id,
    );
  }
  async pdfInfo(id: string): Promise<{ readonly pageCount: number } | null> {
    try {
      const raw = unwrapEnvelope(await send(pdfInfoUrl(this.baseUrl, id), this.token, readJson, { timeoutMs: 15_000 }));
      const count = (raw as { pageCount?: unknown } | null)?.pageCount;
      return typeof count === "number" && Number.isFinite(count) && count >= 1
        ? { pageCount: Math.trunc(count) }
        : null;
    } catch {
      return null;
    }
  }

  private async post(url: string, body: object, timeoutMs?: number, signal?: AbortSignal): Promise<unknown> {
    const data = await send(url, this.token, readJson, { method: "POST", body: JSON.stringify(body), timeoutMs, signal });
    return unwrapEnvelope(data);
  }
  /** Generic authenticated JSON request for optional plugin endpoints. */
  async requestJson(
    path: string,
    options: {
      readonly method?: "GET" | "POST";
      readonly query?: Readonly<Record<string, string | number | undefined>>;
      readonly body?: object;
      readonly timeoutMs?: number;
    } = {},
  ): Promise<unknown> {
    return send(
      buildApiUrl(this.baseUrl, path, options.query),
      this.token,
      readJson,
      {
        method: options.method ?? "GET",
        body: options.body !== undefined ? JSON.stringify(options.body) : undefined,
        timeoutMs: options.timeoutMs,
      },
    );
  }
  async syncDelta(
    since: number | undefined,
    limit = 500,
    afterId?: number,
    options: { checkTombstones?: boolean; fullSync?: boolean } = {},
  ) {
    const data = await send(
      syncDeltaUrl(this.baseUrl, since, limit, afterId, options.checkTombstones, options.fullSync),
      this.token,
      readJson,
    );
    return normalizeDelta(unwrapEnvelope(data));
  }
  async uploadItem(upload: PendingUpload, confirmed?: (bytes: number) => void): Promise<PhoenixItem> {
    let result:unknown;
    if (upload.transferPath) {
      const fields = "filename="+encodeURIComponent(upload.filename)+"&mimeType="+encodeURIComponent(upload.mimeType)
        +(upload.folderId?"&folderId="+encodeURIComponent(upload.folderId):"");
      let reply:{status:number;body:string;transferError?:string;confirmedBytes?:number};
      try {
        reply=await disk.uploadFile(uploadUrl(this.baseUrl)+"/stream?"+fields+(this.resumable?"&resume=1":""),this.token,upload.transferPath);
        if (reply.confirmedBytes && Number.isSafeInteger(reply.confirmedBytes)) confirmed?.(reply.confirmedBytes);
        if (reply.transferError) throw Error(reply.transferError);
      } catch (error) {
        const reason=String(error);
        if(reason.includes("Queued file unavailable")) throw localizedError("error.queued_file_unavailable");
        const code=reason.match(/Transfer interrupted \((-?\d+)\)/)?.[1];
        if(code==="-1100" || code==="-1101") throw transferFailure(
          "error.upload_read_retrying", "error.upload_file_missing");
        if(reason.includes("Could not stage"))throw transferFailure(
          "error.upload_prepare_retrying", "error.upload_prepare_failed");
        if(reason.includes("Background transfer stalled"))throw localizedError("error.upload_stalled", undefined, message => new TransferSessionStalled(message));
        if(offlineTransferCodes.has(Number(code)))throw localizedError("error.upload_interrupted", undefined, message => new NetworkError(message));
        throw transferFailure("error.upload_failed_retrying");
      }
      if(!Number.isInteger(reply.status) || reply.status<200 || reply.status>599)
        throw transferFailure("error.upload_unexpected_retrying");
      if(reply.status===409)throw transferFailure("error.upload_offset_retrying");
      if(reply.status===507)throw apiError("error.desktop_disk_full",undefined,507);
      if(reply.status===413)throw apiError("error.upload_too_large_for_desktop",undefined,413);
      if(reply.status===404)throw apiError("error.update_desktop_to_receive",undefined,404);
      if(reply.status>=300) throw apiError("error.upload_failed_http",{status:reply.status},reply.status);
      try {
        result=unwrapEnvelope(JSON.parse(reply.body));
      } catch {
        throw transferFailure("error.upload_invalid_retrying");
      }
    } else result=await this.post(uploadUrl(this.baseUrl),upload,UPLOAD_TIMEOUT_MS);
    const item = normalizeItem(result);
    if (!item && upload.transferPath) throw transferFailure("error.upload_missing_result_retrying");
    if (!item) throw apiError("error.invalid_response");
    return item;
  }
  /** `GET /api/item/comments`: the item's region, time and item comments, in order (conditional ETag cached in memory). */
  async comments(itemId: string): Promise<import("./comments.ts").ItemComment[]> {
    const cached = this.commentEtags.get(itemId);
    const url = buildApiUrl(this.baseUrl, "/api/item/comments", { id: itemId });
    const result = await send(
      url,
      this.token,
      async (response): Promise<{ readonly comments: import("./comments.ts").ItemComment[]; readonly etag: string | null }> => {
        const etag = readHeader(response, "etag")?.trim() || null;
        if (response.status === 304 && cached) {
          return { comments: cached.comments, etag: etag ?? cached.etag };
        }
        const payload = await response.json();
        return { comments: normalizeComments(unwrapEnvelope(payload)), etag };
      },
      {
        headers: cached ? { "If-None-Match": cached.etag } : undefined,
        allowNotModified: cached !== undefined,
      },
    );
    if (result.etag) {
      this.commentEtags.delete(itemId);
      while (this.commentEtags.size >= 256) {
        const oldest = this.commentEtags.keys().next().value;
        if (oldest === undefined) break;
        this.commentEtags.delete(oldest);
      }
      this.commentEtags.set(itemId, { etag: result.etag, comments: result.comments });
    } else {
      this.commentEtags.delete(itemId);
    }
    return result.comments;
  }
  /** `POST /api/item/comment/add` (Eagle's `addComment`). Undo with `undoChangeSet(changeSetId)`. */
  async addComment(itemId: string, annotation: string, anchor: import("./comments.ts").CommentAnchor = { kind: "item" }) {
    this.commentEtags.delete(itemId);
    return normalizeCommentWrite(await this.post(buildApiUrl(this.baseUrl, "/api/item/comment/add"), { itemId, annotation, ...anchorFields(anchor) }));
  }
  /** `POST /api/item/comment/update` (Eagle's `updateComment`): what is left out is kept. */
  async updateComment(itemId: string, commentId: string, change: { readonly annotation?: string; readonly anchor?: import("./comments.ts").CommentAnchor }) {
    this.commentEtags.delete(itemId);
    const body = { itemId, commentId, ...(change.annotation !== undefined ? { annotation: change.annotation } : {}), ...(change.anchor ? anchorFields(change.anchor) : {}) };
    return normalizeCommentWrite(await this.post(buildApiUrl(this.baseUrl, "/api/item/comment/update"), body));
  }
  /** `POST /api/item/comment/remove` (Eagle's `removeComment`). */
  async removeComment(itemId: string, commentId: string): Promise<string> {
    this.commentEtags.delete(itemId);
    return normalizeCommentWrite(await this.post(buildApiUrl(this.baseUrl, "/api/item/comment/remove"), { itemId, commentId })).changeSetId;
  }
  async assistantChat(message: string, itemIds: readonly string[] = [], signal?: AbortSignal) {
    return normalizeAssistant(await this.post(assistantChatUrl(this.baseUrl), { message, itemIds }, undefined, signal));
  }
  async applyChangeSet(proposalId: string): Promise<string> {
    const data = await this.post(changesetApplyUrl(this.baseUrl), { proposalId });
    if (!data || typeof data !== "object" || !("changeSetId" in data) || !["number", "string"].includes(typeof data.changeSetId)) {
      throw apiError("error.invalid_response");
    }
    return String(data.changeSetId);
  }
  /**
   * Undoes a change set and answers how many rows were left alone because they changed since.
   * A phone batch (`batch-…`) on a desktop that advertises `batchStatusVersion` answers at once
   * with `undoing`; this follows the status until `undone`. A failed undo (`partial`) throws, and
   * asking again finishes it. Older desktops and assistant change sets undo before they answer.
   */
  async undoChangeSet(changeSetId: string, onProgress?: (status: ChangeSetStatus) => void, options?: PollOptions) {
    const watched = this.batchStatus && isBatchId(changeSetId);
    let reply: unknown;
    try {
      reply = await this.post(changesetUndoUrl(this.baseUrl), { changeSetId }, 120_000);
    } catch (error) {
      if (!watched || !(error instanceof NetworkError)) throw error;
      // The answer was lost: if the desktop took the request it is already restoring.
      const known = await this.changeSetStatus(changeSetId).catch(() => null);
      if (!known || (known.status !== "undoing" && known.status !== "undone")) throw error;
      reply = known;
    }
    const first = watched ? normalizeChangeSetStatus(reply) : null;
    if (!first) return Number((reply as { skipped?: number } | null)?.skipped) || 0;
    const last = await pollChangeSet((id) => this.changeSetStatus(id), changeSetId, undoSettled, onProgress, options, first);
    if (last.status !== "undone")
      throw new SuzakuApiError(
        last.error ?? tr(last.status === "partial" ? "error.undo_unfinished" : "error.undo_failed"),
        409,
      );
    return last.skipped;
  }

  /** Fetches `/api/library/info?mobile=1` (falling back to `/api/folder/list` on older daemons) and updates client capability flags. */
  async fetchDirectory(
    timeoutMs = 90_000,
    signal?: AbortSignal,
  ): Promise<{ readonly stats: LibraryStats; readonly folders: PhoenixFolder[] }> {
    const directory = await this.getConditional(
      buildApiUrl(this.baseUrl, "/api/library/info", { mobile: 1 }),
      "library:mobile",
      (payload) => {
        const data = unwrapEnvelope(payload) as Record<string, unknown>;
        const stats = normalizeLibraryInfo(data);
        const mobileFolders =
          data.mobileDirectory === true && Array.isArray(data.folders)
            ? normalizeFolders(data.folders)
            : null;
        return { stats, mobileFolders };
      },
      timeoutMs,
      {
        shouldPersist: (entry) => (entry.mobileFolders?.length ?? 0) <= MAX_PERSISTED_ETAG_FOLDERS,
        signal,
      },
    );
    const { stats: rawStats, mobileFolders } = directory;
    let stats = rawStats;
    if (stats.tagParents === undefined) {
      // Older daemon that did not emit compact `tagParents` in `/api/library/info?mobile=1`:
      // reuse cached `/api/tag/list` result on `304 Not Modified`, latch off on `404`/`405`,
      // and always attach `tagParents` (even `{}`) on success so cleared hierarchies overwrite stale cache.
      const currentEtag = this.etagCache.get("library:mobile")?.etag ?? null;
      if (currentEtag !== null && this.tagListFallback?.etag === currentEtag) {
        stats = { ...stats, tagParents: this.tagListFallback.tagParents };
      } else if (this.tagListSupported) {
        try {
          const tags = await this.tagList(signal);
          const derived = tagParentsFromTagList(tags);
          this.tagListFallback = { etag: currentEtag, tagParents: derived };
          stats = { ...stats, tagParents: derived };
        } catch (error) {
          if (error instanceof SuzakuApiError && !(error instanceof NetworkError) && (error.status === 404 || error.status === 405)) {
            this.tagListSupported = false;
          }
        }
      }
    } else {
      this.tagListFallback = undefined;
    }
    this.listDelta=(stats.listDeltaVersion??0)>=1;
    this.batchStatus=(stats.batchStatusVersion??0)>=1;
    this.batchUpdateMax=stats.itemBatchUpdateMax??0;
    this.copyFormats=stats.imageCopyFormats??[];
    this.stripLocation=!!stats.removeLocation;
    this.resumable=(stats.mobileSearchVersion??0)>=2;
    const folders = mobileFolders ?? await this.folders(signal);
    return { stats, folders };
  }

  async snapshot(pageSize: number, onItems?: (page: PhoenixItem[]) => void): Promise<Snapshot> {
    // Fire /health, directory metadata, and first page concurrently to avoid a serial cold-start RTT.
    // Still wait for /health to confirm readiness before delivering the early onItems callback.
    let pending = true;
    const healthPromise = this.health().then((h) => {
      if (!h.ok) throw apiError("error.server_not_ready");
      return h;
    });
    const [health, directory, items] = await Promise.all([
      healthPromise,
      this.fetchDirectory(90_000),
      // Through listPage, so loading more continues from this page's cursor.
      listPage(this, { limit: pageSize, offset: 0 }).then(async ({ items: page }) => {
        await healthPromise;
        if (pending) onItems?.(page);
        return page;
      }),
    ]).finally(() => { pending = false; });
    return { health, stats: directory.stats, folders: directory.folders, items, plugins: [] };
  }
}

/* ---------------------------------------------------------------------------------------
 * Authenticated thumbnails
 * ------------------------------------------------------------------------------------- */

export function mediaPath(base: string, id: string, kind: "original" | "thumbnail"): string {
  const segment = (s: string) => encodeURIComponent(s).replace(/\./g, "%2E");
  return `libraries/${segment(base)}/${kind}/item-${segment(id)}`;
}

const PDF_PAGE_SUFFIX_RE = /^-pdf-p\d+$/;
const PDF_PAGE_PATH_RE = /^(.*\/thumbnail\/item-.+)-pdf-p\d+$/;

export function pdfPageMediaPath(base: string, id: string, page: number): string {
  const p = Math.max(0, Math.trunc(page));
  return mediaPath(base, `${id}-pdf-p${p}`, "thumbnail");
}

function isPdfPagePathForPrimary(path: string, primaryPath: string): boolean {
  return path.startsWith(primaryPath) && PDF_PAGE_SUFFIX_RE.test(path.slice(primaryPath.length));
}

function primaryPathForPdfPage(path: string): string | null {
  const match = PDF_PAGE_PATH_RE.exec(path);
  return match ? match[1]! : null;
}

const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
export function encodeBase64(buffer: ArrayBuffer): string {
  const bytes = new Uint8Array(buffer);
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const bits = (bytes[i]! << 16) | ((bytes[i + 1] ?? 0) << 8) | (bytes[i + 2] ?? 0);
    out += alphabet[bits >>> 18]! + alphabet[(bits >>> 12) & 63]! +
      (i + 1 < bytes.length ? alphabet[(bits >>> 6) & 63]! : "=") +
      (i + 2 < bytes.length ? alphabet[bits & 63]! : "=");
  }
  return out;
}

export function decodeBase64(value: string): ArrayBuffer {
  if (value.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(value)) throw localizedError("error.invalid_cached_media");
  const padding = value.endsWith("==") ? 2 : value.endsWith("=") ? 1 : 0;
  const bytes = new Uint8Array(value.length / 4 * 3 - padding);
  let pos = 0;
  for (let i = 0; i < value.length; i += 4) {
    const bits = alphabet.indexOf(value[i]!) << 18 | alphabet.indexOf(value[i + 1]!) << 12 |
      Math.max(0, alphabet.indexOf(value[i + 2]!)) << 6 | Math.max(0, alphabet.indexOf(value[i + 3]!));
    bytes[pos++] = bits >>> 16;
    if (pos < bytes.length) bytes[pos++] = bits >>> 8;
    if (pos < bytes.length) bytes[pos++] = bits;
  }
  return bytes.buffer;
}

const RECENT_KEY = "media/recentThumbnails";
const PDF_PAGES_KEY = "media/pdfPages";
export const RECENT_THUMBNAIL_LIMIT = 400;

export const THUMBNAIL_LOADER_LIMIT = 320;
export const EPHEMERAL_THUMBNAIL_LOADER_LIMIT = 160;
export const ORIGINAL_LOADER_LIMIT = 5;

// In-memory index of cached PDF page paths keyed by their primary thumbnail path so
// `deleteCachedThumbnails` always purges every rendered PDF page (even if it aged out of the
// bounded `recentThumbnails` LRU or was written via a custom cache backend in tests).
const knownPdfPagesByPrimary = new Map<string, Set<string>>();

function readPdfPagesIndex(kv: KeyValueStore): Record<string, string[]> {
  try {
    const parsed: unknown = JSON.parse(kv.getString(PDF_PAGES_KEY) ?? "{}");
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out: Record<string, string[]> = {};
    for (const [primary, entries] of Object.entries(parsed as Record<string, unknown>)) {
      if (!Array.isArray(entries)) continue;
      const valid = entries.filter((p): p is string => typeof p === "string" && isPdfPagePathForPrimary(p, primary));
      if (valid.length > 0) out[primary] = valid;
    }
    return out;
  } catch {
    return {};
  }
}

function recordPdfPagePath(path: string, kv?: KeyValueStore): void {
  const primary = primaryPathForPdfPage(path);
  if (!primary) return;
  let set = knownPdfPagesByPrimary.get(primary);
  if (!set) {
    set = new Set<string>();
    knownPdfPagesByPrimary.set(primary, set);
  }
  set.add(path);
  if (!kv) return;
  const index = readPdfPagesIndex(kv);
  const existing = index[primary] ?? [];
  if (!existing.includes(path)) {
    index[primary] = [...existing, path];
    kv.set(PDF_PAGES_KEY, JSON.stringify(index));
  }
}

function forgetPdfPagesForPrimaries(primaries: ReadonlySet<string>, kv: KeyValueStore): string[] {
  const discovered: string[] = [];
  for (const primary of primaries) {
    const mem = knownPdfPagesByPrimary.get(primary);
    if (mem) {
      for (const p of mem) discovered.push(p);
      knownPdfPagesByPrimary.delete(primary);
    }
  }
  const index = readPdfPagesIndex(kv);
  let indexChanged = false;
  for (const primary of primaries) {
    const entries = index[primary];
    if (entries) {
      for (const p of entries) discovered.push(p);
      delete index[primary];
      indexChanged = true;
    }
  }
  if (indexChanged) {
    if (Object.keys(index).length === 0) kv.remove(PDF_PAGES_KEY);
    else kv.set(PDF_PAGES_KEY, JSON.stringify(index));
  }
  return discovered;
}

// O(1) in-memory LRU mirror (oldest -> newest insertion order) for the default MMKV store so
// scrolling does ZERO per-tile JSON parse/stringify or O(N) array copies, flushing back to
// MMKV in a debounced batch every 1.5s using the same newest-first JSON array format.
let defaultRecentSet: Set<string> | null = null;
let defaultMostRecent: string | null = null;
let flushTimer: ReturnType<typeof setTimeout> | null = null;

function hydrateDefaultRecent(): Set<string> {
  if (defaultRecentSet !== null) return defaultRecentSet;
  const set = new Set<string>();
  let list: unknown = [];
  try { list = JSON.parse(storage.getString(RECENT_KEY) ?? "[]"); } catch { list = []; }
  if (Array.isArray(list)) {
    for (let i = list.length - 1; i >= 0; i--) {
      const entry = list[i];
      if (typeof entry === "string" && entry.length > 0) {
        set.delete(entry);
        set.add(entry);
      }
    }
    const first = list[0];
    defaultMostRecent = typeof first === "string" && set.has(first) ? first : null;
  } else {
    defaultMostRecent = null;
  }
  defaultRecentSet = set;
  return set;
}

function serializeDefaultRecent(set: Set<string>): string {
  return JSON.stringify([...set].reverse());
}

function scheduleDefaultRecentFlush() {
  if (flushTimer !== null) return;
  flushTimer = setTimeout(() => {
    flushTimer = null;
    if (defaultRecentSet !== null) {
      storage.set(RECENT_KEY, serializeDefaultRecent(defaultRecentSet));
    }
  }, 1500);
}

export function flushRecentThumbnailCache(): void {
  if (flushTimer !== null) {
    clearTimeout(flushTimer);
    flushTimer = null;
    if (defaultRecentSet !== null) {
      storage.set(RECENT_KEY, serializeDefaultRecent(defaultRecentSet));
    }
  }
}

export function resetRecentThumbnailCache() {
  defaultRecentSet = new Set();
  defaultMostRecent = null;
  knownPdfPagesByPrimary.clear();
  if (flushTimer !== null) {
    clearTimeout(flushTimer);
    flushTimer = null;
  }
  storage.set(RECENT_KEY, "[]");
  storage.remove(PDF_PAGES_KEY);
}

function readCustomRecentList(kv: KeyValueStore): string[] {
  try {
    const parsed: unknown = JSON.parse(kv.getString(RECENT_KEY) ?? "[]");
    return Array.isArray(parsed) ? parsed.filter((p): p is string => typeof p === "string") : [];
  } catch {
    return [];
  }
}

export function isRecentThumbnail(path: string, kv: KeyValueStore = storage): boolean {
  if (kv === storage) return hydrateDefaultRecent().has(path);
  return readCustomRecentList(kv).includes(path);
}

export async function touchThumbnail(path: string, kv: KeyValueStore = storage,
    files: Pick<typeof disk, "hasCacheFile" | "deleteCacheFile"> = disk) {
  recordPdfPagePath(path, kv);
  let expired: string[] = [];
  if (kv === storage) {
    const set = hydrateDefaultRecent();
    if (defaultMostRecent === path && set.has(path)) return;
    set.delete(path);
    set.add(path);
    defaultMostRecent = path;
    while (set.size > RECENT_THUMBNAIL_LIMIT) {
      const oldest = set.values().next().value;
      if (oldest === undefined) break;
      set.delete(oldest);
      expired.push(oldest);
    }
    scheduleDefaultRecentFlush();
  } else {
    const recent = readCustomRecentList(kv);
    if (recent[0] === path) return;
    const next = [path, ...recent.filter(p => p !== path)];
    expired = next.splice(RECENT_THUMBNAIL_LIMIT);
    kv.set(RECENT_KEY, JSON.stringify(next));
  }
  for (const victim of expired) {
    const original = victim.replace("/thumbnail/", "/original/");
    if (!await files.hasCacheFile(original) && !isRecentThumbnail(victim, kv)) await files.deleteCacheFile(victim);
  }
}

// Per-path invalidation generation + pending-delete barriers so an unawaited or deferred
// `deleteCachedThumbnails` can never race with an immediate `mediaBytes` reload (stale disk read)
// or an already in-flight HTTP fetch (stale write-back to disk).
const pathInvalidationGen = new Map<string, number>();
const pendingPathDeletes = new Map<string, Promise<void>>();

function pathGeneration(path: string): number {
  return pathInvalidationGen.get(path) ?? 0;
}

function notePathDeletion(path: string, deleteOp: () => Promise<unknown>): Promise<void> {
  pathInvalidationGen.set(path, pathGeneration(path) + 1);
  const previous = pendingPathDeletes.get(path) ?? Promise.resolve();
  const current = previous
    .catch(() => {})
    .then(() => deleteOp())
    .then(
      () => {},
      () => {},
    );
  const tracked = current.finally(() => {
    if (pendingPathDeletes.get(path) === tracked) {
      pendingPathDeletes.delete(path);
    }
  });
  pendingPathDeletes.set(path, tracked);
  return tracked;
}

async function waitForPendingPathDelete(path: string): Promise<void> {
  while (pendingPathDeletes.has(path)) {
    await pendingPathDeletes.get(path);
  }
}

export async function deleteCachedThumbnails(
  baseUrl: string,
  ids: readonly string[],
  kv: KeyValueStore = storage,
  files: Pick<typeof disk, "deleteCacheFile"> = disk,
): Promise<void> {
  if (!baseUrl || ids.length === 0) return;
  const primaries = new Set(ids.map(id => mediaPath(baseUrl, id, "thumbnail")));
  const paths = new Set<string>(primaries);

  // Discover any cached per-page PDF renders (`item-<id>-pdf-p<N>`) from the PDF page index,
  // recent thumbnail list, and active in-flight media requests so locking, moving, deleting,
  // or editing a PDF scrubs every rendered page alongside its primary thumbnail.
  for (const pdfPagePath of forgetPdfPagesForPrimaries(primaries, kv)) {
    paths.add(pdfPagePath);
  }
  const recentEntries = kv === storage ? hydrateDefaultRecent() : readCustomRecentList(kv);
  for (const entry of recentEntries) {
    for (const primary of primaries) {
      if (isPdfPagePathForPrimary(entry, primary)) {
        paths.add(entry);
        break;
      }
    }
  }
  for (const filesTarget of new Set<object>([disk, files])) {
    const inFlight = inFlightMediaByFiles.get(filesTarget);
    if (!inFlight) continue;
    for (const key of inFlight.keys()) {
      const keyPath = key.split("\n")[2];
      if (!keyPath) continue;
      for (const primary of primaries) {
        if (isPdfPagePathForPrimary(keyPath, primary)) {
          paths.add(keyPath);
          break;
        }
      }
    }
  }

  // Synchronously bump each path's invalidation generation and register the pending delete
  // barrier before any `await` so concurrent `mediaBytes` reloads wait for deletion and
  // in-flight fetches (both primary thumbnails and PDF pages) skip writing stale bytes back.
  const deletions: Promise<void>[] = [];
  for (const path of paths) {
    deletions.push(notePathDeletion(path, () => files.deleteCacheFile(path)));
  }
  if (kv === storage) {
    const set = hydrateDefaultRecent();
    let changed = false;
    for (const path of paths) {
      if (set.delete(path)) changed = true;
    }
    if (changed) {
      if (flushTimer !== null) {
        clearTimeout(flushTimer);
        flushTimer = null;
      }
      const serialized = [...set].reverse();
      defaultMostRecent = serialized[0] ?? null;
      storage.set(RECENT_KEY, JSON.stringify(serialized));
    }
  } else {
    const recent = readCustomRecentList(kv);
    const next = recent.filter(p => !paths.has(p));
    if (next.length !== recent.length) {
      kv.set(RECENT_KEY, JSON.stringify(next));
    }
  }
  await Promise.allSettled(deletions);
}

/**
 * Expands pinned and pending-pin folder IDs across all descendant folders in `folders`,
 * matching `pinFolderOffline(..., includeSubfolders: true)` for O(1) disk-hint lookups.
 */
export function pinnedFolderSubtreeIds(
  folders: readonly Pick<PhoenixFolder, "id" | "parentId">[],
  pinnedFolderIds: readonly string[],
  pendingPinFolderIds: readonly string[] = [],
): ReadonlySet<string> {
  const result = new Set<string>();
  for (const id of pinnedFolderIds) if (id) result.add(id);
  for (const id of pendingPinFolderIds) if (id) result.add(id);
  if (result.size === 0 || folders.length === 0) return result;

  const childrenByParent = new Map<string, string[]>();
  for (const folder of folders) {
    if (!folder.parentId) continue;
    let list = childrenByParent.get(folder.parentId);
    if (!list) {
      list = [];
      childrenByParent.set(folder.parentId, list);
    }
    list.push(folder.id);
  }
  const queue = [...result];
  for (let i = 0; i < queue.length; i++) {
    const children = childrenByParent.get(queue[i]!);
    if (!children) continue;
    for (const childId of children) {
      if (!result.has(childId)) {
        result.add(childId);
        queue.push(childId);
      }
    }
  }
  return result;
}

/**
 * Warms a thumbnail's encoded bytes and disk cache directly via `mediaBytes()` without calling
 * `ImageLoader.loadImage()` (which decodes at full natural resolution and retains full-res bitmaps).
 * Skips protected items completely so password-protected thumbnails never touch disk.
 */
export function prefetchThumbnailBytes(
  client: Pick<PhoenixClient, "baseUrl" | "token" | "thumbnailUrl">,
  id: string,
  isProtected: boolean,
  fetchBytes: typeof mediaBytes = mediaBytes,
  revision?: number,
  signal?: AbortSignal,
): Promise<ArrayBuffer> | undefined {
  if (isProtected || signal?.aborted) return undefined;
  const url = client.thumbnailUrl(id, revision);
  const path = mediaPath(client.baseUrl, id, "thumbnail");
  return signal
    ? fetchBytes(url, client.token, path, true, undefined, { signal })
    : fetchBytes(url, client.token, path, true);
}

export interface MediaDiskHints {
  readonly isOnline: () => boolean;
  readonly mayExistOnDisk: (path: string) => boolean;
}

let mediaDiskHints: MediaDiskHints | null = null;

/**
 * Registers runtime hints so `mediaBytes()` can skip redundant native bridge disk reads for
 * online, unpinned, uncached thumbnails while still checking disk when offline or pinned.
 */
export function setMediaDiskHints(hints: MediaDiskHints | null): void {
  mediaDiskHints = hints;
}

export interface MediaBytesOptions {
  /** Override whether to probe the local cache before fetching over HTTP. */
  readonly checkDisk?: boolean;
  /** Optional abort signal for speculative/cancellable fetches (e.g. grid prefetching). */
  readonly signal?: AbortSignal;
}

type MediaFiles = Pick<typeof disk, "readCacheBytes" | "writeCacheBytes">
  | Pick<typeof disk, "readCacheFile" | "deleteCacheFile" | "writeCacheFile">;

const inFlightMediaByFiles = new WeakMap<object, Map<string, Promise<ArrayBuffer>>>();

function inFlightMap(files: MediaFiles): Map<string, Promise<ArrayBuffer>> {
  let map = inFlightMediaByFiles.get(files);
  if (!map) {
    map = new Map();
    inFlightMediaByFiles.set(files, map);
  }
  return map;
}

async function readMedia(files: MediaFiles, path: string) {
  if ("readCacheBytes" in files) return files.readCacheBytes(path);
  const encoded = await files.readCacheFile(path);
  if (encoded) {
    try { return decodeBase64(encoded); } catch { await files.deleteCacheFile(path); }
  }
  return null;
}

async function writeThumbnail(
  files: MediaFiles,
  path: string,
  bytes: ArrayBuffer,
  isInvalidated?: () => boolean,
) {
  const written = "writeCacheBytes" in files
    ? await files.writeCacheBytes(path, bytes)
    : await files.writeCacheFile(path, encodeBase64(bytes));
  if (!written) return;
  if (isInvalidated?.()) {
    if ("deleteCacheFile" in files && typeof files.deleteCacheFile === "function") {
      void files.deleteCacheFile(path).catch(() => {});
    } else if (files === disk) {
      void disk.deleteCacheFile(path).catch(() => {});
    }
    return;
  }
  recordPdfPagePath(path, files === disk ? storage : undefined);
  if (files === disk) await touchThumbnail(path);
}

function shouldProbeDisk(path: string | undefined, cache: boolean, files: MediaFiles, options?: MediaBytesOptions): boolean {
  if (!path) return false;
  if (options?.checkDisk !== undefined) return options.checkDisk;
  if (cache && files === disk && mediaDiskHints !== null) {
    if (isRecentThumbnail(path)) return true;
    if (!mediaDiskHints.isOnline()) return true;
    return mediaDiskHints.mayExistOnDisk(path);
  }
  return true;
}

function abortError(): NetworkError {
  return new NetworkError("Request aborted");
}

function raceWithSignal<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) return Promise.reject(abortError());
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(abortError());
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (error) => {
        signal.removeEventListener("abort", onAbort);
        reject(error);
      },
    );
  });
}

export function mediaBytes(
  url: string,
  token: string,
  path?: string,
  cache = false,
  files: MediaFiles = disk,
  options?: MediaBytesOptions,
): Promise<ArrayBuffer> {
  const signal = options?.signal;
  if (signal?.aborted) return Promise.reject(abortError());

  const inFlight = inFlightMap(files);
  const primaryPath = path ? primaryPathForPdfPage(path) : null;
  const initialGen = path ? pathGeneration(path) : 0;
  const initialPrimaryGen = primaryPath ? pathGeneration(primaryPath) : 0;
  const flightKey = `${token}\n${url}\n${path ?? ""}\n${cache ? "1" : "0"}\n${initialGen}\n${initialPrimaryGen}`;
  const existing = inFlight.get(flightKey);
  if (existing) return signal ? raceWithSignal(existing, signal) : existing;

  const isInvalidated = (startGen: number, startPrimaryGen: number) =>
    (path !== undefined && (pathGeneration(path) !== startGen || pendingPathDeletes.has(path))) ||
    (primaryPath !== null && (pathGeneration(primaryPath) !== startPrimaryGen || pendingPathDeletes.has(primaryPath)));

  const waitBarriers = async () => {
    if (path) await waitForPendingPathDelete(path);
    if (primaryPath) await waitForPendingPathDelete(primaryPath);
  };

  const task = (async (): Promise<ArrayBuffer> => {
    await waitBarriers();
    if (signal?.aborted) throw abortError();
    let startGen = path ? pathGeneration(path) : 0;
    let startPrimaryGen = primaryPath ? pathGeneration(primaryPath) : 0;
    const probeDisk = shouldProbeDisk(path, cache, files, options);
    if (path && probeDisk) {
      const cached = await readMedia(files, path);
      if (signal?.aborted) throw abortError();
      if (cached?.byteLength && !isInvalidated(startGen, startPrimaryGen)) {
        if (cache && files === disk) void touchThumbnail(path).catch(() => {});
        return cached;
      }
      if (isInvalidated(startGen, startPrimaryGen)) {
        await waitBarriers();
        if (signal?.aborted) throw abortError();
        startGen = pathGeneration(path);
        startPrimaryGen = primaryPath ? pathGeneration(primaryPath) : 0;
      }
    }
    let bytes: ArrayBuffer;
    try {
      bytes = await send(url, token, response => response.arrayBuffer(), signal ? { signal } : undefined);
    } catch (error) {
      if (signal?.aborted) throw error;
      // If we skipped the disk check via the online miss fast path and the network request failed,
      // fall back to disk in case the file exists locally (e.g., pinned or previously cached).
      if (path && !probeDisk && error instanceof NetworkError) {
        await waitBarriers();
        if (signal?.aborted) throw abortError();
        const fallback = await readMedia(files, path).catch(() => null);
        if (fallback?.byteLength && !isInvalidated(startGen, startPrimaryGen)) {
          if (cache && files === disk) void touchThumbnail(path).catch(() => {});
          return fallback;
        }
      }
      throw error;
    }
    if (path && cache && !signal?.aborted && !isInvalidated(startGen, startPrimaryGen)) {
      void writeThumbnail(files, path, bytes, () => isInvalidated(startGen, startPrimaryGen)).catch(() => {});
    }
    return bytes;
  })().finally(() => {
    if (!signal && inFlight.get(flightKey) === task) inFlight.delete(flightKey);
  });

  // Never publish a cancellable prefetch under the shared uncancellable in-flight key so
  // aborting speculative prefetches on scroll can never abort a visible tile load.
  if (!signal) inFlight.set(flightKey, task);
  return task;
}

export function createAuthenticatedImageLoader(url: string, token: string, path?: string, cache = false): ImageLoader | undefined {
  try {
    const { ImageLoader } = require("nitro-ui-renderer/hybrids");
    return new ImageLoader(() => mediaBytes(url, token, path, cache));
  } catch { return undefined; }
}

/** Creates an ephemeral in-memory ImageLoader from already-fetched encoded bytes (never hits disk). */
export function createMemoryImageLoader(bytes: ArrayBuffer): ImageLoader | undefined {
  if (!bytes || bytes.byteLength === 0) return undefined;
  try {
    const { ImageLoader } = require("nitro-ui-renderer/hybrids");
    return new ImageLoader(() => Promise.resolve(bytes), { allowCaching: false });
  } catch { return undefined; }
}

/** Drops in-memory thumbnail ImageLoaders and in-flight fetches for `id` so a refreshed poster reloads. */
export function evictThumbnailLoader(baseUrl: string, token: string, id: string): void {
  if (!baseUrl || !id) return;
  evictImageLoaders([id], baseUrl);
  const inFlight = inFlightMediaByFiles.get(disk);
  if (inFlight) {
    const normalizedBase = baseUrl.replace(/\/+$/, "");
    const path = mediaPath(baseUrl, id, "thumbnail");
    for (const key of [...inFlight.keys()]) {
      const [keyToken, keyUrl, keyPath] = key.split("\n");
      if (token && keyToken !== token) continue;
      if (
        keyPath === path ||
        (keyPath && isPdfPagePathForPrimary(keyPath, path)) ||
        (keyUrl && (keyUrl.startsWith(`${normalizedBase}/`) || keyUrl.startsWith(`${normalizedBase}?`)) && itemIdFromMediaUrl(keyUrl) === id)
      ) {
        inFlight.delete(key);
      }
    }
  }
}

/**
 * Purges in-memory loaders, disk-cached thumbnail (and any cached PDF page renders), bumps the
 * item's thumbnail revision so Grid, Viewer, Compare, and Moodboards immediately re-fetch, and
 * refreshes the library delta.
 */
export async function invalidateResetThumbnail(
  baseUrl: string,
  token: string,
  id: string,
  options: {
    readonly kv?: KeyValueStore;
    readonly files?: Pick<typeof disk, "deleteCacheFile">;
    readonly bumpRevision: () => void;
    readonly refresh?: () => Promise<unknown>;
  },
): Promise<void> {
  evictThumbnailLoader(baseUrl, token, id);
  await deleteCachedThumbnails(baseUrl, [id], options.kv ?? storage, options.files ?? disk);
  options.bumpRevision();
  if (options.refresh) {
    await options.refresh();
  }
}

// A loader retains its encoded input and decoded image. Keep a small independent
// working set for large originals so paging never evicts a screen of thumbnails, and a
// dedicated in-memory pool for uncached (password-protected) thumbnails so they never touch disk.
interface CachedImageLoader {
  readonly loader: ImageLoader;
  readonly itemId?: string;
  readonly url: string;
}

const thumbnails = new Map<string, CachedImageLoader>();
const ephemeralThumbnails = new Map<string, CachedImageLoader>();
const originals = new Map<string, CachedImageLoader>();

function itemIdFromMediaUrl(url: string): string | undefined {
  const match = /[?&]id=([^&]+)/.exec(url);
  if (!match) return undefined;
  try { return decodeURIComponent(match[1]!); } catch { return match[1]; }
}

export function imageLoaderFor(
  url: string,
  token: string,
  path?: string,
  cache = false,
  kind: "thumbnail" | "original" = cache ? "thumbnail" : "original",
  itemId?: string,
  createLoader: () => ImageLoader | undefined = () => createAuthenticatedImageLoader(url, token, path, cache),
): ImageLoader | undefined {
  const key = `${token}\n${url}\n${cache ? "1" : "0"}`;
  const loaders = kind === "original" ? originals : cache ? thumbnails : ephemeralThumbnails;
  const limit =
    kind === "original"
      ? ORIGINAL_LOADER_LIMIT
      : cache
        ? THUMBNAIL_LOADER_LIMIT
        : EPHEMERAL_THUMBNAIL_LOADER_LIMIT;
  const existing = loaders.get(key);
  const entry = existing ?? (() => {
    const loader = createLoader();
    if (!loader) return undefined;
    return { loader, itemId: itemId ?? itemIdFromMediaUrl(url), url };
  })();
  if (!entry) return undefined;
  if (existing) loaders.delete(key);
  loaders.set(key, entry);
  if (loaders.size > limit) {
    const oldest = loaders.keys().next();
    if (!oldest.done) loaders.delete(oldest.value);
  }
  return entry.loader;
}

/**
 * Evicts cached in-memory `ImageLoader` entries for `ids` across thumbnail, ephemeral-thumbnail,
 * and original pools without wiping unrelated items in the pool. When `baseUrl` is supplied, only
 * loaders belonging to that server are evicted.
 */
export function evictImageLoaders(ids: readonly string[], baseUrl?: string): number {
  if (ids.length === 0) return 0;
  const targetIds = new Set(ids);
  const normalizedBase = baseUrl ? baseUrl.replace(/\/+$/, "") : undefined;
  let evicted = 0;
  for (const pool of [thumbnails, ephemeralThumbnails, originals]) {
    for (const [key, entry] of [...pool]) {
      if (!entry.itemId || !targetIds.has(entry.itemId)) continue;
      if (normalizedBase && !entry.url.startsWith(`${normalizedBase}/`) && !entry.url.startsWith(`${normalizedBase}?`)) {
        continue;
      }
      pool.delete(key);
      evicted++;
    }
  }
  return evicted;
}

export function clearImageLoaders(): void {
  thumbnails.clear();
  ephemeralThumbnails.clear();
  originals.clear();
  inFlightMediaByFiles.get(disk)?.clear();
}
