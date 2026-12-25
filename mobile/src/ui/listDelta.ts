import type { ItemUpdate } from "./api.ts";
import type { PhoenixItem } from "./protocol.ts";

export type ListDelta = {
  addTags?: string[];
  removeTags?: string[];
  addFolders?: string[];
  removeFolders?: string[];
};
const folded = (v: string) => v.toLowerCase(),
  exact = (v: string) => v;
function difference(a: readonly string[], b: readonly string[], key: (s: string) => string) {
  const existing = new Set(b.map(key));
  return a.filter((v) => !existing.has(key(v)));
}

// Capture the user's intent against the version they saw. Never infer it
// from the version on the desktop at reconnect time.
export function intent(item: PhoenixItem, update: ItemUpdate): ItemUpdate {
  if (!update.tags && !update.folders) return update;
  const { tags, folders, ...rest } = update;
  const delta: ListDelta = {};
  if (tags) {
    delta.addTags = difference(tags, item.tags, exact);
    delta.removeTags = difference(item.tags, tags, exact);
  }
  if (folders) {
    delta.addFolders = difference(folders, item.folders, exact);
    delta.removeFolders = difference(item.folders, folders, exact);
  }
  return { ...rest, ...delta };
}
function merge(
  values: readonly string[],
  added: string[] = [],
  removed: string[] = [],
  key: (s: string) => string,
) {
  const next = new Map(values.map((v) => [key(v), v]));
  for (const value of removed) next.delete(key(value));
  for (const value of added) if (!next.has(key(value))) next.set(key(value), value);
  return [...next.values()];
}
export function resolveLists(item: PhoenixItem, update: ItemUpdate): ItemUpdate {
  const { addTags, removeTags, addFolders, removeFolders, ...fields } = update;
  return {
    ...fields,
    ...(addTags || removeTags ? { tags: merge(item.tags, addTags, removeTags, folded) } : {}),
    ...(addFolders || removeFolders ? { folders: merge(item.folders, addFolders, removeFolders, exact) } : {}),
  };
}
