// Pure row math for the media wall. No NitroUI imports, so `node --test` covers exactly the
// numbers the app lays out with.
//
// Starlight `List` rows MUST carry an explicit numeric pixel height: it collapses
// `aspectRatio`-only items to 0pt. Every row spec built here has a positive integer `height`.

import { tr, type TranslationKey } from "../i18n/core.ts";
import {
  chunkRows,
  clampCompactColumns,
  clampWideColumns,
  type DisplayMode,
  type ThumbnailAspect,
} from "./logic.ts";
import { formatBytes, type PhoenixItem } from "./protocol.ts";

/** Canonical outer horizontal screen gutter and card interior padding across the entire app. */
export const GUTTER = 16;
export const CARD_PAD = 16;
/** Gap between cells (and the outer edge) in points for edge-to-edge justified and masonry walls. */
export const GAP = 4;
/** Outer horizontal padding, horizontal gap, and vertical row spacing for the dense uniform grid. */
export const UNIFORM_PAD = GUTTER;
export const UNIFORM_GAP = 4;
export const UNIFORM_ROW_GAP = 4;
/** Pro File List row height. */
export const LIST_ROW_HEIGHT = 68;
/** Minimum interactive tile box width/height in points. */
export const MIN_TILE_BOX = 44;
/** Line heights of the caption block under a media card (18pt name and 18pt meta). */
export const FILENAME_LINE = 18;
export const METADATA_LINE = 18;
/** Subfolder strip card dimensions (spec §4). */
export const SUBFOLDER_CARD_WIDTH = 132;
export const SUBFOLDER_CARD_COVER_HEIGHT = 88;
export const SUBFOLDER_CARD_HEIGHT = 138;
export const SUBFOLDER_HEADER_HEIGHT = 44;
export const SUBFOLDER_GRID_GAP = 8;
/**
 * How many items one masonry band holds per column. Deep bands keep the columns' natural ragged
 * edge rare (it only shows between bands), so no cell ever has to be stretched to square them off.
 */
export const MASONRY_BAND_DEPTH = 12;

/**
 * Scales the user's preferred column count smoothly for wider panes (foldable open / landscape / iPad)
 * so cards stay in a comfortable 130..185pt visual band instead of ballooning to 300pt+.
 */
export function responsiveColumns(columns: number, width: number): number {
  const base = Math.max(2, Math.min(5, Math.floor(columns)));
  if (width >= 720) return Math.min(8, Math.max(5, base + 2));
  if (width >= 520) return Math.min(6, base + 1);
  return base;
}

/**
 * Resolves active column density from explicit compact (2..5) & wide (3..8) preferences,
 * then caps by available pane width so the smallest interactive tile box stays >= 44pt.
 */
export function resolveColumns(
  compactColumns: number,
  wideColumns: number,
  windowClass: "compact" | "wide",
  paneWidth: number,
  outerPad = 8,
  gap = GAP,
): number {
  const preferred =
    windowClass === "wide" ? clampWideColumns(wideColumns) : clampCompactColumns(compactColumns);
  const usable = Math.max(MIN_TILE_BOX, Math.floor(paneWidth) - outerPad * 2);
  const maxFitting = Math.max(1, Math.floor((usable + gap) / (MIN_TILE_BOX + gap)));
  return Math.max(1, Math.min(preferred, maxFitting));
}

/**
 * Distributes the exact integer remainder of `width - 2*outerPad - gap*(columns-1)` across leading cells
 * so rows fill the exact pixel budget with zero trailing drift.
 */
export function distributeColumnWidths(
  columns: number,
  width: number,
  outerPad = 8,
  gap = GAP,
): number[] {
  const count = Math.max(1, Math.floor(columns));
  const usable = Math.max(count * MIN_TILE_BOX, Math.floor(width) - outerPad * 2 - gap * (count - 1));
  const base = Math.floor(usable / count);
  const remainder = usable - base * count;
  return Array.from({ length: count }, (_, i) => base + (i < remainder ? 1 : 0));
}

/** Expanded subfolder grid column count: `max(2, floor((C - 16 + 8) / 148))`. */
export function subfolderGridColumns(paneWidth: number): number {
  return Math.max(2, Math.floor((Math.max(148, paneWidth) - 16 + SUBFOLDER_GRID_GAP) / 148));
}

/** Width of one card in a horizontal SubfolderStrip so visible cards align to the gutter with a clear peek of the next card. */
export function subfolderStripCardWidth(paneWidth: number): number {
  const usable = Math.max(140, Math.floor(paneWidth) - GUTTER * 2);
  const cols = Math.max(2, Math.floor((usable + SUBFOLDER_GRID_GAP) / 150));
  return Math.max(112, Math.min(184, Math.floor((usable - SUBFOLDER_GRID_GAP * cols - 16) / cols)));
}

export interface LayoutOptions {
  readonly mode: DisplayMode;
  readonly columns: number;
  readonly width: number;
  readonly thumbnailAspect: ThumbnailAspect;
  readonly showFilenames: boolean;
  readonly showMetadata: boolean;
}

/** Natural aspect (width / height) clamped to 0.55..1.8; 1 when unknown. */
export function aspectOf(item: PhoenixItem): number {
  return item.width > 0 && item.height > 0 ? Math.min(1.8, Math.max(0.55, item.width / item.height)) : 1;
}

/** Height of a justified row: cells share the row width in proportion to their aspect. */
export function justifiedRowHeight(aspects: readonly number[], columns: number, width: number): number {
  const count = Math.max(1, Math.floor(columns));
  const missing = Math.max(0, count - aspects.length);
  const sum = aspects.reduce((total, value) => total + value, 0);
  const average = aspects.length === 0 ? 1 : sum / aspects.length;
  const available = Math.max(120, width - GAP * (count + 1));
  return Math.round(Math.max(88, Math.min(260, available / Math.max(sum + missing * average, 0.5))));
}

/** Width of one masonry column cell (tight 2pt gap). */
export function cellWidth(columns: number, width: number): number {
  const count = Math.max(1, Math.floor(columns));
  return Math.max(24, Math.floor((width - GAP * (count + 1)) / count));
}

/** Width of one uniform card (8pt outer margin + 4pt gutter). */
export function uniformCellWidth(columns: number, width: number): number {
  const count = Math.max(1, Math.floor(columns));
  return Math.max(24, Math.floor((width - UNIFORM_PAD * 2 - UNIFORM_GAP * (count - 1)) / count));
}

/** Thumbnail frame height of a uniform card for the chosen crop. */
export function uniformThumbHeight(cell: number, aspect: ThumbnailAspect): number {
  if (aspect === "tall") return Math.round(cell * 1.5);
  return aspect === "portrait" ? Math.round(cell * 1.25) : cell;
}

/** Caption block height under a uniform card; 0 when neither filename nor metadata is shown. */
export function captionHeight(showFilenames: boolean, showMetadata: boolean): number {
  return (showFilenames ? FILENAME_LINE : 0) + (showMetadata ? METADATA_LINE : 0) + (showFilenames || showMetadata ? 6 : 0);
}

export interface JustifiedRow {
  readonly kind: "justified";
  readonly key: string;
  readonly start: number;
  readonly items: readonly PhoenixItem[];
  readonly aspects: readonly number[];
  /** Empty slots in a short last row (a spacer takes their share so cells keep their proportions). */
  readonly missing: number;
  /** Thumbnail height (the row itself adds captionHeight + bottom gap). */
  readonly cellHeight: number;
  readonly captionHeight: number;
  readonly height: number;
}
export interface UniformRow {
  readonly kind: "uniform";
  readonly key: string;
  readonly start: number;
  readonly items: readonly PhoenixItem[];
  readonly columns: number;
  readonly cellWidth: number;
  readonly cellWidths: readonly number[];
  readonly cellHeight: number;
  readonly captionHeight: number;
  readonly height: number;
}
export interface MasonryCell {
  readonly item: PhoenixItem;
  /** Index into the full item list (the viewer's start index). */
  readonly index: number;
  readonly thumbHeight: number;
  readonly captionHeight: number;
  readonly height: number;
}
export interface MasonryRow {
  readonly kind: "masonry";
  readonly key: string;
  readonly start: number;
  readonly columns: readonly (readonly MasonryCell[])[];
  readonly cellWidth: number;
  /** The tallest column. Shorter columns leave their slack as empty space below the last cell. */
  readonly bandHeight: number;
  readonly height: number;
}
export interface ListRow {
  readonly kind: "list";
  readonly key: string;
  readonly start: number;
  readonly item: PhoenixItem;
  readonly height: number;
}
export type WallRow = JustifiedRow | UniformRow | MasonryRow | ListRow;

function justifiedRows(items: readonly PhoenixItem[], o: LayoutOptions): JustifiedRow[] {
  const caption = captionHeight(o.showFilenames, o.showMetadata);
  const maxFittingCols = Math.max(1, Math.floor((Math.max(MIN_TILE_BOX, o.width - GAP) + GAP) / (MIN_TILE_BOX + GAP)));
  const cols = Math.max(1, Math.min(Math.floor(o.columns), maxFittingCols));
  return chunkRows(items, cols).map((chunk, rowIndex) => {
    const aspects = chunk.map(aspectOf);
    const cellHeight = justifiedRowHeight(aspects, cols, o.width);
    return {
      kind: "justified" as const,
      key: `j:${cols}:${chunk[0]?.id ?? rowIndex}`,
      start: rowIndex * cols,
      items: chunk,
      aspects,
      missing: Math.max(0, cols - chunk.length),
      cellHeight,
      captionHeight: caption,
      height: cellHeight + caption + GAP,
    };
  });
}

function uniformRows(items: readonly PhoenixItem[], o: LayoutOptions): UniformRow[] {
  const cols = Math.max(1, Math.floor(o.columns));
  const cell = uniformCellWidth(cols, o.width);
  const cellWidths = distributeColumnWidths(cols, o.width, UNIFORM_PAD, UNIFORM_GAP);
  const thumb = uniformThumbHeight(cell, o.thumbnailAspect);
  const caption = captionHeight(o.showFilenames, o.showMetadata);
  return chunkRows(items, cols).map((chunk, rowIndex) => ({
    kind: "uniform" as const,
    key: `u:${cols}:${o.thumbnailAspect}:${chunk[0]?.id ?? rowIndex}`,
    start: rowIndex * cols,
    items: chunk,
    columns: cols,
    cellWidth: cell,
    cellWidths,
    cellHeight: thumb,
    captionHeight: caption,
    height: thumb + caption + UNIFORM_ROW_GAP,
  }));
}

/**
 * Staggered columns in bands. Each band takes `columns * MASONRY_BAND_DEPTH` items and drops each
 * into the currently shortest column, so the columns end nearly level. Every cell keeps its own
 * aspect ratio: the band is as tall as its tallest column and shorter columns simply end early.
 * The band is a rectangle with an explicit height, which is what a virtualized `List` row needs.
 */
function masonryRows(items: readonly PhoenixItem[], o: LayoutOptions): MasonryRow[] {
  const cols = Math.max(1, Math.floor(o.columns));
  const cell = cellWidth(cols, o.width);
  const caption = captionHeight(o.showFilenames, o.showMetadata);
  const perBand = cols * MASONRY_BAND_DEPTH;
  const rows: MasonryRow[] = [];
  for (let start = 0; start < items.length; start += perBand) {
    const slice = items.slice(start, start + perBand);
    const columns: MasonryCell[][] = Array.from({ length: cols }, () => []);
    const totals = new Array<number>(cols).fill(0);
    slice.forEach((item, offset) => {
      let target = 0;
      for (let c = 1; c < cols; c += 1) if ((totals[c] ?? 0) < (totals[target] ?? 0)) target = c;
      const thumbHeight = Math.max(MIN_TILE_BOX, Math.round(cell / aspectOf(item)));
      const height = thumbHeight + caption;
      columns[target]?.push({ item, index: start + offset, thumbHeight, captionHeight: caption, height });
      totals[target] = (totals[target] ?? 0) + height + GAP;
    });
    const tallest = Math.max(...totals, MIN_TILE_BOX);
    rows.push({
      kind: "masonry", key: `m:${cols}:${slice[0]?.id ?? start}`, start, columns, cellWidth: cell,
      bandHeight: tallest, height: tallest,
    });
  }
  return rows;
}

function listRows(items: readonly PhoenixItem[]): ListRow[] {
  return items.map((item, index) => ({ kind: "list" as const, key: `l:${item.id}`, start: index, item, height: LIST_ROW_HEIGHT }));
}

/** All rows for the wall in the chosen display mode; every row has a positive integer `height`. */
export function buildWallRows(items: readonly PhoenixItem[], options: LayoutOptions): WallRow[] {
  switch (options.mode) {
    case "justified": return justifiedRows(items, options);
    case "uniform": return uniformRows(items, options);
    case "masonry": return masonryRows(items, options);
    case "list": return listRows(items);
  }
}

/** A header row above the wall: its natural content height and where it sits in its slot. */
export interface HeaderSlot {
  readonly height: number;
  readonly align?: "start" | "center";
}

/** Headers retain their geometry while switching gallery layouts. */
export function headerSlotHeight(natural: number, _mode: DisplayMode): number {
  return Math.max(1,Math.round(natural));
}

/** Bottom edge, in list content coordinates, of the content of header `index`. */
export function headerContentBottom(slots: readonly HeaderSlot[], index: number, mode: DisplayMode): number {
  let top = 0;
  for (let i = 0; i < index && i < slots.length; i += 1) top += headerSlotHeight(slots[i]?.height ?? LIST_ROW_HEIGHT, mode);
  const own = slots[index];
  if (own === undefined) return top;
  const slot = headerSlotHeight(own.height, mode);
  const natural = Math.min(own.height, slot);
  return Math.round(top + (own.align === "start" ? 0 : (slot - natural) / 2) + natural);
}

/**
 * Where a popover anchored under header `index` goes, in the grid pane's coordinates: below the
 * header's content, moved up by how far the list has scrolled, never above the floating top bar.
 */
export function headerPopoverTop(slots: readonly HeaderSlot[], index: number, mode: DisplayMode, scrollTop: number, scrollY: number): number {
  return Math.round(Math.max(scrollTop + 4, scrollTop + headerContentBottom(slots, index, mode) - Math.max(0, scrollY) + 4));
}

/** True when every row carries an explicit, positive, whole-point height. */
export function rowsHaveExplicitHeights(rows: readonly WallRow[]): boolean {
  return rows.every((row) => Number.isInteger(row.height) && row.height > 0);
}

/** `42 MP`, `2400×3000` (small images) or `4K` / `1080p` (video) from pixel dimensions. */
export function resolutionLabel(item: PhoenixItem): string {
  const { width, height } = item;
  if (width <= 0 || height <= 0) return "";
  if (item.kind === "video") {
    const long = Math.max(width, height);
    const short = Math.min(width, height);
    return long >= 3800 ? "4K" : `${short}p`;
  }
  const megapixels = (width * height) / 1_000_000;
  return megapixels >= 4 ? `${Math.round(megapixels)} MP` : `${width}×${height}`;
}

/** Caption line under a uniform card and in a list row: `42 MP · 48.2 MB`. */
export function itemMetaText(item: PhoenixItem): string {
  return [resolutionLabel(item), formatBytes(item.size)].filter((part) => part !== "").join(" · ");
}

const MONTH_KEYS = [
  "grid.month_january", "grid.month_february", "grid.month_march", "grid.month_april",
  "grid.month_may", "grid.month_june", "grid.month_july", "grid.month_august",
  "grid.month_september", "grid.month_october", "grid.month_november", "grid.month_december",
] as const satisfies readonly TranslationKey[];

/** Month heading such as `January 2026` in the active UI language, or `Undated`. */
export function monthTitle(time: number | null | undefined): string {
  if (!time) return tr("grid.undated");
  const d = new Date(time);
  return tr(MONTH_KEYS[d.getMonth()]!, { year: d.getFullYear() });
}

export function monthSections(items:readonly PhoenixItem[], options:LayoutOptions, dates:boolean, indexed = false) {
  const starts = new Map<string,string>();
  if(!dates || (!indexed && items.length<60)) return {wall:buildWallRows(items,options),starts};
  const wall:WallRow[]=[];
  const month = (item:PhoenixItem)=>{
    const time=item.createdAt??item.modifiedAt;
    if(!time)return -1;
    const d=new Date(time);
    return d.getFullYear()*12+d.getMonth();
  };
  for(let start=0;start<items.length;) {
    const first=items[start]!, section=month(first);
    let end=start+1;
    while(end<items.length && month(items[end]!)===section) end++;
    const part=buildWallRows(items.slice(start,end),options);
    if(part.length) starts.set(part[0]!.key,monthTitle(first.createdAt??first.modifiedAt));
    for(const row of part){
      if(row.kind==="masonry") wall.push({...row,start:row.start+start,columns:row.columns.map(col=>col.map(c=>({...c,index:c.index+start})))});
      else wall.push({...row,start:row.start+start});
    }
    start=end;
  }
  return {wall,starts};
}
