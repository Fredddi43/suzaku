// Serializable CollectionQuery normalization, key generation, JS matching,
// SQLite BrowseOptions translation, wire ItemListQuery compilation and batch eligibility.
// Pure module (zero NitroUI imports) so `node --test` verifies exact JS <-> SQLite <-> wire parity.

import { tr } from "../../i18n/core.ts";
import {
  colorFamilyFor,
  compareItemsBySort,
  folderSubtreeIds,
  isFavourite,
  legacySortFrom,
  matchesRating,
  matchesShape,
  matchesTagFilter,
  naturalCompare,
  shuffleKey,
  type BrowseOptions,
  type ColorFamily,
  type TagFilter,
} from "../logic.ts";
import type { ItemListQuery, MediaKind, PhoenixFolder, PhoenixItem } from "../protocol.ts";
import { activeRefine, hasServerOnlyGpsOperator, resolveRefine, type FieldName, type Refine } from "../refine.ts";
import { compileSearch, tagToken } from "../search.ts";
import type {
  CollectionBase,
  CollectionQuery,
  CollectionSort,
  RatingFilter,
  SearchField,
  SmartFolderPreset,
} from "../studioContracts.ts";
import type { Scope } from "../batch.ts";
import type { TagParentsMap } from "../tagHierarchy.ts";

function exactTagDslToken(tag: string, negated = false): string {
  const value = /\s/.test(tag) ? '"' + tag.replaceAll('"', "") + '"' : tag;
  return (negated ? "-exact_tag:" : "exact_tag:") + value;
}

const SEARCH_FIELD_TO_REFINE: Record<SearchField, FieldName> = {
  name: "name",
  tags: "tags",
  notes: "notes",
  url: "url",
  extension: "extension",
  folderName: "folder_name",
  folderDescription: "folder_description",
  ocrText: "ocr_text",
};

/** Default sort per collection base (desktop parity). */
export function defaultSortForBase(base: CollectionBase): CollectionSort {
  switch (base.kind) {
    case "recent":
      return { key: "modified", direction: "desc" };
    case "all":
    case "unsorted":
    case "favorites":
    case "untagged":
    case "trash":
    case "folder":
    case "smart":
    case "search":
      return { key: "created", direction: "desc" };
  }
}

export function createCollectionQuery(
  base: CollectionBase,
  overrides: Partial<Omit<CollectionQuery, "base">> = {},
): CollectionQuery {
  return normalizeCollectionQuery({
    base,
    sort: overrides.sort ?? defaultSortForBase(base),
    ...overrides,
  });
}

function dedupeSorted(values: readonly string[] | undefined, lower = false): string[] | undefined {
  if (!values || values.length === 0) return undefined;
  const seen = new Map<string, string>();
  for (const raw of values) {
    const clean = raw.trim().replace(/^\.+/, "");
    if (!clean) continue;
    const key = clean.toLowerCase();
    if (!seen.has(key)) seen.set(key, lower ? key : clean);
  }
  if (seen.size === 0) return undefined;
  return [...seen.values()].sort((a, b) => naturalCompare(a, b));
}

function normalizeTagFilter(filter: TagFilter | undefined): TagFilter | undefined {
  if (!filter) return undefined;
  const exclude = dedupeSorted(filter.exclude) ?? [];
  const excludedLower = new Set(exclude.map((t) => t.toLowerCase()));
  const include = (dedupeSorted(filter.include) ?? []).filter((t) => !excludedLower.has(t.toLowerCase()));
  const required = (dedupeSorted(filter.required) ?? []).filter((t) => !excludedLower.has(t.toLowerCase()));
  const exactExclude = dedupeSorted(filter.exactExclude) ?? [];
  const exactExcludedLower = new Set(exactExclude.map((t) => t.toLowerCase()));
  const exactInclude = (dedupeSorted(filter.exactInclude) ?? []).filter(
    (t) => !excludedLower.has(t.toLowerCase()) && !exactExcludedLower.has(t.toLowerCase()),
  );
  if (
    include.length === 0 &&
    exclude.length === 0 &&
    required.length === 0 &&
    exactInclude.length === 0 &&
    exactExclude.length === 0
  ) {
    return undefined;
  }
  return {
    include,
    exclude,
    rule: filter.rule === "or" ? "or" : "and",
    ...(required.length > 0 ? { required } : {}),
    ...(exactInclude.length > 0 ? { exactInclude } : {}),
    ...(exactExclude.length > 0 ? { exactExclude } : {}),
  };
}

function normalizeRating(rating: RatingFilter | undefined): RatingFilter | undefined {
  if (!rating || rating.mode === "any") return undefined;
  return rating;
}

/** Normalizes a `CollectionQuery` into canonical sorted-array form for stable keys & hashing. */
export function normalizeCollectionQuery(query: CollectionQuery): CollectionQuery {
  const kinds = query.kinds?.length
    ? ([...new Set(query.kinds)].sort() as MediaKind[])
    : undefined;
  const extensions = dedupeSorted(query.extensions, true);
  const searchFields = query.searchFields?.length
    ? ([...new Set(query.searchFields)].sort() as SearchField[])
    : undefined;
  const tagFilter = normalizeTagFilter(query.tagFilter);
  const rating = normalizeRating(query.rating);
  const searchText = query.searchText?.trim() || undefined;
  const sort: CollectionSort = {
    key: query.sort.key,
    direction: query.sort.direction,
    ...(query.sort.key === "random" && query.sort.seed !== undefined && Number.isFinite(query.sort.seed)
      ? { seed: Math.trunc(query.sort.seed) >>> 0 }
      : {}),
  };
  return {
    base: query.base,
    ...(searchText ? { searchText } : {}),
    ...(searchFields ? { searchFields } : {}),
    ...(tagFilter ? { tagFilter } : {}),
    ...(query.colorFamily ? { colorFamily: query.colorFamily } : {}),
    ...(query.shape ? { shape: query.shape } : {}),
    ...(rating ? { rating } : {}),
    ...(kinds ? { kinds } : {}),
    ...(extensions ? { extensions } : {}),
    ...(query.unseenOnly ? { unseenOnly: true } : {}),
    ...(query.favoritesOnly ? { favoritesOnly: true } : {}),
    ...(query.dateFromMs !== undefined && Number.isFinite(query.dateFromMs) ? { dateFromMs: query.dateFromMs } : {}),
    ...(query.dateToMs !== undefined && Number.isFinite(query.dateToMs) ? { dateToMs: query.dateToMs } : {}),
    sort,
  };
}

/** Deterministic serializable cache/session key; never serializes Sets, predicates or credentials. */
export function collectionQueryKey(sessionId: string, query: CollectionQuery, revision = 0): string {
  const normalized = normalizeCollectionQuery(query);
  return JSON.stringify([sessionId, revision, normalized]);
}

/** Deterministic 31-bit seeded shuffle mix identical in JS and SQLite. */
export function randomSeedParams(seed: number): { readonly mult: number; readonly add: number } {
  const u = seed >>> 0;
  const mult = ((Math.imul(u, 2654435761) >>> 0) & 0xffff) | 1;
  const add = (Math.imul(u ^ 0x9e3779b9, 2246822519) >>> 0) & 0x7fffffff;
  return { mult, add };
}

export function seededShuffleRank(id: string, seed?: number): number {
  const base = shuffleKey(id);
  if (seed === undefined || !Number.isFinite(seed)) return base;
  const { mult, add } = randomSeedParams(seed);
  return (base * mult + add) & 0x7fffffff;
}

/** Compares two items using the exact same ordering & tie-breaks as SQLite `selectCatalog`. */
export function compareForCatalog(
  a: PhoenixItem,
  b: PhoenixItem,
  sort: CollectionSort,
  folderId?: string | null,
): number {
  if (sort.key === "random") {
    const dir = sort.direction === "asc" ? 1 : -1;
    const ra = seededShuffleRank(a.id, sort.seed);
    const rb = seededShuffleRank(b.id, sort.seed);
    const tie = a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
    // Unseeded, descending reads the shuffled index backwards, so the id tie-break flips too.
    const seeded = sort.seed !== undefined && Number.isFinite(sort.seed);
    return (ra - rb) * dir || (!seeded && sort.direction === "desc" ? -tie : tie);
  }
  if (sort.key === "modified") {
    const dir = sort.direction === "asc" ? 1 : -1;
    const ma = a.modifiedAt ?? 0;
    const mb = b.modifiedAt ?? 0;
    return (ma - mb) * dir || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0) * -dir;
  }
  return compareItemsBySort(a, b, sort, folderId);
}

/** Intersects two rating filters; returns null when the intersection is impossible (empty). */
function intersectRatings(a: RatingFilter | undefined, b: RatingFilter | undefined): RatingFilter | null | undefined {
  const ra = normalizeRating(a);
  const rb = normalizeRating(b);
  if (!ra) return rb;
  if (!rb) return ra;
  if (ra.mode === "exact" && rb.mode === "exact") {
    return ra.stars === rb.stars ? ra : null;
  }
  if (ra.mode === "exact" && rb.mode === "min") {
    return ra.stars >= rb.stars ? ra : null;
  }
  if (ra.mode === "min" && rb.mode === "exact") {
    return rb.stars >= ra.stars ? rb : null;
  }
  if (ra.mode === "min" && rb.mode === "min") {
    return { mode: "min", stars: Math.max(ra.stars, rb.stars) as 1 | 2 | 3 | 4 | 5 };
  }
  return rb;
}

/** Merges a base collection/preset query with transient user facets (AND across every facet), preserving empty intersections as zero matches. */
export function mergeCollectionQueries(
  baseQuery: CollectionQuery,
  overlay: Partial<Omit<CollectionQuery, "base">> & { readonly sort?: CollectionSort },
): CollectionQuery {
  let impossible =
    (baseQuery.dateFromMs !== undefined &&
      baseQuery.dateToMs !== undefined &&
      baseQuery.dateFromMs > baseQuery.dateToMs) ||
    (overlay.dateFromMs !== undefined &&
      overlay.dateToMs !== undefined &&
      overlay.dateFromMs > overlay.dateToMs);

  const baseTag = baseQuery.tagFilter;
  const overlayTag = overlay.tagFilter;
  const rawExc = [
    ...(baseTag?.exclude ?? []),
    ...(overlayTag?.exclude ?? []),
  ];
  const excLower = new Set(rawExc.map((t) => t.trim().toLowerCase()).filter(Boolean));
  const baseInc = (baseTag?.include ?? []).map((t) => t.trim()).filter(Boolean);
  const overlayInc = (overlayTag?.include ?? []).map((t) => t.trim()).filter(Boolean);
  const baseReq = (baseTag?.required ?? []).map((t) => t.trim()).filter(Boolean);
  const overlayReq = (overlayTag?.required ?? []).map((t) => t.trim()).filter(Boolean);
  const baseExactInc = (baseTag?.exactInclude ?? []).map((t) => t.trim()).filter(Boolean);
  const overlayExactInc = (overlayTag?.exactInclude ?? []).map((t) => t.trim()).filter(Boolean);
  const rawExactExc = [
    ...(baseTag?.exactExclude ?? []),
    ...(overlayTag?.exactExclude ?? []),
  ];
  const exactExcLower = new Set(rawExactExc.map((t) => t.trim().toLowerCase()).filter(Boolean));
  const combinedExactInc = [...baseExactInc, ...overlayExactInc];
  const baseRule = baseTag?.rule === "or" ? "or" : "and";
  const overlayRule = overlayTag?.rule === "or" ? "or" : "and";

  // Check each tag filter side and all explicit required/exact tags independently against the combined exclude set.
  if ([...baseReq, ...overlayReq].some((t) => excLower.has(t.toLowerCase()))) impossible = true;
  if (combinedExactInc.some((t) => excLower.has(t.toLowerCase()) || exactExcLower.has(t.toLowerCase()))) {
    impossible = true;
  }
  if (baseInc.length > 0 && excLower.size > 0) {
    if (baseRule === "and") {
      if (baseInc.some((t) => excLower.has(t.toLowerCase()))) impossible = true;
    } else if (baseInc.every((t) => excLower.has(t.toLowerCase()))) {
      impossible = true;
    }
  }
  if (overlayInc.length > 0 && excLower.size > 0) {
    if (overlayRule === "and") {
      if (overlayInc.some((t) => excLower.has(t.toLowerCase()))) impossible = true;
    } else if (overlayInc.every((t) => excLower.has(t.toLowerCase()))) {
      impossible = true;
    }
  }
  if (
    baseQuery.base.kind === "untagged" &&
    (baseInc.length > 0 || overlayInc.length > 0 || baseReq.length > 0 || overlayReq.length > 0 || combinedExactInc.length > 0)
  ) {
    impossible = true;
  }

  // Preserve exact AND/OR semantics AND literal characters (such as quotes) via `TagFilter.required`:
  // never serialize required tags through `tagToken()` into `searchText`.
  let mergedTagFilter: TagFilter | undefined;
  const exactExtras = {
    ...(combinedExactInc.length > 0 ? { exactInclude: combinedExactInc } : {}),
    ...(rawExactExc.length > 0 ? { exactExclude: rawExactExc } : {}),
  };
  if (baseInc.length > 0 && overlayInc.length > 0 && baseRule !== overlayRule) {
    const andInc = baseRule === "and" ? baseInc : overlayInc;
    const orInc = baseRule === "or" ? baseInc : overlayInc;
    const required = [...baseReq, ...overlayReq, ...andInc];
    mergedTagFilter = { include: orInc, exclude: rawExc, rule: "or", required, ...exactExtras };
  } else {
    const combinedInc = [...baseInc, ...overlayInc];
    const combinedRule =
      baseInc.length > 0 && overlayInc.length > 0
        ? baseRule
        : baseInc.length > 0
          ? baseRule
          : overlayInc.length > 0
            ? overlayRule
            : "and";
    const combinedReq = [...baseReq, ...overlayReq];
    if (combinedRule === "and") {
      const allAnd = [...combinedInc, ...combinedReq];
      mergedTagFilter =
        allAnd.length > 0 || rawExc.length > 0 || combinedExactInc.length > 0 || rawExactExc.length > 0
          ? { include: allAnd, exclude: rawExc, rule: "and", ...exactExtras }
          : undefined;
    } else {
      mergedTagFilter =
        combinedInc.length > 0 || rawExc.length > 0 || combinedReq.length > 0 || combinedExactInc.length > 0 || rawExactExc.length > 0
          ? {
              include: combinedInc,
              exclude: rawExc,
              rule: "or",
              ...(combinedReq.length > 0 ? { required: combinedReq } : {}),
              ...exactExtras,
            }
          : undefined;
    }
  }

  let kinds: readonly MediaKind[] | undefined;
  if (baseQuery.kinds?.length && overlay.kinds?.length) {
    const intersection = baseQuery.kinds.filter((k) => overlay.kinds!.includes(k));
    if (intersection.length === 0) impossible = true;
    kinds = intersection;
  } else {
    kinds = overlay.kinds ?? baseQuery.kinds;
  }

  let extensions: readonly string[] | undefined;
  if (baseQuery.extensions?.length && overlay.extensions?.length) {
    const overlayExtSet = new Set(overlay.extensions.map((e) => e.trim().replace(/^\.+/, "").toLowerCase()));
    const intersection = baseQuery.extensions.filter((e) =>
      overlayExtSet.has(e.trim().replace(/^\.+/, "").toLowerCase()),
    );
    if (intersection.length === 0) impossible = true;
    extensions = intersection;
  } else {
    extensions = overlay.extensions ?? baseQuery.extensions;
  }

  let colorFamily = overlay.colorFamily ?? baseQuery.colorFamily;
  if (baseQuery.colorFamily && overlay.colorFamily && baseQuery.colorFamily !== overlay.colorFamily) {
    impossible = true;
  }

  let shape = overlay.shape ?? baseQuery.shape;
  if (baseQuery.shape && overlay.shape && baseQuery.shape !== overlay.shape) {
    if (
      (baseQuery.shape === "landscape" && overlay.shape === "panoramic") ||
      (baseQuery.shape === "panoramic" && overlay.shape === "landscape")
    ) {
      shape = "panoramic";
    } else {
      impossible = true;
    }
  }

  const mergedRating = intersectRatings(baseQuery.rating, overlay.rating);
  if (mergedRating === null) impossible = true;

  const searchText = [baseQuery.searchText, overlay.searchText].filter(Boolean).join(" ").trim() || undefined;
  const dateFromMs = impossible
    ? 1
    : baseQuery.dateFromMs !== undefined && overlay.dateFromMs !== undefined
      ? Math.max(baseQuery.dateFromMs, overlay.dateFromMs)
      : (overlay.dateFromMs ?? baseQuery.dateFromMs);
  const dateToMs = impossible
    ? 0
    : baseQuery.dateToMs !== undefined && overlay.dateToMs !== undefined
      ? Math.min(baseQuery.dateToMs, overlay.dateToMs)
      : (overlay.dateToMs ?? baseQuery.dateToMs);

  return normalizeCollectionQuery({
    base: baseQuery.base,
    searchText,
    searchFields: overlay.searchFields ?? baseQuery.searchFields,
    tagFilter: mergedTagFilter,
    colorFamily,
    shape,
    rating: mergedRating ?? undefined,
    kinds,
    extensions,
    unseenOnly: Boolean(baseQuery.unseenOnly || overlay.unseenOnly),
    favoritesOnly: Boolean(baseQuery.favoritesOnly || overlay.favoritesOnly),
    dateFromMs,
    dateToMs,
    sort: overlay.sort ?? baseQuery.sort,
  });
}

function mergeSmartPresetQuery(presetQuery: CollectionQuery, overlay: CollectionQuery): CollectionQuery {
  return mergeCollectionQueries(presetQuery, overlay);
}

export function serverOrderBy(sort: CollectionSort): string {
  const field = {
    manual: "MANUAL",
    created: "CREATED",
    modified: "MODIFIED",
    name: "NAME",
    size: "FILESIZE",
    rating: "RATING",
    random: "RANDOM",
  }[sort.key];
  if (sort.key === "random") return "RANDOM";
  return sort.direction === "desc" ? `-${field}` : field;
}

export interface CompiledCollectionQuery {
  readonly normalized: CollectionQuery;
  readonly resolved: CollectionQuery;
  readonly supported: boolean;
  readonly empty: boolean;
  readonly unsupportedReason: string | null;
  readonly trash: boolean;
  readonly folderId: string | null;
  readonly recursive: boolean;
  readonly folderScope: ReadonlySet<string> | undefined;
  readonly localOnlyReason: string | null;
  readonly matches: (item: PhoenixItem) => boolean;
  readonly compare: (a: PhoenixItem, b: PhoenixItem) => number;
  readonly toBrowseOptions: () => BrowseOptions;
  readonly toItemListQuery: (offset: number, limit: number, mobileSearchVersion?: number) => ItemListQuery | null;
  readonly toBatchScope: () => Scope | undefined;
}

/**
 * Compiles any `CollectionQuery` into a single shared representation usable by JS filtering,
 * SQLite catalog paging, server `/api/item/list` requests and `/api/item/update-matching` batches.
 */
export function compileCollectionQuery(
  input: CollectionQuery,
  folders: readonly PhoenixFolder[],
  presets: readonly SmartFolderPreset[] = [],
  now = Date.now(),
  tagParents?: TagParentsMap,
): CompiledCollectionQuery {
  const normalized = normalizeCollectionQuery(input);

  // Resolve a smart preset base, following presets that themselves reference a preset (local
  // presets saved from a smart collection before drafts were flattened).
  let resolved = normalized;
  const seenPresets = new Set<string>();
  while (resolved.base.kind === "smart") {
    const presetId = resolved.base.presetId;
    if (seenPresets.has(presetId)) {
      return unsupportedQuery(normalized, tr("library.smart_folder_self_reference"));
    }
    seenPresets.add(presetId);
    const preset = presets.find((p) => p.id === presetId);
    if (!preset) {
      return unsupportedQuery(normalized, tr("library.smart_folder_not_found"));
    }
    if (!preset.supported) {
      return unsupportedQuery(normalized, tr("library.open_on_desktop"));
    }
    resolved = mergeSmartPresetQuery(preset.query, resolved);
  }

  const base = resolved.base;
  const trash = base.kind === "trash";
  const unsorted = base.kind === "unsorted";
  const untagged = base.kind === "untagged";
  const favoritesOnly = Boolean(resolved.favoritesOnly || base.kind === "favorites");
  const unseenOnly = Boolean(resolved.unseenOnly);

  const folderId =
    base.kind === "folder"
      ? base.folderId
      : base.kind === "search" && base.folderId
        ? base.folderId
        : null;
  const recursive =
    base.kind === "folder"
      ? base.recursive
      : base.kind === "search"
        ? base.recursive !== false
        : false;
  const folderScope =
    folderId !== null
      ? recursive
        ? folderSubtreeIds(folders, folderId)
        : new Set([folderId])
      : undefined;

  // Build Refine scope when explicit searchFields are requested.
  const refine: Refine = {};
  if (resolved.searchFields?.length) {
    const scope: Partial<Record<FieldName, boolean>> = {};
    for (const field of resolved.searchFields) {
      scope[SEARCH_FIELD_TO_REFINE[field]] = true;
    }
    refine.scope = scope;
  }

  // Combine search base text + transient searchText.
  const rawSearch = [base.kind === "search" ? base.query : "", resolved.searchText ?? ""]
    .map((s) => s.trim())
    .filter(Boolean)
    .join(" ");

  // When explicit searchFields are chosen, treat terms literally against those fields
  // (using compileSearch's refine scope path) rather than dropping terms.
  const compiledSearch = rawSearch
    ? compileSearch(rawSearch, folders, now, refine, tagParents)
    : undefined;
  if (compiledSearch?.serverOnly) {
    return unsupportedQuery(
      normalized,
      tr(
        hasServerOnlyGpsOperator(rawSearch)
          ? "searchui.connect_to_search_location"
          : "library.open_on_desktop",
      ),
    );
  }
  const searchConstraints = compiledSearch?.options.constraints;
  const searchOrientation = compiledSearch?.options.orientation;
  const searchShape = compiledSearch?.options.shape;
  const effectiveShape = resolved.shape ?? searchShape ?? null;

  // Merge rating bounds (exact rating vs min rating).
  const rating: RatingFilter = resolved.rating ?? { mode: "any" };

  // Build unified constraints for SQLite selectCatalog.
  const browseOptions: BrowseOptions = {
    sort: legacySortFrom(resolved.sort),
    sortSpec: resolved.sort,
    folderId: folderId,
    includeSubfolders: recursive,
    colorFamily: resolved.colorFamily ?? null,
    shape: effectiveShape,
    orientation: searchOrientation ?? null,
    rating,
    tagFilter: resolved.tagFilter,
    ...(tagParents ? { tagParents } : {}),
    kinds: resolved.kinds,
    formats: resolved.extensions,
    favourite: favoritesOnly ? true : undefined,
    unseenOnly: unseenOnly || undefined,
    dateFromMs: resolved.dateFromMs,
    dateToMs: resolved.dateToMs,
    constraints: {
      refine: activeRefine(refine)
        ? resolveRefine(refine, folders, searchConstraints?.terms ?? [], now)
        : searchConstraints?.refine,
      include: searchConstraints?.include ?? [],
      exclude: searchConstraints?.exclude ?? [],
      exactInclude: searchConstraints?.exactInclude ?? [],
      exactExclude: searchConstraints?.exactExclude ?? [],
      kinds: searchConstraints?.kinds ?? [],
      extensions: searchConstraints?.extensions ?? [],
      terms: searchConstraints?.terms ?? [],
      min: searchConstraints?.min ?? 0,
      max: searchConstraints?.max ?? 5,
      fav: Boolean(searchConstraints?.fav || favoritesOnly),
      unseen: Boolean(searchConstraints?.unseen || unseenOnly),
      untagged: Boolean(searchConstraints?.untagged || untagged),
      unsorted: Boolean(searchConstraints?.unsorted || unsorted),
      scope: searchConstraints?.scope,
      after: searchConstraints?.after ?? -Infinity,
      before: searchConstraints?.before ?? Infinity,
    },
  };

  // Detect whether the desktop server can faithfully answer every predicate.
  const hasOrTags = resolved.tagFilter?.rule === "or" && (resolved.tagFilter.include.length ?? 0) > 1;
  const hasQuotedTag = Boolean(
    resolved.tagFilter &&
      [
        ...resolved.tagFilter.include,
        ...resolved.tagFilter.exclude,
        ...(resolved.tagFilter.required ?? []),
        ...(resolved.tagFilter.exactInclude ?? []),
        ...(resolved.tagFilter.exactExclude ?? []),
      ].some((t) => t.includes('"')),
  );
  const hasMultipleKinds = (resolved.kinds?.length ?? 0) > 1;
  const hasMultipleExts = (resolved.extensions?.length ?? 0) > 1;
  const hasPanoramic = effectiveShape === "panoramic";
  const hasExactRating = rating.mode === "exact";
  const hasColor = Boolean(resolved.colorFamily);
  const hasSearchFields = Boolean(resolved.searchFields?.length);
  const hasDateBounds = resolved.dateFromMs !== undefined || resolved.dateToMs !== undefined;
  const hasTrashBase = trash;

  // Determine local-only reason when server wire query cannot encode the exact predicate.
  let localOnlyReason: string | null = null;
  if (hasColor) localOnlyReason = "Indexed items only";
  else if (hasPanoramic) localOnlyReason = "Indexed items only";
  else if (hasOrTags) localOnlyReason = "Indexed items only";
  else if (hasSearchFields) localOnlyReason = "Indexed items only";
  else if (hasTrashBase) localOnlyReason = "Indexed items only";
  else if (hasQuotedTag) localOnlyReason = "Indexed items only";

  const empty =
    (resolved.dateFromMs !== undefined &&
      resolved.dateToMs !== undefined &&
      resolved.dateFromMs > resolved.dateToMs) ||
    (untagged &&
      ((resolved.tagFilter?.include.length ?? 0) > 0 ||
        (resolved.tagFilter?.required?.length ?? 0) > 0 ||
        (resolved.tagFilter?.exactInclude?.length ?? 0) > 0));

  function matches(item: PhoenixItem): boolean {
    if (empty) return false;
    if (trash ? !item.trashed : item.trashed) return false;
    if (unsorted && item.folders.length > 0) return false;
    if (untagged && item.tags.length > 0) return false;
    if (favoritesOnly && !isFavourite(item)) return false;
    if (unseenOnly && item.seen) return false;
    if (folderScope && !item.folders.some((id) => folderScope.has(id))) return false;
    if (effectiveShape && !matchesShape(item, effectiveShape)) return false;
    if (searchOrientation && !matchesShape(item, searchOrientation)) return false;
    if (!matchesRating(item, rating)) return false;
    if (resolved.kinds?.length && !resolved.kinds.includes(item.kind)) return false;
    if (resolved.extensions?.length && !resolved.extensions.includes(item.ext.toLowerCase())) return false;
    if (resolved.tagFilter && !matchesTagFilter(item, resolved.tagFilter, tagParents)) return false;
    if (resolved.colorFamily && !item.palettes.some((p) => colorFamilyFor(p.color) === resolved.colorFamily)) {
      return false;
    }
    if (resolved.dateFromMs !== undefined || resolved.dateToMs !== undefined) {
      const time = item.createdAt ?? item.modifiedAt;
      if (time == null) return false;
      if (resolved.dateFromMs !== undefined && time < resolved.dateFromMs) return false;
      if (resolved.dateToMs !== undefined && time > resolved.dateToMs) return false;
    }
    if (compiledSearch?.options.matches && !compiledSearch.options.matches(item)) return false;
    return true;
  }

  function buildDslParts(): string[] {
    const parts: string[] = [];
    if (rawSearch) parts.push(rawSearch);
    if (unsorted) parts.push("is:unsorted");
    if (untagged) parts.push("is:untagged");
    if (favoritesOnly) parts.push("is:favorite");
    if (unseenOnly) parts.push("is:unseen");
    if (resolved.shape && resolved.shape !== "panoramic") parts.push(`shape:${resolved.shape}`);
    if (rating.mode === "min") parts.push(`rating:${rating.stars}`);
    else if (rating.mode === "exact") parts.push(`rating:=${rating.stars}`);
    if (resolved.kinds?.length) {
      for (const k of resolved.kinds) {
        parts.push(`kind:${k === "animated_image" ? "gif" : k}`);
      }
    }
    if (resolved.extensions?.length) {
      for (const ext of resolved.extensions) parts.push(`ext:${ext}`);
    }
    if (resolved.tagFilter) {
      for (const t of resolved.tagFilter.required ?? []) parts.push(tagToken(t));
      for (const t of resolved.tagFilter.include) parts.push(tagToken(t));
      for (const t of resolved.tagFilter.exclude) parts.push(`-${tagToken(t)}`);
      for (const t of resolved.tagFilter.exactInclude ?? []) parts.push(exactTagDslToken(t, false));
      for (const t of resolved.tagFilter.exactExclude ?? []) parts.push(exactTagDslToken(t, true));
    }
    return parts;
  }

  const hasExactTags = Boolean(
    (resolved.tagFilter?.exactInclude?.length ?? 0) > 0 ||
      (resolved.tagFilter?.exactExclude?.length ?? 0) > 0,
  );
  function toItemListQuery(offset: number, limit: number, mobileSearchVersion = 0): ItemListQuery | null {
    if (empty || localOnlyReason !== null) return null;
    const dslParts = buildDslParts();
    const needsDsl =
      dslParts.length > 0 &&
      (hasMultipleKinds ||
        hasMultipleExts ||
        hasExactRating ||
        hasExactTags ||
        unsorted ||
        Boolean(resolved.tagFilter?.exclude.length) ||
        (resolved.tagFilter?.include.length ?? 0) > 1 ||
        Boolean(rawSearch));

    if (needsDsl && mobileSearchVersion < 1) {
      // Older server without DSL support: cannot safely encode complex DSL.
      if (
        hasMultipleKinds ||
        hasMultipleExts ||
        hasExactRating ||
        hasExactTags ||
        unsorted ||
        Boolean(resolved.tagFilter?.exclude.length) ||
        (resolved.tagFilter?.include.length ?? 0) > 1
      ) {
        return null;
      }
    }

    const orderBy = serverOrderBy(resolved.sort);
    const seed = resolved.sort.key === "random" ? resolved.sort.seed : undefined;

    if (mobileSearchVersion >= 1 && dslParts.length > 0) {
      return {
        limit,
        offset,
        folderId: folderId ?? undefined,
        includeSubfolders: folderId !== null ? recursive : undefined,
        orderBy,
        ...(seed !== undefined ? { seed } : {}),
        dsl: dslParts.join(" "),
        ...(resolved.dateFromMs !== undefined ? { afterMs: resolved.dateFromMs } : {}),
        ...(resolved.dateToMs !== undefined ? { beforeMs: resolved.dateToMs + 1 } : {}),
      };
    }

    if (hasExactRating || hasExactTags || hasMultipleKinds || hasMultipleExts || unsorted || Boolean(resolved.tagFilter?.exclude.length)) {
      return null;
    }

    return {
      limit,
      offset,
      folderId: folderId ?? undefined,
      includeSubfolders: folderId !== null ? recursive : undefined,
      orderBy,
      ...(seed !== undefined ? { seed } : {}),
      ...(rawSearch ? { keyword: compiledSearch?.keyword || rawSearch } : {}),
      ...(untagged ? { untagged: true } : {}),
      ...(favoritesOnly ? { favourite: true } : {}),
      ...(unseenOnly ? { unseen: true } : {}),
      ...(rating.mode === "min" ? { minRating: rating.stars } : {}),
      ...(resolved.kinds?.length === 1 ? { kind: resolved.kinds[0] } : {}),
      ...(resolved.extensions?.length === 1 ? { ext: resolved.extensions[0] } : {}),
      ...(resolved.shape && resolved.shape !== "panoramic" ? { orientation: resolved.shape } : {}),
      ...(resolved.tagFilter?.include.length ? { tags: resolved.tagFilter.include.join(",") } : {}),
      ...(resolved.dateFromMs !== undefined ? { afterMs: resolved.dateFromMs } : {}),
      ...(resolved.dateToMs !== undefined ? { beforeMs: resolved.dateToMs + 1 } : {}),
    };
  }

  function toBatchScope(): Scope | undefined {
    // Batch edits must NEVER silently drop a predicate.
    if (empty || hasColor || hasPanoramic || hasOrTags || hasQuotedTag || hasSearchFields || hasDateBounds) {
      return undefined;
    }
    if (trash) {
      // Trash batch only supports restoring the whole trash when no extra facets are active.
      if (
        rawSearch ||
        resolved.tagFilter ||
        resolved.shape ||
        rating.mode !== "any" ||
        resolved.kinds?.length ||
        resolved.extensions?.length ||
        unseenOnly ||
        favoritesOnly
      ) {
        return undefined;
      }
      return { scope: "trash" };
    }
    const dsl = buildDslParts().join(" ").trim();
    if (folderId !== null) {
      return { folderId, recursive, ...(dsl ? { dsl } : {}) };
    }
    return { scope: "all", ...(dsl ? { dsl } : {}) };
  }

  return {
    normalized,
    resolved,
    supported: true,
    empty,
    unsupportedReason: null,
    trash,
    folderId,
    recursive,
    folderScope,
    localOnlyReason,
    matches,
    compare: (a, b) => compareForCatalog(a, b, resolved.sort, folderId !== null && !recursive ? folderId : null),
    toBrowseOptions: () => browseOptions,
    toItemListQuery,
    toBatchScope,
  };
}

function unsupportedQuery(normalized: CollectionQuery, reason: string): CompiledCollectionQuery {
  return {
    normalized,
    resolved: normalized,
    supported: false,
    empty: true,
    unsupportedReason: reason,
    trash: false,
    folderId: null,
    recursive: false,
    folderScope: undefined,
    localOnlyReason: reason,
    matches: () => false,
    compare: () => 0,
    toBrowseOptions: () => ({ matches: () => false }),
    toItemListQuery: () => null,
    toBatchScope: () => undefined,
  };
}

/** Human-readable active filter count for Display badge / empty state. */
export function countActiveQueryFilters(query: CollectionQuery): number {
  let count = 0;
  if (query.colorFamily) count += 1;
  if (
    query.tagFilter &&
    (query.tagFilter.include.length > 0 ||
      query.tagFilter.exclude.length > 0 ||
      (query.tagFilter.required?.length ?? 0) > 0 ||
      (query.tagFilter.exactInclude?.length ?? 0) > 0 ||
      (query.tagFilter.exactExclude?.length ?? 0) > 0)
  )
    count += 1;
  if (query.shape) count += 1;
  if (query.rating && query.rating.mode !== "any") count += 1;
  if ((query.kinds?.length ?? 0) > 0 || (query.extensions?.length ?? 0) > 0) count += 1;
  if (query.unseenOnly) count += 1;
  if (query.favoritesOnly) count += 1;
  if (query.dateFromMs !== undefined || query.dateToMs !== undefined) count += 1;
  return count;
}

/** Clears only transient facets, preserving base, folder/recursion, smart preset, search scope and sort. */
export function clearTransientQueryFilters(query: CollectionQuery): CollectionQuery {
  return normalizeCollectionQuery({
    base: query.base,
    sort: query.sort,
  });
}

export type ColorFilterChoice = ColorFamily | null;
