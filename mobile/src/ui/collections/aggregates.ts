// Pure aggregate computations for sidebar counts, grouped tag browser entries,
// exact BLAKE3 duplicate clusters, and random folder/image selection.
// Shared by demo mode, SQLite row mergers and unit tests.

import { tr } from "../../i18n/core.ts";
import { isFavourite, naturalCompare } from "../logic.ts";
import { FAVOURITE_TAG, lockedFolderSubtreeIds, type PhoenixFolder, type PhoenixItem, type TagGroup } from "../protocol.ts";
import type { DuplicateCluster, SidebarCounts, TagSummaryEntry } from "../studioContracts.ts";
import { tagHierarchyIndex, type TagParentsMap } from "../tagHierarchy.ts";

/** Desktop sidebar Recent badge cap (`min(active, 5000)` -> "5,000+"). */
export const SIDEBAR_RECENT_CAP = 5_000;

const BLAKE3_RE = /^[0-9a-f]{64}$/i;

export function isValidBlake3(digest: string | undefined): digest is string {
  return typeof digest === "string" && BLAKE3_RE.test(digest);
}

/** Computes exact `SidebarCounts` from in-memory items (demo mode & unindexed fallback). */
export function sidebarCountsFromItems(
  activeItems: readonly PhoenixItem[],
  trashedItems: readonly PhoenixItem[] = [],
  tagGroups: readonly TagGroup[] = [],
  tagParents?: TagParentsMap,
): SidebarCounts {
  let all = 0;
  let unsorted = 0;
  let favorites = 0;
  let untagged = 0;
  let trash = trashedItems.length;
  const distinctTags = new Set<string>();
  const digestCounts = new Map<string, number>();

  for (const group of tagGroups) {
    for (const tag of group.tags) {
      const key = tag.toLowerCase();
      if (key && key !== FAVOURITE_TAG) distinctTags.add(key);
    }
  }
  for (const name of tagHierarchyIndex(tagParents).allNames) {
    const key = name.toLowerCase();
    if (key && key !== FAVOURITE_TAG) distinctTags.add(key);
  }

  for (const item of activeItems) {
    if (item.trashed) {
      trash += 1;
      continue;
    }
    all += 1;
    if (item.folders.length === 0) unsorted += 1;
    if (isFavourite(item)) favorites += 1;
    if (item.tags.length === 0) untagged += 1;
    for (const tag of item.tags) {
      const key = tag.toLowerCase();
      if (key && key !== FAVOURITE_TAG) distinctTags.add(key);
    }
    if (isValidBlake3(item.blake3)) {
      const d = item.blake3.toLowerCase();
      digestCounts.set(d, (digestCounts.get(d) ?? 0) + 1);
    }
  }

  let duplicateClusters = 0;
  for (const count of digestCounts.values()) {
    if (count > 1) duplicateClusters += 1;
  }

  return {
    all,
    recent: Math.min(all, SIDEBAR_RECENT_CAP),
    unsorted,
    favorites,
    tags: distinctTags.size,
    untagged,
    duplicates: duplicateClusters,
    trash,
  };
}

/**
 * Reconciles local/partial SQLite sidebar counts with authoritative desktop library totals
 * so a 1.5M library never shows a 4,096 partial-window count in All Items / Recent.
 */
export function reconcileSidebarCounts(
  local: SidebarCounts,
  stats: { readonly totalItems?: number; readonly totalTags?: number },
  partial: boolean,
): SidebarCounts {
  const localAll = local.all ?? 0;
  const localTags = local.tags ?? 0;
  const serverAll = Math.max(0, Math.round(stats.totalItems ?? 0));
  const serverTags = Math.max(0, Math.round(stats.totalTags ?? 0));
  const all = partial || serverAll > localAll + 250 ? Math.max(localAll, serverAll) : localAll;
  const tags = partial || serverTags > localTags ? Math.max(localTags, serverTags) : localTags;
  return {
    ...local,
    all,
    recent: Math.min(all, SIDEBAR_RECENT_CAP),
    tags,
  };
}

/**
 * Merges `libraryStats.tagGroups`, `tagParents`, and indexed tag counts by folded lowercase name.
 * - Preserves display spelling from tag groups (or hierarchy / assigned tag when ungrouped).
 * - Retains group members and parent container tags even with zero direct assignments.
 * - Appends ungrouped assigned & container tags with `group: null, color: null`.
 * - Annotates `parent` and `hasChildren` when a tag hierarchy is present.
 * - Filters by `term` matching either tag name or group name (keeping ancestor context when a
 *   descendant matches so nested trees stay navigable).
 */
export function mergeTagSummaries(
  assignedCounts: ReadonlyMap<string, { readonly name: string; readonly count: number }>,
  tagGroups: readonly TagGroup[] = [],
  term = "",
  tagParents?: TagParentsMap,
): TagSummaryEntry[] {
  const needle = term.trim().toLowerCase();
  const hierarchy = tagHierarchyIndex(tagParents);
  const entries: TagSummaryEntry[] = [];
  const placed = new Set<string>();

  // When searching with a hierarchy, also match a parent tag if any of its descendants match.
  const ancestorMatchesNeedle = new Set<string>();
  if (needle !== "" && !hierarchy.empty) {
    const check = (rawTag: string, groupMatches = false) => {
      const lower = rawTag.toLowerCase();
      if (groupMatches || lower.includes(needle)) {
        for (const anc of hierarchy.ancestors(lower)) ancestorMatchesNeedle.add(anc);
      }
    };
    for (const group of tagGroups) {
      const groupMatches = group.name.toLowerCase().includes(needle);
      for (const rawTag of group.tags) check(rawTag, groupMatches);
    }
    for (const [lower] of assignedCounts.entries()) check(lower);
    for (const name of hierarchy.allNames) check(name);
  }

  const annotate = (
    name: string,
    group: string | null,
    color: string | null,
    count: number,
  ): TagSummaryEntry => {
    if (hierarchy.empty) return { name, group, color, count };
    const parent = hierarchy.parentOf(name);
    const hasChildren = hierarchy.hasChildren(name);
    return {
      name,
      group,
      color,
      count,
      ...(parent !== null ? { parent } : {}),
      ...(hasChildren ? { hasChildren: true } : {}),
    };
  };

  for (const group of tagGroups) {
    const groupMatches = needle !== "" && group.name.toLowerCase().includes(needle);
    for (const rawTag of group.tags) {
      const lower = rawTag.toLowerCase();
      if (!lower || lower === FAVOURITE_TAG || placed.has(lower)) continue;
      placed.add(lower);
      if (needle !== "" && !groupMatches && !lower.includes(needle) && !ancestorMatchesNeedle.has(lower)) continue;
      const assigned = assignedCounts.get(lower);
      entries.push(annotate(rawTag, group.name, group.color, assigned?.count ?? 0));
    }
  }

  const ungrouped: TagSummaryEntry[] = [];
  for (const [lower, info] of assignedCounts.entries()) {
    if (!lower || lower === FAVOURITE_TAG || placed.has(lower)) continue;
    placed.add(lower);
    if (needle !== "" && !lower.includes(needle) && !ancestorMatchesNeedle.has(lower)) continue;
    const displayName = hierarchy.canonicalName.get(lower) ?? info.name;
    ungrouped.push(annotate(displayName, null, null, info.count));
  }
  for (const name of hierarchy.allNames) {
    const lower = name.toLowerCase();
    if (!lower || lower === FAVOURITE_TAG || placed.has(lower)) continue;
    placed.add(lower);
    if (needle !== "" && !lower.includes(needle) && !ancestorMatchesNeedle.has(lower)) continue;
    const assigned = assignedCounts.get(lower);
    ungrouped.push(annotate(name, null, null, assigned?.count ?? 0));
  }
  ungrouped.sort((a, b) => b.count - a.count || naturalCompare(a.name, b.name));
  return [...entries, ...ungrouped];
}

/** Builds grouped `TagSummaryEntry[]` directly from items + tagGroups + tagParents (demo / fallback) with deduplicated subtree counts. */
export function tagSummariesFromItems(
  items: readonly PhoenixItem[],
  tagGroups: readonly TagGroup[] = [],
  term = "",
  tagParents?: TagParentsMap,
): TagSummaryEntry[] {
  const hierarchy = tagHierarchyIndex(tagParents);
  const counts = new Map<string, { name: string; count: number }>();
  for (const item of items) {
    if (item.trashed) continue;
    const seenForItem = new Set<string>();
    for (const tag of item.tags) {
      const lower = tag.toLowerCase();
      if (!lower || lower === FAVOURITE_TAG) continue;
      if (!seenForItem.has(lower)) {
        seenForItem.add(lower);
        const existing = counts.get(lower);
        if (existing) existing.count += 1;
        else counts.set(lower, { name: hierarchy.canonicalName.get(lower) ?? tag, count: 1 });
      }
      if (!hierarchy.empty) {
        for (const anc of hierarchy.ancestors(lower)) {
          if (anc === FAVOURITE_TAG || seenForItem.has(anc)) continue;
          seenForItem.add(anc);
          const existing = counts.get(anc);
          if (existing) existing.count += 1;
          else counts.set(anc, { name: hierarchy.canonicalName.get(anc) ?? anc, count: 1 });
        }
      }
    }
  }
  return mergeTagSummaries(counts, tagGroups, term, tagParents);
}

/** Exact BLAKE3 duplicate clusters only (never matches by filename, size or visual similarity). */
export function duplicateClustersFromItems(items: readonly PhoenixItem[]): DuplicateCluster[] {
  const byDigest = new Map<string, PhoenixItem[]>();
  for (const item of items) {
    if (item.trashed || !isValidBlake3(item.blake3)) continue;
    const digest = item.blake3.toLowerCase();
    const bucket = byDigest.get(digest);
    if (bucket) bucket.push(item);
    else byDigest.set(digest, [item]);
  }
  const clusters: DuplicateCluster[] = [];
  for (const [digest, members] of byDigest.entries()) {
    if (members.length <= 1) continue;
    members.sort((a, b) => (b.createdAt ?? b.modifiedAt ?? 0) - (a.createdAt ?? a.modifiedAt ?? 0) || (a.id < b.id ? -1 : 1));
    clusters.push({ digest, count: members.length, items: members });
  }
  clusters.sort((a, b) => b.count - a.count || (a.digest < b.digest ? -1 : 1));
  return clusters;
}

/**
 * Picks a random nonempty direct folder (preferring `itemCount > 0`, falling back to
 * `recursiveItemCount > 0`), excluding `excludeId` whenever another candidate exists.
 */
export function pickRandomFolder(
  folders: readonly PhoenixFolder[],
  excludeId?: string | null,
  rng: () => number = Math.random,
): PhoenixFolder | null {
  const lockedIds = lockedFolderSubtreeIds(folders);
  const unlocked = folders.filter((f) => !lockedIds.has(f.id));
  const direct = unlocked.filter((f) => f.itemCount > 0);
  const pool = direct.length > 0 ? direct : unlocked.filter((f) => f.recursiveItemCount > 0);
  if (pool.length === 0) return null;
  const filtered = excludeId ? pool.filter((f) => f.id !== excludeId) : pool;
  const choices = filtered.length > 0 ? filtered : pool;
  const idx = Math.min(choices.length - 1, Math.max(0, Math.floor(rng() * choices.length)));
  return choices[idx] ?? null;
}

/**
 * Picks a random active image (`image` or `animated_image`), excluding `excludeId` when possible.
 */
export function pickRandomImage(
  items: readonly PhoenixItem[],
  excludeId?: string | null,
  rng: () => number = Math.random,
): PhoenixItem | null {
  const pool = items.filter((i) => !i.trashed && (i.kind === "image" || i.kind === "animated_image"));
  if (pool.length === 0) return null;
  const filtered = excludeId ? pool.filter((i) => i.id !== excludeId) : pool;
  const choices = filtered.length > 0 ? filtered : pool;
  const idx = Math.min(choices.length - 1, Math.max(0, Math.floor(rng() * choices.length)));
  return choices[idx] ?? null;
}

export interface TagBrowserSection {
  readonly title: string;
  readonly color: string | null;
  readonly entries: readonly TagSummaryEntry[];
}

/** Groups `TagSummaryEntry[]` preserving tag-group order and appending `Ungrouped` at the end. */
export function buildTagBrowserSections(entries: readonly TagSummaryEntry[]): TagBrowserSection[] {
  const byGroup = new Map<string, { color: string | null; entries: TagSummaryEntry[] }>();
  const ungrouped: TagSummaryEntry[] = [];
  for (const entry of entries) {
    if (entry.group === null) {
      ungrouped.push(entry);
      continue;
    }
    const existing = byGroup.get(entry.group);
    if (existing) existing.entries.push(entry);
    else byGroup.set(entry.group, { color: entry.color, entries: [entry] });
  }
  const sections: TagBrowserSection[] = [];
  for (const [title, data] of byGroup.entries()) {
    sections.push({ title, color: data.color, entries: data.entries });
  }
  if (ungrouped.length > 0) {
    sections.push({ get title() { return tr("library.ungrouped"); }, color: null, entries: ungrouped });
  }
  return sections;
}

/** Final-keeper guard: only allow trashing when at least 2 active copies remain in the cluster. */
export function canTrashDuplicateMember(
  cluster: DuplicateCluster,
  trashedIds: ReadonlySet<string>,
): boolean {
  let active = 0;
  for (const item of cluster.items) {
    if (!item.trashed && !trashedIds.has(item.id)) active += 1;
  }
  return active > 1;
}

/** Reconciles loaded duplicate clusters against locally trashed IDs. */
export function reconcileDuplicateClusters(
  clusters: readonly DuplicateCluster[],
  trashedIds: ReadonlySet<string>,
): DuplicateCluster[] {
  const next: DuplicateCluster[] = [];
  for (const cluster of clusters) {
    const active = cluster.items.filter((item) => !item.trashed && !trashedIds.has(item.id));
    if (active.length > 1) {
      next.push({ digest: cluster.digest, count: active.length, items: active });
    }
  }
  return next;
}

/** Ranks Quick Jump matches strictly: exact (0) > prefix (1) > contains (2) > secondary (3). */
export function rankQuickJumpMatches<T>(
  items: readonly T[],
  rawNeedle: string,
  primary: (item: T) => string,
  secondary?: (item: T) => string,
  limit = 40,
): T[] {
  const needle = rawNeedle.trim().toLowerCase();
  if (!needle) return items.slice(0, limit);
  const scored: { item: T; rank: number; name: string }[] = [];
  for (const item of items) {
    const p = primary(item);
    const pl = p.toLowerCase();
    let rank = -1;
    if (pl === needle) rank = 0;
    else if (pl.startsWith(needle)) rank = 1;
    else if (pl.includes(needle)) rank = 2;
    else if (secondary) {
      const sl = secondary(item).toLowerCase();
      if (sl.includes(needle)) rank = 3;
    }
    if (rank >= 0) scored.push({ item, rank, name: p });
  }
  scored.sort((a, b) => a.rank - b.rank || naturalCompare(a.name, b.name));
  return scored.slice(0, limit).map((s) => s.item);
}
