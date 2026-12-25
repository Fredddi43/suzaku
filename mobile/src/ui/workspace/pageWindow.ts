// Pure bounded pagination & revalidation helpers for Gallery (`useStudioPage`),
// kept free of React/Nitro imports so Node behavioral tests exercise every race and boundary.

import type { PhoenixItem } from "../protocol.ts";
import type { CollectionPage, CollectionQuery } from "../studioContracts.ts";

export const MAX_ACCUMULATED_ITEMS = 4800;
export const REVALIDATE_CHUNK_SIZE = 600;

export interface AccumulatedPageState {
  readonly key: string;
  readonly windowStartCursor: string | null;
  readonly items: readonly PhoenixItem[];
  readonly previousCursor: string | null;
  readonly nextCursor: string | null;
  readonly total: number | null;
  readonly source: CollectionPage["source"];
  readonly error: string | null;
}

export type PageReader = (
  query: CollectionQuery,
  cursor?: string | null,
  limit?: number,
) => Promise<CollectionPage>;

export function mergeAppendedItems(
  existing: readonly PhoenixItem[],
  incoming: readonly PhoenixItem[],
): PhoenixItem[] {
  const seen = new Set(existing.map((item) => item.id));
  const out = [...existing];
  for (const item of incoming) {
    if (seen.has(item.id)) continue;
    seen.add(item.id);
    out.push(item);
  }
  return out;
}

/**
 * Revalidates a window of up to `targetCount` items in bounded chunks of `chunkSize`
 * following `nextCursor`, so insertions never drop boundary items and deletions in deep
 * pages never linger as stale tail entries.
 */
export async function revalidateWindow(
  read: PageReader,
  query: CollectionQuery,
  windowStartCursor: string | null,
  targetCount: number,
  isCurrent: () => boolean,
  chunkSize = REVALIDATE_CHUNK_SIZE,
): Promise<{
  readonly items: PhoenixItem[];
  readonly previousCursor: string | null;
  readonly nextCursor: string | null;
  readonly total: number | null;
  readonly source: CollectionPage["source"];
  readonly error: string | null;
} | null> {
  const goal = Math.max(1, Math.min(targetCount, MAX_ACCUMULATED_ITEMS));
  let cursor: string | null = windowStartCursor;
  const items: PhoenixItem[] = [];
  const seen = new Set<string>();
  let previousCursor: string | null = null;
  let nextCursor: string | null = null;
  let total: number | null = null;
  let source: CollectionPage["source"] = "index";
  let error: string | null = null;
  let first = true;

  while (items.length < goal) {
    const remaining = goal - items.length;
    const limit = Math.min(chunkSize, remaining);
    const page = await read(query, cursor, limit);
    if (!isCurrent()) return null;

    if (first) {
      previousCursor = page.previousCursor;
      first = false;
    }
    source = page.source;
    error = page.error;
    if (page.total !== null) total = page.total;

    const beforeLen = items.length;
    for (const item of page.items) {
      if (seen.has(item.id)) continue;
      seen.add(item.id);
      items.push(item);
    }
    const progressed = items.length > beforeLen;
    nextCursor = page.nextCursor;

    if (error || !nextCursor || !progressed || nextCursor === cursor) {
      if (!progressed && items.length > 0 && cursor !== windowStartCursor) {
        nextCursor = null;
      }
      break;
    }
    cursor = nextCursor;
  }

  return { items, previousCursor, nextCursor, total, source, error };
}

/**
 * Applies an append response only when it matches the active generation, window key,
 * and expected cursor — preventing concurrent/stale responses from terminating scrolling.
 */
export function applyAppendResult(
  prev: AccumulatedPageState | undefined,
  params: {
    readonly key: string;
    readonly windowStartCursor: string | null;
    readonly expectedCursor: string;
    readonly activeGeneration: number;
    readonly requestGeneration: number;
    readonly nextPage: CollectionPage;
  },
): AccumulatedPageState | undefined {
  if (!prev) return prev;
  if (params.requestGeneration !== params.activeGeneration) return prev;
  if (prev.key !== params.key || prev.windowStartCursor !== params.windowStartCursor) return prev;
  if (prev.nextCursor !== params.expectedCursor) return prev;

  const merged = mergeAppendedItems(prev.items, params.nextPage.items);
  const progressed = merged.length > prev.items.length;
  return {
    ...prev,
    items: merged,
    nextCursor: progressed ? params.nextPage.nextCursor : null,
    total: params.nextPage.total ?? prev.total,
    source: params.nextPage.source,
    error: params.nextPage.error,
  };
}
