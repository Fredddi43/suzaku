import { folderIndex, naturalCompare } from "../logic.ts";
import type { PhoenixFolder } from "../protocol.ts";

export interface TreeRow {
  folder: PhoenixFolder;
  depth: number;
  guides: readonly ("full" | "end" | "gap")[];
  expanded: boolean;
  hasChildren: boolean;
  ancestor: boolean;
}

export function directoryTree(folders: readonly PhoenixFolder[]) {
  const { byId, roots, children } = folderIndex(folders);
  const rootList = [...roots];
  const known = new Set<string>();
  const detached = new Set<string>();
  const names = new Map<string, string>();
  const desktopPins: PhoenixFolder[] = [];
  // Promote one node from each rootless cycle, breaking its incoming edge once.
  for (const folder of byId.values()) {
    if (folder.pinned) desktopPins.push(folder);
    names.set(folder.id, folder.name.toLowerCase());
    if (known.has(folder.id)) continue;
    const path = new Set<string>();
    let current: PhoenixFolder | undefined = folder;
    while (current && !known.has(current.id)) {
      if (path.has(current.id)) {
        detached.add(current.id);
        rootList.push(current);
        break;
      }
      path.add(current.id);
      current = current.parentId === null ? undefined : byId.get(current.parentId);
    }
    for (const id of path) known.add(id);
  }
  const sorted = new Map<string | null, readonly PhoenixFolder[]>();
  function level(parent: string | null) {
    const cached = sorted.get(parent);
    if (cached) return cached;
    const entries = parent === null ? rootList : (children.get(parent) ?? []);
    const rows = entries
      .filter((f) => parent === null || !detached.has(f.id))
      .sort((a, b) => naturalCompare(a.name, b.name));
    sorted.set(parent, rows);
    return rows;
  }
  function parentOf(folder: PhoenixFolder) {
    return detached.has(folder.id) || folder.parentId === null || !byId.has(folder.parentId) ? null : folder.parentId;
  }
  return { byId, names, desktopPins, level, parentOf, children, detached };
}
export type DirectoryTree = ReturnType<typeof directoryTree>;

// A bounded suffix is enough to match paths across separators. Yield between chunks
// so a new keystroke can retire this traversal, even in a 54k-deep directory.
export function* matchingBranches(tree: DirectoryTree, filter: string): Generator<void, Set<string>> {
  const needle = filter
    .trim()
    .toLowerCase()
    .replace(/\s*[›/\\]\s*/g, "/");
  const matches = new Set<string>();
  const stack = [{ list: tree.level(null), index: 0, prefix: "", parent: null as string | null }];
  let visits = 0;
  while (stack.length) {
    if (++visits % 512 === 0) yield;
    const top = stack[stack.length - 1]!;
    const folder = top.list[top.index++];
    if (!folder) {
      stack.pop();
      const grand = stack[stack.length - 1]?.parent;
      if (top.parent && grand && matches.has(top.parent)) matches.add(grand);
      continue;
    }
    const path = top.prefix + tree.names.get(folder.id);
    if (path.includes(needle)) {
      matches.add(folder.id);
      if (top.parent) matches.add(top.parent);
    }
    if (tree.children.has(folder.id)) {
      stack.push({ list: tree.level(folder.id), index: 0, prefix: (path + "/").slice(-needle.length), parent: folder.id });
    }
  }
  return matches;
}

export function flattenTree(
  tree: DirectoryTree,
  expanded: ReadonlySet<string>,
  collapsed: ReadonlySet<string>,
  active: string | null,
  matches: ReadonlySet<string> | null,
  maxDepth: number,
): TreeRow[] {
  const ancestors = new Set<string>();
  let current = active ? tree.byId.get(active) : undefined;
  while (current) {
    const parent = tree.parentOf(current);
    if (parent === null || ancestors.has(parent)) break;
    ancestors.add(parent);
    current = tree.byId.get(parent);
  }
  const visible = (level: readonly PhoenixFolder[]) => (matches ? level.filter((f) => matches.has(f.id)) : level);
  const rows: TreeRow[] = [];
  const seen = new Set<string>();
  const stack = [{ list: visible(tree.level(null)), index: 0 }];
  while (stack.length) {
    const top = stack[stack.length - 1]!;
    const folder = top.list[top.index++];
    if (!folder) {
      stack.pop();
      continue;
    }
    if (seen.has(folder.id)) continue;
    seen.add(folder.id);
    const depth = stack.length - 1;
    const guides: TreeRow["guides"][number][] = [];
    for (let i = Math.max(1, depth - maxDepth + 1); i <= depth; i++) {
      const level = stack[i]!;
      guides.push(level.index < level.list.length ? "full" : i === depth ? "end" : "gap");
    }
    const ancestor = ancestors.has(folder.id);
    const wantsOpen = !!matches || expanded.has(folder.id) || (ancestor && !collapsed.has(folder.id));
    const children = tree.children.get(folder.id);
    const next = wantsOpen && children ? visible(tree.level(folder.id)) : [];
    const hasChildren = matches ? next.length > 0 : !!children?.some((child) => !tree.detached.has(child.id));
    rows.push({ folder, depth, guides, ancestor, expanded: next.length > 0, hasChildren });
    if (next.length) stack.push({ list: next, index: 0 });
  }
  return rows;
}
