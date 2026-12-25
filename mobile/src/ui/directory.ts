import { folderIndex, naturalCompare } from "./logic.ts";
import type { PhoenixFolder, PhoenixItem } from "./protocol.ts";

export function folderTotals(folders: readonly PhoenixFolder[], items: readonly PhoenixItem[], indexed?: ReadonlyMap<string,number>) {
  const { byId } = folderIndex(folders);
  const totals = new Map<string, number>();
  function add(ids: readonly string[], n: number) {
    if (n <= 0) return;
    const seen = new Set<string>();
    for (const id of ids) {
      let node = byId.get(id);
      while (node && !seen.has(node.id)) {
        seen.add(node.id);
        totals.set(node.id,(totals.get(node.id) ?? 0)+n);
        node = node.parentId ? byId.get(node.parentId) : undefined;
      }
    }
  }
  if (indexed) for (const [id,n] of indexed) add([id],n);
  else for (const item of items) if (!item.seen && !item.trashed) add(item.folders,1);
  return totals;
}
export const orders = ["Name","Recent","Unseen","Files"] as const;
export function level(folders: readonly PhoenixFolder[], parent: string | null, query: string,
  sort: typeof orders[number], counts: ReadonlyMap<string,number>, pins?: ReadonlySet<string>) {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const index = folderIndex(folders);
  const group = pins
    ? [...pins].flatMap(id => index.byId.get(id) ?? [])
    : parent === null ? index.roots : index.children.get(parent) ?? [];
  const matches = group.filter(folder => words.every(word => folder.name.toLowerCase().includes(word)));
  function value(f: PhoenixFolder) {
    if (sort === "Unseen") return counts.get(f.id) ?? 0;
    if (sort === "Recent") return f.modifiedAt;
    if (sort === "Files") return f.recursiveItemCount;
    return 0;
  }
  return matches.sort((a,b) => value(b)-value(a) || naturalCompare(a.name,b.name));
}
