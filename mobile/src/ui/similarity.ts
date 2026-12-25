import { colorFamilyFor, matchesBrowse, type BrowseOptions } from "./logic.ts";
import type { PhoenixItem } from "./protocol.ts";
import type { Refine } from "./refine.ts";

// The offline approximation is derived at query time. It must never become an
// extra constraint on a desktop ranking, even when the search was saved offline.
export function localSimilarity(source: PhoenixItem | undefined, filters: Refine) {
  if (!source?.width || !source.height || !source.palettes[0]) return;
  const ratio = source.width / source.height;
  return {
    colorFamily: colorFamilyFor(source.palettes[0].color),
    filters: {
      ...filters,
      ratio: {
        min: Math.max(filters.ratio?.min ?? 0, ratio * 0.8),
        max: Math.min(filters.ratio?.max ?? Infinity, ratio * 1.25),
      },
    },
  };
}

export function filterRanking(rows: readonly PhoenixItem[], options: BrowseOptions) {
  return rows.filter((item) => matchesBrowse(item, options));
}
