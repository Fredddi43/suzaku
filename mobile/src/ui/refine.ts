import type { TranslationKey } from "../i18n/core.ts";
import type { PhoenixFolder, PhoenixItem } from "./protocol.ts";
import type { ColorFamily } from "./logic.ts";
import type { Saved } from "./search.ts";
import { tagToken } from "./tagToken.ts";

export const fields = {
  name: "sort.name",
  tags: "filter.tags",
  url: "refine.field_url",
  notes: "inspector.notes",
  extension: "refine.field_extension",
  folder_name: "searchui.folder",
  folder_description: "refine.field_folder_description",
  ocr_text: "smartui.text",
} satisfies Record<string, TranslationKey>;
export type FieldName = keyof typeof fields;

/**
 * Full value signature for scrolling Search `ActiveFiltersBar` header rows so replacing one tag,
 * format, rating, shape, color, or omit refinement always invalidates cached `List` cells.
 */
export function searchActiveFiltersSig(
  filters: {
    readonly tagFilter: { readonly include: readonly string[]; readonly exclude: readonly string[]; readonly rule: string };
    readonly shape: string | null;
    readonly rating: unknown;
    readonly kinds: readonly string[];
    readonly formats: readonly string[];
    readonly unseenOnly: boolean;
    readonly favoritesOnly: boolean;
  },
  colorFamily: ColorFamily | null,
  headerWidth: number,
  extra: Refine,
): string {
  return JSON.stringify([
    colorFamily,
    filters.tagFilter.include,
    filters.tagFilter.exclude,
    filters.tagFilter.rule,
    filters.shape,
    filters.rating,
    filters.kinds,
    filters.formats,
    filters.unseenOnly,
    filters.favoritesOnly,
    extra,
    headerWidth,
  ]);
}
export const ranges = {
  size_bytes: "Size in bytes",
  width: "Width in pixels",
  height: "Height in pixels",
  duration_ms: "Duration in ms",
  ratio: "Width ÷ height",
};
export type Bound = keyof typeof ranges;
export type Span = { min?: number | null; max?: number | null };
export const periods = {
  Today: "refine.period_today",
  Yesterday: "refine.period_yesterday",
  Last7Days: "refine.period_7_days",
  Last30Days: "refine.period_30_days",
  Last90Days: "refine.period_90_days",
  LastYear: "refine.period_12_months",
  Custom: "refine.period_custom",
} satisfies Record<string, TranslationKey>;
type Period = { preset: keyof typeof periods; from_ms?: number | null; to_ms?: number | null };
export type Refine = Partial<Record<Bound, Span | null>> & {
  scope?: Partial<Record<FieldName, boolean>>;
  added?: Period | null;
  modified?: Period | null;
  rating_set?: number;
  has_note?: boolean | null;
  has_url?: boolean | null;
  note_text?: string;
  url_text?: string;
  folders?: number[];
  digest?: string;
  omit?: string;
};
// Read the query subset supported by this client. Reject malformed entries
// before binding to SQLite or rendering controls.
export function validRefine(raw: unknown): raw is Refine {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return false;
  const x = raw as Refine;
  const numeric = (v: unknown) => v == null || Number.isFinite(v);
  if (
    x.scope != null &&
    (typeof x.scope !== "object" ||
      !Object.entries(x.scope).every(([k, v]) => Object.hasOwn(fields, k) && typeof v === "boolean"))
  )
    return false;
  if (x.folders != null && (!Array.isArray(x.folders) || !x.folders.every(Number.isSafeInteger))) return false;
  if (![x.has_note, x.has_url].every((v) => v == null || typeof v === "boolean")) return false;
  if (![x.note_text, x.url_text, x.omit, x.digest].every((v) => v == null || typeof v === "string"))
    return false;
  if (x.rating_set != null && (!Number.isInteger(x.rating_set) || x.rating_set < 0 || x.rating_set > 63))
    return false;
  for (const time of [x.added, x.modified])
    if (
      time != null &&
      (!Object.hasOwn(periods, time.preset) || !numeric(time.from_ms) || !numeric(time.to_ms))
    )
      return false;
  return (Object.keys(ranges) as Bound[]).every((k) => {
    const b = x[k];
    return b == null || (typeof b === "object" && numeric(b.min) && numeric(b.max));
  });
}

export function windowOf(period: Period, now: number) {
  if (period.preset === "Custom") return [period.from_ms, period.to_ms] as const;
  const start = new Date(now);
  start.setHours(0, 0, 0, 0);
  const end = new Date(start);
  if (period.preset !== "Yesterday") end.setDate(end.getDate() + 1);
  if (period.preset === "LastYear") {
    start.setDate(start.getDate() - 364);
  } else
    start.setDate(
      start.getDate() - { Today: 0, Yesterday: 1, Last7Days: 6, Last30Days: 29, Last90Days: 89 }[period.preset],
    );
  return [start.getTime(), end.getTime()] as const;
}

export function boundsOf(x: Refine, now: number) {
  const bounds: [keyof typeof ranges | "modified" | "created", Span][] = [];
  for (const key of Object.keys(ranges) as Bound[]) {
    const b = x[key];
    if (b && (b.min != null || b.max != null)) bounds.push([key, b]);
  }
  for (const key of ["added", "modified"] as const) {
    if (!x[key]) continue;
    const [min, to] = windowOf(x[key], now);
    bounds.push([key === "added" ? "created" : "modified", { min, max: to == null ? null : to - 1 }]);
  }
  return bounds;
}
export function isOcrOnlyScope(scope: Partial<Record<FieldName, boolean>> | undefined): boolean {
  if (!scope) return false;
  const enabled = (Object.keys(scope) as FieldName[]).filter((k) => scope[k] === true);
  return enabled.length === 1 && enabled[0] === "ocr_text";
}

export function activeRefine(x: Refine) {
  return !!(
    x.digest ||
    x.omit ||
    x.scope ||
    x.folders?.length ||
    x.rating_set ||
    x.has_note != null ||
    x.has_url != null ||
    x.note_text ||
    x.url_text ||
    boundsOf(x, Date.now()).length
  );
}

export function resolveRefine(x: Refine, folders: readonly PhoenixFolder[], terms: string[], now: number) {
  const bounds = boundsOf(x, now);
  const scope = x.scope;
  const scoped = scope
    ? terms.map((term) => {
        const ids = new Set<string>();
        if (scope.folder_name || scope.folder_description)
          for (const f of folders) {
            if (
              (scope.folder_name && f.name.toLowerCase().includes(term)) ||
              (scope.folder_description && f.description?.toLowerCase().includes(term))
            )
              ids.add(f.id);
          }
        return { term, ids };
      })
    : [];
  const subtree = new Set<string>();
  if (x.folders?.length) {
    const children = new Map<string, string[]>();
    const roots = new Set(x.folders);
    for (const f of folders) {
      if (f.numericId != null && roots.has(f.numericId)) subtree.add(f.id);
      if (f.parentId) {
        if (!children.has(f.parentId)) children.set(f.parentId, []);
        children.get(f.parentId)!.push(f.id);
      }
    }
    for (const id of subtree) for (const child of children.get(id) ?? []) subtree.add(child);
  }
  function matches(i: PhoenixItem) {
    if (x.omit === i.id || (x.digest && x.digest.toLowerCase() !== (i.blake3 ?? "").toLowerCase())) return false;
    if (x.folders?.length && !i.folders.some((id) => subtree.has(id))) return false;
    if (x.rating_set && !(x.rating_set & (1 << i.star))) return false;
    if (x.has_note != null && !!i.annotation !== x.has_note) return false;
    if (x.has_url != null && !!i.url !== x.has_url) return false;
    if (x.note_text && !i.annotation.toLowerCase().includes(x.note_text.toLowerCase())) return false;
    if (x.url_text && !i.url.toLowerCase().includes(x.url_text.toLowerCase())) return false;
    for (const [key, b] of bounds) {
      const n =
        key === "size_bytes"
          ? i.size
          : key === "duration_ms"
            ? i.durationMs
            : key === "created"
              ? (i.createdAt ?? i.modifiedAt)
              : key === "modified"
                ? i.modifiedAt
                : key === "ratio"
                  ? i.width && i.height
                    ? i.width / i.height
                    : undefined
                  : i[key];
      if (n == null || (b.min != null && n < b.min) || (b.max != null && n > b.max)) return false;
    }
    return (
      !scope ||
      scoped.every(
        ({ term, ids }) =>
          (scope.name && i.name.toLowerCase().includes(term)) ||
          (scope.tags && i.tags.some((t) => t.toLowerCase().includes(term))) ||
          (scope.extension &&
            !!term.replace(/^\./, "") &&
            i.ext.toLowerCase().includes(term.replace(/^\./, ""))) ||
          (scope.notes && i.annotation.toLowerCase().includes(term)) ||
          (scope.url && i.url.toLowerCase().includes(term)) ||
          (scope.ocr_text && !!i.ocrText && i.ocrText.toLowerCase().includes(term)) ||
          i.folders.some((id) => ids.has(id)),
      )
    );
  }
  return { x, bounds, subtree, scoped, matches };
}

export const FONT_EXTENSIONS = ["ttf", "otf", "woff", "woff2", "ttc"] as const;
export const MODEL_3D_EXTENSIONS = ["glb", "gltf", "obj", "fbx", "stl"] as const;

/** Every `extra` key that `resolveRefine` on mobile can actually evaluate. */
const SUPPORTED_REFINE_KEYS = new Set<string>([
  "scope",
  "added",
  "modified",
  "size_bytes",
  "width",
  "height",
  "duration_ms",
  "ratio",
  "rating_set",
  "folders",
  "has_url",
  "url_text",
  "has_note",
  "note_text",
  "digest",
  "omit",
]);

function isEmptyExtraValue(value: unknown): boolean {
  if (value == null) return true;
  if (typeof value === "string") return value.trim() === "";
  if (Array.isArray(value)) return value.length === 0;
  if (typeof value === "object") {
    return Object.values(value as Record<string, unknown>).every(isEmptyExtraValue);
  }
  return false;
}

/** Validates a `bbox:minLat,minLon,maxLat,maxLon` value matching `phoenix_core::GeoBbox::new`. */
export function isValidBboxValue(value: string): boolean {
  const parts = value.split(",").map((s) => s.trim());
  if (parts.length !== 4 || parts.some((p) => p === "")) return false;
  const nums = parts.map(Number);
  if (nums.some((n) => !Number.isFinite(n))) return false;
  const [minLat, minLon, maxLat, maxLon] = nums as [number, number, number, number];
  return (
    minLat >= -90 &&
    maxLat <= 90 &&
    minLon >= -180 &&
    maxLon <= 180 &&
    minLat <= maxLat &&
    minLon <= maxLon
  );
}

/** True when `query` contains any server-only GPS operator (`has:gps`, `-has:gps`, `bbox:...`). */
export function hasServerOnlyGpsOperator(query: string): boolean {
  const tokens = query.match(/(?:[^"\s]+|"[^"]*"?)+/g) ?? [];
  for (const raw of tokens) {
    const token = raw.replace(/"/g, "");
    const match = /^(-?#|[^:]+:)(.+)$/.exec(token);
    if (!match) continue;
    const key = match[1]!.toLowerCase();
    const value = match[2]!.trim().toLowerCase();
    if ((key === "has:" || key === "-has:") && value === "gps") return true;
    if (key === "bbox:" && isValidBboxValue(value)) return true;
  }
  return false;
}

/** True when `query` contains any server-only search operator (`has:gps`, `bbox:`, `exact_tag:`, `-exact_tag:`). */
export function hasServerOnlySearchOperator(query: string): boolean {
  const tokens = query.match(/(?:[^"\s]+|"[^"]*"?)+/g) ?? [];
  for (const raw of tokens) {
    const token = raw.replace(/"/g, "");
    const match = /^(-?#|[^:]+:)(.+)$/.exec(token);
    if (!match) continue;
    const key = match[1]!.toLowerCase();
    const value = match[2]!.trim().toLowerCase();
    if (!value) continue;
    if ((key === "has:" || key === "-has:") && value === "gps") return true;
    if (key === "bbox:" && isValidBboxValue(value)) return true;
    if (key === "exact_tag:" || key === "-exact_tag:") return true;
  }
  return false;
}

// Desktop SmartFolderPreset::to_json. Keep definitions read-only, and never
// silently broaden a preset when a desktop-only predicate (such as `extra.exif`
// or `extra.custom_color`) is present.
export function smartFolder(raw: unknown): Saved | undefined {
  const p = raw as Record<string, unknown>;
  if (!p || typeof p.name !== "string" || !p.name || typeof p.id !== "string") return;
  if (p.extra != null && (typeof p.extra !== "object" || Array.isArray(p.extra))) return;
  const rawExtra = (p.extra ?? {}) as Record<string, unknown>;
  for (const [key, value] of Object.entries(rawExtra)) {
    if (!SUPPORTED_REFINE_KEYS.has(key) && !isEmptyExtraValue(value)) return;
  }
  const extra: Refine = {};
  for (const [key, value] of Object.entries(rawExtra)) {
    if (SUPPORTED_REFINE_KEYS.has(key)) {
      (extra as Record<string, unknown>)[key] = value;
    }
  }
  const strings = (value: unknown): string[] =>
    Array.isArray(value) && value.every((v) => typeof v === "string") ? value : [];
  if (
    !validRefine(extra) ||
    [p.tags, p.excluded_tags, p.extensions, p.kinds].some(
      (v) => v != null && (!Array.isArray(v) || v.length !== strings(v).length),
    )
  )
    return;
  if (p.min_rating != null && (!Number.isInteger(p.min_rating) || Number(p.min_rating)<0 || Number(p.min_rating)>5)) return;
  if (p.search_query != null && typeof p.search_query !== "string") return;
  if (typeof p.search_query === "string" && hasServerOnlySearchOperator(p.search_query)) return;
  if (Array.isArray(p.exact_tags) && p.exact_tags.length > 0) return;
  if (Array.isArray(p.exact_excluded_tags) && p.exact_excluded_tags.length > 0) return;
  if (p.orientation != null && !["square", "landscape", "portrait"].includes(String(p.orientation))) return;
  if (
    p.color != null &&
    !["monochrome", "red", "orange", "yellow", "green", "cyan", "blue", "purple", "pink"].includes(
      String(p.color),
    )
  )
    return;
  const rawKinds = strings(p.kinds).map((k) => k.trim().toLowerCase());
  const color = p.color === "monochrome" ? "neutral" : (p.color as ColorFamily | null);
  const validMediaKinds = new Set(["image", "video", "animated_image", "other"]);
  const hasFontKind = rawKinds.some((k) => k === "font" || k === "fonts");
  const mediaKinds = rawKinds.filter((k) => k !== "font" && k !== "fonts");
  if (
    (Array.isArray(p.oklab_bins) && p.oklab_bins.length) ||
    mediaKinds.some((k) => !validMediaKinds.has(k)) ||
    (hasFontKind && mediaKinds.length > 0) ||
    [...strings(p.tags), ...strings(p.excluded_tags)].some((t) => t.includes('"'))
  )
    return;
  let extensions = strings(p.extensions).map((e) => e.trim().replace(/^\.+/, "").toLowerCase()).filter(Boolean);
  if (hasFontKind) {
    const fontSet = new Set<string>(FONT_EXTENSIONS);
    if (extensions.length === 0) {
      extensions = [...FONT_EXTENSIONS];
    } else {
      extensions = extensions.filter((e) => fontSet.has(e));
      if (extensions.length === 0) return;
    }
  }
  const query = [
    p.search_query,
    ...strings(p.tags).map(tagToken),
    ...strings(p.excluded_tags).map((t) => "-" + tagToken(t)),
    p.tag_untagged || p.untagged_only ? "is:untagged" : "",
    p.unsorted_only ? "is:unsorted" : "",
    p.favourites_only ? "is:fav" : "",
    p.unseen_only ? "is:unseen" : "",
    p.min_rating ? "rating:" + p.min_rating : "",
    p.orientation ? "shape:" + p.orientation : "",
    ...mediaKinds.map((k) => "kind:" + (k === "animated_image" ? "gif" : k)),
    ...extensions.map((e) => "ext:" + e),
  ]
    .filter(Boolean)
    .join(" ");
  const s = extra.scope;
  const defaultScope =
    s?.name && s.url && s.notes && s.tags && s.ocr_text !== false && !s.folder_name && !s.folder_description && !s.extension;
  return {
    query,
    name: p.name,
    any: p.tags_any === true,
    color: color ?? null,
    extra: { ...extra, scope: defaultScope ? undefined : s },
  };
}
