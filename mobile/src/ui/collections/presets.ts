// Smart Folder Presets: immutable built-ins, read-only desktop smart folders parsed via
// `smartFolder(raw)` (preserving raw ID and marking unsupported predicates "Open on desktop"),
// and per-library editable local presets persisted cleanly alongside legacy saved searches.

import { tr } from "../../i18n/core.ts";
import { colorRuleLabel, mediaKindLabel, shapeFilterLabel } from "../filterLabels.ts";
import type { TagFilter } from "../logic.ts";
import { SuzakuApiError, type MediaKind, type PhoenixFolder } from "../protocol.ts";
import { activeRefine, smartFolder, type FieldName, type Refine } from "../refine.ts";
import { compileSearch, readSearches, type Saved } from "../search.ts";
import { storage, type KeyValueStore } from "../storage.ts";
import type {
  CollectionQuery,
  RatingFilter,
  SearchField,
  SmartFolderPreset,
} from "../studioContracts.ts";
import { createCollectionQuery, mergeCollectionQueries, normalizeCollectionQuery } from "./query.ts";

export const BUILTIN_SMART_FOLDERS: readonly SmartFolderPreset[] = [
  {
    id: "builtin:top-rated",
    name: "Top Rated",
    origin: "builtin",
    supported: true,
    query: createCollectionQuery(
      { kind: "all" },
      {
        rating: { mode: "min", stars: 4 },
        sort: { key: "rating", direction: "desc" },
      },
    ),
  },
  {
    id: "builtin:unseen-videos",
    name: "Unseen Videos",
    origin: "builtin",
    supported: true,
    query: createCollectionQuery(
      { kind: "all" },
      {
        kinds: ["video"],
        unseenOnly: true,
        sort: { key: "created", direction: "desc" },
      },
    ),
  },
];

/** The name to show for `preset`: built-ins keep their stored English name and translate here. */
export function smartPresetName(preset: Pick<SmartFolderPreset, "id" | "name">): string {
  switch (preset.id) {
    case "builtin:top-rated": return tr("smartui.builtin_top_rated");
    case "builtin:unseen-videos": return tr("smartui.builtin_unseen_videos");
    default: return preset.name;
  }
}

function presetStorageKey(libraryKey: string): string {
  return `studio/smartFolders/v1/${encodeURIComponent(libraryKey || "sample")}`;
}

function legacySavedKey(libraryKey: string): string {
  return `search/saved/v1/${libraryKey || "sample"}`;
}

/** Converts a legacy `Saved` search record into a normalized `CollectionQuery`. */
export function queryFromSaved(saved: Saved): CollectionQuery {
  const compiled = compileSearch(saved.query, [], Date.now(), saved.extra ?? {});
  const c = compiled.options.constraints!;
  const exactInclude = c.exactInclude ?? [];
  const exactExclude = c.exactExclude ?? [];
  const tagFilter: TagFilter | undefined =
    c.include.length > 0 || c.exclude.length > 0 || exactInclude.length > 0 || exactExclude.length > 0
      ? {
          include: c.include,
          exclude: c.exclude,
          rule: saved.any ? "or" : "and",
          ...(exactInclude.length > 0 ? { exactInclude } : {}),
          ...(exactExclude.length > 0 ? { exactExclude } : {}),
        }
      : undefined;
  let rating: RatingFilter | undefined;
  if (c.min > 0 && c.min === c.max) {
    rating = { mode: "exact", stars: c.min as 0 | 1 | 2 | 3 | 4 | 5 };
  } else if (c.min > 0) {
    rating = { mode: "min", stars: Math.min(5, Math.max(1, c.min)) as 1 | 2 | 3 | 4 | 5 };
  } else if (c.max === 0) {
    rating = { mode: "exact", stars: 0 };
  }
  const base = saved.folderId
    ? c.unsorted || c.untagged
      ? ({
          kind: "search",
          query: [c.unsorted ? "is:unsorted" : "", c.untagged ? "is:untagged" : ""].filter(Boolean).join(" "),
          folderId: saved.folderId,
          recursive: true,
        } as const)
      : ({ kind: "folder", folderId: saved.folderId, recursive: true } as const)
    : c.unsorted
      ? ({ kind: "unsorted" } as const)
      : c.untagged
        ? ({ kind: "untagged" } as const)
        : ({ kind: "all" } as const);
  const shape = compiled.options.shape ?? compiled.options.orientation;
  const preservedSearchText = [compiled.keyword, ...compiled.serverOnlyTerms]
    .filter(Boolean)
    .join(" ");
  return normalizeCollectionQuery({
    base,
    ...(preservedSearchText ? { searchText: preservedSearchText } : {}),
    ...(tagFilter ? { tagFilter } : {}),
    ...(saved.color ? { colorFamily: saved.color } : {}),
    ...(shape ? { shape } : {}),
    ...(rating ? { rating } : {}),
    ...(c.kinds.length ? { kinds: c.kinds as MediaKind[] } : {}),
    ...(c.extensions.length ? { extensions: c.extensions } : {}),
    ...(c.unseen ? { unseenOnly: true } : {}),
    ...(c.fav ? { favoritesOnly: true } : {}),
    ...(Number.isFinite(c.after) ? { dateFromMs: c.after } : {}),
    ...(Number.isFinite(c.before) ? { dateToMs: c.before - 1 } : {}),
    sort:
      compiled.options.sort === "rating"
        ? { key: "rating", direction: "desc" }
        : compiled.options.sort === "oldest"
          ? { key: "created", direction: "asc" }
          : compiled.options.sort === "name"
            ? { key: "name", direction: "asc" }
            : compiled.options.sort === "size"
              ? { key: "size", direction: "desc" }
              : compiled.options.sort === "random"
                ? { key: "random", direction: "asc" }
                : { key: "created", direction: "desc" },
  });
}

const REFINE_TO_SEARCH_FIELD: Record<FieldName, SearchField> = {
  name: "name",
  tags: "tags",
  notes: "notes",
  url: "url",
  extension: "extension",
  folder_name: "folderName",
  folder_description: "folderDescription",
  ocr_text: "ocrText",
};

const SEARCH_FIELD_TO_REFINE_KEY: Record<SearchField, FieldName> = {
  name: "name",
  tags: "tags",
  notes: "notes",
  url: "url",
  extension: "extension",
  folderName: "folder_name",
  folderDescription: "folder_description",
  ocrText: "ocr_text",
};

export type DesktopSmartFolderColor =
  | "monochrome"
  | "red"
  | "orange"
  | "yellow"
  | "green"
  | "cyan"
  | "blue"
  | "purple"
  | "pink";

/** Native Suzaku `SmartFolderPreset` JSON shape accepted by `/api/smartFolder/create|update`. */
export interface DesktopSmartFolderPayload {
  readonly name: string;
  readonly min_rating: number | null;
  readonly unseen_only: boolean;
  readonly favourites_only: boolean;
  readonly kinds: readonly MediaKind[];
  readonly orientation: "portrait" | "landscape" | "square" | null;
  readonly color: DesktopSmartFolderColor | null;
  readonly extensions: readonly string[];
  readonly tags: readonly string[];
  readonly excluded_tags: readonly string[];
  readonly tags_any: boolean;
  readonly tag_untagged: boolean;
  readonly oklab_bins: readonly number[];
  readonly search_query: string;
  readonly untagged_only: boolean;
  readonly unsorted_only: boolean;
  readonly extra: Readonly<Record<string, unknown>>;
}

export type SerializeSmartFolderResult =
  | { readonly ok: true; readonly payload: DesktopSmartFolderPayload }
  | { readonly ok: false; readonly reason: string };

/** Returns the server-side preset ID for a synced (`desktop:…`) preset, or `null` for local/built-in presets. */
export function desktopSmartFolderId(presetId: string): string | null {
  if (!presetId.startsWith("desktop:")) return null;
  const raw = presetId.slice("desktop:".length).trim();
  return raw ? raw : null;
}

/**
 * Serializes a mobile `CollectionQuery` into Suzaku Desktop's native `SmartFolderPreset` JSON
 * payload so it round-trips losslessly through `/api/smartFolder/create` and `/api/smartFolder/update`.
 * Returns `{ ok: false, reason }` when the query contains a mobile-only rule that desktop presets
 * cannot express without widening or turning into an unsupported "Open on desktop" preset.
 */
export function serializeDesktopSmartFolder(
  name: string,
  input: CollectionQuery,
  folders: readonly PhoenixFolder[] = [],
): SerializeSmartFolderResult {
  const cleanName = name.trim();
  if (!cleanName) return { ok: false, reason: tr("smartui.needs_name") };
  const query = normalizeCollectionQuery(input);

  if (query.dateFromMs !== undefined && query.dateToMs !== undefined && query.dateFromMs > query.dateToMs) {
    return { ok: false, reason: tr("smartui.reason_conflicting") };
  }
  if (query.shape === "panoramic") {
    return { ok: false, reason: tr("smartui.reason_panoramic") };
  }
  if (query.tagFilter?.rule === "or" && (query.tagFilter.required?.length ?? 0) > 0) {
    return { ok: false, reason: tr("smartui.reason_tag_rules") };
  }
  if (
    query.tagFilter &&
    [
      ...query.tagFilter.include,
      ...query.tagFilter.exclude,
      ...(query.tagFilter.required ?? []),
      ...(query.tagFilter.exactInclude ?? []),
      ...(query.tagFilter.exactExclude ?? []),
    ].some((t) => t.includes('"'))
  ) {
    return { ok: false, reason: tr("smartui.reason_tag_quotes") };
  }

  let untaggedOnly = false;
  let unsortedOnly = false;
  let favouritesOnly = Boolean(query.favoritesOnly);
  const searchParts: string[] = [];
  let folderId: string | null = null;

  switch (query.base.kind) {
    case "all":
      break;
    case "unsorted":
      unsortedOnly = true;
      break;
    case "untagged":
      untaggedOnly = true;
      break;
    case "favorites":
      favouritesOnly = true;
      break;
    case "folder":
      if (!query.base.recursive) {
        return { ok: false, reason: tr("smartui.reason_non_recursive") };
      }
      folderId = query.base.folderId;
      break;
    case "search":
      if (query.base.folderId) {
        if (query.base.recursive === false) {
          return { ok: false, reason: tr("smartui.reason_non_recursive") };
        }
        folderId = query.base.folderId;
      }
      for (const token of query.base.query.split(/\s+/).filter(Boolean)) {
        const lower = token.toLowerCase();
        if (lower === "is:unsorted") unsortedOnly = true;
        else if (lower === "is:untagged") untaggedOnly = true;
        else if (lower === "is:favorites" || lower === "is:fav" || lower === "is:favourite") favouritesOnly = true;
        else searchParts.push(token);
      }
      break;
    case "recent":
    case "trash":
    case "smart":
      return { ok: false, reason: tr("smartui.reason_scope") };
  }

  const extra: Record<string, unknown> = {};
  if (folderId !== null) {
    const folder = folders.find((f) => f.id === folderId);
    if (!folder || folder.numericId === undefined) {
      return { ok: false, reason: tr("smartui.reason_folders_loading") };
    }
    extra.folders = [folder.numericId];
  }

  if (query.searchText?.trim()) searchParts.push(query.searchText.trim());
  for (const t of query.tagFilter?.exactInclude ?? []) {
    const val = /\s/.test(t) ? '"' + t.replaceAll('"', "") + '"' : t;
    searchParts.push(`exact_tag:${val}`);
  }
  for (const t of query.tagFilter?.exactExclude ?? []) {
    const val = /\s/.test(t) ? '"' + t.replaceAll('"', "") + '"' : t;
    searchParts.push(`-exact_tag:${val}`);
  }
  const searchQuery = searchParts.join(" ");

  if (searchQuery && query.searchFields?.length) {
    const scope: Record<FieldName, boolean> = {
      name: false,
      folder_name: false,
      folder_description: false,
      extension: false,
      tags: false,
      url: false,
      notes: false,
      ocr_text: false,
    };
    for (const field of query.searchFields) {
      scope[SEARCH_FIELD_TO_REFINE_KEY[field]] = true;
    }
    const isDefaultScope =
      scope.name && scope.url && scope.notes && scope.tags && scope.ocr_text !== false &&
      !scope.folder_name && !scope.folder_description && !scope.extension;
    if (!isDefaultScope) extra.scope = scope;
  }

  let minRating: number | null = null;
  if (query.rating && query.rating.mode !== "any") {
    if (query.rating.mode === "min") minRating = query.rating.stars;
    else extra.rating_set = 1 << query.rating.stars;
  }

  if (query.dateFromMs !== undefined || query.dateToMs !== undefined) {
    extra.added = {
      preset: "Custom",
      from_ms: query.dateFromMs ?? null,
      to_ms: query.dateToMs !== undefined ? query.dateToMs + 1 : null,
    };
  }

  const tags = query.tagFilter
    ? [...new Set([...(query.tagFilter.required ?? []), ...query.tagFilter.include])]
    : [];
  const excludedTags = query.tagFilter ? [...query.tagFilter.exclude] : [];
  const tagsAny = Boolean(query.tagFilter && query.tagFilter.rule === "or");
  const color: DesktopSmartFolderColor | null = query.colorFamily
    ? (query.colorFamily === "neutral" ? "monochrome" : query.colorFamily)
    : null;
  const orientation =
    query.shape === "portrait" || query.shape === "landscape" || query.shape === "square"
      ? query.shape
      : null;

  return {
    ok: true,
    payload: {
      name: cleanName,
      min_rating: minRating,
      unseen_only: Boolean(query.unseenOnly),
      favourites_only: favouritesOnly,
      kinds: query.kinds ? [...query.kinds] : [],
      orientation,
      color,
      extensions: query.extensions ? [...query.extensions] : [],
      tags,
      excluded_tags: excludedTags,
      tags_any: tagsAny,
      tag_untagged: false,
      oklab_bins: [],
      search_query: searchQuery,
      untagged_only: untaggedOnly,
      unsorted_only: unsortedOnly,
      extra,
    },
  };
}

export interface SmartFolderSyncClient {
  smartFolders(): Promise<unknown[]>;
  createSmartFolder(
    body: Readonly<Record<string, unknown>>,
  ): Promise<{ readonly smartFolder: Record<string, unknown>; readonly droppedRules: readonly string[] }>;
  updateSmartFolder(
    id: string,
    body: Readonly<Record<string, unknown>>,
  ): Promise<{ readonly smartFolder: Record<string, unknown>; readonly droppedRules: readonly string[] }>;
  deleteSmartFolder(
    id: string,
  ): Promise<{ readonly deleted: Record<string, unknown> | null; readonly undoable: boolean }>;
}

export interface SmartFolderSyncResult {
  readonly ok: boolean;
  readonly preset?: SmartFolderPreset;
  readonly synced: boolean;
  readonly readOnly?: boolean;
  readonly message?: string;
}

function isNetworkFailure(error: unknown): boolean {
  return error instanceof Error && error.name === "NetworkError";
}

function apiErrorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * Saves a smart folder preset, syncing with `phoenixd` when connected and online, and falling
 * back cleanly to local device storage in demo/offline mode or for mobile-only predicates.
 * Refuses silently dropping edits on Read-Only Mode (`423`) or server errors (`400`/`401`/`500`),
 * keeps local-only presets local when `localOnly` is set, and sends `{ name }` only on rename-only
 * edits of synced desktop presets so untouched desktop rules are preserved.
 */
export async function syncSaveSmartFolder(options: {
  readonly preset: SmartFolderPreset;
  readonly libraryKey: string;
  readonly folders: readonly PhoenixFolder[];
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly client: SmartFolderSyncClient | null;
  readonly localOnly?: boolean;
  readonly previousPreset?: SmartFolderPreset;
  readonly kv?: KeyValueStore;
  readonly currentServerList?: readonly unknown[];
  readonly onServerList?: (list: readonly unknown[]) => void;
  readonly onNetworkError?: (error: unknown) => void;
}): Promise<SmartFolderSyncResult> {
  const { preset, libraryKey, folders, demoMode, online, client, localOnly, previousPreset, onServerList, onNetworkError } = options;
  const kv = options.kv ?? storage;
  const remoteId = desktopSmartFolderId(preset.id);

  if (localOnly && remoteId === null) {
    saveLocalPreset(libraryKey, preset, kv);
    return { ok: true, preset, synced: false };
  }

  if (demoMode || !online || !client) {
    if (remoteId !== null) {
      return {
        ok: false,
        synced: false,
        message: tr("smartui.offline_update"),
      };
    }
    saveLocalPreset(libraryKey, preset, kv);
    return {
      ok: true,
      preset,
      synced: false,
      ...(demoMode ? {} : { message: tr("smartui.saved_offline") }),
    };
  }

  const isRenameOnly = Boolean(
    remoteId !== null &&
    previousPreset &&
    JSON.stringify(normalizeCollectionQuery(previousPreset.query)) ===
      JSON.stringify(normalizeCollectionQuery(preset.query)),
  );

  if (remoteId !== null && previousPreset?.editable === false && !isRenameOnly) {
    return {
      ok: false,
      synced: false,
      message: tr("smartui.desktop_only_rules"),
    };
  }

  let body: Record<string, unknown>;
  if (isRenameOnly) {
    const cleanName = preset.name.trim();
    if (!cleanName) return { ok: false, synced: false, message: tr("smartui.needs_name") };
    body = { name: cleanName };
  } else {
    const serialized = serializeDesktopSmartFolder(preset.name, preset.query, folders);
    if (!serialized.ok) {
      if (remoteId !== null) {
        return { ok: false, synced: false, message: serialized.reason };
      }
      saveLocalPreset(libraryKey, preset, kv);
      return {
        ok: true,
        preset,
        synced: false,
        message: tr("smartui.reason_saved_on_device", { reason: serialized.reason }),
      };
    }
    body = serialized.payload as unknown as Record<string, unknown>;
  }

  try {
    const reply = remoteId !== null
      ? await client.updateSmartFolder(remoteId, body)
      : await client.createSmartFolder(body);

    if (remoteId === null && preset.id.startsWith("local:") && loadLocalPresets(libraryKey, kv).some((p) => p.id === preset.id)) {
      deleteLocalPreset(libraryKey, preset.id, kv);
    }

    let freshList: readonly unknown[] | null = null;
    try {
      freshList = await client.smartFolders();
    } catch {
      const existing = [...(options.currentServerList ?? [])];
      const returnedId = typeof reply.smartFolder.id === "string" ? reply.smartFolder.id : null;
      const idx = returnedId
        ? existing.findIndex((entry) => entry && typeof entry === "object" && (entry as Record<string, unknown>).id === returnedId)
        : -1;
      if (idx >= 0) existing[idx] = reply.smartFolder;
      else existing.push(reply.smartFolder);
      freshList = existing;
    }
    onServerList?.(freshList);

    const parsed = parseDesktopSmartFolder(reply.smartFolder, folders);
    return { ok: true, preset: parsed ?? preset, synced: true };
  } catch (error) {
    if (error instanceof SuzakuApiError && error.status === 423) {
      return {
        ok: false,
        synced: false,
        readOnly: true,
        message: tr("smartui.read_only_sync"),
      };
    }
    if (isNetworkFailure(error)) {
      onNetworkError?.(error);
      if (remoteId === null) {
        saveLocalPreset(libraryKey, preset, kv);
        return {
          ok: true,
          preset,
          synced: false,
          message: tr("smartui.connection_lost_saved"),
        };
      }
      return {
        ok: false,
        synced: false,
        message: tr("smartui.connection_lost_update"),
      };
    }
    if (error instanceof SuzakuApiError && (error.status === 403 || error.status === 404 || error.status === 405)) {
      if (remoteId === null) {
        saveLocalPreset(libraryKey, preset, kv);
        return {
          ok: true,
          preset,
          synced: false,
          message: tr("smartui.saved_update_desktop"),
        };
      }
      return { ok: false, synced: false, message: apiErrorMessage(error) };
    }
    return { ok: false, synced: false, message: apiErrorMessage(error) };
  }
}

/**
 * Deletes a smart folder preset: calls `/api/smartFolder/delete` for synced (`desktop:…`)
 * presets (respecting Read-Only Mode `423`), or removes a local-only preset from device storage.
 */
export async function syncDeleteSmartFolder(options: {
  readonly presetId: string;
  readonly libraryKey: string;
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly client: SmartFolderSyncClient | null;
  readonly kv?: KeyValueStore;
  readonly currentServerList?: readonly unknown[];
  readonly onServerList?: (list: readonly unknown[]) => void;
  readonly onNetworkError?: (error: unknown) => void;
}): Promise<SmartFolderSyncResult> {
  const { presetId, libraryKey, demoMode, online, client, onServerList, onNetworkError } = options;
  const kv = options.kv ?? storage;
  const remoteId = desktopSmartFolderId(presetId);

  if (remoteId === null) {
    deleteLocalPreset(libraryKey, presetId, kv);
    return { ok: true, synced: false };
  }

  if (demoMode || !online || !client) {
    return {
      ok: false,
      synced: false,
      message: tr("smartui.offline_delete"),
    };
  }

  try {
    await client.deleteSmartFolder(remoteId);
    let freshList: readonly unknown[] | null = null;
    try {
      freshList = await client.smartFolders();
    } catch {
      freshList = (options.currentServerList ?? []).filter(
        (entry) => !(entry && typeof entry === "object" && (entry as Record<string, unknown>).id === remoteId),
      );
    }
    onServerList?.(freshList);
    return { ok: true, synced: true };
  } catch (error) {
    if (error instanceof SuzakuApiError && error.status === 423) {
      return {
        ok: false,
        synced: false,
        readOnly: true,
        message: tr("smartui.read_only_delete"),
      };
    }
    if (isNetworkFailure(error)) {
      onNetworkError?.(error);
      return {
        ok: false,
        synced: false,
        message: tr("smartui.connection_lost_delete"),
      };
    }
    return { ok: false, synced: false, message: apiErrorMessage(error) };
  }
}

/** Every `extra` key the desktop's `ExtraQuery` serializes and this client reads. */
const KNOWN_EXTRA_KEYS = new Set([
  "scope", "added", "modified", "size_bytes", "width", "height", "duration_ms", "ratio", "rating_set",
  "custom_color", "folders", "has_url", "url_text", "has_note", "note_text", "digest", "omit",
]);

function emptyExtraValue(value: unknown): boolean {
  if (value == null) return true;
  if (typeof value === "string") return value.trim() === "";
  if (Array.isArray(value)) return value.length === 0;
  if (typeof value === "object") {
    return Object.values(value as Record<string, unknown>).every(emptyExtraValue);
  }
  return false;
}

/** A `rating_set` bit mask (bit n = exactly n stars) as a rating filter, when one exists. */
function ratingFromSet(mask: number): RatingFilter | null {
  const stars = [0, 1, 2, 3, 4, 5].filter((n) => mask & (1 << n));
  if (stars.length === 1) return { mode: "exact", stars: stars[0] as 0 | 1 | 2 | 3 | 4 | 5 };
  const lo = stars[0]!;
  if (lo >= 1 && stars.length === 6 - lo) return { mode: "min", stars: lo as 1 | 2 | 3 | 4 | 5 };
  return null;
}

/**
 * The `CollectionQuery` of a desktop Smart Folder, or null when its `extra` holds a rule a
 * `CollectionQuery` cannot express (size, resolution, duration, ratio, modified date, relative
 * added date, note or URL, several folders, an unknown folder, or an unknown key). Mapped:
 * `folders` (one folder, by `PhoenixFolder.numericId`, with subfolders), `scope` (search fields),
 * a custom `added` range and a `rating_set` that is one star count or "n stars or more".
 */
export function queryFromDesktopSaved(saved: Saved, folders: readonly PhoenixFolder[]): CollectionQuery | null {
  const rest: Record<string, unknown> = { ...(saved.extra ?? {}) };
  for (const [key, value] of Object.entries(rest)) {
    if (!KNOWN_EXTRA_KEYS.has(key) && !emptyExtraValue(value)) return null;
  }
  const { folders: folderIds, scope, added, rating_set: ratingSet } = rest as Refine;
  delete rest.folders;
  delete rest.scope;
  delete rest.added;
  delete rest.rating_set;
  if (activeRefine(rest as Refine)) return null;

  let folderId = saved.folderId;
  if (folderIds?.length) {
    if (folderIds.length !== 1) return null;
    const folder = folders.find((f) => f.numericId === folderIds[0]);
    if (!folder || (folderId && folderId !== folder.id)) return null;
    folderId = folder.id;
  }
  if (added && added.preset !== "Custom") return null;
  if (ratingSet && saved.query.split(/\s+/).some((t) => /^rating:/i.test(t))) return null;
  const rating = ratingSet ? ratingFromSet(ratingSet) : undefined;
  if (rating === null) return null;

  const { extra: _extra, ...plain } = saved;
  const query = queryFromSaved({ ...plain, ...(folderId ? { folderId } : {}) });
  const searchFields = query.searchText && scope
    ? (Object.keys(scope) as FieldName[]).filter((k) => scope[k]).map((k) => REFINE_TO_SEARCH_FIELD[k])
    : [];
  if (query.searchText && scope && searchFields.length === 0) return null;
  const overlay = {
    ...(searchFields.length ? { searchFields } : {}),
    ...(rating ? { rating } : {}),
    ...(added?.from_ms != null ? { dateFromMs: added.from_ms } : {}),
    ...(added?.to_ms != null ? { dateToMs: added.to_ms - 1 } : {}),
  };
  return Object.keys(overlay).length ? mergeCollectionQueries(query, overlay) : query;
}

/**
 * Parses a desktop smart folder entry from `/api/library/info`.
 * - Preserves the raw desktop ID (`desktop:<id>`).
 * - Uses `smartFolder(raw)` for strict predicate validation and `queryFromDesktopSaved` to map
 *   its `extra` rules; `extra.folders` resolves through `folders` (`PhoenixFolder.numericId`).
 * - A preset with a rule mobile cannot express (`custom_color`, `oklab_bins`, size, duration,
 *   ratio, notes or URL, several or unknown folders, …) stays visible with `supported: false`
 *   and `unsupportedReason: "Open on desktop"` instead of being silently broadened.
 */
export function parseDesktopSmartFolder(raw: unknown, folders: readonly PhoenixFolder[] = []): SmartFolderPreset | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const record = raw as Record<string, unknown>;
  const rawId = typeof record.id === "string" && record.id.trim() ? record.id.trim() : null;
  const name = typeof record.name === "string" && record.name.trim() ? record.name.trim() : null;
  if (!rawId || !name) return null;

  const parsed = smartFolder(raw);
  const id = rawId.startsWith("desktop:") ? rawId : `desktop:${rawId}`;
  const query = parsed ? queryFromDesktopSaved(parsed, folders) : null;
  const isOcrOnlyQuery = Boolean(
    query?.searchText?.trim() &&
      query.searchFields?.length === 1 &&
      query.searchFields[0] === "ocrText",
  );
  if (!parsed || !query || isOcrOnlyQuery) {
    return {
      id,
      name,
      origin: "desktop",
      query: createCollectionQuery({ kind: "all" }),
      supported: false,
      unsupportedReason: "Open on desktop",
    };
  }
  return {
    id,
    name: parsed.name,
    origin: "desktop",
    query,
    supported: true,
    ...(record.tag_untagged === true ? { editable: false } : {}),
  };
}

function isValidLocalPreset(raw: unknown): raw is SmartFolderPreset {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return false;
  const p = raw as Record<string, unknown>;
  if (typeof p.id !== "string" || !p.id.trim() || typeof p.name !== "string" || !p.name.trim()) {
    return false;
  }
  if (!p.query || typeof p.query !== "object") return false;
  const q = p.query as Record<string, unknown>;
  if (!q.base || typeof q.base !== "object" || !q.sort || typeof q.sort !== "object") return false;
  return true;
}

/**
 * Loads persisted local smart folders for a library. If none are persisted yet, migrates any
 * legacy saved searches from `search/saved/v1/<library>` without overwriting the legacy key.
 */
export function loadLocalPresets(
  libraryKey: string,
  kv: Pick<KeyValueStore, "getString"> = storage,
): SmartFolderPreset[] {
  const key = presetStorageKey(libraryKey);
  const raw = kv.getString(key);
  if (raw !== undefined) {
    try {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) {
        return parsed.filter(isValidLocalPreset).map((entry) => ({
          id: entry.id,
          name: entry.name.trim(),
          origin: "local" as const,
          query: normalizeCollectionQuery(entry.query),
          supported: true,
        }));
      }
    } catch { /* fall through */ }
  }
  return migrateSavedSearchesToPresets(libraryKey, kv);
}

/** Non-destructively projects legacy saved searches into local `SmartFolderPreset` entries. */
export function migrateSavedSearchesToPresets(
  libraryKey: string,
  kv: Pick<KeyValueStore, "getString"> = storage,
): SmartFolderPreset[] {
  const legacy = readSearches(kv.getString(legacySavedKey(libraryKey)));
  return legacy.map((entry, idx) => ({
    id: `local:migrated-${idx}-${entry.name.toLowerCase().replace(/[^a-z0-9]+/g, "-").slice(0, 24)}`,
    name: entry.name,
    origin: "local" as const,
    query: queryFromSaved(entry),
    supported: true,
  }));
}

export function saveLocalPreset(
  libraryKey: string,
  preset: SmartFolderPreset,
  kv: KeyValueStore = storage,
): SmartFolderPreset[] {
  const existing = loadLocalPresets(libraryKey, kv);
  const cleanId = preset.id.startsWith("local:") ? preset.id : `local:${preset.id}`;
  const clean: SmartFolderPreset = {
    id: cleanId,
    name: preset.name.trim() || tr("smartui.default_name"),
    origin: "local",
    query: normalizeCollectionQuery(preset.query),
    supported: true,
  };
  const idx = existing.findIndex((p) => p.id === cleanId);
  const next = idx >= 0
    ? existing.map((p, i) => (i === idx ? clean : p))
    : [clean, ...existing];
  kv.set(presetStorageKey(libraryKey), JSON.stringify(next));
  return next;
}

export function deleteLocalPreset(
  libraryKey: string,
  presetId: string,
  kv: KeyValueStore = storage,
): SmartFolderPreset[] {
  const next = loadLocalPresets(libraryKey, kv).filter((p) => p.id !== presetId);
  kv.set(presetStorageKey(libraryKey), JSON.stringify(next));
  return next;
}

/** Combined list in sidebar/browser order: Built-in → Desktop → On this device. */
export function allSmartFolderPresets(
  libraryKey: string,
  desktopRaw: readonly unknown[] | undefined,
  kv: Pick<KeyValueStore, "getString"> = storage,
  folders: readonly PhoenixFolder[] = [],
): SmartFolderPreset[] {
  const desktop = (desktopRaw ?? []).flatMap((raw) => {
    const parsed = parseDesktopSmartFolder(raw, folders);
    return parsed ? [parsed] : [];
  });
  const local = loadLocalPresets(libraryKey, kv);
  return [...BUILTIN_SMART_FOLDERS, ...desktop, ...local];
}

/** Concise human-readable summary of a `CollectionQuery`'s active predicates. */
export function summarizeCollectionQuery(query: CollectionQuery): string {
  const parts: string[] = [];
  if (query.base.kind === "unsorted") parts.push(tr("nav.unsorted"));
  else if (query.base.kind === "untagged") parts.push(tr("nav.untagged"));
  else if (query.base.kind === "favorites") parts.push(tr("nav.favorites"));
  else if (query.base.kind === "recent") parts.push(tr("nav.recent"));
  else if (query.base.kind === "trash") parts.push(tr("nav.trash"));
  if (query.searchText?.trim()) parts.push(`"${query.searchText.trim()}"`);
  if (query.rating && query.rating.mode !== "any") {
    parts.push(
      query.rating.mode === "min" ? `≥${query.rating.stars} ★` : `=${query.rating.stars} ★`,
    );
  }
  if (query.kinds?.length) {
    parts.push(query.kinds.map(mediaKindLabel).join(" / "));
  }
  if (query.extensions?.length) parts.push(query.extensions.map((e) => e.toUpperCase()).join(", "));
  if (query.shape) parts.push(shapeFilterLabel(query.shape));
  if (query.colorFamily) parts.push(colorRuleLabel(query.colorFamily));
  if (query.tagFilter?.include.length) {
    const included = query.tagFilter.include.map((t) => `+${t}`);
    parts.push(query.tagFilter.rule === "or" ? included.reduce((a, b) => tr("smartui.either", { a, b })) : included.join(" "));
  }
  if (query.tagFilter?.exclude.length) {
    parts.push(query.tagFilter.exclude.map((t) => `−${t}`).join(" "));
  }
  if (query.unseenOnly) parts.push(tr("filter.unseen"));
  if (query.favoritesOnly && query.base.kind !== "favorites") parts.push(tr("nav.favorites"));
  return parts.length > 0 ? parts.join(" · ") : tr("smartui.all_items");
}

/**
 * Combines native smart presets with legacy `Saved` searches for Quick Jump.
 * Drops lossy `local:migrated-*` projections whenever the raw `saved` list is present so prepending
 * new saved searches or using duplicate names always opens the exact original `Saved` record.
 */
export function mergeQuickJumpSmartPresets(
  storePresets: readonly SmartFolderPreset[],
  saved: readonly Saved[],
): {
  readonly combined: readonly SmartFolderPreset[];
  readonly savedById: ReadonlyMap<string, Saved>;
} {
  const savedById = new Map<string, Saved>();
  const combined: SmartFolderPreset[] = saved.length > 0
    ? storePresets.filter((p) => !p.id.startsWith("local:migrated-"))
    : [...storePresets];
  saved.forEach((s, idx) => {
    const id = `saved:${idx}`;
    savedById.set(id, s);
    combined.push({
      id,
      name: s.name,
      origin: "local",
      supported: true,
      query: createCollectionQuery({ kind: "all" }, { searchText: s.query, colorFamily: s.color }),
    });
  });
  return { combined, savedById };
}
