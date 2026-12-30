import {readEdit,type ItemEdit} from "./imageEdit.ts";
import type { TranslationKey, TranslationParams } from "../i18n/core.ts";
import { localizedError } from "./errorText.ts";
import { normalizeTagParents, type TagListEntry, type TagParentsMap } from "./tagHierarchy.ts";
// Suzaku mobile HTTP protocol. Kept free of native dependencies for offline use.

export const DEFAULT_SERVER_URL = "";
export const ITEM_PAGE_SIZE = 120;
export const FAVOURITE_TAG = "favourite";

export type MediaKind = "image" | "animated_image" | "video" | "other";

export interface PaletteSwatch {
  /** sRGB channels `0..=255`. */
  readonly color: readonly [number, number, number];
  /** Share of the image area, `0..=1`. */
  readonly ratio: number;
}

export interface CameraExifInfo {
  readonly make?: string;
  readonly model?: string;
  readonly camera?: string;
  readonly lensModel?: string;
  readonly iso?: number;
  readonly aperture?: number;
  readonly apertureLabel?: string;
  readonly focalLengthMm?: number;
  readonly focalLength35mm?: number;
  readonly focalLengthLabel?: string;
  readonly exposureSecs?: number;
  readonly exposureLabel?: string;
  readonly takenAt?: string;
  readonly gpsLatitude?: number;
  readonly gpsLongitude?: number;
  readonly gpsAltitudeM?: number;
}

export interface PhoenixItem {
  readonly imageEdit?:ItemEdit;
  readonly blake3?:string;
  readonly id: string;
  readonly name: string;
  readonly ext: string;
  readonly kind: MediaKind;
  readonly size: number;
  readonly width: number;
  readonly height: number;
  /** `0..=5`. */
  readonly star: number;
  readonly tags: readonly string[];
  readonly folders: readonly string[];
  readonly folderPositions?: Readonly<Record<string, number>>;
  readonly url: string;
  readonly annotation: string;
  readonly palettes: readonly PaletteSwatch[];
  readonly favourite: boolean;
  readonly seen: boolean;
  readonly commentCount?: number;
  readonly durationMs?: number;
  readonly fps?: number;
  readonly createdAt?: number;
  readonly trashed?: boolean;
  readonly modifiedAt?: number;
  readonly exif?: CameraExifInfo;
  readonly ocrText?: string;
}

export interface PhoenixFolder {
  readonly color?:string;
  readonly description?:string;
  readonly numericId?:number;
  readonly id: string;
  readonly name: string;
  readonly parentId: string | null;
  readonly recursiveItemCount: number;
  readonly unseenCount?:number;
  readonly childCount: number;
  readonly coverItemId?: string;
  readonly pinned?: boolean;
  readonly isLocked?: boolean;
  readonly isPasswordProtected?: boolean;
  readonly passwordTips?: string;
  readonly parent: string | null;
  readonly itemCount: number;
  readonly modifiedAt: number;
}


export interface PhoenixPlugin {
  readonly id: string;
  readonly name: string;
  readonly version: string;
  readonly description: string;
  /** `Window | Inspector | Format | Service`. */
  readonly kind: string;
  /** `NativeBuiltin | WebShim | ApiBridge | ElectronOnly`. */
  readonly compat: string;
  readonly nativeEquivalent: string | null;
}

export interface TagGroup {
  readonly name: string;
  readonly color: string;
  readonly tags: readonly string[];
}

export interface LibraryStats {
  readonly smartFolders?:readonly unknown[];
  readonly actions?:readonly unknown[];
  readonly imageCopyFormats?: string[];
  readonly removeLocation?:boolean;
  /** `1`: batch edits answer at once and report progress on `/api/changeset/status`. */
  readonly batchStatusVersion?: number;
  /** `1`: `POST /api/item/update` accepts `addTags`, `removeTags`, `addFolders` and `removeFolders`. */
  readonly listDeltaVersion?: number;
  /** Most ids one `POST /api/item/batch-update` call may carry; absent on an older daemon. */
  readonly itemBatchUpdateMax?: number;
  /** Optional server-advertised `*Version` feature flags consumed by built-in plugins. */
  readonly pluginCapabilities?: Readonly<Record<string, number>>;
  /** The name the desktop advertises over Bonjour, when one is configured. */
  readonly discoveryName?: string;
  readonly similarVersion?: number;
  readonly extendedImageEdits?: boolean;
  readonly imageEditVersion?:number;
  readonly mobileSearchVersion?: number;
  readonly totalTags?:number;
  readonly tagGroups?: readonly TagGroup[];
  /** Compact child-tag -> parent-tag map emitted by `/api/library/info?mobile=1` (or derived from `/api/tag/list`). */
  readonly tagParents?: TagParentsMap;
  readonly totalItems: number;
  readonly folderCount: number;
  readonly tagGroupCount: number;
  readonly name: string;
  /** Server hash of protected folder topology + verifiers; changes require mobile purge/resync. */
  readonly lockGeneration?: string;
  /** Local fingerprint derived from desktop library path + name before path is dropped. */
  readonly libraryFingerprint?: string;
  readonly backupLibraryId?: string;
  /** True when Suzaku Desktop's Read-Only Mode is active. */
  readonly readOnlyMode?: boolean;
}

export interface HealthInfo {
  readonly ok: boolean;
  readonly service: string;
  readonly version: string;
  readonly epoch: number;
}

/** What a `suzaku://pair` (or legacy `phoenix://pair`) link carries. `token` is absent for a tokenless link. */
export interface PairingTicket {
  readonly url: string;
  readonly token?: string;
  readonly name?: string;
}

/* ---------------------------------------------------------------------------------------
 * Server URL + request URLs
 * ------------------------------------------------------------------------------------- */

const HOST_PATTERN = /^(?:[A-Za-z0-9](?:[A-Za-z0-9._-]*[A-Za-z0-9])?|\[[0-9A-Fa-f:.]+\])$/;

/**
 * Normalises user-typed server text into `scheme://host[:port]` without a trailing slash or
 * path. A bare `host` or `host:port` gets `http://`. Returns `null` for anything that is not
 * an http(s) server address.
 */
export function normalizeServerUrl(raw: string): string | null {
  let text = raw.trim();
  if (text === "") return null;
  if (!/^[A-Za-z][A-Za-z0-9+.-]*:\/\//.test(text)) text = `http://${text}`;
  const match = /^(https?):\/\/([^/?#@\s]+)(?:[/?#].*)?$/i.exec(text);
  if (match === null) return null;
  const scheme = (match[1] ?? "").toLowerCase();
  const authority = match[2] ?? "";
  let host = authority;
  let port: string | null = null;
  const portMatch = /^(.*):(\d{1,5})$/.exec(authority);
  if (portMatch !== null) {
    host = portMatch[1] ?? "";
    port = portMatch[2] ?? null;
  }
  if (!HOST_PATTERN.test(host)) return null;
  if (port !== null) {
    const value = Number(port);
    if (value < 1 || value > 65535) return null;
  }
  return `${scheme}://${host}${port === null ? "" : `:${port}`}`;
}

export type QueryValue = string | number | boolean | null | undefined;

/** Serialises query parameters, skipping `null`/`undefined`/empty strings, with stable order. */
export function encodeQuery(params: Readonly<Record<string, QueryValue>>): string {
  const parts: string[] = [];
  for (const key of Object.keys(params)) {
    const value = params[key];
    if (value === null || value === undefined || value === "") continue;
    parts.push(`${encodeURIComponent(key)}=${encodeURIComponent(String(value))}`);
  }
  return parts.join("&");
}

/** Joins a normalised base, an absolute path and optional query parameters. */
export function buildApiUrl(
  base: string,
  path: string,
  params: Readonly<Record<string, QueryValue>> = {},
): string {
  const root = base.replace(/\/+$/, "");
  const route = path.startsWith("/") ? path : `/${path}`;
  const query = encodeQuery(params);
  return query === "" ? `${root}${route}` : `${root}${route}?${query}`;
}

export function thumbnailUrl(base: string, itemId: string, revision?: number): string {
  const v = revision !== undefined && Number.isFinite(revision) && revision > 0 ? Math.trunc(revision) : undefined;
  return buildApiUrl(base, "/api/item/thumbnail", { id: itemId, v });
}

export interface ItemListQuery {
  readonly afterMs?:number;
  readonly beforeMs?:number;
  readonly limit?: number;
  readonly offset?: number;
  readonly keyword?: string;
  readonly dsl?: string;
  readonly folderId?: string | null;
  readonly includeSubfolders?: boolean;
  readonly untagged?: boolean;
  readonly unrated?: boolean;
  readonly includeTrashed?: boolean;
  readonly favourite?: boolean;
  readonly unseen?: boolean;
  readonly minRating?: number;
  readonly kind?: MediaKind;
  readonly orientation?: "portrait" | "landscape" | "square";
  readonly orderBy?: string;
  readonly seed?: number;
  readonly tags?: string;
  readonly ext?: string;
  /** Keyset paging: "" for the first page, then the server's `nextCursor`. Replaces `offset`. */
  readonly cursor?: string;
}

export function itemListUrl(base: string, query: ItemListQuery = {}): string {
  const url = buildApiUrl(base, "/api/item/list", {
    limit: query.limit ?? ITEM_PAGE_SIZE,
    offset: query.cursor === undefined ? query.offset ?? 0 : undefined,
    keyword: query.keyword?.trim(),
    dsl: query.dsl?.trim(),
    afterMs:query.afterMs, beforeMs:query.beforeMs,
    folders: query.folderId,
    includeSubfolders: query.includeSubfolders,
    untagged: query.untagged,
    unrated: query.unrated,
    includeTrashed: query.includeTrashed,
    favourite: query.favourite,
    unseen: query.unseen,
    minRating: query.minRating,
    kind: query.kind,
    orientation: query.orientation,
    orderBy: query.orderBy,
    seed: query.seed,
    tags: query.tags,
    ext: query.ext,
  });
  // Sent even when empty: an empty cursor asks for the first keyset page.
  return query.cursor === undefined ? url : `${url}&cursor=${encodeURIComponent(query.cursor)}`;
}
/** One `/api/item/list` answer: `{items, nextCursor}` for a keyset request, or the bare array an
 * older phoenixd (or an offset request) answers, which `keyset: false` marks. */
export interface ItemListPage { items: PhoenixItem[]; nextCursor: string | null; keyset: boolean }
export function normalizeItemListPage(data: Json): ItemListPage {
  if (Array.isArray(data)) return { items: normalizeItems(data), nextCursor: null, keyset: false };
  if (!isRecord(data) || !Array.isArray(data["items"])) throw apiError("error.invalid_item_page");
  const next = data["nextCursor"];
  if (next !== null && next !== undefined && (typeof next !== "string" || !next)) throw apiError("error.invalid_item_page_cursor");
  return { items: normalizeItems(data["items"]), nextCursor: next ?? null, keyset: true };
}

/** Headers for a request: `Authorization: Bearer` only when a non-empty token is configured. */
export function authHeaders(
  token: string,
  extra: Readonly<Record<string, string>> = {},
): Record<string, string> {
  const headers: Record<string, string> = { ...extra };
  const trimmed = token.trim();
  if (trimmed !== "") headers["Authorization"] = `Bearer ${trimmed}`;
  return headers;
}

/* ---------------------------------------------------------------------------------------
 * Pairing links: phoenix://pair?url=<server>&token=<bearer>  |  ?host=<h>&port=<p>&token=<t>
 * ------------------------------------------------------------------------------------- */

function decodeComponent(value: string): string | null {
  try {
    return decodeURIComponent(value.replace(/\+/g, " "));
  } catch {
    return null;
  }
}

/** Parses a raw query string into the first value of each key; `null` on bad escapes. */
export function parseQuery(query: string): Record<string, string> | null {
  const out: Record<string, string> = {};
  for (const pair of query.split("&")) {
    if (pair === "") continue;
    const eq = pair.indexOf("=");
    const rawKey = eq < 0 ? pair : pair.slice(0, eq);
    const rawValue = eq < 0 ? "" : pair.slice(eq + 1);
    const key = decodeComponent(rawKey);
    const value = decodeComponent(rawValue);
    if (key === null || value === null) return null;
    if (!(key in out)) out[key] = value;
  }
  return out;
}

/**
 * Parses a `phoenix://pair?...` link. Accepts `url=` (an http(s) address) or `host=` plus an
 * optional `port=` / `scheme=`. A link without `token=` yields a ticket without a token,
 * which [`pairingSettings`] turns into an empty bearer token. Returns `null` for anything
 * that is not a well-formed pairing link.
 */
export function parsePairingUri(raw: string): PairingTicket | null {
  const text = raw.trim();
  const match = /^(?:suzaku|phoenix):\/\/pair\/?(?:\?([^#]*))?(?:#.*)?$/i.exec(text);
  if (match === null) return null;
  const params = parseQuery(match[1] ?? "");
  if (params === null) return null;

  let url: string | null = null;
  const direct = params["url"];
  if (direct !== undefined && direct.trim() !== "") {
    url = normalizeServerUrl(direct);
  } else {
    const host = params["host"]?.trim() ?? "";
    if (host !== "") {
      const scheme = (params["scheme"] ?? "http").toLowerCase();
      if (scheme !== "http" && scheme !== "https") return null;
      const port = params["port"]?.trim();
      if (port !== undefined && port !== "" && !/^\d{1,5}$/.test(port)) return null;
      url = normalizeServerUrl(`${scheme}://${host}${port ? `:${port}` : ""}`);
    }
  }
  if (url === null) return null;

  const token = params["token"]?.trim();
  const name = params["name"]?.trim();
  return {
    url,
    ...(token !== undefined && token !== "" ? { token } : {}),
    ...(name !== undefined && name !== "" ? { name } : {}),
  };
}

/** Whether a URL string is a Phoenix pairing link (case-insensitive scheme + host). */
export function isPairingUri(raw: string): boolean {
  return /^(?:suzaku|phoenix):\/\/pair(?:[/?#]|$)/i.test(raw.trim());
}

/** Whether a URL string is a desktop plugin source link (`suzaku://add-plugin-source?...`). */
export function isPluginSourceUri(raw: string): boolean {
  return /^(?:suzaku|phoenix):\/\/add-plugin-source(?:[/?#]|$)/i.test(raw.trim());
}

export type DeepLinkNoticeKey =
  | "store.plugin_source_desktop_only"
  | "store.pairing_link_malformed"
  | "store.unsupported_link";

export type IncomingDeepLink =
  | { readonly kind: "inbox" }
  | { readonly kind: "pairing"; readonly ticket: PairingTicket }
  | { readonly kind: "notice"; readonly key: DeepLinkNoticeKey }
  | { readonly kind: "ignore" };

/** Classifies an incoming `suzaku://` (or legacy `phoenix://`) link delivered to Suzaku Mobile. */
export function classifyDeepLink(raw: string): IncomingDeepLink {
  const trimmed = raw.trim();
  if (trimmed === "suzaku://inbox") return { kind: "inbox" };
  if (isPluginSourceUri(trimmed)) {
    return { kind: "notice", key: "store.plugin_source_desktop_only" };
  }
  if (isPairingUri(trimmed)) {
    const ticket = parsePairingUri(trimmed);
    return ticket
      ? { kind: "pairing", ticket }
      : { kind: "notice", key: "store.pairing_link_malformed" };
  }
  if (/^(?:suzaku|phoenix):\/\//i.test(trimmed)) {
    return { kind: "notice", key: "store.unsupported_link" };
  }
  return { kind: "ignore" };
}

/* ---------------------------------------------------------------------------------------
 * Response normalisation
 * ------------------------------------------------------------------------------------- */

export const RAW_EXTENSIONS = new Set([
  "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "pef", "raf", "srw",
]);

const IMAGE_EXTENSIONS = new Set([
  "png", "jpg", "jpeg", "webp", "gif", "bmp", "avif", "heic", "heif", "tif", "tiff", "svg", "svgz", "ico", "psd",
  ...RAW_EXTENSIONS,
]);
const VIDEO_EXTENSIONS = new Set(["mp4", "mov", "m4v", "webm", "mkv", "avi", "wmv", "flv"]);

export function isPsdExtension(ext: string): boolean {
  return ext.trim().replace(/^\./, "").toLowerCase() === "psd";
}

export function isRawExtension(ext: string): boolean {
  return RAW_EXTENSIONS.has(ext.trim().replace(/^\./, "").toLowerCase());
}

export function kindFromExt(ext: string): MediaKind {
  const normalized = ext.trim().replace(/^\./, "").toLowerCase();
  if (normalized === "gif" || normalized === "apng") return "animated_image";
  if (IMAGE_EXTENSIONS.has(normalized)) return "image";
  if (VIDEO_EXTENSIONS.has(normalized)) return "video";
  return "other";
}

type Json = unknown;

function isRecord(value: Json): value is Record<string, Json> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function str(value: Json, fallback = ""): string {
  if (typeof value === "string") return value;
  if (typeof value === "number") return String(value);
  return fallback;
}

function num(value: Json, fallback = 0): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

function strings(value: Json): string[] {
  return Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : [];
}

/** `itemBatchUpdate: {version: 1, maxItems}` as a chunk size of at most 256; 0 when absent. */
function batchUpdateMax(value: unknown): number {
  if (!value || typeof value !== "object") return 0;
  const record = value as Record<string, unknown>;
  if (record["version"] !== 1) return 0;
  const max = record["maxItems"];
  return typeof max === "number" && Number.isSafeInteger(max) && max > 0 ? Math.min(256, max) : 0;
}

export class SuzakuApiError extends Error {
  readonly status: number;

  constructor(message: string, status = 0) {
    super(message);
    this.name = "SuzakuApiError";
    this.status = status;
  }
}

/** A [`SuzakuApiError`] with a catalog message. */
export const apiError = (key: TranslationKey, params?: TranslationParams, status = 0) =>
  localizedError(key, params, message => new SuzakuApiError(message, status));

/** Unwraps Eagle's JSend envelope; throws a [`SuzakuApiError`] for `status: "error"`. */
export function unwrapEnvelope(body: Json): Json {
  if (!isRecord(body)) throw apiError("error.unexpected_response");
  if (body["status"] === "success") return body["data"];
  const message = str(body["error"], str(body["message"]));
  throw message ? new SuzakuApiError(message) : apiError("error.server_error");
}

function isMediaKind(value: unknown): value is MediaKind {
  return value === "video" || value === "image" || value === "animated_image" || value === "other";
}

function optionalNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

function optionalString(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() !== "" ? value.trim() : undefined;
}

export function normalizeCameraExif(raw: unknown): CameraExifInfo | undefined {
  if (!isRecord(raw)) return undefined;
  const make = optionalString(raw["make"]);
  const model = optionalString(raw["model"]);
  const camera = optionalString(raw["camera"]);
  const lensModel = optionalString(raw["lensModel"]);
  const iso = optionalNumber(raw["iso"]);
  const aperture = optionalNumber(raw["aperture"]);
  const apertureLabel = optionalString(raw["apertureLabel"]);
  const focalLengthMm = optionalNumber(raw["focalLengthMm"]);
  const focalLength35mm = optionalNumber(raw["focalLength35mm"]);
  const focalLengthLabel = optionalString(raw["focalLengthLabel"]);
  const exposureSecs = optionalNumber(raw["exposureSecs"]);
  const exposureLabel = optionalString(raw["exposureLabel"]);
  const takenAt = optionalString(raw["takenAt"]);
  const rawLat = optionalNumber(raw["gpsLatitude"]);
  const rawLon = optionalNumber(raw["gpsLongitude"]);
  const rawAlt = optionalNumber(raw["gpsAltitudeM"]);
  const validGps =
    rawLat !== undefined &&
    rawLon !== undefined &&
    rawLat >= -90 &&
    rawLat <= 90 &&
    rawLon >= -180 &&
    rawLon <= 180 &&
    !(rawLat === 0 && rawLon === 0);
  const out: CameraExifInfo = {
    ...(make !== undefined ? { make } : {}),
    ...(model !== undefined ? { model } : {}),
    ...(camera !== undefined ? { camera } : {}),
    ...(lensModel !== undefined ? { lensModel } : {}),
    ...(iso !== undefined && iso > 0 ? { iso: Math.round(iso) } : {}),
    ...(aperture !== undefined && aperture > 0 ? { aperture } : {}),
    ...(apertureLabel !== undefined ? { apertureLabel } : {}),
    ...(focalLengthMm !== undefined && focalLengthMm > 0 ? { focalLengthMm } : {}),
    ...(focalLength35mm !== undefined && focalLength35mm > 0 ? { focalLength35mm: Math.round(focalLength35mm) } : {}),
    ...(focalLengthLabel !== undefined ? { focalLengthLabel } : {}),
    ...(exposureSecs !== undefined && exposureSecs > 0 ? { exposureSecs } : {}),
    ...(exposureLabel !== undefined ? { exposureLabel } : {}),
    ...(takenAt !== undefined ? { takenAt } : {}),
    ...(validGps ? { gpsLatitude: rawLat, gpsLongitude: rawLon } : {}),
    ...(validGps && rawAlt !== undefined ? { gpsAltitudeM: rawAlt } : {}),
  };
  return Object.keys(out).length > 0 ? out : undefined;
}

export function formatGpsCoordinates(lat: number, lon: number, altitudeM?: number): string {
  const latHem = lat < 0 ? "S" : "N";
  const lonHem = lon < 0 ? "W" : "E";
  const base = `${Math.abs(lat).toFixed(4)}° ${latHem}, ${Math.abs(lon).toFixed(4)}° ${lonHem}`;
  if (typeof altitudeM === "number" && Number.isFinite(altitudeM)) {
    // Match Rust `f64::round()` (ties away from zero) and normalize `-0` to `0`.
    const rounded = (Math.sign(altitudeM) * Math.round(Math.abs(altitudeM))) || 0;
    return `${base} · ${rounded} m`;
  }
  return base;
}

export function formatGpsCopyText(lat: number, lon: number): string {
  return `${lat.toFixed(6)}, ${lon.toFixed(6)}`;
}

export function buildGpsMapsUrl(lat: number, lon: number, os: string): { primary: string; fallback: string } {
  const latS = lat.toFixed(6);
  const lonS = lon.toFixed(6);
  const fallback = `https://www.openstreetmap.org/?mlat=${latS}&mlon=${lonS}#map=15/${latS}/${lonS}`;
  if (os === "ios") {
    return { primary: `https://maps.apple.com/?ll=${latS},${lonS}&q=${latS},${lonS}`, fallback };
  }
  if (os === "android") {
    return { primary: `geo:${latS},${lonS}?q=${latS},${lonS}`, fallback };
  }
  return { primary: fallback, fallback };
}

export function normalizeItem(raw: Json): PhoenixItem | null {
  if (!isRecord(raw)) return null;
  const id = str(raw["id"]);
  if (id === "") return null;
  const ext = str(raw["ext"]).replace(/^\./, "").toLowerCase();
  const palettes: PaletteSwatch[] = [];
  if (Array.isArray(raw["palettes"])) {
    for (const entry of raw["palettes"]) {
      if (typeof entry === "string" && /^#?[0-9a-f]{6}$/i.test(entry)) {
        const value = parseInt(entry.replace("#", ""), 16);
        palettes.push({ color: [value >> 16, (value >> 8) & 255, value & 255], ratio: 1 / raw["palettes"].length });
        continue;
      }
      if (!isRecord(entry)) continue;
      const color = entry["color"];
      if (!Array.isArray(color) || color.length < 3) continue;
      palettes.push({
        color: [num(color[0]), num(color[1]), num(color[2])],
        ratio: num(entry["ratio"]),
      });
    }
  }
  let folderPositions: Record<string, number> | undefined;
  if (isRecord(raw["folderPositions"])) {
    for (const [k, v] of Object.entries(raw["folderPositions"])) {
      if (k && typeof v === "number" && Number.isFinite(v)) {
        folderPositions ??= {};
        folderPositions[k] = Math.trunc(v);
      }
    }
  }
  const exif = normalizeCameraExif(raw["exif"]);
  const rawOcr = typeof raw["ocrText"] === "string"
    ? raw["ocrText"]
    : typeof raw["ocr_text"] === "string"
      ? raw["ocr_text"]
      : undefined;
  const ocrText = rawOcr?.trim() ? rawOcr.trim() : undefined;
  return {
    id,
    name: str(raw["name"], id),
    ext,
    kind: isMediaKind(raw.kind) ? raw.kind : kindFromExt(ext),
    favourite: typeof raw.favourite === "boolean" ? raw.favourite : strings(raw.tags).includes(FAVOURITE_TAG),
    seen: raw.seen === true,
    trashed: (raw.trashed ?? raw.isDeleted) === true,
    ...(readEdit(raw.imageEdit)?{imageEdit:readEdit(raw.imageEdit)}:{}),
    ...(typeof raw.blake3==="string" && /^[0-9a-f]{64}$/i.test(raw.blake3)?{blake3:raw.blake3}:{}),
    ...(optionalNumber(raw.commentCount) !== undefined ? { commentCount: Math.max(0, Math.round(optionalNumber(raw.commentCount)!)) } : {}),
    ...(folderPositions !== undefined ? { folderPositions } : {}),
    durationMs: optionalNumber(raw.durationMs),
    ...(optionalNumber(raw.fps ?? raw.frameRate) !== undefined && optionalNumber(raw.fps ?? raw.frameRate)! > 0
      ? { fps: optionalNumber(raw.fps ?? raw.frameRate) }
      : {}),
    createdAt: optionalNumber(raw.createdAt ?? raw.btime),
    size: num(raw["size"]),
    width: num(raw["width"]),
    height: num(raw["height"]),
    star: Math.min(5, Math.max(0, Math.round(num(raw["star"])))),
    tags: strings(raw["tags"]),
    folders: strings(raw["folders"]),
    url: str(raw["url"]),
    annotation: str(raw["annotation"]),
    palettes,
    modifiedAt: optionalNumber(raw.modifiedAt ?? raw.modificationTime),
    ...(exif !== undefined ? { exif } : {}),
    ...(ocrText !== undefined ? { ocrText } : {}),
  };
}

export function normalizeItems(data: Json): PhoenixItem[] {
  if (!Array.isArray(data)) return [];
  const out: PhoenixItem[] = [];
  for (const entry of data) {
    const item = normalizeItem(entry);
    if (item !== null) out.push(item);
  }
  return out;
}

export function normalizeFolders(data: Json): PhoenixFolder[] {
  if (!Array.isArray(data)) return [];
  const out: PhoenixFolder[] = [];
  for (const entry of data) {
    if (!isRecord(entry)) continue;
    const id = str(entry["id"]);
    if (id === "") continue;
    const parent = str(entry.parentId ?? entry.parent) || null;
    const count = Math.max(0, Math.round(num(entry.itemCount ?? entry.imageCount)));
    const isLocked = entry.isLocked === true;
    const isPasswordProtected = entry.isPasswordProtected === true || isLocked;
    const tips = typeof entry.passwordTips === "string" ? entry.passwordTips.trim() : "";
    out.push({
      id,
      name: str(entry["name"], id),
      parent,
      parentId: parent,
      itemCount: isLocked ? 0 : count,
      recursiveItemCount: isLocked ? 0 : num(entry.recursiveItemCount, count),
      ...(typeof entry.unseenCount==="number"?{unseenCount: isLocked ? 0 : entry.unseenCount}:{}),
      childCount: num(entry.childCount),
      ...(typeof entry.color==="string" && /^#[a-f0-9]{6}$/i.test(entry.color)?{color:entry.color}:{}),
      ...(typeof entry.numericId==="number"?{numericId:entry.numericId}:{}),
      ...(typeof entry.description==="string"?{description:entry.description}:{}),
      ...(isLocked ? { isLocked: true } : {}),
      ...(isPasswordProtected ? { isPasswordProtected: true } : {}),
      ...(tips ? { passwordTips: tips } : {}),
      coverItemId: isLocked ? undefined : (str(entry.coverItemId) || undefined),
      pinned: entry.pinned === true,
      modifiedAt: num(entry["modificationTime"]),
    });
  }
  return out;
}

/** O(F) set of every folder ID that is currently locked or sits under a locked ancestor. */
export function lockedFolderSubtreeIds(folders: readonly PhoenixFolder[]): Set<string> {
  const byId = new Map<string, PhoenixFolder>();
  for (const folder of folders) byId.set(folder.id, folder);
  // 1 = visiting (cycle guard), 2 = unlocked, 3 = locked
  const state = new Map<string, 1 | 2 | 3>();
  const locked = new Set<string>();
  const check = (id: string): boolean => {
    const memo = state.get(id);
    if (memo === 3) return true;
    if (memo === 2 || memo === 1) return false;
    const folder = byId.get(id);
    if (!folder) return false;
    if (folder.isLocked) {
      state.set(id, 3);
      locked.add(id);
      return true;
    }
    state.set(id, 1);
    const ancestorLocked = folder.parentId ? check(folder.parentId) : false;
    state.set(id, ancestorLocked ? 3 : 2);
    if (ancestorLocked) locked.add(id);
    return ancestorLocked;
  };
  for (const folder of folders) check(folder.id);
  return locked;
}

/**
 * Partitions tracked protected item IDs (`itemId -> protectedFolderIds`; empty set means the
 * item's folder membership was unknown when fetched) on relock: returns IDs whose folders are now
 * locked (or unknown) for thumbnail scrubbing, and removes only those from `tracked` so items in
 * other still-unlocked protected folders stay tracked until those folders relock too.
 */
export function drainRelockedTrackedItems(
  tracked: Map<string, ReadonlySet<string>>,
  lockedFolderIds: ReadonlySet<string>,
): string[] {
  const scrubbed: string[] = [];
  for (const [id, folderIds] of [...tracked]) {
    const unknownFolder = folderIds.size === 0;
    let intersectsLocked = unknownFolder;
    if (!intersectsLocked) {
      for (const fid of folderIds) {
        if (lockedFolderIds.has(fid)) {
          intersectsLocked = true;
          break;
        }
      }
    }
    if (intersectsLocked) {
      scrubbed.push(id);
      tracked.delete(id);
    }
  }
  return scrubbed;
}

/** Outermost password-locked ancestor (or `folderId` itself) blocking access to `folderId`. */
export function blockingLockedFolder(
  folders: readonly PhoenixFolder[],
  folderId: string | null | undefined,
): PhoenixFolder | null {
  if (!folderId) return null;
  const byId = new Map<string, PhoenixFolder>();
  for (const folder of folders) byId.set(folder.id, folder);
  const seen = new Set<string>();
  let currentId: string | null = folderId;
  let blocker: PhoenixFolder | null = null;
  while (currentId) {
    if (seen.has(currentId)) break;
    seen.add(currentId);
    const folder = byId.get(currentId);
    if (!folder) break;
    if (folder.isLocked) blocker = folder;
    currentId = folder.parentId;
  }
  return blocker;
}

/** Whether `folderId` or any of its ancestors carries an Eagle password lock (locked or session-unlocked). */
export function isFolderPasswordProtectedInTree(
  folders: readonly PhoenixFolder[],
  folderId: string | null | undefined,
): boolean {
  if (!folderId) return false;
  const byId = new Map<string, PhoenixFolder>();
  for (const folder of folders) byId.set(folder.id, folder);
  const seen = new Set<string>();
  let currentId: string | null = folderId;
  while (currentId) {
    if (seen.has(currentId)) break;
    seen.add(currentId);
    const folder = byId.get(currentId);
    if (!folder) break;
    if (folder.isLocked || folder.isPasswordProtected) return true;
    currentId = folder.parentId;
  }
  return false;
}

/** `/api/plugins` is a raw list (no envelope) with snake_case fields. */
export function normalizePlugins(data: Json): PhoenixPlugin[] {
  if (!Array.isArray(data)) return [];
  const out: PhoenixPlugin[] = [];
  for (const entry of data) {
    if (!isRecord(entry)) continue;
    const id = str(entry["id"]);
    if (id === "") continue;
    const equivalent = entry["native_equivalent"];
    out.push({
      id,
      name: str(entry["name"], id),
      version: str(entry["version"]),
      description: str(entry["description"]),
      kind: str(entry["kind"], "Window"),
      compat: str(entry["compat"], "ElectronOnly"),
      nativeEquivalent: typeof equivalent === "string" && equivalent !== "" ? equivalent : null,
    });
  }
  return out;
}

/** Output formats a copy may use. HEIC output is not supported. */
const COPY_FORMATS = ["jpg", "png", "webp"];

export type ChangeSetState = "running" | "complete" | "undoing" | "undone" | "partial" | "failed";
const CHANGE_SET_STATES: readonly string[] = ["running", "complete", "undoing", "undone", "partial", "failed"];

/** One batch edit as `GET /api/changeset/status` and `/api/changeset/history` report it. */
export interface ChangeSetStatus {
  readonly changeSetId: string;
  readonly status: ChangeSetState;
  readonly action: string;
  /** Rows the current phase (the edit, or the undo) processes. */
  readonly total: number;
  readonly done: number;
  /** Rows the edit changed. */
  readonly changed: number;
  /** Rows an undo left alone because they were edited since. */
  readonly skipped: number;
  readonly error: string | null;
  readonly createdAt: number;
  readonly updatedAt: number;
}

export function normalizeChangeSetStatus(data: Json): ChangeSetStatus | null {
  if (!isRecord(data)) return null;
  const id = data["changeSetId"];
  const status = data["status"];
  if (typeof id !== "string" || !id || typeof status !== "string" || !CHANGE_SET_STATES.includes(status)) return null;
  const count = (value: Json) => Math.max(0, Math.round(num(value)));
  const error = data["error"];
  return {
    changeSetId: id,
    status: status as ChangeSetState,
    action: str(data["action"]),
    total: count(data["total"]),
    done: count(data["done"]),
    changed: count(data["changed"]),
    skipped: count(data["skipped"]),
    error: typeof error === "string" && error.trim() ? error : null,
    createdAt: num(data["createdAt"]),
    updatedAt: num(data["updatedAt"]),
  };
}

/**
 * Derives a stable, non-secret local fingerprint from the authenticated library path and name
 * before `normalizeLibraryInfo` drops the raw filesystem path.
 */
export function computeLibraryFingerprint(path: unknown, name: unknown): string | undefined {
  const p = typeof path === "string" ? path.trim() : "";
  const n = typeof name === "string" ? name.trim() : "";
  if (!p) return undefined;
  const input = `${p}\u0000${n}`;
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b1;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h1 = Math.imul(h1 ^ code, 0x01000193) >>> 0;
    h2 = Math.imul(h2 ^ (code + i), 0x85ebca6b) >>> 0;
  }
  return `lib-${h1.toString(16).padStart(8, "0")}${h2.toString(16).padStart(8, "0")}`;
}

export function normalizeLibraryInfo(data: Json): LibraryStats {
  const record = isRecord(data) ? data : {};
  const groups: TagGroup[] = [];
  if (Array.isArray(record["tagGroups"])) {
    for (const group of record["tagGroups"]) {
      if (!isRecord(group)) continue;
      const name = str(group["name"]);
      const tags = strings(group["tags"]);
      const color = str(group["color"]);
      if (name && Array.isArray(group["tags"])) groups.push({ name, tags, color: /^#[a-f0-9]{6}$/i.test(color) ? color : "#888888" });
    }
  }
  const rawName = str(record["name"]);
  const lockGeneration = str(record["lockGeneration"]);
  const fingerprint = computeLibraryFingerprint(record["path"] ?? record["libraryPath"], rawName);
  const pluginCapabilities: Record<string, number> = {};
  for (const [key, value] of Object.entries(record)) {
    if (key.endsWith("Version") && typeof value === "number" && Number.isFinite(value) && value >= 1) {
      pluginCapabilities[key] = Math.trunc(value);
    }
  }
  const hasTagParents = isRecord(record["tagParents"]);
  const tagParents = hasTagParents ? normalizeTagParents(record["tagParents"]) : undefined;
  return {
    totalItems: Math.max(0, Math.round(num(record["totalItems"]))),
    folderCount: Array.isArray(record["folders"]) ? record["folders"].length : 0,
    ...(typeof record["totalTags"]==="number"?{totalTags:num(record["totalTags"])}:{}),
    ...(Array.isArray(record.smartFolders)?{smartFolders:record.smartFolders}:{}),
    ...(Array.isArray(record.actions)?{actions:record.actions}:{}),
    ...(Array.isArray(record.imageCopyFormats)?{imageCopyFormats:record.imageCopyFormats.filter((v):v is string=>typeof v==="string"&&COPY_FORMATS.includes(v))}:{}),
    ...(record.removeLocation===true?{removeLocation:true}:{}),
    ...(num(record["batchStatusVersion"]) >= 1 ? {batchStatusVersion:1} : {}),
    ...(num(record["listDeltaVersion"]) >= 1 ? {listDeltaVersion:1} : {}),
    ...(batchUpdateMax(record["itemBatchUpdate"]) > 1 ? {itemBatchUpdateMax:batchUpdateMax(record["itemBatchUpdate"])} : {}),
    ...(Object.keys(pluginCapabilities).length > 0 ? { pluginCapabilities } : {}),
    ...(str(record["discoveryName"]) ? {discoveryName:str(record["discoveryName"])} : {}),
    ...(record.similarVersion === 1 ? { similarVersion: 1 } : {}),
    ...(record.extendedImageEdits === true ? { extendedImageEdits: true } : {}),
    ...(record.imageEditVersion===1?{imageEditVersion:1}:{}),
    ...(num(record["mobileSearchVersion"]) > 0 ? {mobileSearchVersion:num(record["mobileSearchVersion"])} : {}),
    ...(groups.length ? { tagGroups: groups } : {}),
    ...(tagParents !== undefined ? { tagParents } : {}),
    ...(lockGeneration ? { lockGeneration } : {}),
    ...(typeof record["backupLibraryId"] === "string" && /^[0-9a-f]{64}$/.test(record["backupLibraryId"])
      ? { backupLibraryId: record["backupLibraryId"] } : {}),
    ...(fingerprint !== undefined ? { libraryFingerprint: fingerprint } : {}),
    ...(typeof record["readOnlyMode"] === "boolean"
      ? { readOnlyMode: record["readOnlyMode"] }
      : typeof record["read_only_mode"] === "boolean"
        ? { readOnlyMode: record["read_only_mode"] }
        : {}),
    tagGroupCount: groups.length,
    name: str(record["discoveryName"]) || rawName,
  };
}

export function normalizeHealth(body: Json): HealthInfo {
  const record = isRecord(body) ? body : {};
  return {
    ok: record["ok"] === true,
    service: str(record["service"]),
    version: str(record["version"]),
    epoch: num(record["epoch"]),
  };
}

/** Compact "1.4 MB" style size. */
export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000;
    unit += 1;
  }
  const text = unit === 0 || value >= 100 ? String(Math.round(value)) : value.toFixed(1);
  return `${text} ${units[unit]}`;
}

/** `1234567` to `"1,234,567"` without `Intl` (which Hermes may not ship). */
export function formatCount(value: number): string {
  const whole = Math.max(0, Math.round(Number.isFinite(value) ? value : 0));
  return String(whole).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}

/** Normalizes `GET /api/tag/list` (`{ tags: [{ id, name, group, groupId, parentId }] }`). */
export function normalizeTagList(data: unknown): TagListEntry[] {
  const list = Array.isArray(data)
    ? data
    : isRecord(data) && Array.isArray(data["tags"])
      ? data["tags"]
      : [];
  const out: TagListEntry[] = [];
  for (const raw of list) {
    if (!isRecord(raw)) continue;
    const id = optionalNumber(raw["id"]);
    const name = str(raw["name"]).trim();
    if (id === undefined || !Number.isSafeInteger(id) || !name) continue;
    const group = typeof raw["group"] === "string" && raw["group"].trim() ? raw["group"].trim() : null;
    const groupId = optionalNumber(raw["groupId"]);
    const parentId = optionalNumber(raw["parentId"]);
    out.push({
      id,
      name,
      group,
      groupId: groupId !== undefined && Number.isSafeInteger(groupId) ? groupId : null,
      parentId: parentId !== undefined && Number.isSafeInteger(parentId) ? parentId : null,
    });
  }
  return out;
}

export const originalUrl = (base: string, id: string, removeLocation = false) =>
  buildApiUrl(base, "/api/item/original", {
    id,
    ...(removeLocation ? { removeLocation: 1 } : {}),
  });
export const pdfInfoUrl = (base: string, id: string) => buildApiUrl(base, "/api/item/pdf-info", { id });
export const pdfPageUrl = (base: string, id: string, page: number) => buildApiUrl(base, "/api/item/pdf-page", { id, page });
/** `checkTombstones` asks phoenixd for 410 Gone when deletions after `since` may have been
 * pruned; only an incremental sync sends it. `fullSync` marks page 1+ of a full sync or resync
 * so protected vault items stay excluded without emitting tombstones on later pages. */
export const syncDeltaUrl = (
  base: string,
  since: number | undefined,
  limit: number,
  afterId?: number,
  checkTombstones = false,
  fullSync = false,
) =>
  buildApiUrl(base, "/api/sync/delta", {
    since,
    limit,
    afterId,
    checkTombstones: checkTombstones ? 1 : undefined,
    fullSync: fullSync ? 1 : undefined,
  });
export const uploadUrl = (base: string) => buildApiUrl(base, "/api/item/upload");
export const assistantChatUrl = (base: string) => buildApiUrl(base, "/api/assistant/chat");
export const changesetApplyUrl = (base: string) => buildApiUrl(base, "/api/changeset/apply");
export const changesetUndoUrl = (base: string) => buildApiUrl(base, "/api/changeset/undo");
export const changesetStatusUrl = (base: string, changeSetId: string) =>
  buildApiUrl(base, "/api/changeset/status", { changeSetId });
export const changesetHistoryUrl = (base: string, limit: number) =>
  buildApiUrl(base, "/api/changeset/history", { limit });

/** A synced item whose `url` / `annotation` may be absent on the wire (absent = keep the stored value). */
export type DeltaItem = Omit<PhoenixItem, "url" | "annotation"> & { readonly url?: string; readonly annotation?: string };

export interface SyncDelta {
  readonly items: DeltaItem[];
  readonly deletedIds: string[];
  readonly serverEpoch: number;
  readonly lockGeneration?: string;
  readonly protectedFolderIds?: readonly string[];
  readonly nextSince: number;
  readonly nextAfterId: number;
  readonly hasMore: boolean;
}

export function normalizeDelta(data: unknown): SyncDelta {
  if (!isRecord(data) || !Array.isArray(data.items) || optionalNumber(data.nextSince) === undefined ||
      optionalNumber(data.serverEpoch) === undefined || !Number.isSafeInteger(data.nextAfterId) || typeof data.hasMore !== "boolean") {
    throw apiError("error.invalid_sync_page");
  }
  const items: DeltaItem[] = [];
  for (const raw of data.items) {
    const item = normalizeItem(raw);
    if (item === null) throw apiError("error.invalid_sync_item");
    // Absent on the wire means "unchanged here": do not let the "" default wipe a stored value.
    const { url, annotation, ...rest } = item;
    const record = raw as Record<string, unknown>;
    items.push({ ...rest, ...(typeof record["url"] === "string" ? { url } : {}),
      ...(typeof record["annotation"] === "string" ? { annotation } : {}) });
  }
  const lockGeneration = str(data.lockGeneration);
  const protectedFolderIds = Array.isArray(data.protectedFolderIds) ? strings(data.protectedFolderIds) : undefined;
  return {
    items, deletedIds: strings(data.deletedIds),
    serverEpoch: num(data.serverEpoch),
    ...(lockGeneration ? { lockGeneration } : {}),
    ...(protectedFolderIds !== undefined ? { protectedFolderIds } : {}),
    nextSince: num(data.nextSince),
    nextAfterId: num(data.nextAfterId), hasMore: data.hasMore,
  };
}

export interface AssistantProposal {
  id: string;
  summary: string;
  itemIds: string[];
  status: "proposed" | "applied" | "undone" | "dismissed";
}
export interface AssistantReply {
  text: string;
  items?: PhoenixItem[];
  intent?: string;
  total?: number;
  stats?: Readonly<Record<string, unknown>> & { groups?: string[][] };
  proposal?: AssistantProposal;
  itemIds: string[];
}

export function normalizeAssistant(data: unknown): AssistantReply {
  if (!isRecord(data)) throw apiError("error.invalid_response");
  const text = str(data.message ?? data.text ?? data.reply);
  if (!text) throw apiError("error.empty_assistant_response");
  const proposal = data.proposal;
  const itemIds = strings(data.itemIds);
  const items = normalizeItems(data.items);
  const reply: AssistantReply = { text, itemIds, items, total: optionalNumber(data.total) };
  if (typeof data.intent === "string") reply.intent = data.intent;
  if (isRecord(data.stats)) {
    const { groups, ...rest } = data.stats;
    reply.stats = Array.isArray(groups) ? { ...rest, groups: groups.filter(Array.isArray).map(strings) } : rest;
  }
  if ((reply.intent && reply.intent !== "proposal") || !isRecord(proposal)) return reply;
  const id = str(proposal.id ?? proposal.proposalId);
  if (!id) throw apiError("error.invalid_response");
  return { ...reply, proposal: { id, summary: str(proposal.summary, text), itemIds: strings(proposal.itemIds), status: "proposed" } };
}
