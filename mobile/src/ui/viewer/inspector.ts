import type { PhoenixItem } from "../protocol.ts";
import type { InfoDraft, InfoTouched } from "../logic.ts";
import type { WorkspaceIntent } from "../studioContracts.ts";
import { colorFamilyFor, editedFields } from "../logic.ts";
import { intent, resolveLists, type ListDelta } from "../listDelta.ts";
import type { ItemUpdate } from "../api.ts";

let activeGuard: (() => Promise<boolean>) | undefined;
export function registerInspector(guard: () => Promise<boolean>) {
  activeGuard = guard;
  return () => { if (guard === activeGuard) activeGuard = undefined; };
}
export async function guardInspector(proceed: () => void, stay?: () => void) {
  if (!activeGuard || await activeGuard()) proceed();
  else stay?.();
}

export type InspectorDraft = InfoDraft & { readonly lists?: ListDelta };
export const drafts = new Map<string, {draft: InspectorDraft; touched: InfoTouched}>();

// Keep additions and removals relative to the version on screen, so a sync during
// editing can change other memberships without the subsequent Save reverting it.
export function editMembership(draft: InspectorDraft, item: PhoenixItem, change: Pick<ItemUpdate, "tags" | "folders">): InspectorDraft {
  return { ...draft, lists: { ...draft.lists, ...intent(item, change) } };
}

export function inspectorPatch(draft: InspectorDraft, touched: InfoTouched, item: PhoenixItem): ItemUpdate {
  const fields = editedFields(draft, touched, item);
  if (!draft.lists) return fields;
  const { tags, folders } = resolveLists(item, draft.lists);
  const changed = (next: readonly string[], current: readonly string[]) =>
    next.length !== current.length || next.some((value, index) => value !== current[index]);
  return {
    ...fields,
    ...(tags && changed(tags, item.tags) ? { tags } : {}),
    ...(folders && changed(folders, item.folders) ? { folders } : {}),
  };
}

export function inspectorSwatches(item: PhoenixItem) {
  const sum = item.palettes.reduce((n,p) => n + Math.max(0,p.ratio || 0),0);
  return item.palettes.map(({color,ratio}) => ({
    hex:"#"+color.map(c => c.toString(16).padStart(2,"0")).join("").toUpperCase(),
    share:sum ? Math.max(0,ratio || 0)/sum : 1/item.palettes.length,
    family:colorFamilyFor(color),
  }));
}
export function similarItems(id: string, rows: readonly PhoenixItem[]) {
  const seen = new Set([id]);
  return rows.filter(row => {
    if (row.trashed || seen.has(row.id)) return false;
    seen.add(row.id);
    return true;
  }).slice(0,24);
}
export function tagIntent(tag: string): WorkspaceIntent {
  return {kind:"openCollection",title:tag,query:{base:{kind:"all"},tagFilter:{include:[tag],exclude:[],rule:"and"},sort:{key:"created",direction:"desc"}}};
}
export function sourceLink(url: string) {
  return /^https?:\/\/[^\s/@?#]+(?:[/?#][^\s]*)?$/i.test(url.trim()) ? url.trim() : undefined;
}
