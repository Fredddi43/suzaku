// Plain-language copy for the paged collection browsers. Kept free of hashing/format jargon
// (BLAKE3, digests) so users only ever read what the screen means. Getters resolve in the active
// UI language on every read.

import { tr } from "../../i18n/core.ts";

export const TAGS_COPY = {
  get loading() { return tr("library.tags_loading"); },
  get loadError() { return tr("library.tags_load_error"); },
  get emptyLibrary() { return tr("library.tags_empty"); },
  get emptySearch() { return tr("library.tags_no_match"); },
};

export const DUPLICATES_COPY = {
  get loading() { return tr("dupes.loading"); },
  get loadError() { return tr("dupes.load_error"); },
  get emptyTitle() { return tr("dupes.empty_title"); },
  get empty() { return tr("dupes.empty"); },
};

export function tagCountLabel(_count: number, hasMore: boolean, formatted: string): string {
  return tr("count.tags", { count: `${formatted}${hasMore ? "+" : ""}` });
}

export function duplicateGroupCountLabel(_count: number, formatted: string): string {
  return tr("dupes.set_count", { count: formatted });
}

export function duplicateClusterTitle(formattedCount: string): string {
  return tr("dupes.identical_copies", { count: formattedCount });
}
