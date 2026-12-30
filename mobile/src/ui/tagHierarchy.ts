// Pure hierarchical tag graph utilities shared by offline SQLite queries, in-memory filters,
// Smart Folders, deduplicated subtree counts, and collapsible nested tag browsers.
// Zero NitroUI imports so `node --test` tests the exact code the app runs.

import { FAVOURITE_TAG } from "./protocol.ts";

/** Compact child-tag -> parent-tag map emitted by `/api/library/info?mobile=1` (`tagParents`). */
export type TagParentsMap = Readonly<Record<string, string>>;

/** One tag entry returned by `GET /api/tag/list`. */
export interface TagListEntry {
  readonly id: number;
  readonly name: string;
  readonly group: string | null;
  readonly groupId: number | null;
  readonly parentId: number | null;
}

/** Sanitizes a raw `tagParents` object into a clean `{ [child]: parent }` record (ignoring self-links). */
export function normalizeTagParents(raw: unknown): Record<string, string> {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return {};
  const out: Record<string, string> = {};
  for (const [rawChild, rawParent] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof rawParent !== "string") continue;
    const child = rawChild.trim();
    const parent = rawParent.trim();
    if (!child || !parent) continue;
    if (child.toLowerCase() === parent.toLowerCase()) continue;
    if (child.toLowerCase() === FAVOURITE_TAG || parent.toLowerCase() === FAVOURITE_TAG) continue;
    out[child] = parent;
  }
  return out;
}

/** Builds a compact `{ [childName]: parentName }` map from a `GET /api/tag/list` payload. */
export function tagParentsFromTagList(entries: readonly TagListEntry[]): Record<string, string> {
  const byId = new Map<number, string>();
  for (const entry of entries) {
    const name = entry.name.trim();
    if (name && Number.isSafeInteger(entry.id)) byId.set(entry.id, name);
  }
  const out: Record<string, string> = {};
  for (const entry of entries) {
    if (entry.parentId === null || entry.parentId === entry.id) continue;
    const child = entry.name.trim();
    const parent = byId.get(entry.parentId);
    if (!child || !parent || child.toLowerCase() === parent.toLowerCase()) continue;
    if (child.toLowerCase() === FAVOURITE_TAG || parent.toLowerCase() === FAVOURITE_TAG) continue;
    out[child] = parent;
  }
  return out;
}

/** True when `tagParents` has at least one parent-child edge. */
export function hasTagHierarchy(tagParents: TagParentsMap | undefined): boolean {
  if (!tagParents) return false;
  for (const _ in tagParents) return true;
  return false;
}

/** Memoized client-side tag hierarchy index with cycle-safe descendant & ancestor traversal. */
export interface TagHierarchyIndex {
  readonly empty: boolean;
  /** Lowercase child -> lowercase parent. */
  readonly parentByLower: ReadonlyMap<string, string>;
  /** Lowercase parent -> direct child lowers. */
  readonly childrenByLower: ReadonlyMap<string, readonly string[]>;
  /** Lowercase tag -> canonical display spelling seen in `tagParents`. */
  readonly canonicalName: ReadonlyMap<string, string>;
  /** Every canonical tag name referenced as a parent or child in the graph. */
  readonly allNames: readonly string[];
  /** Lowercase `tag` plus every descendant tag (cycle-safe, memoized). */
  descendants(tag: string): ReadonlySet<string>;
  /** Ancestor lowers walking upward from `tag`'s parent (excluding `tag`, cycle-safe). */
  ancestors(tag: string): readonly string[];
  /** Display name of `tag`'s direct parent, or `null` when root. */
  parentOf(tag: string): string | null;
  /** True when `tag` has at least one direct child in the hierarchy. */
  hasChildren(tag: string): boolean;
  /** True when `candidate` equals `ancestor` or descends from it (cycle-check for reparenting). */
  isDescendantOrSelf(candidate: string, ancestor: string): boolean;
  /** Edge pairs `[childLower, parentLower]` for SQLite recursive CTE binding. */
  readonly edges: readonly (readonly [string, string])[];
}

const EMPTY_INDEX: TagHierarchyIndex = {
  empty: true,
  parentByLower: new Map(),
  childrenByLower: new Map(),
  canonicalName: new Map(),
  allNames: [],
  descendants(tag: string): ReadonlySet<string> {
    const lower = tag.trim().toLowerCase();
    return lower ? new Set([lower]) : new Set();
  },
  ancestors(): readonly string[] {
    return [];
  },
  parentOf(): string | null {
    return null;
  },
  hasChildren(): boolean {
    return false;
  },
  isDescendantOrSelf(candidate: string, ancestor: string): boolean {
    const a = ancestor.trim().toLowerCase();
    return Boolean(a && candidate.trim().toLowerCase() === a);
  },
  edges: [],
};

const hierarchyCache = new WeakMap<TagParentsMap, TagHierarchyIndex>();

/** Returns a memoized, cycle-safe `TagHierarchyIndex` for `tagParents`. */
export function tagHierarchyIndex(tagParents?: TagParentsMap): TagHierarchyIndex {
  if (!tagParents) return EMPTY_INDEX;
  const cached = hierarchyCache.get(tagParents);
  if (cached) return cached;

  const entries = Object.entries(tagParents);
  if (entries.length === 0) {
    hierarchyCache.set(tagParents, EMPTY_INDEX);
    return EMPTY_INDEX;
  }

  const parentByLower = new Map<string, string>();
  const childrenMutable = new Map<string, string[]>();
  const canonicalName = new Map<string, string>();
  const edges: [string, string][] = [];

  for (const [rawChild, rawParent] of entries) {
    if (typeof rawParent !== "string") continue;
    const child = rawChild.trim();
    const parent = rawParent.trim();
    if (!child || !parent) continue;
    const childLower = child.toLowerCase();
    const parentLower = parent.toLowerCase();
    if (childLower === parentLower) continue;
    if (childLower === FAVOURITE_TAG || parentLower === FAVOURITE_TAG) continue;
    if (!canonicalName.has(childLower)) canonicalName.set(childLower, child);
    if (!canonicalName.has(parentLower)) canonicalName.set(parentLower, parent);
    if (parentByLower.has(childLower)) continue;
    parentByLower.set(childLower, parentLower);
    edges.push([childLower, parentLower]);
    const list = childrenMutable.get(parentLower);
    if (list) list.push(childLower);
    else childrenMutable.set(parentLower, [childLower]);
  }

  if (edges.length === 0) {
    hierarchyCache.set(tagParents, EMPTY_INDEX);
    return EMPTY_INDEX;
  }

  const childrenByLower: ReadonlyMap<string, readonly string[]> = childrenMutable;
  const allNames = [...canonicalName.values()];
  const descendantMemo = new Map<string, ReadonlySet<string>>();
  const ancestorMemo = new Map<string, readonly string[]>();

  function descendants(tag: string): ReadonlySet<string> {
    const root = tag.trim().toLowerCase();
    if (!root) return new Set();
    const hit = descendantMemo.get(root);
    if (hit) return hit;
    const visited = new Set<string>([root]);
    const stack = [root];
    while (stack.length > 0) {
      const current = stack.pop()!;
      const kids = childrenByLower.get(current);
      if (!kids) continue;
      for (const kid of kids) {
        if (!visited.has(kid)) {
          visited.add(kid);
          stack.push(kid);
        }
      }
    }
    descendantMemo.set(root, visited);
    return visited;
  }

  function ancestors(tag: string): readonly string[] {
    const start = tag.trim().toLowerCase();
    if (!start) return [];
    const hit = ancestorMemo.get(start);
    if (hit) return hit;
    const chain: string[] = [];
    const visited = new Set<string>([start]);
    let cur = parentByLower.get(start);
    while (cur && !visited.has(cur)) {
      visited.add(cur);
      chain.push(cur);
      cur = parentByLower.get(cur);
    }
    ancestorMemo.set(start, chain);
    return chain;
  }

  function parentOf(tag: string): string | null {
    const parentLower = parentByLower.get(tag.trim().toLowerCase());
    if (!parentLower) return null;
    return canonicalName.get(parentLower) ?? parentLower;
  }

  function hasChildren(tag: string): boolean {
    const kids = childrenByLower.get(tag.trim().toLowerCase());
    return Boolean(kids && kids.length > 0);
  }

  function isDescendantOrSelf(candidate: string, ancestor: string): boolean {
    const target = candidate.trim().toLowerCase();
    const root = ancestor.trim().toLowerCase();
    if (!target || !root) return false;
    return descendants(root).has(target);
  }

  const index: TagHierarchyIndex = {
    empty: false,
    parentByLower,
    childrenByLower,
    canonicalName,
    allNames,
    descendants,
    ancestors,
    parentOf,
    hasChildren,
    isDescendantOrSelf,
    edges,
  };
  hierarchyCache.set(tagParents, index);
  return index;
}

/** Returns a new `TagParentsMap` with `tag` moved under `parent` (or promoted to root when `null`). */
export function withUpdatedTagParent(
  current: TagParentsMap | undefined,
  tag: string,
  parent: string | null,
): Record<string, string> {
  const next: Record<string, string> = {};
  const targetLower = tag.trim().toLowerCase();
  for (const [k, v] of Object.entries(current ?? {})) {
    if (k.toLowerCase() !== targetLower) next[k] = v;
  }
  const cleanParent = parent?.trim() ?? "";
  if (cleanParent && cleanParent.toLowerCase() !== targetLower) {
    next[tag.trim()] = cleanParent;
  }
  return next;
}

export interface TagTreeRow<T> {
  readonly entry: T;
  readonly depth: number;
  readonly hasChildren: boolean;
  readonly collapsed: boolean;
  /** Non-null when this tag has a parent that is NOT rendered as an ancestor in the same list. */
  readonly externalParent: string | null;
}

/**
 * Orders a list of tag entries into a depth-first collapsible tree using `tagParents`.
 * - Preserves relative sibling order from `entries`.
 * - When a tag's parent is absent from `entries` (for instance, in another tag group), places
 *   the tag at depth 0 and sets `externalParent` so callers can display a parent breadcrumb.
 * - When `filtering` is true, ignores `collapsed` so matching descendants stay visible.
 * - Strictly cycle-safe: every input entry appears at most once (and every entry appears when expanded).
 */
export function buildTagTreeRows<T extends { readonly name: string }>(
  entries: readonly T[],
  tagParents: TagParentsMap | undefined,
  collapsed: ReadonlySet<string>,
  filtering = false,
): TagTreeRow<T>[] {
  if (entries.length === 0) return [];
  const hierarchy = tagHierarchyIndex(tagParents);
  if (hierarchy.empty) {
    return entries.map((entry) => ({
      entry,
      depth: 0,
      hasChildren: false,
      collapsed: false,
      externalParent: null,
    }));
  }

  const entryByLower = new Map<string, T>();
  const order: string[] = [];
  for (const entry of entries) {
    const lower = entry.name.toLowerCase();
    if (entryByLower.has(lower)) continue;
    entryByLower.set(lower, entry);
    order.push(lower);
  }

  const localChildren = new Map<string, string[]>();
  const roots: string[] = [];

  for (const lower of order) {
    const parentLower = hierarchy.parentByLower.get(lower);
    if (parentLower && entryByLower.has(parentLower)) {
      const list = localChildren.get(parentLower);
      if (list) list.push(lower);
      else localChildren.set(parentLower, [lower]);
    } else {
      roots.push(lower);
    }
  }

  const rows: TagTreeRow<T>[] = [];
  const visited = new Set<string>();
  const hiddenByCollapse = new Set<string>();

  function markHiddenDescendants(lower: string) {
    const stack = [...(localChildren.get(lower) ?? [])];
    while (stack.length > 0) {
      const cur = stack.pop()!;
      if (hiddenByCollapse.has(cur) || visited.has(cur)) continue;
      hiddenByCollapse.add(cur);
      for (const kid of localChildren.get(cur) ?? []) stack.push(kid);
    }
  }

  function visit(lower: string, depth: number, inheritedParentInList: boolean) {
    if (visited.has(lower)) return;
    visited.add(lower);
    const entry = entryByLower.get(lower)!;
    const kids = localChildren.get(lower) ?? [];
    const isCollapsed = !filtering && kids.length > 0 && collapsed.has(lower);
    const externalParent = !inheritedParentInList ? hierarchy.parentOf(entry.name) : null;
    rows.push({
      entry,
      depth,
      hasChildren: kids.length > 0,
      collapsed: isCollapsed,
      externalParent,
    });
    if (isCollapsed) {
      markHiddenDescendants(lower);
    } else {
      for (const kid of kids) visit(kid, depth + 1, true);
    }
  }

  for (const root of roots) visit(root, 0, false);

  // Break any disconnected cycle among entries so no uncollapsed tag is ever hidden.
  for (const lower of order) {
    if (!visited.has(lower) && !hiddenByCollapse.has(lower)) visit(lower, 0, false);
  }

  return rows;
}
