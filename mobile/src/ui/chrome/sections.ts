// The three peer sections (D33): Folders, All Items, Assistant. Pure data + navigation, no UI.
// Desktop Sync and Search are not sections: Desktop Sync (pairing, sync, offline cache) lives in
// the Folders action list, sidebar footer and section menu; Search is its own control. Type-only imports so node --test can load this file.
//
// Top-level sections switch IN PLACE inside the single permanent root Workspace ("Home") with zero
// push/pop slide animation and zero artificial timer delay. Only pushed drill-down screens
// (FolderDetail, Viewer, Search, LibraryHub, preset walls) sit above the root; tapping any section
// from a pushed screen updates the workspace section and pops once to the root.

import type { TranslateFn, TranslationKey } from "../../i18n/core.ts";
import type { RootRoutes } from "../routes.ts";

export type SectionId = "folders" | "files" | "assistant";

/**
 * Name of the pairing / sync / offline-cache hub everywhere it appears (sidebar footer, Folders
 * action, its own title). Deliberately not "Library", which is the Folders screen's collection
 * header (All Items, Favorites, Videos, Tags, Trash).
 */
export const DESKTOP_SYNC_LABEL = "Desktop Sync";
export const DESKTOP_SYNC_LABEL_KEY: TranslationKey = "nav.desktop_sync";

export interface SectionDef {
  readonly id: SectionId;
  readonly label: string;
  readonly labelKey: TranslationKey;
  readonly icon: "folder" | "grid" | "assistant";
  readonly route: keyof Pick<RootRoutes, "Home" | "Wall" | "Assistant">;
}

export interface WorkspaceFolder {
  readonly folderId: string;
  readonly name: string;
}

export const SECTIONS: readonly SectionDef[] = [
  { id: "folders", label: "Folders", labelKey: "nav.folders", icon: "folder", route: "Home" },
  { id: "files", label: "All Items", labelKey: "nav.all_items", icon: "grid", route: "Wall" },
  { id: "assistant", label: "Assistant", labelKey: "nav.assistant", icon: "assistant", route: "Assistant" },
];

export interface SectionNavigation {
  getState(): { readonly routes: readonly { readonly name: string }[] };
  popToTop(): void;
  push(name: string, params?: unknown): void;
}

/**
 * Switches section cleanly with zero push-after-pop glitch. Updates the persistent root workspace
 * section immediately; if the user is on any pushed route above the root, pops once to reveal it.
 */
export function goToSection(
  navigation: SectionNavigation,
  id: SectionId,
  setSection: (id: SectionId) => void,
): void {
  const section = SECTIONS.find((entry) => entry.id === id);
  if (section === undefined) return;
  setSection(section.id);
  const routes = navigation.getState().routes;
  if (routes.length > 1) navigation.popToTop();
}

export const COLLECTIONS = [
  { id: "all", label: "All Items", labelKey: "nav.all_items" as TranslationKey, icon: "grid" },
  { id: "recent", label: "Recent", labelKey: "nav.recent" as TranslationKey, icon: "clock" },
  { id: "unsorted", label: "Unsorted", labelKey: "nav.unsorted" as TranslationKey, icon: "inbox" },
  { id: "favorites", label: "Favorites", labelKey: "nav.favorites" as TranslationKey, icon: "heart-outline" },
] as const;
export const TOOLS = [
  { id: "tags", label: "All Tags", labelKey: "nav.all_tags" as TranslationKey, icon: "tag" },
  { id: "untagged", label: "Untagged", labelKey: "nav.untagged" as TranslationKey, icon: "untagged" },
  { id: "duplicates", label: "Duplicates", labelKey: "nav.duplicates" as TranslationKey, icon: "copy" },
  { id: "randomFolder", label: "Random Folder", labelKey: "nav.random_folder" as TranslationKey, icon: "shuffle" },
  { id: "randomImage", label: "Random Image", labelKey: "nav.random_image" as TranslationKey, icon: "photos" },
  { id: "trash", label: "Trash", labelKey: "nav.trash" as TranslationKey, icon: "trash" },
  { id: "assistant", label: "Assistant", labelKey: "nav.assistant" as TranslationKey, icon: "assistant" },
] as const;
export type Destination = (typeof COLLECTIONS | typeof TOOLS)[number];

export function sectionLabel(section: SectionDef, t: TranslateFn): string {
  return t(section.labelKey);
}

export function destinationLabel(destination: Destination, t: TranslateFn): string {
  return t(destination.labelKey);
}

/** Title for an open collection: a sidebar destination's own name follows the UI language, anything else shows as given. */
export function collectionTitle(title: string | undefined, baseKind: string, t: TranslateFn): string {
  if (title === undefined) return t("nav.all_items");
  const destination = [...COLLECTIONS, ...TOOLS].find((entry) => entry.id === baseKind && entry.label === title);
  return destination ? destinationLabel(destination, t) : title;
}

export function desktopSyncLabel(t: TranslateFn): string {
  return t(DESKTOP_SYNC_LABEL_KEY);
}

export function destinationIntent({id, label}: Destination): import("../studioContracts.ts").WorkspaceIntent {
  switch (id) {
    case "randomFolder": case "randomImage": return {kind:id};
    case "tags": case "duplicates": case "assistant": return {kind:"openUtility",destination:id};
    default: return {kind:"openCollection",title:label,query:{base:{kind:id},sort:{key:id==="recent"?"modified":"created",direction:"desc"}}};
  }
}
