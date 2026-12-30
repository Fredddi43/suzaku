import { tr, type TranslationKey } from "../i18n/core.ts";
import { mediaKindLabel, shapeFilterLabel } from "./filterLabels.ts";
import { FONT_EXTENSIONS, MODEL_3D_EXTENSIONS, activeRefine, isOcrOnlyScope, isValidBboxValue, resolveRefine, validRefine, type Refine } from "./refine.ts";
// Interactive grammar in phoenix-core/src/query.rs. Keep malformed terms searchable as text.
import { isFavourite, SORTS, type BrowseOptions, type Orientation, type SortId } from "./logic.ts";
import type { MediaKind, PhoenixFolder, PhoenixItem } from "./protocol.ts";
import type { ShapeFilter } from "./studioContracts.ts";
import { tagHierarchyIndex, type TagParentsMap } from "./tagHierarchy.ts";

function calendarDay(input: string): number | undefined {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(input);
  if (!match) return;
  const year = Number(match[1]), month = Number(match[2]) - 1, day = Number(match[3]);
  const date = new Date(year, month, day);
  if (year < 100) date.setFullYear(year);
  if (date.getFullYear() === year && date.getMonth() === month && date.getDate() === day) return date.getTime();
}

/** Include descendants of every matching root, even if names repeat in unrelated branches. */
function folderScope(folders: readonly PhoenixFolder[], name: string): Set<string> {
  const children = new Map<string, string[]>();
  const pending: string[] = [];
  for (const folder of folders) {
    if (folder.name.toLowerCase() === name) pending.push(folder.id);
    if (folder.parentId === null) continue;
    const ids = children.get(folder.parentId);
    if (ids) ids.push(folder.id);
    else children.set(folder.parentId, [folder.id]);
  }
  const scope = new Set<string>();
  while (pending.length) {
    const id = pending.pop()!;
    if (scope.has(id)) continue;
    scope.add(id);
    for (const child of children.get(id) ?? []) pending.push(child);
  }
  return scope;
}

export function compileSearch(input: string, folders: readonly PhoenixFolder[], now = Date.now(), extra:Refine={}, tagParents?: TagParentsMap) {
  const include: string[] = [], exclude: string[] = [], exactInclude: string[] = [], exactExclude: string[] = [], words: string[] = [];
  const kinds = new Set<MediaKind>(), extensions = new Set<string>();
  let min = 0, max = 5, fav = false, unseen = false, untagged = false, unsorted = false;
  let after = -Infinity, before = Infinity;
  let folder: string | undefined, orientation: Orientation | undefined, panoramic = false, sort: SortId = "newest";
  const serverOnlyTerms: string[] = [];
  let serverOnly = false;

  let sorted = false;
  function operator(token: string, raw: string): boolean {
    const match = /^(-?#|[^:]+:)(.+)$/.exec(token);
    if (!match) return false;
    const value = match[2]!.trim().toLowerCase();
    if (!value) return false;
    switch (match[1]!.toLowerCase()) {
      case "#": case "tag:": include.push(value); break;
      case "-#": case "-tag:": exclude.push(value); break;
      case "exact_tag:": exactInclude.push(value); break;
      case "-exact_tag:": exactExclude.push(value); break;
      case "ext:": {
        const ext = value.replace(/^\.+/, "");
        if (!ext) return false;
        if (ext === "jpg" || ext === "jpeg") {
          extensions.add("jpg");
          extensions.add("jpeg");
        } else {
          extensions.add(ext);
        }
        break;
      }
      case "kind:":
        if (value === "image" || value === "video" || value === "other") kinds.add(value);
        else if (value === "gif" || value === "animated" || value === "animated_image") kinds.add("animated_image");
        else if (value === "font" || value === "fonts") {
          for (const ext of FONT_EXTENSIONS) extensions.add(ext);
        } else if (value === "3d" || value === "model" || value === "models") {
          for (const ext of MODEL_3D_EXTENSIONS) extensions.add(ext);
        } else return false;
        break;
      case "rating:": {
        const rating = /^(>=|<=|>|<|=)?([0-5])$/.exec(value);
        if (!rating) return false;
        const op = rating[1] ?? ">=", n = Number(rating[2]);
        if ((op === ">" && n === 5) || (op === "<" && n === 0)) return false;
        if (op !== "<" && op !== "<=") min = Math.max(min, n + Number(op === ">"));
        if (op !== ">" && op !== ">=") max = Math.min(max, n - Number(op === "<"));
        break;
      }
      case "is:":
        if (["fav", "favorite", "favourite", "favorited", "favourited"].includes(value)) fav = true;
        else if (value === "unseen") unseen = true;
        else if (value === "untagged") untagged = true;
        else if (value === "unsorted") unsorted = true;
        else return false;
        break;
      case "fav:": case "unseen:": {
        if (!/^(true|false|yes|no|0|1)$/.test(value)) return false;
        const on = /^(true|yes|1)$/.test(value);
        if (match[1]!.toLowerCase() === "fav:") fav = on;
        else unseen = on;
        break;
      }
      case "folder:":
        if (folder && value !== folder) return false;
        folder = value; break;
      case "sort:": {
        const option = SORTS.find(s => s.id === value);
        if (!option || sorted) return false;
        sorted = true;
        sort = option.id; break;
      }
      case "shape:":
        if (value === "panoramic" || value === "panorama" || value === "pano") {
          panoramic = true;
          orientation = undefined;
          break;
        }
        if (value !== "landscape" && value !== "square" && value !== "portrait") return false;
        orientation = value;
        panoramic = false;
        break;
      case "after:": case "before:": {
        const day = calendarDay(value);
        if (day === undefined) return false;
        if (match[1]!.toLowerCase() === "after:") after = Math.max(after, day);
        else before = Math.min(before, day);
        break;
      }
      case "last:":
        if (!/^[1-9]\d{0,3}d$/.test(value)) return false;
        after = Math.max(after, now - Number(value.slice(0, -1)) * 86400000); break;
      case "has:": case "-has:":
        if (value !== "gps") return false;
        serverOnly = true;
        serverOnlyTerms.push(raw);
        break;
      case "bbox:":
        if (!isValidBboxValue(value)) return false;
        serverOnly = true;
        serverOnlyTerms.push(raw);
        break;
      default: return false;
    }
    return true;
  }

  for (const raw of lex(input)) {
    const token = raw.replace(/"/g, "");
    if (token && !operator(token, raw)) words.push(token);
  }
  const scope = folder ? folderScope(folders, folder) : undefined;
  const terms = words.map(word => word.toLowerCase());
  // Local SQLite does not index OCR text; an OCR-only custom scope requires the desktop server.
  if (terms.length > 0 && isOcrOnlyScope(extra.scope)) {
    serverOnly = true;
  }
  const hierarchy = tagHierarchyIndex(tagParents);
  const refine=activeRefine(extra)?resolveRefine(extra,folders,terms,now):undefined;
  function matches(item: PhoenixItem) {
    if(refine && !refine.matches(item))return false;
    if (item.star < min || item.star > max || (fav && !isFavourite(item)) || (unseen && item.seen)) return false;
    if ((untagged && item.tags.length) || (unsorted && item.folders.length)) return false;
    if (panoramic && !(item.width > 0 && item.height > 0 && item.width / item.height >= 2)) return false;
    if (extensions.size && !extensions.has(item.ext.toLowerCase())) return false;
    if (kinds.size && !kinds.has(item.kind)) return false;
    if (scope && !item.folders.some(id => scope.has(id))) return false;
    if (after !== -Infinity || before !== Infinity) {
      const time = item.createdAt ?? item.modifiedAt;
      if (time == null || time < after || time >= before) return false;
    }
    const own = new Set(item.tags.map(t => t.toLowerCase()));
    const hasExact = (tag: string) => own.has(tag);
    const hasRecursive = (tag: string) => {
      for (const candidate of hierarchy.descendants(tag)) {
        if (own.has(candidate)) return true;
      }
      return false;
    };
    if (!include.every(hasRecursive) || exclude.some(hasRecursive)) return false;
    if (!exactInclude.every(hasExact) || exactExclude.some(hasExact)) return false;
    if (!terms.length || extra.scope) return true;
    const text = [item.name, item.url, item.annotation, ...item.tags].join(" ").toLowerCase();
    return terms.every(t => text.includes(t));
  }
  const options: BrowseOptions = {
    sort,
    orientation,
    ...(panoramic ? { shape: "panoramic" as const } : {}),
    ...(tagParents ? { tagParents } : {}),
    matches,
    constraints: { refine, include, exclude, exactInclude, exactExclude, kinds: [...kinds], extensions: [...extensions], terms, min, max, fav, unseen, untagged, unsorted, scope, after, before },
  };
  return { options, keyword: words.join(" "), serverOnly, serverOnlyTerms };
}

export function savedQueries(raw?: string): string[] {
  try {
    const values: unknown = JSON.parse(raw ?? "[]");
    if (Array.isArray(values)) return values.filter((value): value is string => typeof value === "string" && !!value.trim());
  } catch { /* An unreadable preference must not break Search. */ }
  return [];
}

export function lex(query: string) {
  return query.match(/(?:[^"\s]+|"[^"]*"?)+/g) ?? [];
}

export {tagToken} from "./tagToken.ts";

export const fields = { tags: /^-?(?:#|tag:)/i, formats: /^ext:/i, rating: /^rating:/i, kind: /^kind:/i };

export type StatusFlag = "unseen" | "favorite" | "untagged" | "unsorted";

/** Recognizes only tokens that `compileSearch` parses as a specific filter family, leaving malformed text intact. */
export function classifyFilterToken(raw: string):
  | { kind: "tags" | "exact_tags" | "formats" | "rating" | "kind" | "shape" | "date" | "folder" | "location" }
  | { kind: "status"; flag: StatusFlag }
  | null {
  const token = raw.replace(/"/g, "");
  const match = /^(-?#|[^:]+:)(.+)$/.exec(token);
  if (!match) return null;
  const key = match[1]!.toLowerCase();
  const value = match[2]!.trim().toLowerCase();
  if (!value) return null;
  switch (key) {
    case "#":
    case "tag:":
    case "-#":
    case "-tag:":
      return { kind: "tags" };
    case "exact_tag:":
    case "-exact_tag:":
      return { kind: "exact_tags" };
    case "ext:":
      return value.replace(/^\.+/, "") ? { kind: "formats" } : null;
    case "kind:":
      return value === "image" || value === "video" || value === "other" || value === "gif" || value === "animated" || value === "animated_image" || value === "font" || value === "fonts" || value === "3d" || value === "model" || value === "models"
        ? { kind: "kind" }
        : null;
    case "rating:": {
      const r = /^(>=|<=|>|<|=)?([0-5])$/.exec(value);
      if (!r) return null;
      const op = r[1] ?? ">=", n = Number(r[2]);
      if ((op === ">" && n === 5) || (op === "<" && n === 0)) return null;
      return { kind: "rating" };
    }
    case "shape:":
      return value === "portrait" || value === "landscape" || value === "square" || value === "panoramic" || value === "panorama" || value === "pano"
        ? { kind: "shape" }
        : null;
    case "is:":
      if (["fav", "favorite", "favourite", "favorited", "favourited"].includes(value)) return { kind: "status", flag: "favorite" };
      if (value === "unseen") return { kind: "status", flag: "unseen" };
      if (value === "untagged") return { kind: "status", flag: "untagged" };
      if (value === "unsorted") return { kind: "status", flag: "unsorted" };
      return null;
    case "fav:":
      return /^(true|false|yes|no|0|1)$/.test(value) ? { kind: "status", flag: "favorite" } : null;
    case "unseen:":
      return /^(true|false|yes|no|0|1)$/.test(value) ? { kind: "status", flag: "unseen" } : null;
    case "after:":
    case "before:":
      return calendarDay(value) !== undefined ? { kind: "date" } : null;
    case "last:":
      return /^[1-9]\d{0,3}d$/.test(value) ? { kind: "date" } : null;
    case "folder:":
      return { kind: "folder" };
    case "has:":
    case "-has:":
      return value === "gps" ? { kind: "location" } : null;
    case "bbox:":
      return isValidBboxValue(value) ? { kind: "location" } : null;
    default:
      return null;
  }
}

export function editQuery(query: string, field: keyof typeof fields, values: readonly string[]) {
  return [...lex(query).filter((t) => classifyFilterToken(t)?.kind !== field), ...values].join(" ");
}

export function replaceShapeToken(query: string, shape: "portrait" | "landscape" | "square" | "panoramic" | null): string {
  return [...lex(query).filter((t) => classifyFilterToken(t)?.kind !== "shape"), ...(shape ? ["shape:" + shape] : [])].join(" ");
}

export function replaceKindTokens(query: string, kinds: readonly MediaKind[]): string {
  return [
    ...lex(query).filter((t) => classifyFilterToken(t)?.kind !== "kind"),
    ...kinds.map((k) => "kind:" + (k === "animated_image" ? "gif" : k)),
  ].join(" ");
}

export function setStatusToken(query: string, flag: StatusFlag, on: boolean): string {
  const kept = lex(query).filter((t) => {
    const cls = classifyFilterToken(t);
    return !(cls?.kind === "status" && cls.flag === flag);
  });
  return [...kept, ...(on ? ["is:" + flag] : [])].join(" ");
}

/** Removes all recognized filter operators while preserving free-text search terms, malformed text (e.g. `kind:draft`), and `sort:`. */
export function clearQueryFilters(query: string): string {
  return lex(query).filter((t) => classifyFilterToken(t) === null).join(" ");
}

/** Bitmask (bits 0..5) of ratings allowed by `compileSearch`'s `min`/`max`, or `0` when unconstrained. */
export function queryRatingMask(min: number, max: number): number {
  if (min <= 0 && max >= 5) return 0;
  let mask = 0;
  for (let n = 0; n <= 5; n++) {
    if (n >= min && n <= max) mask |= 1 << n;
  }
  return mask;
}

/** Effective Refine rating bitmask combining `Refine.rating_set` with any `rating:` token in the query. */
export function resolveRefineRatingMask(ratingSet: number | undefined, min: number, max: number): number {
  const hasQuery = min > 0 || max < 5;
  const qMask = queryRatingMask(min, max);
  const rMask = ratingSet ?? 0;
  if (rMask && hasQuery) return rMask & qMask;
  return rMask || qMask;
}

/** Full Refine rating presentation state, distinguishing unconstrained ("Any") from disjoint ("None (no match)"). */
export function refineRatingState(
  ratingSet: number | undefined,
  min: number,
  max: number,
): {
  readonly constrained: boolean;
  readonly mask: number;
  readonly stars: readonly number[];
  readonly summary: string;
} {
  const constrained = Boolean(ratingSet) || min > 0 || max < 5;
  const mask = resolveRefineRatingMask(ratingSet, min, max);
  const stars = [0, 1, 2, 3, 4, 5].filter((n) => (mask & (1 << n)) !== 0);
  const summary = !constrained
    ? tr("filter.any")
    : stars.length === 0
      ? tr("refine.none_no_match")
      : stars.map((n) => (n ? n + "★" : tr("filter.unrated"))).join(", ");
  return { constrained, mask, stars, summary };
}

/**
 * Toggles a single star rating (`0..5`) or clears all ratings (`star === null`) in Refine.
 * Always strips `rating:` tokens from `query` when updating `refine.rating_set` so the two
 * representations can never contradict each other.
 */
export function toggleRefineRating(
  query: string,
  refine: Refine,
  star: number | null,
): { readonly query: string; readonly refine: Refine } {
  const cleanQuery = editQuery(query, "rating", []);
  if (star === null) {
    const { rating_set: _r, ...rest } = refine;
    return { query: cleanQuery, refine: rest };
  }
  const c = compileSearch(query, []).options.constraints!;
  const currentMask = resolveRefineRatingMask(refine.rating_set, c.min, c.max);
  const nextMask = currentMask ^ (1 << star);
  if (nextMask === 0 || nextMask === 0b111111) {
    const { rating_set: _r, ...rest } = refine;
    return { query: cleanQuery, refine: rest };
  }
  return { query: cleanQuery, refine: { ...refine, rating_set: nextMask } };
}

const STATUS_KEYS: Record<StatusFlag, TranslationKey> = {
  unseen: "filter.unseen",
  favorite: "searchui.status_favorite",
  untagged: "nav.untagged",
  unsorted: "nav.unsorted",
};
const SORTED_BY_KEYS: Record<SortId, TranslationKey> = {
  newest: "searchui.by_newest",
  oldest: "searchui.by_oldest",
  name: "searchui.by_name",
  rating: "searchui.by_rating",
  size: "searchui.by_size",
  random: "searchui.by_random",
  manual: "searchui.by_manual",
};

export function humanQuery(query: string) {
  return lex(query).map(token => {
    const clean = token.replaceAll('"',"");
    const [key,...tail] = clean.split(":");
    const value = tail.join(":");
    if (!value) return clean.startsWith("-#") ? tr("searchui.without", { name: clean.slice(2) }) : clean.replace(/^#/,"");
    const cls = classifyFilterToken(token);
    const lower = value.toLowerCase();
    switch (key?.toLowerCase()) {
      case "last":
        return cls?.kind === "date"
          ? (lower === "1d" ? tr("searchui.last_day") : tr("searchui.last_days", { count: lower.replace(/d$/, "") }))
          : clean;
      case "rating":
        if (cls?.kind !== "rating") return clean;
        return /^\d$/.test(value) ? (value === "5" ? tr("refine.stars", { count: value }) : tr("searchui.stars_and_up", { count: value })) : tr("searchui.rating_is", { value });
      case "ext": return cls?.kind === "formats" ? value.toUpperCase() : clean;
      case "kind":
        if (cls?.kind !== "kind") return clean;
        if (lower === "font" || lower === "fonts") return tr("filter.fonts");
        if (lower === "3d" || lower === "model" || lower === "models") return "3D";
        return mediaKindLabel(lower === "gif" || lower === "animated" ? "animated_image" : lower as MediaKind);
      case "folder": return tr("searchui.in", { name: value });
      case "-tag": return tr("searchui.without", { name: value });
      case "tag": return value;
      case "-exact_tag": return tr("searchui.without", { name: value });
      case "exact_tag": return value;
      case "is":
        return cls?.kind === "status" ? tr(STATUS_KEYS[cls.flag]) : clean;
      case "shape": {
        if (cls?.kind !== "shape") return clean;
        const normalizedShape: ShapeFilter =
          lower === "panorama" || lower === "pano" ? "panoramic" : (lower as ShapeFilter);
        return shapeFilterLabel(normalizedShape);
      }
      case "sort": {
        const sort = SORTS.find((option) => option.id === lower);
        return sort ? tr(SORTED_BY_KEYS[sort.id]) : clean;
      }
      case "after": return cls?.kind === "date" ? tr("searchui.after", { date: value }) : clean;
      case "before": return cls?.kind === "date" ? tr("searchui.before", { date: value }) : clean;
      default: return key![0]?.toUpperCase()+key!.slice(1)+" "+value;
    }
  }).join(" · ");
}

import type { ColorFamily } from "./logic.ts";
export type Saved = { query:string; name:string; color:ColorFamily|null; any:boolean; extra?:Refine; folderId?:string; folderName?:string };
export function readSearches(raw?:string): Saved[] {
  try {
    const values = JSON.parse(raw ?? "[]");
    if (!Array.isArray(values)) return [];
    return values.flatMap((value): Saved[] => {
      if (typeof value === "string" && value.trim()) return [{query:value,name:humanQuery(value),color:null,any:false}];
      if (!value || typeof value.name!=="string" || !value.name.trim() || typeof value.query!=="string") return [];
      const color = ["red","orange","yellow","green","cyan","blue","purple","pink","neutral"].includes(value.color)?value.color:null;
      if(value.extra!=null && !validRefine(value.extra))return [];
      const extra=value.extra;
      const folderId = typeof value.folderId === "string" && value.folderId ? value.folderId : undefined;
      const folderName = typeof value.folderName === "string" && value.folderName ? value.folderName : undefined;
      return value.query || color || extra || folderId
        ? [{query:value.query,name:value.name,color,any:value.any===true,...(extra?{extra}:{}),...(folderId?{folderId}:{}),...(folderName?{folderName}:{})}]
        : [];
    });
  } catch { return []; }
}

/** Resolve mobile calendar filters once, including across a time-zone boundary. */
export function desktopQuery(input:string, version=0) {
  const {keyword,options}=compileSearch(input,[]);
  const c=options.constraints!;
  if (!version) return {keyword};
  return {dsl:input, ...(Number.isFinite(c.after)?{afterMs:c.after}:{}),
    ...(Number.isFinite(c.before)?{beforeMs:c.before}:{})};
}

export type MatchAction = "favorite" | "unfavorite" | "seen" | "unseen" | "trash" | "rate" | "restore";
