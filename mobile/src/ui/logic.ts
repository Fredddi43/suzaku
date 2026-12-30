// Pure browse logic: filter chips, sorting, columns, optimistic edits and the pairing rule.
// No NitroUI imports, so `node --test` covers exactly what the app runs.

import { tr, type TranslationKey } from "../i18n/core.ts";
import {
  DEFAULT_SERVER_URL,
  FAVOURITE_TAG,
  type MediaKind,
  type PairingTicket,
  type PhoenixFolder,
  type PhoenixItem,
} from "./protocol.ts";
import type {
  CollectionSort,
  RatingFilter,
  ShapeFilter,
  SortDirection,
  SortKey,
  StudioPreferences,
  ThemeChoice,
} from "./studioContracts.ts";
import { tagHierarchyIndex, type TagParentsMap } from "./tagHierarchy.ts";

export type FilterId = "all" | "images" | "videos" | "topRated" | "favourites" | "unseen" | "untagged" | "rated4";
export type SortId = "manual" | "newest" | "name" | "rating" | "size" | "oldest" | "random";

export const FILTERS: readonly { readonly id: FilterId }[] = [
  { id: "all" },
  { id: "images" },
  { id: "videos" },
  { id: "rated4" },
  { id: "unseen" },
  { id: "untagged" },
  { id: "favourites" },
];

export const SORTS: readonly { readonly id: SortId }[] = [
  { id: "newest" },
  { id: "name" },
  { id: "rating" },
  { id: "size" },
  { id: "oldest" },
  { id: "random" },
  { id: "manual" },
];

export const MIN_COLUMNS = 2;
export const MAX_COLUMNS = 5;
export const DEFAULT_COLUMNS = 4;
export const MIN_COMPACT_COLUMNS = 2;
export const MAX_COMPACT_COLUMNS = 5;
export const DEFAULT_COMPACT_COLUMNS = 3;
export const MIN_WIDE_COLUMNS = 3;
export const MAX_WIDE_COLUMNS = 8;
export const DEFAULT_WIDE_COLUMNS = 5;
export const TOP_RATED_MIN_STAR = 4;

export function clampColumns(value: number): number {
  if (!Number.isFinite(value)) return DEFAULT_COLUMNS;
  return Math.min(MAX_COLUMNS, Math.max(MIN_COLUMNS, Math.round(value)));
}

export function clampCompactColumns(value: number): number {
  if (!Number.isFinite(value)) return DEFAULT_COMPACT_COLUMNS;
  return Math.min(MAX_COMPACT_COLUMNS, Math.max(MIN_COMPACT_COLUMNS, Math.round(value)));
}

export function clampWideColumns(value: number): number {
  if (!Number.isFinite(value)) return DEFAULT_WIDE_COLUMNS;
  return Math.min(MAX_WIDE_COLUMNS, Math.max(MIN_WIDE_COLUMNS, Math.round(value)));
}

/** `label` is the English text; screens show `labelKey`. */
export const SORT_KEYS: readonly { readonly key: SortKey; readonly label: string; readonly labelKey: TranslationKey }[] = [
  { key: "manual", label: "Manual Order", labelKey: "display.sort_manual_order" },
  { key: "created", label: "Date Created", labelKey: "display.sort_date_created" },
  { key: "modified", label: "Date Modified", labelKey: "display.sort_date_modified" },
  { key: "name", label: "Name", labelKey: "sort.name" },
  { key: "size", label: "File Size", labelKey: "display.sort_file_size" },
  { key: "rating", label: "Rating", labelKey: "sort.rating" },
  { key: "random", label: "Random", labelKey: "sort.random" },
];

export function defaultDirectionForSort(key: SortKey): SortDirection {
  return key === "manual" || key === "name" || key === "random" ? "asc" : "desc";
}

/** Migrates a legacy SortId into the independent CollectionSort model. */
export function sortFromLegacy(sort: SortId, seed?: number): CollectionSort {
  switch (sort) {
    case "manual": return { key: "manual", direction: "asc" };
    case "newest": return { key: "created", direction: "desc" };
    case "oldest": return { key: "created", direction: "asc" };
    case "name": return { key: "name", direction: "asc" };
    case "size": return { key: "size", direction: "desc" };
    case "rating": return { key: "rating", direction: "desc" };
    case "random": return seed !== undefined ? { key: "random", direction: "asc", seed } : { key: "random", direction: "asc" };
  }
}

/** Projects a CollectionSort back to the nearest legacy SortId for older consumers. */
export function legacySortFrom(sort: CollectionSort): SortId {
  switch (sort.key) {
    case "manual": return "manual";
    case "created": return sort.direction === "asc" ? "oldest" : "newest";
    case "modified": return sort.direction === "asc" ? "oldest" : "newest";
    case "name": return "name";
    case "size": return "size";
    case "rating": return "rating";
    case "random": return "random";
  }
}


/** Panoramic (w/h >= 2.0) is a narrower alternative to landscape; landscape matches any w > h. */
export function matchesShape(item: PhoenixItem, shape: ShapeFilter): boolean {
  if (!item.width || !item.height || item.width <= 0 || item.height <= 0) return false;
  switch (shape) {
    case "portrait": return item.width < item.height;
    case "square": return item.width === item.height;
    case "landscape": return item.width > item.height;
    case "panoramic": return item.width / item.height >= 2.0;
  }
}

export function matchesRating(item: PhoenixItem, rating: RatingFilter): boolean {
  switch (rating.mode) {
    case "any": return true;
    case "min": return item.star >= rating.stars;
    case "exact": return item.star === rating.stars;
  }
}

export function nextSort(sort: SortId): SortId {
  const index = SORTS.findIndex((entry) => entry.id === sort);
  const next = SORTS[(index + 1) % SORTS.length];
  return next === undefined ? "newest" : next.id;
}

export function isFavourite(item: PhoenixItem): boolean {
  return item.favourite ?? item.tags.includes(FAVOURITE_TAG);
}

export function matchesFilter(item: PhoenixItem, filter: FilterId): boolean {
  switch (filter) {
    case "all":
      return true;
    case "images":
      return item.kind === "image" || item.kind === "animated_image";
    case "videos":
      return item.kind === "video";
    case "unseen": return !item.seen;
    case "untagged": return item.tags.length === 0;
    case "rated4":
    case "topRated":
      return item.star >= TOP_RATED_MIN_STAR;
    case "favourites":
      return isFavourite(item);
  }
}

/** Case-insensitive match over name, extension, tags and notes; every word must match. */
export function matchesQuery(item: PhoenixItem, query: string): boolean {
  const words = query.toLowerCase().split(/\s+/).filter((word) => word !== "");
  if (words.length === 0) return true;
  const haystack = [item.name, item.url, item.annotation, ...item.tags].join(" ").toLowerCase();
  return words.every((word) => haystack.includes(word));
}

export function archiveBoundary(stamp:number, oldest:boolean) {
  const day = new Date(stamp);
  return new Date(day.getFullYear(), day.getMonth() + (oldest ? 0 : 1), 1).getTime();
}

export interface BrowseOptions {
  readonly archiveMonth?: number;
  readonly constraints?: import("./catalog.ts").Constraints;
  readonly matches?: (item: PhoenixItem) => boolean;
  readonly filter?: FilterId;
  readonly sort?: SortId;
  readonly sortSpec?: CollectionSort;
  readonly query?: string;
  readonly orientation?: Orientation | null;
  readonly shape?: ShapeFilter | null;
  readonly rating?: RatingFilter;
  readonly colorFamily?: ColorFamily | null;
  readonly tags?: readonly string[];
  readonly tagFilter?: TagFilter;
  /** Compact child -> parent tag graph for recursive tag matching. */
  readonly tagParents?: TagParentsMap;
  /** File extensions (lower-case, no dot); an item matches when its extension is listed. */
  readonly formats?: readonly string[];
  readonly minRating?: number;
  readonly kind?: MediaKind;
  readonly kinds?: readonly MediaKind[];
  readonly favourite?: boolean;
  readonly unseenOnly?: boolean;
  readonly dateFromMs?: number;
  readonly dateToMs?: number;
  readonly includeSubfolders?: boolean;
  readonly folderId?: string | null;
  /** Pre-resolved recursive folder scope used by search/browse filtering and reconciliation. */
  readonly folderIds?: ReadonlySet<string>;
}

/** Case-insensitive natural order ("set 2" before "set 10") without `Intl`, which Hermes may lack. */
export function naturalCompare(a: string, b: string): number {
  const left = a.toLowerCase().match(/\d+|\D+/g) ?? [];
  const right = b.toLowerCase().match(/\d+|\D+/g) ?? [];
  const count = Math.min(left.length, right.length);
  for (let i = 0; i < count; i += 1) {
    const x = left[i] ?? "";
    const y = right[i] ?? "";
    if (x === y) continue;
    const bothNumbers = /^\d/.test(x) && /^\d/.test(y);
    if (bothNumbers) return Number(x) - Number(y) || (x < y ? -1 : 1);
    return x < y ? -1 : 1;
  }
  return left.length - right.length;
}

export function compareItemsBySort(
  a: PhoenixItem,
  b: PhoenixItem,
  sort: CollectionSort,
  folderId?: string | null,
): number {
  const dir = sort.direction === "asc" ? 1 : -1;
  const createdA = a.createdAt ?? a.modifiedAt ?? 0;
  const createdB = b.createdAt ?? b.modifiedAt ?? 0;
  // As stored in the catalog's `modified` column: no fallback to the creation time.
  const modifiedA = a.modifiedAt ?? 0;
  const modifiedB = b.modifiedAt ?? 0;
  const tie = () => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
  switch (sort.key) {
    case "manual": {
      if (folderId) {
        const rawA = a.folderPositions?.[folderId];
        const rawB = b.folderPositions?.[folderId];
        const idxA = rawA !== undefined ? rawA : a.folders.indexOf(folderId);
        const idxB = rawB !== undefined ? rawB : b.folders.indexOf(folderId);
        const posA = rawA !== undefined || idxA >= 0 ? idxA : Number.MAX_SAFE_INTEGER;
        const posB = rawB !== undefined || idxB >= 0 ? idxB : Number.MAX_SAFE_INTEGER;
        return (posA - posB) * dir || tie() * dir;
      }
      return (createdA - createdB) * dir || (sort.direction === "asc" ? -tie() : tie());
    }
    case "created":
      return (createdA - createdB) * dir || (sort.direction === "asc" ? -tie() : tie());
    // An ascending order is its descending index read backwards, tie-breaks included (catalog.ts).
    case "modified":
      return (modifiedA - modifiedB) * dir || tie() * -dir;
    case "name":
      // `name DESC,id DESC`: the name index read backwards.
      return naturalCompare(a.name, b.name) * dir || tie() * dir;
    case "size":
      return (a.size - b.size) * dir || tie() * -dir;
    case "rating":
      return ((a.star - b.star) || (createdA - createdB)) * dir || tie() * -dir;
    case "random": {
      const ka = shuffleKey(a.id, sort.seed);
      const kb = shuffleKey(b.id, sort.seed);
      // Unseeded, descending reads the shuffled index backwards; a seeded order sorts with id ascending.
      const seeded = sort.seed !== undefined && Number.isFinite(sort.seed);
      return (ka - kb) * dir || (!seeded && sort.direction === "desc" ? -tie() : tie());
    }
  }
}

export function compareItems(a: PhoenixItem, b: PhoenixItem, sort: SortId, folderId?: string | null): number {
  const timeA = a.createdAt ?? a.modifiedAt ?? 0;
  const timeB = b.createdAt ?? b.modifiedAt ?? 0;
  switch (sort) {
    case "manual":
      return compareItemsBySort(a, b, { key: "manual", direction: "asc" }, folderId);
    case "oldest": return timeA - timeB || naturalCompare(a.name, b.name);
    case "random": return shuffleKey(a.id) - shuffleKey(b.id) || naturalCompare(a.id, b.id);
    case "newest":
      return timeB - timeA || naturalCompare(a.name, b.name);
    case "name":
      return naturalCompare(a.name, b.name);
    case "rating":
      return b.star - a.star || timeB - timeA;
    case "size":
      return b.size - a.size || naturalCompare(a.name, b.name);
  }
}

/** Filters then sorts; never mutates its input. */
export function browseItems(
  items: readonly PhoenixItem[],
  options: BrowseOptions = {},
): PhoenixItem[] {
  const matched = items.filter((item) => matchesBrowse(item, options));
  const manualFolder = options.folderId && !options.includeSubfolders ? options.folderId : null;
  if (options.sortSpec) {
    const spec = options.sortSpec;
    return matched.sort((a, b) => compareItemsBySort(a, b, spec, manualFolder));
  }
  return matched.sort((a, b) => compareItems(a, b, options.sort ?? "newest", manualFolder));
}

/** Rows of `columns` items for the single-column `List`. */
export function chunkRows<T>(items: readonly T[], columns: number): T[][] {
  const size = Math.max(1, Math.floor(columns));
  const rows: T[][] = [];
  for (let i = 0; i < items.length; i += size) rows.push(items.slice(i, i + size));
  return rows;
}

/* ---------------------------------------------------------------------------------------
 * Optimistic edits (pure; the store persists them with POST /api/item/update when live)
 * ------------------------------------------------------------------------------------- */

export function withStar(item: PhoenixItem, star: number): PhoenixItem {
  const clamped = Math.min(5, Math.max(0, Math.round(star)));
  return { ...item, star: clamped };
}

/** Adds a trimmed tag once (case-insensitive); returns the same item when nothing changes. */
export function withTag(item: PhoenixItem, tag: string): PhoenixItem {
  const name = tag.trim();
  if (name === "") return item;
  const lower = name.toLowerCase();
  if (item.tags.some((existing) => existing.toLowerCase() === lower)) return item;
  return { ...item, tags: [...item.tags, name] };
}

/* ---------------------------------------------------------------------------------------
 * Connection settings + pairing
 * ------------------------------------------------------------------------------------- */

export interface ConnectionSettings {
  readonly serverUrl: string;
  readonly bearerToken: string;
  readonly demoMode: boolean;
}

export function defaultSettings(): ConnectionSettings {
  return { serverUrl: DEFAULT_SERVER_URL, bearerToken: "", demoMode: true };
}

/**
 * Applies a confirmed pairing ticket to the settings. The bearer token is ALWAYS overwritten
 * with the ticket's token (or empty), so a tokenless link can never send a previously stored
 * token to a different host.
 */
export function pairingSettings(
  settings: ConnectionSettings,
  ticket: PairingTicket,
): ConnectionSettings {
  return { ...settings, serverUrl: ticket.url, bearerToken: ticket.token ?? "", demoMode: false };
}


export type Orientation = "portrait" | "landscape" | "square";
/** Legacy two-way layout key, kept so stored preferences and old callers keep working. */
export type GridLayout = "square" | "natural";

/* ---------------------------------------------------------------------------------------
 * Display options (persisted): view type, density, thumbnail crop and card captions
 * ------------------------------------------------------------------------------------- */

export type DisplayMode = "justified" | "uniform" | "masonry" | "list";
export type ThumbnailAspect = "tall" | "square" | "portrait" | "fit";

export const DISPLAY_MODES: readonly { readonly id: DisplayMode; readonly label: string; readonly labelKey: TranslationKey }[] = [
  { id: "justified", label: "Justified", labelKey: "layout.justified" },
  { id: "uniform", label: "Uniform", labelKey: "display.uniform" },
  { id: "masonry", label: "Masonry", labelKey: "display.masonry" },
  { id: "list", label: "List", labelKey: "layout.list" },
];

/** Ratios such as `2:3` have no `labelKey`: they read the same in every language. */
export const THUMBNAIL_ASPECTS: readonly { readonly id: ThumbnailAspect; readonly label: string; readonly labelKey?: TranslationKey }[] = [
  { id: "tall", label: "2:3" },
  { id: "square", label: "1:1" },
  { id: "portrait", label: "4:5" },
  { id: "fit", label: "Fit", labelKey: "display.fit" },
];

export interface DisplayPrefs {
  readonly displayMode: DisplayMode;
  readonly columns: number;
  readonly thumbnailAspect: ThumbnailAspect;
  readonly showFilenames: boolean;
  readonly showMetadata: boolean;
  readonly showBadges: boolean;
  readonly showSubfoldersStrip: boolean;
  readonly sort: SortId;
}

export const DEFAULT_DISPLAY_PREFS: DisplayPrefs = {
  displayMode: "uniform",
  columns: DEFAULT_COLUMNS,
  thumbnailAspect: "tall",
  showFilenames: false,
  showMetadata: false,
  showBadges: true,
  showSubfoldersStrip: true,
  sort: "newest",
};

/** Maps the legacy `gridLayout` key (`natural` / `square`) to a display mode. */
export function displayModeFromLegacy(layout: string | undefined): DisplayMode {
  return layout === "natural" ? "justified" : "uniform";
}

/** The legacy layout key a display mode corresponds to (written alongside the new key). */
export function legacyLayoutFor(mode: DisplayMode): GridLayout {
  return mode === "justified" || mode === "masonry" ? "natural" : "square";
}

const parseBool = (value: string | undefined, fallback: boolean): boolean =>
  value === "true" || value === "1" ? true : value === "false" || value === "0" ? false : fallback;

/**
 * Reads display preferences from any string store. Old installs only have `gridLayout`
 * (`natural` becomes `justified`, `square` becomes `uniform`); unknown values fall back to the
 * defaults and the column count is clamped to 2..5.
 */
export function parseDisplayPrefs(read: (key: string) => string | undefined): DisplayPrefs {
  const d = DEFAULT_DISPLAY_PREFS;
  const mode = read("displayMode");
  const aspect = read("thumbnailAspect");
  const columns = read("columns");
  return {
    displayMode: DISPLAY_MODES.find((entry) => entry.id === mode)?.id ?? displayModeFromLegacy(read("gridLayout")),
    columns: columns === undefined ? d.columns : clampColumns(Number(columns)),
    thumbnailAspect: THUMBNAIL_ASPECTS.find((entry) => entry.id === aspect)?.id ?? d.thumbnailAspect,
    showFilenames: parseBool(read("showFilenames"), d.showFilenames),
    showMetadata: parseBool(read("showMetadata"), d.showMetadata),
    showBadges: parseBool(read("showBadges"), d.showBadges),
    showSubfoldersStrip: parseBool(read("showSubfoldersStrip"), d.showSubfoldersStrip),
    sort: SORTS.find((entry) => entry.id === read("sort"))?.id ?? d.sort,
  };
}

/** The key/value pairs `parseDisplayPrefs` reads back (plus the legacy `gridLayout`). */
export function serializeDisplayPrefs(prefs: DisplayPrefs): Record<string, string> {
  return {
    displayMode: prefs.displayMode,
    gridLayout: legacyLayoutFor(prefs.displayMode),
    columns: String(clampColumns(prefs.columns)),
    thumbnailAspect: prefs.thumbnailAspect,
    showFilenames: String(prefs.showFilenames),
    showMetadata: String(prefs.showMetadata),
    showBadges: String(prefs.showBadges),
    showSubfoldersStrip: String(prefs.showSubfoldersStrip),
    sort: prefs.sort,
  };
}

/* ---------------------------------------------------------------------------------------
 * Studio preferences (new profiles default to Justified, 3 compact / 5 wide columns,
 * migrating existing `uniform` profiles cleanly without discarding user choices).
 * ------------------------------------------------------------------------------------- */

export const STUDIO_PREFS_KEY = "studio/prefs/v1";
const VALID_SCHEMES: readonly ThemeChoice[] = ["system", "dark", "light"];
const VALID_VIDEO_RATES = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2];

export const DEFAULT_STUDIO_PREFS: StudioPreferences = {
  scheme: "system",
  displayMode: "justified",
  compactColumns: DEFAULT_COMPACT_COLUMNS,
  wideColumns: DEFAULT_WIDE_COLUMNS,
  aspect: "square",
  showNames: false,
  showMeta: false,
  showExtension: false,
  showBadges: true,
  includeSubfolders: true,
  showSubfolderStrip: true,
  filmstripOpen: undefined,
  videoAutoplay: true,
  videoMuted: true,
  videoLoop: true,
  videoRate: 1,
  viewerSwipeRtl: false,
  stripLocationOnShare: false,
  wideSidebarCollapsed: false,
};

function clampVideoRate(rate: unknown): number {
  if (typeof rate !== "number" || !Number.isFinite(rate)) return 1;
  let best = 1;
  let dist = Infinity;
  for (const candidate of VALID_VIDEO_RATES) {
    const d = Math.abs(candidate - rate);
    if (d < dist) { dist = d; best = candidate; }
  }
  return best;
}

/**
 * Parses `StudioPreferences` from any string key-value store.
 * - Fresh installs (no `studio/prefs/v1` and no legacy display keys) default to Justified,
 *   3 compact / 5 wide columns, square grid aspect.
 * - Existing installs migrate legacy `displayMode` (including `"uniform"`), `gridLayout`,
 *   `columns`, `thumbnailAspect`, and card toggles cleanly.
 */
export function parseStudioPrefs(read: (key: string) => string | undefined): StudioPreferences {
  const d = DEFAULT_STUDIO_PREFS;
  const raw = read(STUDIO_PREFS_KEY);
  if (raw !== undefined) {
    try {
      const p = JSON.parse(raw) as Record<string, unknown>;
      if (p && typeof p === "object" && !Array.isArray(p)) {
        const mode = DISPLAY_MODES.find((e) => e.id === p.displayMode)?.id ?? d.displayMode;
        const aspect = THUMBNAIL_ASPECTS.find((e) => e.id === p.aspect)?.id ?? d.aspect;
        const scheme = VALID_SCHEMES.includes(p.scheme as ThemeChoice) ? (p.scheme as ThemeChoice) : d.scheme;
        return {
          scheme,
          displayMode: mode,
          compactColumns: typeof p.compactColumns === "number" ? clampCompactColumns(p.compactColumns) : d.compactColumns,
          wideColumns: typeof p.wideColumns === "number" ? clampWideColumns(p.wideColumns) : d.wideColumns,
          aspect,
          showNames: typeof p.showNames === "boolean" ? p.showNames : d.showNames,
          showMeta: typeof p.showMeta === "boolean" ? p.showMeta : d.showMeta,
          showExtension: typeof p.showExtension === "boolean" ? p.showExtension : d.showExtension,
          showBadges: typeof p.showBadges === "boolean" ? p.showBadges : d.showBadges,
          includeSubfolders: typeof p.includeSubfolders === "boolean" ? p.includeSubfolders : d.includeSubfolders,
          showSubfolderStrip: typeof p.showSubfolderStrip === "boolean" ? p.showSubfolderStrip : d.showSubfolderStrip,
          filmstripOpen: typeof p.filmstripOpen === "boolean" ? p.filmstripOpen : undefined,
          videoAutoplay: typeof p.videoAutoplay === "boolean" ? p.videoAutoplay : d.videoAutoplay,
          videoMuted: typeof p.videoMuted === "boolean" ? p.videoMuted : d.videoMuted,
          videoLoop: typeof p.videoLoop === "boolean" ? p.videoLoop : d.videoLoop,
          videoRate: clampVideoRate(p.videoRate),
          viewerSwipeRtl: typeof p.viewerSwipeRtl === "boolean" ? p.viewerSwipeRtl : d.viewerSwipeRtl,
          stripLocationOnShare: typeof p.stripLocationOnShare === "boolean" ? p.stripLocationOnShare : d.stripLocationOnShare,
          wideSidebarCollapsed: typeof p.wideSidebarCollapsed === "boolean" ? p.wideSidebarCollapsed : d.wideSidebarCollapsed,
        };
      }
    } catch { /* fall through to legacy migration or defaults */ }
  }
  const hasLegacy =
    read("displayMode") !== undefined ||
    read("gridLayout") !== undefined ||
    read("columns") !== undefined ||
    read("thumbnailAspect") !== undefined ||
    read("showFilenames") !== undefined ||
    read("showMetadata") !== undefined ||
    read("showBadges") !== undefined ||
    read("showSubfoldersStrip") !== undefined;
  if (!hasLegacy) return d;
  const legacy = parseDisplayPrefs(read);
  return {
    ...d,
    displayMode: legacy.displayMode,
    compactColumns: clampCompactColumns(legacy.columns),
    wideColumns: clampWideColumns(Math.max(DEFAULT_WIDE_COLUMNS, legacy.columns + 1)),
    aspect: legacy.thumbnailAspect,
    showNames: legacy.showFilenames,
    showMeta: legacy.showMetadata,
    showBadges: legacy.showBadges,
    showSubfolderStrip: legacy.showSubfoldersStrip,
  };
}

export function serializeStudioPrefs(prefs: StudioPreferences): string {
  return JSON.stringify({
    scheme: VALID_SCHEMES.includes(prefs.scheme) ? prefs.scheme : "system",
    displayMode: DISPLAY_MODES.find((e) => e.id === prefs.displayMode)?.id ?? "justified",
    compactColumns: clampCompactColumns(prefs.compactColumns),
    wideColumns: clampWideColumns(prefs.wideColumns),
    aspect: THUMBNAIL_ASPECTS.find((e) => e.id === prefs.aspect)?.id ?? "square",
    showNames: !!prefs.showNames,
    showMeta: !!prefs.showMeta,
    showExtension: !!prefs.showExtension,
    showBadges: !!prefs.showBadges,
    includeSubfolders: !!prefs.includeSubfolders,
    showSubfolderStrip: !!prefs.showSubfolderStrip,
    ...(typeof prefs.filmstripOpen === "boolean" ? { filmstripOpen: prefs.filmstripOpen } : {}),
    videoAutoplay: !!prefs.videoAutoplay,
    videoMuted: !!prefs.videoMuted,
    videoLoop: !!prefs.videoLoop,
    videoRate: clampVideoRate(prefs.videoRate),
    viewerSwipeRtl: !!prefs.viewerSwipeRtl,
    stripLocationOnShare: !!prefs.stripLocationOnShare,
    wideSidebarCollapsed: !!prefs.wideSidebarCollapsed,
  });
}

/* ---------------------------------------------------------------------------------------
 * Multi-tag filter: include / exclude, AND / OR
 * ------------------------------------------------------------------------------------- */

export type TagMatchRule = "and" | "or";
export interface TagFilter {
  readonly include: readonly string[];
  readonly exclude: readonly string[];
  readonly rule: TagMatchRule;
  /** Additional tags that must ALL match (AND) even when `rule === "or"`, preserving exact characters (e.g. quotes). */
  readonly required?: readonly string[];
  /** Tags that must match directly without descendant expansion (`exact_tag:`). */
  readonly exactInclude?: readonly string[];
  /** Tags that must not match directly (`-exact_tag:`, descendants allowed). */
  readonly exactExclude?: readonly string[];
}
export const EMPTY_TAG_FILTER: TagFilter = { include: [], exclude: [], rule: "and" };

export function tagFilterActive(filter: TagFilter): boolean {
  return (
    filter.include.length > 0 ||
    filter.exclude.length > 0 ||
    (filter.required?.length ?? 0) > 0 ||
    (filter.exactInclude?.length ?? 0) > 0 ||
    (filter.exactExclude?.length ?? 0) > 0
  );
}

/**
 * Included tags must match all (`and`) or any (`or`) of the item's tags; any `required` tags must
 * all match; excluded tags must match none of them. Comparison is case-insensitive and expands
 * parent tags recursively via `tagParents` unless specified in `exactInclude` / `exactExclude`.
 */
export function matchesTagFilter(
  item: PhoenixItem,
  filter: TagFilter,
  tagParents?: TagParentsMap,
): boolean {
  const own = new Set(item.tags.map((tag) => tag.toLowerCase()));
  const hierarchy = tagHierarchyIndex(tagParents);
  const hasExact = (tag: string) => own.has(tag.toLowerCase());
  const hasRecursive = (tag: string) => {
    for (const candidate of hierarchy.descendants(tag)) {
      if (own.has(candidate)) return true;
    }
    return false;
  };
  if (filter.exclude.some(hasRecursive)) return false;
  if (filter.exactExclude && filter.exactExclude.some(hasExact)) return false;
  if (filter.exactInclude && !filter.exactInclude.every(hasExact)) return false;
  if (filter.required && !filter.required.every(hasRecursive)) return false;
  if (filter.include.length === 0) return true;
  return filter.rule === "or" ? filter.include.some(hasRecursive) : filter.include.every(hasRecursive);
}

/** Cycles a tag through off → include → exclude → off. Case-insensitive; returns a new filter. */
export function cycleTag(filter: TagFilter, tag: string, mode: "include" | "exclude"): TagFilter {
  const lower = tag.toLowerCase();
  const without = (list: readonly string[]) => list.filter((entry) => entry.toLowerCase() !== lower);
  const inInclude = filter.include.some((entry) => entry.toLowerCase() === lower);
  const inExclude = filter.exclude.some((entry) => entry.toLowerCase() === lower);
  if (mode === "include") {
    return inInclude ? { ...filter, include: without(filter.include) } : { ...filter, include: [...without(filter.include), tag], exclude: without(filter.exclude) };
  }
  return inExclude ? { ...filter, exclude: without(filter.exclude) } : { ...filter, exclude: [...without(filter.exclude), tag], include: without(filter.include) };
}

/**
 * Adds `tag` to the include list (case-insensitive, never twice) and drops it from the exclude
 * list. Tapping a tag anywhere (Info, Popular Tags) lands here, so the wall shows `#tag ×`.
 */
export function includeTag(filter: TagFilter, tag: string): TagFilter {
  const name = tag.trim();
  if (name === "") return filter;
  const lower = name.toLowerCase();
  const same = (entry: string) => entry.toLowerCase() === lower;
  if (filter.include.some(same) && !filter.exclude.some(same)) return filter;
  return {
    ...filter,
    include: filter.include.some(same) ? filter.include : [...filter.include, name],
    exclude: filter.exclude.filter((entry) => !same(entry)),
  };
}

/** File formats (extensions) with item counts over `items`, most used first. */
export function formatCounts(items: readonly PhoenixItem[]): { readonly ext: string; readonly count: number }[] {
  const counts = new Map<string, number>();
  for (const item of items) {
    const ext = item.ext.toLowerCase();
    if (ext !== "") counts.set(ext, (counts.get(ext) ?? 0) + 1);
  }
  return [...counts.entries()].map(([ext, count]) => ({ ext, count })).sort((a, b) => b.count - a.count || naturalCompare(a.ext, b.ext));
}

/** Tags with deduplicated subtree item counts over `items`, most used first (the favourites marker is not a tag). */
export function tagCounts(
  items: readonly PhoenixItem[],
  tagParents?: TagParentsMap,
): { readonly tag: string; readonly count: number }[] {
  const hierarchy = tagHierarchyIndex(tagParents);
  const counts = new Map<string, { tag: string; count: number }>();
  for (const item of items) {
    const seenForItem = new Set<string>();
    for (const tag of item.tags) {
      if (tag === FAVOURITE_TAG) continue;
      const key = tag.toLowerCase();
      if (!key || key === FAVOURITE_TAG) continue;
      if (!seenForItem.has(key)) {
        seenForItem.add(key);
        const entry = counts.get(key);
        if (entry === undefined) counts.set(key, { tag: hierarchy.canonicalName.get(key) ?? tag, count: 1 });
        else entry.count += 1;
      }
      if (!hierarchy.empty) {
        for (const anc of hierarchy.ancestors(key)) {
          if (anc === FAVOURITE_TAG || seenForItem.has(anc)) continue;
          seenForItem.add(anc);
          const entry = counts.get(anc);
          if (entry === undefined) counts.set(anc, { tag: hierarchy.canonicalName.get(anc) ?? anc, count: 1 });
          else entry.count += 1;
        }
      }
    }
  }
  return [...counts.values()].sort((a, b) => b.count - a.count || naturalCompare(a.tag, b.tag));
}
export type ColorFamily = "red" | "orange" | "yellow" | "green" | "cyan" | "blue" | "purple" | "pink" | "neutral";
export function colorFamilyFor([r, g, b]: readonly [number, number, number]): ColorFamily {
  const hi = Math.max(r, g, b), span = hi - Math.min(r, g, b);
  if (span < 24 || hi < 28) return "neutral";
  let hue = hi === r ? (g - b) / span : hi === g ? 2 + (b - r) / span : 4 + (r - g) / span;
  hue = (hue * 60 + 360) % 360;
  if (hue < 15 || hue >= 345) return "red";
  if (hue < 45) return "orange";
  if (hue < 70) return "yellow";
  if (hue < 160) return "green";
  if (hue < 200) return "cyan";
  if (hue < 255) return "blue";
  return hue < 295 ? "purple" : "pink";
}

// A stable shuffle keeps virtualized pages in the same order while scrolling.
export function shuffleKey(id: string, seed?: number): number {
  let key = 2166136261;
  if (seed !== undefined && Number.isFinite(seed)) {
    key = Math.imul(key ^ (seed >>> 0), 16777619);
  }
  for (let i = 0; i < id.length; i++) key = Math.imul(key ^ id.charCodeAt(i), 16777619);
  return Math.imul(key ^ (key >>> 16), 2246822507) >>> 0;
}

/** Resolves a folder plus all descendant folder IDs when `recursive` is true. */
export function descendantFolderIds(
  folders: readonly PhoenixFolder[],
  folderId: string,
  recursive = true,
): ReadonlySet<string> {
  if (!recursive) return new Set([folderId]);
  const children = new Map<string, string[]>();
  for (const folder of folders) {
    if (folder.parentId === null) continue;
    const list = children.get(folder.parentId);
    if (list) list.push(folder.id);
    else children.set(folder.parentId, [folder.id]);
  }
  const scope = new Set<string>();
  const pending = [folderId];
  while (pending.length) {
    const id = pending.pop()!;
    if (scope.has(id)) continue;
    scope.add(id);
    for (const child of children.get(id) ?? []) pending.push(child);
  }
  return scope;
}

export function matchesBrowse(item: PhoenixItem, opts: BrowseOptions, folderIds?: ReadonlySet<string>): boolean {
  if (opts.archiveMonth) {
    const oldest = opts.sortSpec ? opts.sortSpec.key === "created" && opts.sortSpec.direction === "asc" : opts.sort === "oldest";
    const time = item.createdAt ?? item.modifiedAt ?? 0;
    if ((time >= archiveBoundary(opts.archiveMonth, oldest)) !== oldest) return false;
  }
  if (item.trashed || !matchesFilter(item, opts.filter ?? "all")) return false;
  const scopeIds = folderIds ?? opts.folderIds;
  if (scopeIds ? !item.folders.some(id => scopeIds.has(id)) : opts.folderId && !item.folders.includes(opts.folderId)) return false;
  if (opts.shape && !matchesShape(item, opts.shape)) return false;
  if (opts.orientation && !matchesShape(item, opts.orientation)) return false;
  if (opts.rating && !matchesRating(item, opts.rating)) return false;
  if (opts.kinds && opts.kinds.length > 0 && !opts.kinds.includes(item.kind)) return false;
  if (opts.unseenOnly && item.seen) return false;
  if (opts.dateFromMs !== undefined || opts.dateToMs !== undefined) {
    const time = item.createdAt ?? item.modifiedAt;
    if (time == null) return false;
    if (opts.dateFromMs !== undefined && time < opts.dateFromMs) return false;
    if (opts.dateToMs !== undefined && time > opts.dateToMs) return false;
  }
  const tagHierarchy = opts.tags?.length ? tagHierarchyIndex(opts.tagParents) : undefined;
  return (!opts.kind || item.kind === opts.kind) &&
    (opts.minRating === undefined || item.star >= opts.minRating) &&
    (opts.favourite === undefined || isFavourite(item) === opts.favourite) &&
    (!opts.tags || opts.tags.every(tag => {
      const descendants = tagHierarchy!.descendants(tag);
      return item.tags.some(t => descendants.has(t.toLowerCase()));
    })) &&
    (!opts.tagFilter || matchesTagFilter(item, opts.tagFilter, opts.tagParents)) &&
    (!opts.formats || opts.formats.length === 0 || opts.formats.includes(item.ext.toLowerCase())) &&
    (!opts.colorFamily || item.palettes.some(p => colorFamilyFor(p.color) === opts.colorFamily)) &&
    (!opts.query || matchesQuery(item, opts.query)) &&
    (!opts.matches || opts.matches(item));
}

// A directory is immutable for the lifetime of a published snapshot. Index once, then
// sort only the levels the user visits. Never scan the full directory on a tap or swipe.
interface FolderIndex {
  readonly byId: ReadonlyMap<string, PhoenixFolder>;
  readonly roots: readonly PhoenixFolder[];
  readonly children: ReadonlyMap<string | null, readonly PhoenixFolder[]>;
}
const directoryCache = new WeakMap<readonly PhoenixFolder[], FolderIndex>();

export function folderIndex(folders: readonly PhoenixFolder[]): FolderIndex {
  const cached = directoryCache.get(folders);
  if (cached) return cached;
  const byId = new Map(folders.map(folder => [folder.id, folder]));
  const children = new Map<string | null, PhoenixFolder[]>();
  const roots: PhoenixFolder[] = [];
  for (const folder of folders) {
    const parent = folder.parentId;
    if (parent === null || !byId.has(parent)) roots.push(folder);
    const group = children.get(parent);
    if (group) group.push(folder);
    else children.set(parent, [folder]);
  }
  const index = { byId, roots, children };
  directoryCache.set(folders, index);
  return index;
}

export function childFoldersOf(folders: readonly PhoenixFolder[], parentId: string | null): PhoenixFolder[] {
  const children = folderIndex(folders).children.get(parentId) ?? [];
  return [...children].sort((a, b) => naturalCompare(a.name, b.name));
}

export function breadcrumbFor(folders: readonly PhoenixFolder[], folderId: string): PhoenixFolder[] {
  const { byId } = folderIndex(folders);
  const chain: PhoenixFolder[] = [];
  const seen = new Set<string>();
  let folder = byId.get(folderId);
  while (folder && !seen.has(folder.id)) {
    chain.push(folder);
    seen.add(folder.id);
    folder = folder.parentId === null ? undefined : byId.get(folder.parentId);
  }
  return chain.reverse();
}

export interface DisambiguatedFolderChoice {
  readonly folder: PhoenixFolder;
  readonly label: string;
}

/**
 * Produces strictly unique, human-readable labels for `targetFolders`.
 * Folders with unique names keep their bare name; same-named folders (or names colliding with
 * `reservedLabels`, such as "Library root") expand with their parent path (`Parent / Folder`),
 * and identical sibling paths receive a stable numeric suffix so label -> folder ID lookup is exact.
 */
export function disambiguateFolderLabels(
  targetFolders: readonly PhoenixFolder[],
  allFolders: readonly PhoenixFolder[],
  reservedLabels?: ReadonlySet<string>,
): {
  readonly choices: readonly DisambiguatedFolderChoice[];
  readonly byLabel: ReadonlyMap<string, PhoenixFolder>;
} {
  const nameCounts = new Map<string, number>();
  for (const folder of targetFolders) {
    nameCounts.set(folder.name, (nameCounts.get(folder.name) ?? 0) + 1);
  }
  const chains = targetFolders.map((folder) => {
    const chain = breadcrumbFor(allFolders, folder.id);
    return chain.length > 0 ? chain.map((entry) => entry.name) : [folder.name];
  });
  const depths = targetFolders.map((folder, index) => {
    const collides = (nameCounts.get(folder.name) ?? 0) > 1 || (reservedLabels?.has(folder.name) ?? false);
    return collides ? Math.min(2, chains[index]!.length) : 1;
  });
  const labelAt = (index: number) => chains[index]!.slice(-depths[index]!).join(" / ");

  // Expand parent path depth whenever two labels still collide (up to full breadcrumb).
  let grew = true;
  while (grew) {
    grew = false;
    const seen = new Map<string, number[]>();
    for (let i = 0; i < targetFolders.length; i++) {
      const label = labelAt(i);
      const group = seen.get(label);
      if (group) group.push(i);
      else seen.set(label, [i]);
    }
    for (const [label, indices] of seen) {
      if (indices.length <= 1 && !reservedLabels?.has(label)) continue;
      for (const idx of indices) {
        if (depths[idx]! < chains[idx]!.length) {
          depths[idx] = depths[idx]! + 1;
          grew = true;
        }
      }
    }
  }

  const used = new Set<string>(reservedLabels ?? []);
  const choices: DisambiguatedFolderChoice[] = [];
  const byLabel = new Map<string, PhoenixFolder>();
  for (let i = 0; i < targetFolders.length; i++) {
    const folder = targetFolders[i]!;
    const base = labelAt(i);
    let label = base;
    if (used.has(label)) {
      let suffix = 2;
      while (used.has(`${base} (${suffix})`)) suffix++;
      label = `${base} (${suffix})`;
    }
    used.add(label);
    choices.push({ folder, label });
    byLabel.set(label, folder);
  }
  return { choices, byLabel };
}


export function folderSubtreeIds(folders: readonly PhoenixFolder[], folderId: string): Set<string> {
  const { children } = folderIndex(folders);
  const result = new Set<string>();
  const pending = [folderId];
  while (pending.length) {
    const next = pending.pop()!;
    if (result.has(next)) continue;
    result.add(next);
    for (const child of children.get(next) ?? []) pending.push(child.id);
  }
  return result;
}

export function itemsInFolder(items: readonly PhoenixItem[], folders: readonly PhoenixFolder[], folderId: string, includeSubfolders = false): PhoenixItem[] {
  const ids = includeSubfolders ? folderSubtreeIds(folders, folderId) : new Set([folderId]);
  return items.filter(item => !item.trashed && item.folders.some(id => ids.has(id)));
}

/** Keeps at most `max` items. Over the cap the OLDEST go, so the newest at the top of the grid never vanish. */
export function retainNewest(items: readonly PhoenixItem[], max: number): PhoenixItem[] {
  if (items.length <= max) return [...items];
  return [...items].sort((a, b) => compareItems(a, b, "newest") || a.id.localeCompare(b.id)).slice(0, max);
}

export interface InfoDraft { readonly name: string; readonly note: string; readonly url: string }
export interface InfoTouched { readonly name: boolean; readonly note: boolean; readonly url: boolean }
/** The Info-screen fields the user actually edited, as an update. Untouched fields are never submitted. */
export function editedFields(draft: InfoDraft, touched: InfoTouched, current: PhoenixItem): { name?: string; annotation?: string; url?: string } {
  const fields: { name?: string; annotation?: string; url?: string } = {};
  if (touched.name && draft.name.trim() !== "" && draft.name.trim() !== current.name) fields.name = draft.name.trim();
  if (touched.note && draft.note !== current.annotation) fields.annotation = draft.note;
  if (touched.url && draft.url.trim() !== current.url) fields.url = draft.url.trim();
  return fields;
}

/* ---------------------------------------------------------------------------------------
 * Wall helpers: sort pill text, folder covers, format spectrum
 * ------------------------------------------------------------------------------------- */

/** Short sort text for the bottom pill: `Date ↓`, `Date ↑`, `Name`, `Size`, `Rating`, `Random`. */
export function sortPillLabel(sort: SortId): string {
  switch (sort) {
    case "manual": return tr("sort.manual");
    case "newest": return tr("display.sort_date_descending");
    case "oldest": return tr("display.sort_date_ascending");
    case "name": return tr("sort.name");
    case "size": return tr("sort.size");
    case "rating": return tr("sort.rating");
    case "random": return tr("sort.random");
  }
}

export const AUDIO_EXTENSIONS: ReadonlySet<string> = new Set([
  "mp3", "wav", "flac", "ogg", "m4a", "aac", "opus", "wma",
]);

export function isAudioItem(item: Pick<PhoenixItem, "ext">): boolean {
  return AUDIO_EXTENSIONS.has(item.ext.trim().replace(/^\.+/, "").toLowerCase());
}

export function isPdfItem(item: Pick<PhoenixItem, "ext">): boolean {
  return item.ext.trim().replace(/^\.+/, "").toLowerCase() === "pdf";
}

export function clampPdfPage(page: number, pageCount: number): number {
  const total = Number.isFinite(pageCount) && pageCount >= 1 ? Math.trunc(pageCount) : 1;
  const target = Number.isFinite(page) ? Math.trunc(page) : 1;
  return Math.min(total, Math.max(1, target));
}

/** Deterministic acoustic waveform bar heights in `[0.18, 1.0]` seeded by item id and byte size. */
export function audioWaveformBars(id: string, size: number, barCount = 36): number[] {
  const count = Math.max(4, Math.min(80, Math.trunc(barCount)));
  let hash = 0x811c9dc5 ^ (Math.trunc(size) >>> 0);
  for (let i = 0; i < id.length; i += 1) {
    hash = Math.imul(hash ^ id.charCodeAt(i), 0x01000193) >>> 0;
  }
  const mid = (count - 1) / 2;
  const half = Math.max(1, count * 0.6);
  const bars: number[] = [];
  for (let i = 0; i < count; i += 1) {
    hash = (Math.imul(hash, 1664525) + 1013904223) >>> 0;
    const raw = hash / 0xffffffff;
    const dist = Math.abs(i - mid) / half;
    const edge = Math.max(0.35, 1 - dist * dist * 0.45);
    bars.push(Math.min(1, Math.max(0.18, 0.18 + raw * 0.82 * edge)));
  }
  return bars;
}

// A cover needs only its external ID. Do not wait for a delta containing the item body.
const coverDefaults: Omit<PhoenixItem,"id"> = { name:"",ext:"",kind:"image",size:0,width:0,height:0,
  star:0,tags:[],folders:[],url:"",annotation:"",palettes:[],favourite:false,seen:true };
export function thumbnailRecord(id: string): PhoenixItem { return { ...coverDefaults,id }; }

/** First loaded item of every folder, for cover thumbnails (a folder's own cover item wins). */
export function folderCovers(items: readonly PhoenixItem[], folders: readonly PhoenixFolder[]): Map<string, PhoenixItem> {
  const byId = new Map(items.map((item) => [item.id, item]));
  const covers = new Map<string, PhoenixItem>();
  for (const folder of folders) {
    const own = folder.coverItemId === undefined ? undefined : byId.get(folder.coverItemId);
    if (own !== undefined && !own.trashed) covers.set(folder.id, own);
    else if (!own && folder.coverItemId) covers.set(folder.id, thumbnailRecord(folder.coverItemId));
  }
  for (const item of items) {
    if (item.trashed) continue;
    for (const folderId of item.folders) if (!covers.has(folderId)) covers.set(folderId, item);
  }
  return covers;
}


/** Viewer preset zoom levels; double-tap jumps straight to the middle one. */
export const ZOOM_STEPS: readonly number[] = [1, 2.5, 4];
export const DOUBLE_TAP_ZOOM = 2.5;

/** The preset after `zoom`: the first step above it, wrapping back to 1 past the last. */
export function nextZoomStep(zoom: number, steps: readonly number[] = ZOOM_STEPS): number {
  return steps.find((step) => step > zoom + 0.01) ?? steps[0] ?? 1;
}

/** One density step per deliberate pinch. Ignore small translations and cancelled gestures. */
export function columnsAfterPinch(current: number, scale: number): number {
  if (!Number.isFinite(scale) || scale <= 0) return current;
  return clampColumns(current + (scale < 0.84 ? 1 : scale > 1.19 ? -1 : 0));
}
