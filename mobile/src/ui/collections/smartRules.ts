// Smart Folder rule editing: every rule a `CollectionQuery` can hold (scope and folder in `base`,
// text, search fields, tags, tag matching, color, extensions, media types, rating, shape, unseen,
// favorites and dates) as removable chips, plus the setters behind the inline tag, color, folder
// and extension controls, the "Save a copy" flow and the intent that opens a preset as a
// workspace collection.

import { tr, type TranslationKey } from "../../i18n/core.ts";
import { colorRuleLabel, mediaKindLabel, shapeFilterLabel } from "../filterLabels.ts";
import type { ColorFamily, TagFilter } from "../logic.ts";
import type {
  CollectionBase,
  CollectionQuery,
  SearchField,
  SmartFolderPreset,
  WorkspaceIntent,
} from "../studioContracts.ts";
import { smartPresetName } from "./presets.ts";
import { createCollectionQuery, mergeCollectionQueries, normalizeCollectionQuery } from "./query.ts";

export type SmartRuleKind =
  | "based"
  | "conflict"
  | "scope"
  | "folder"
  | "text"
  | "fields"
  | "tag"
  | "tagMatch"
  | "color"
  | "extension"
  | "kind"
  | "rating"
  | "shape"
  | "unseen"
  | "favorites"
  | "dateFrom"
  | "dateTo";

export interface SmartRuleChip {
  /** Stable id passed back to `removeSmartRule`. */
  readonly id: string;
  readonly kind: SmartRuleKind;
  readonly label: string;
}

export interface SmartFolderScope {
  readonly folderId: string;
  readonly recursive: boolean;
}

/** The editor state the Smart Folders screen keeps while a preset is open for editing. */
export interface SmartFolderDraft {
  readonly id: string | null;
  readonly name: string;
  readonly query: CollectionQuery;
}

const BASE_SCOPES = ["recent", "unsorted", "untagged", "favorites", "trash"] as const;
type BaseScope = (typeof BASE_SCOPES)[number];

const SCOPE_KEYS: Record<BaseScope, TranslationKey> = {
  recent: "nav.recent",
  unsorted: "nav.unsorted",
  untagged: "nav.untagged",
  favorites: "nav.favorites",
  trash: "nav.trash",
};

const SEARCH_FIELD_KEYS: Record<SearchField, TranslationKey> = {
  name: "smartui.field_name",
  tags: "smartui.field_tags",
  notes: "smartui.field_notes",
  url: "smartui.field_url",
  extension: "smartui.field_extension",
  folderName: "smartui.field_folder_name",
  folderDescription: "smartui.field_folder_description",
  ocrText: "smartui.text",
};

/** Splits a base into its folder scope and its scope tokens (`is:unsorted`, free search words). */
function decomposeBase(base: CollectionBase): { readonly folder: SmartFolderScope | null; readonly tokens: readonly string[] } {
  switch (base.kind) {
    case "all":
    case "smart":
      // A `smart` base gets its own "Based on" chip; it never has a folder or scope tokens.
      return { folder: null, tokens: [] };
    case "folder":
      return { folder: { folderId: base.folderId, recursive: base.recursive }, tokens: [] };
    case "search":
      return {
        folder: base.folderId ? { folderId: base.folderId, recursive: base.recursive !== false } : null,
        tokens: base.query.split(/\s+/).filter(Boolean),
      };
    default:
      return { folder: null, tokens: [`is:${base.kind}`] };
  }
}

function baseScopeOf(token: string): BaseScope | null {
  const name = token.startsWith("is:") ? token.slice(3) : "";
  return (BASE_SCOPES as readonly string[]).includes(name) ? (name as BaseScope) : null;
}

function composeBase(folder: SmartFolderScope | null, tokens: readonly string[]): CollectionBase {
  if (!folder && tokens.length === 0) return { kind: "all" };
  if (!folder && tokens.length === 1) {
    const scope = baseScopeOf(tokens[0]!);
    if (scope) return { kind: scope };
  }
  if (folder && tokens.length === 0) return { kind: "folder", folderId: folder.folderId, recursive: folder.recursive };
  return {
    kind: "search",
    query: tokens.join(" "),
    ...(folder ? { folderId: folder.folderId, recursive: folder.recursive } : {}),
  };
}

function scopeLabel(token: string): string {
  const scope = baseScopeOf(token);
  return scope ? tr(SCOPE_KEYS[scope]) : tr("smartui.rule_search", { text: token });
}

function dayLabel(ms: number): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

/** The folder scope a query is limited to, if any. */
export function smartFolderScope(query: CollectionQuery): SmartFolderScope | null {
  return decomposeBase(query.base).folder;
}

/** Whether the date bounds can never match (how `mergeCollectionQueries` marks conflicting rules). */
function conflicting(query: CollectionQuery): boolean {
  return query.dateFromMs !== undefined && query.dateToMs !== undefined && query.dateFromMs > query.dateToMs;
}

/**
 * Every active rule of `query` as a removable chip, in reading order. `folderName` resolves a
 * folder id to its display name; unknown folders still get a chip so the rule stays clearable.
 * A base that still references a Smart Folder (one `flattenSmartDraftQuery` could not resolve)
 * gets a "Based on <name>" chip, named by `presetName`. Date bounds that can never match show as
 * one "No matches (conflicting rules)" chip instead of two 1970 dates.
 */
export function smartRuleChips(
  query: CollectionQuery,
  folderName: (folderId: string) => string | undefined = () => undefined,
  presetName: (presetId: string) => string | undefined = () => undefined,
): SmartRuleChip[] {
  const chips: SmartRuleChip[] = [];
  if (query.base.kind === "smart") {
    const name = presetName(query.base.presetId);
    chips.push({ id: "based", kind: "based", label: name ? tr("smartui.rule_based_on", { name }) : tr("smartui.rule_based_on_missing") });
  }
  if (conflicting(query)) chips.push({ id: "conflict", kind: "conflict", label: tr("smartui.rule_conflict") });
  const { folder, tokens } = decomposeBase(query.base);
  if (folder) {
    const name = folderName(folder.folderId) ?? tr("smartui.unknown_folder");
    chips.push({ id: "folder", kind: "folder", label: tr(folder.recursive ? "searchui.in" : "smartui.rule_in_folder_only", { name }) });
  }
  for (const token of tokens) chips.push({ id: `scope:${token}`, kind: "scope", label: scopeLabel(token) });
  // The editor keeps typed text raw (a trailing space survives typing), so trim for display.
  const text = query.searchText?.trim();
  if (text) chips.push({ id: "text", kind: "text", label: `"${text}"` });
  if (query.searchFields?.length) chips.push({ id: "fields", kind: "fields", label: tr("smartui.rule_search_in", { fields: query.searchFields.map((field) => tr(SEARCH_FIELD_KEYS[field])).join(", ") }) });
  const tags = query.tagFilter;
  if (tags) {
    for (const tag of tags.include) chips.push({ id: `tag:+:${tag}`, kind: "tag", label: `+${tag}` });
    for (const tag of tags.required ?? []) chips.push({ id: `tag:=:${tag}`, kind: "tag", label: `+${tr("smartui.rule_required_tag", { tag })}` });
    for (const tag of tags.exclude) chips.push({ id: `tag:-:${tag}`, kind: "tag", label: `−${tag}` });
    if (tags.rule === "or") chips.push({ id: "tagMatch", kind: "tagMatch", label: tr("smartui.rule_any_tag") });
  }
  if (query.colorFamily) chips.push({ id: "color", kind: "color", label: colorRuleLabel(query.colorFamily) });
  for (const ext of query.extensions ?? []) chips.push({ id: `ext:${ext}`, kind: "extension", label: `.${ext}` });
  for (const kind of query.kinds ?? []) chips.push({ id: `kind:${kind}`, kind: "kind", label: mediaKindLabel(kind) });
  if (query.rating && query.rating.mode !== "any") {
    const { mode, stars } = query.rating;
    chips.push({ id: "rating", kind: "rating", label: mode === "min" ? `≥${stars} ★` : stars === 0 ? tr("filter.unrated") : `${stars} ★` });
  }
  if (query.shape) chips.push({ id: "shape", kind: "shape", label: shapeFilterLabel(query.shape) });
  if (query.unseenOnly) chips.push({ id: "unseen", kind: "unseen", label: tr("filter.unseen") });
  if (query.favoritesOnly) chips.push({ id: "favorites", kind: "favorites", label: tr("smartui.rule_favorites_only") });
  if (!conflicting(query)) {
    if (query.dateFromMs !== undefined) chips.push({ id: "dateFrom", kind: "dateFrom", label: tr("smartui.rule_from", { date: dayLabel(query.dateFromMs) }) });
    if (query.dateToMs !== undefined) chips.push({ id: "dateTo", kind: "dateTo", label: tr("smartui.rule_until", { date: dayLabel(query.dateToMs) }) });
  }
  return chips;
}

function withTags(query: CollectionQuery, tags: TagFilter | undefined): CollectionQuery {
  const { tagFilter: _old, ...rest } = query;
  return normalizeCollectionQuery(tags ? { ...rest, tagFilter: tags } : rest);
}

function without<K extends keyof CollectionQuery>(query: CollectionQuery, ...keys: K[]): CollectionQuery {
  const next: Record<string, unknown> = { ...query };
  for (const key of keys) delete next[key];
  return normalizeCollectionQuery(next as unknown as CollectionQuery);
}

/** Clears the one rule `chipId` (from `smartRuleChips`) names and leaves every other rule alone. */
export function removeSmartRule(query: CollectionQuery, chipId: string): CollectionQuery {
  if (chipId === "based") return query.base.kind === "smart" ? normalizeCollectionQuery({ ...query, base: { kind: "all" } }) : query;
  if (chipId === "conflict") return without(query, "dateFromMs", "dateToMs");
  if (chipId === "folder") {
    return normalizeCollectionQuery({ ...query, base: composeBase(null, decomposeBase(query.base).tokens) });
  }
  if (chipId.startsWith("scope:")) {
    const token = chipId.slice("scope:".length);
    const { folder, tokens } = decomposeBase(query.base);
    const index = tokens.indexOf(token);
    if (index < 0) return query;
    return normalizeCollectionQuery({ ...query, base: composeBase(folder, tokens.filter((_, i) => i !== index)) });
  }
  if (chipId.startsWith("tag:")) {
    const tags = query.tagFilter;
    if (!tags) return query;
    const sign = chipId.charAt(4);
    const tag = chipId.slice(6);
    return withTags(query, {
      include: sign === "+" ? tags.include.filter((t) => t !== tag) : tags.include,
      exclude: sign === "-" ? tags.exclude.filter((t) => t !== tag) : tags.exclude,
      rule: tags.rule,
      ...(tags.required ? { required: sign === "=" ? tags.required.filter((t) => t !== tag) : tags.required } : {}),
    });
  }
  if (chipId === "tagMatch") return query.tagFilter ? withTags(query, { ...query.tagFilter, rule: "and" }) : query;
  if (chipId.startsWith("ext:")) {
    const ext = chipId.slice(4);
    return normalizeCollectionQuery({ ...query, extensions: (query.extensions ?? []).filter((e) => e !== ext) });
  }
  if (chipId.startsWith("kind:")) {
    const kind = chipId.slice(5);
    return normalizeCollectionQuery({ ...query, kinds: (query.kinds ?? []).filter((k) => k !== kind) });
  }
  switch (chipId) {
    case "text": return without(query, "searchText", "searchFields");
    case "fields": return without(query, "searchFields");
    case "color": return without(query, "colorFamily");
    case "rating": return without(query, "rating");
    case "shape": return without(query, "shape");
    case "unseen": return without(query, "unseenOnly");
    case "favorites": return without(query, "favoritesOnly");
    case "dateFrom": return without(query, "dateFromMs");
    case "dateTo": return without(query, "dateToMs");
    default: return query;
  }
}

/**
 * Adds `tag` to the included or excluded tags, moving it out of the other list. Including a tag
 * that is already required leaves it required: under "Match any" an included tag is only one of
 * several options, so moving it would quietly loosen the rule.
 */
export function addSmartTagRule(query: CollectionQuery, tag: string, mode: "include" | "exclude"): CollectionQuery {
  const clean = tag.trim();
  if (!clean) return query;
  const lower = clean.toLowerCase();
  const tags = query.tagFilter ?? { include: [], exclude: [], rule: "and" as const };
  if (mode === "include" && tags.required?.some((t) => t.toLowerCase() === lower)) return query;
  const keep = (list: readonly string[]) => list.filter((t) => t.toLowerCase() !== lower);
  return withTags(query, {
    include: mode === "include" ? [...keep(tags.include), clean] : keep(tags.include),
    exclude: mode === "exclude" ? [...keep(tags.exclude), clean] : keep(tags.exclude),
    rule: tags.rule,
    ...(tags.required ? { required: keep(tags.required) } : {}),
  });
}

/** Switches between matching all included tags (`and`) or any of them (`or`). */
export function setSmartTagMatchRule(query: CollectionQuery, rule: "and" | "or"): CollectionQuery {
  return query.tagFilter ? withTags(query, { ...query.tagFilter, rule }) : query;
}

export function setSmartColorRule(query: CollectionQuery, color: ColorFamily | null): CollectionQuery {
  return color ? normalizeCollectionQuery({ ...query, colorFamily: color }) : without(query, "colorFamily");
}

/** Adds one or more extensions (`"jpg, .png"`), lower-cased and without leading dots. */
export function addSmartExtensionRule(query: CollectionQuery, input: string): CollectionQuery {
  const added = input.split(/[\s,]+/).map((e) => e.trim().replace(/^\.+/, "").toLowerCase()).filter(Boolean);
  if (added.length === 0) return query;
  return normalizeCollectionQuery({ ...query, extensions: [...(query.extensions ?? []), ...added] });
}

/**
 * Limits the query to `folder` (or, with null, lifts the folder limit) while keeping its
 * Unsorted/Untagged scope. Recent and Trash have no folder form and are dropped; Favorites
 * becomes the "Favorites only" rule. A base that references a Smart Folder is left alone, since
 * replacing it would drop that preset's rules: remove the "Based on" rule first.
 */
export function setSmartFolderRule(query: CollectionQuery, folder: SmartFolderScope | null): CollectionQuery {
  if (query.base.kind === "smart") return query;
  const { tokens } = decomposeBase(query.base);
  if (!folder) return normalizeCollectionQuery({ ...query, base: composeBase(null, tokens) });
  const favorites = tokens.includes("is:favorites");
  const kept = tokens.filter((t) => t !== "is:recent" && t !== "is:trash" && t !== "is:favorites");
  return normalizeCollectionQuery({
    ...query,
    base: composeBase(folder, kept),
    ...(favorites ? { favoritesOnly: true } : {}),
  });
}

/**
 * Resolves a query whose base references a Smart Folder (a draft started from a smart collection
 * with filters on, or a local preset saved that way before rules were flattened) into that
 * preset's own rules plus the query's, following chains of references, so every rule shows as a
 * chip and none is lost when the folder rule rewrites the base. The result is a snapshot: later
 * edits to the referenced preset no longer flow through. A missing or unsupported preset, or a
 * reference cycle, keeps the `smart` base (shown as a "Based on" chip) instead of widening to
 * All Items.
 */
export function flattenSmartDraftQuery(
  query: CollectionQuery,
  presets: readonly SmartFolderPreset[],
  seen: ReadonlySet<string> = new Set(),
): CollectionQuery {
  if (query.base.kind !== "smart") return query;
  const presetId = query.base.presetId;
  if (seen.has(presetId)) return query;
  const preset = presets.find((p) => p.id === presetId && p.supported);
  if (!preset) return query;
  const resolved = flattenSmartDraftQuery(preset.query, presets, new Set([...seen, presetId]));
  if (resolved.base.kind === "smart") return query;
  const { base: _base, ...overlay } = query;
  return mergeCollectionQueries(resolved, overlay);
}

/** The editor state for an existing local preset: its rules flattened so each is a chip. */
export function editSmartPresetDraft(preset: SmartFolderPreset, presets: readonly SmartFolderPreset[]): SmartFolderDraft {
  return { id: preset.id, name: preset.name, query: flattenSmartDraftQuery(preset.query, presets) };
}

/**
 * A local copy of `preset` (any Smart Folder reference in its base flattened through `presets`,
 * as in `flattenSmartDraftQuery`), the editor state that opens it, and the confirmation toast.
 */
export function duplicateSmartPreset(
  preset: SmartFolderPreset,
  presets: readonly SmartFolderPreset[] = [],
  now = Date.now(),
): { readonly copy: SmartFolderPreset; readonly draft: SmartFolderDraft; readonly toast: string } {
  const copy: SmartFolderPreset = {
    id: `local:${now}`,
    name: tr("smartui.copy_name", { name: smartPresetName(preset) }),
    origin: "local",
    query: flattenSmartDraftQuery(preset.query, presets),
    supported: true,
  };
  return {
    copy,
    draft: { id: copy.id, name: copy.name, query: copy.query },
    toast: tr("smartui.saved_on_device_named", { name: copy.name }),
  };
}

/**
 * Opens `preset` as a workspace collection. The base references the preset so the collection
 * resolves its full query (tags, color, folder, extensions, …) through `compileCollectionQuery`.
 */
export function smartPresetOpenIntent(preset: SmartFolderPreset): Extract<WorkspaceIntent, { kind: "openCollection" }> {
  return {
    kind: "openCollection",
    title: smartPresetName(preset),
    query: createCollectionQuery({ kind: "smart", presetId: preset.id }, { sort: preset.query.sort }),
  };
}
