// Pure structural comparators and per-row helpers for the media wall (`Grid.tsx`),
// kept free of React/Nitro imports so Node unit tests exercise them directly.

import type { WallRow } from "./gridLayout.ts";
import { sameImageEdit } from "./imageEdit.ts";
import type { PhoenixItem } from "./protocol.ts";

export { sameImageEdit };

export const EMPTY_IDS: readonly string[] = [];

export interface CardFlags {
  readonly showFilenames: boolean;
  readonly showMetadata: boolean;
  readonly showExtension: boolean;
  readonly showBadges: boolean;
  readonly fit: boolean;
  readonly paneWidth: number;
}

export interface RowData {
  readonly row: WallRow;
  readonly selecting: boolean;
  /** Ids of this row's items that are selected. */
  readonly selected: readonly string[];
  readonly flags: CardFlags;
  readonly folder?: string;
  readonly offline: boolean;
}

export function rowItems(row: WallRow): readonly PhoenixItem[] {
  switch (row.kind) {
    case "justified":
    case "uniform":
      return row.items;
    case "masonry":
      return row.columns.flatMap((column) => column.map((cell) => cell.item));
    case "list":
      return [row.item];
  }
}

export function selectedRowIds(row: WallRow, selectedSet: ReadonlySet<string>): readonly string[] {
  if (selectedSet.size === 0) return EMPTY_IDS;
  let picked: string[] | undefined;
  if (row.kind === "list") {
    return selectedSet.has(row.item.id) ? [row.item.id] : EMPTY_IDS;
  }
  if (row.kind === "masonry") {
    for (const column of row.columns) {
      for (const cell of column) {
        if (selectedSet.has(cell.item.id)) {
          if (!picked) picked = [];
          picked.push(cell.item.id);
        }
      }
    }
    return picked ?? EMPTY_IDS;
  }
  for (const item of row.items) {
    if (selectedSet.has(item.id)) {
      if (!picked) picked = [];
      picked.push(item.id);
    }
  }
  return picked ?? EMPTY_IDS;
}

export function dateMapSignature(dateMap: ReadonlyMap<string, string>): string {
  const firstKeys: string[] = [];
  let prev2: string | undefined;
  let prev1: string | undefined;
  let count = 0;
  for (const [k, v] of dateMap) {
    if (firstKeys.length < 3) firstKeys.push(k);
    prev2 = prev1;
    prev1 = v;
    count++;
  }
  const lastValues = count === 0 ? "" : count === 1 ? prev1! : `${prev2},${prev1}`;
  return `${dateMap.size}:${firstKeys.join(",")}:${lastValues}`;
}

export function sameGridItem(a: PhoenixItem, b: PhoenixItem): boolean {
  if (a === b) return true;
  return (
    a.id === b.id &&
    a.name === b.name &&
    a.ext === b.ext &&
    a.kind === b.kind &&
    a.width === b.width &&
    a.height === b.height &&
    a.size === b.size &&
    a.star === b.star &&
    a.favourite === b.favourite &&
    a.seen === b.seen &&
    a.durationMs === b.durationMs &&
    a.createdAt === b.createdAt &&
    a.modifiedAt === b.modifiedAt &&
    sameImageEdit(a.imageEdit, b.imageEdit) &&
    a.tags.length === b.tags.length &&
    a.tags.every((tag, i) => tag === b.tags[i]) &&
    a.folders.length === b.folders.length &&
    a.folders.every((folderId, i) => folderId === b.folders[i])
  );
}

export function sameRow(a: RowData, b: RowData): boolean {
  if (
    a.row.start !== b.row.start ||
    a.folder !== b.folder ||
    a.row.key !== b.row.key ||
    a.row.height !== b.row.height ||
    a.selecting !== b.selecting ||
    a.offline !== b.offline
  ) {
    return false;
  }
  if (
    a.flags.showFilenames !== b.flags.showFilenames ||
    a.flags.showMetadata !== b.flags.showMetadata ||
    a.flags.showExtension !== b.flags.showExtension ||
    a.flags.showBadges !== b.flags.showBadges ||
    a.flags.fit !== b.flags.fit ||
    a.flags.paneWidth !== b.flags.paneWidth
  ) {
    return false;
  }
  if (a.selected.length !== b.selected.length || a.selected.some((id, i) => id !== b.selected[i])) {
    return false;
  }
  const left = rowItems(a.row);
  const right = rowItems(b.row);
  if (left.length !== right.length || left.some((item, i) => !sameGridItem(item, right[i]!))) {
    return false;
  }
  // Same items, same height: a width change still moves cells, so compare the cell geometry too.
  if (a.row.kind === "uniform" && b.row.kind === "uniform") return a.row.cellWidth === b.row.cellWidth;
  if (a.row.kind === "masonry" && b.row.kind === "masonry") return a.row.cellWidth === b.row.cellWidth;
  if (a.row.kind === "justified" && b.row.kind === "justified") return a.row.cellHeight === b.row.cellHeight;
  return true;
}
