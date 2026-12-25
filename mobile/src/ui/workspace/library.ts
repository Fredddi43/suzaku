import type { TranslateFn, TranslationKey } from "../../i18n/core.ts";
import { isFavourite, tagCounts } from "../logic.ts";
import type { PhoenixItem, PhoenixFolder } from "../protocol.ts";
import type {
  CollectionSort,
  ViewerSequence,
  CollectionPage,
  CollectionQuery,
  SidebarCounts,
  SmartFolderPreset,
  DesktopProfileSummary,
} from "../studioContracts.ts";

export interface StudioLibrary {
  sortSpec?: CollectionSort;
  registerSequence?: (
    sequence: ViewerSequence,
    meta: { query: CollectionQuery; previousCursor: string | null; nextCursor: string | null },
  ) => ViewerSequence;
  randomFolder?: (exclude?: string | null) => PhoenixFolder | null;
  randomImage?: () => Promise<PhoenixItem | null>;
  readCounts?: () => Promise<SidebarCounts>;
  readPage?: (query: CollectionQuery, cursor?: string | null) => Promise<CollectionPage>;
  smartPresets?: readonly SmartFolderPreset[];
  profiles?: readonly DesktopProfileSummary[];
  switchProfile?: (id: string) => Promise<void>;
}

export const builtins: readonly SmartFolderPreset[] = [
  {
    id: "top-rated",
    name: "Top Rated",
    origin: "builtin",
    supported: true,
    query: { base: { kind: "all" }, rating: { mode: "min", stars: 4 }, sort: { key: "rating", direction: "desc" } },
  },
  {
    id: "unseen-videos",
    name: "Unseen Videos",
    origin: "builtin",
    supported: true,
    query: { base: { kind: "all" }, kinds: ["video"], unseenOnly: true, sort: { key: "created", direction: "desc" } },
  },
];

const BUILTIN_NAME_KEYS: Readonly<Record<string, TranslationKey>> = {
  "top-rated": "smartui.builtin_top_rated",
  "unseen-videos": "smartui.builtin_unseen_videos",
};

/** Name to show for a smart folder preset. Built-in ones follow the UI language; `name` stays the stored value. */
export function presetLabel(preset: Pick<SmartFolderPreset, "id" | "name" | "origin">, t: TranslateFn): string {
  const key = preset.origin === "builtin" ? BUILTIN_NAME_KEYS[preset.id.replace(/^builtin:/, "")] : undefined;
  return key === undefined ? preset.name : t(key);
}

export function sampleCounts(items: readonly PhoenixItem[], trash: number): SidebarCounts {
  const visible = items.filter((item) => !item.trashed);
  return {
    all: visible.length,
    recent: Math.min(visible.length, 5000),
    unsorted: visible.filter((item) => !item.folders.length).length,
    favorites: visible.filter(isFavourite).length,
    tags: tagCounts(visible).length,
    untagged: visible.filter((item) => !item.tags.length).length,
    duplicates: null,
    trash,
  };
}

export function readShortcuts(raw?: string): string[] {
  try {
    const list: unknown = JSON.parse(raw ?? "[]");
    return Array.isArray(list) ? list.filter((id): id is string => typeof id === "string") : [];
  } catch {
    return [];
  }
}

export function countText(count: number | null, compact: boolean) {
  if (count === null) return "—";
  if (compact && count >= 1000) {
    const million = count >= 1_000_000;
    return Number((count / (million ? 1_000_000 : 1_000)).toFixed(1)) + (million ? "M" : "k");
  }
  return String(count).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
}
