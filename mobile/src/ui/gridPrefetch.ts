// Pure scroll-direction-aware thumbnail prefetch range calculator & bounded concurrency controller.
// Zero React/Nitro imports so unit tests cover the exact geometry, concurrency, priority, and abort math.

import type { WallRow } from "./gridLayout.ts";

export type ScrollDirection = "down" | "up";

export interface PrefetchRowEntry {
  readonly top: number;
  readonly bottom: number;
  readonly row: WallRow;
}

export interface RowSlotLike {
  readonly height?: number;
  readonly row?: WallRow;
}

export interface PrefetchRangeOptions {
  readonly scrollY: number;
  readonly viewportHeight: number;
  readonly direction: ScrollDirection;
  /** Number of rows ahead of the viewport to prefetch (default 3). */
  readonly aheadRows?: number;
  /** Hard cap on item IDs returned per batch so wide/masonry grids never flood the network. */
  readonly maxItems?: number;
  /** When true (initial warm-up), include currently visible rows before ahead rows. */
  readonly includeVisible?: boolean;
}

export const DEFAULT_PREFETCH_AHEAD_ROWS = 3;
export const DEFAULT_PREFETCH_MAX_ITEMS = 24;
export const DEFAULT_PREFETCH_THROTTLE_MS = 120;
export const DEFAULT_PREFETCH_DEDUP_LIMIT = 256;
export const DEFAULT_PREFETCH_CONCURRENCY = 3;

/** Precomputes cumulative `[top, bottom)` offsets for each `WallRow` in a virtualized list. */
export function indexWallRowOffsets(
  slots: readonly RowSlotLike[],
  contentTopOffset = 0,
): PrefetchRowEntry[] {
  const out: PrefetchRowEntry[] = [];
  let y = Math.max(0, contentTopOffset);
  for (const slot of slots) {
    const height = Math.max(0, slot.height ?? 0);
    if (slot.row) {
      out.push({ top: y, bottom: y + height, row: slot.row });
    }
    y += height;
  }
  return out;
}

/** Collects thumbnail-eligible item IDs from one `WallRow`, skipping `kind === "other"`. */
export function collectRowThumbnailIds(
  row: WallRow,
  direction: ScrollDirection,
  maxCount: number,
): string[] {
  if (maxCount <= 0) return [];
  const out: string[] = [];
  switch (row.kind) {
    case "uniform":
    case "justified":
      for (const item of row.items) {
        if (item.kind === "other") continue;
        out.push(item.id);
        if (out.length >= maxCount) break;
      }
      return out;
    case "list":
      return row.item.kind === "other" ? [] : [row.item.id];
    case "masonry": {
      // Interleave columns from the edge nearest the viewport so every column warms evenly.
      const maxDepth = row.columns.reduce((m, col) => Math.max(m, col.length), 0);
      for (let d = 0; d < maxDepth && out.length < maxCount; d++) {
        for (const col of row.columns) {
          const idx = direction === "down" ? d : col.length - 1 - d;
          if (idx < 0 || idx >= col.length) continue;
          const item = col[idx]!.item;
          if (item.kind === "other") continue;
          out.push(item.id);
          if (out.length >= maxCount) break;
        }
      }
      return out;
    }
  }
}

/** First index with `entry.bottom > y`, or `entries.length` if all entries are above `y`. */
function findFirstVisibleIndex(entries: readonly PrefetchRowEntry[], y: number): number {
  let lo = 0;
  let hi = entries.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (entries[mid]!.bottom <= y) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/**
 * Computes the ordered list of thumbnail item IDs to prefetch for the current viewport and
 * scroll direction (closest rows to the viewport edge first, bounded by `maxItems`).
 */
export function computePrefetchItemIds(
  indexed: readonly PrefetchRowEntry[],
  options: PrefetchRangeOptions,
): string[] {
  if (indexed.length === 0) return [];
  const aheadRows = Math.max(0, options.aheadRows ?? DEFAULT_PREFETCH_AHEAD_ROWS);
  const maxItems = Math.max(0, options.maxItems ?? DEFAULT_PREFETCH_MAX_ITEMS);
  if (maxItems === 0) return [];

  const viewportHeight = Math.max(1, options.viewportHeight);
  const visibleTop = Math.max(0, options.scrollY);
  const visibleBottom = visibleTop + viewportHeight;

  const firstVisible = findFirstVisibleIndex(indexed, visibleTop);
  let lastVisible = firstVisible;
  while (lastVisible < indexed.length && indexed[lastVisible]!.top < visibleBottom) {
    lastVisible++;
  }
  // `lastVisible` is now exclusive; clamp to inclusive bounds for visible rows.
  const firstVisIdx = Math.min(firstVisible, indexed.length - 1);
  const lastVisIdx = Math.max(firstVisIdx, Math.min(lastVisible - 1, indexed.length - 1));

  const out: string[] = [];
  const seen = new Set<string>();
  const pushRow = (entry: PrefetchRowEntry, dir: ScrollDirection) => {
    const remaining = maxItems - out.length;
    if (remaining <= 0) return;
    for (const id of collectRowThumbnailIds(entry.row, dir, remaining)) {
      if (seen.has(id)) continue;
      seen.add(id);
      out.push(id);
      if (out.length >= maxItems) return;
    }
  };

  if (options.includeVisible && firstVisible < indexed.length) {
    for (let i = firstVisible; i <= lastVisIdx && out.length < maxItems; i++) {
      pushRow(indexed[i]!, "down");
    }
  }

  if (options.direction === "down") {
    const start = firstVisible >= indexed.length ? indexed.length : lastVisIdx + 1;
    const end = Math.min(indexed.length, start + aheadRows);
    for (let i = start; i < end && out.length < maxItems; i++) {
      pushRow(indexed[i]!, "down");
    }
  } else {
    const start = firstVisible - 1;
    const end = Math.max(0, firstVisible - aheadRows);
    for (let i = start; i >= end && out.length < maxItems; i--) {
      pushRow(indexed[i]!, "up");
    }
  }

  return out;
}

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return value !== null && (typeof value === "object" || typeof value === "function") &&
    typeof (value as { then?: unknown }).then === "function";
}

interface ActivePrefetch {
  readonly controller: AbortController;
  generation: number;
}

/**
 * Bounded-concurrency, cancellable LRU dedup + throttle controller for grid thumbnail prefetching.
 *
 * - Caps in-flight async prefetches (`maxConcurrent`, default 3) so speculative work never
 *   saturates the HTTP connection pool or daemon workers needed by visible tiles.
 * - Replaces pending work with the newest viewport window (closest-to-viewport first) and
 *   immediately aborts stale in-flight prefetches on scroll reversal, viewport shift, or unmount.
 */
export class GridPrefetcher {
  private readonly dedupLimit: number;
  private readonly throttleMs: number;
  private readonly maxConcurrent: number;
  private readonly now: () => number;
  private readonly onPrefetch: (id: string, signal: AbortSignal) => void | Promise<unknown>;
  private readonly seen = new Set<string>();
  private readonly active = new Map<string, ActivePrefetch>();
  private queue: string[] = [];
  private generation = 0;
  private lastDirection: ScrollDirection | null = null;
  private lastDispatchAt = -Infinity;
  private pendingTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingIds: readonly string[] | null = null;
  private pendingDirection: ScrollDirection | undefined = undefined;

  constructor(options: {
    readonly onPrefetch: (id: string, signal: AbortSignal) => void | Promise<unknown>;
    readonly dedupLimit?: number;
    readonly throttleMs?: number;
    readonly maxConcurrent?: number;
    readonly now?: () => number;
  }) {
    this.onPrefetch = options.onPrefetch;
    this.dedupLimit = Math.max(16, options.dedupLimit ?? DEFAULT_PREFETCH_DEDUP_LIMIT);
    this.throttleMs = Math.max(0, options.throttleMs ?? DEFAULT_PREFETCH_THROTTLE_MS);
    this.maxConcurrent = Math.max(1, Math.trunc(options.maxConcurrent ?? DEFAULT_PREFETCH_CONCURRENCY));
    this.now = options.now ?? Date.now;
  }

  /** Number of currently in-flight async prefetch requests. */
  get inFlightCount(): number {
    return this.active.size;
  }

  /** Number of prioritized prefetch IDs queued behind the concurrency cap. */
  get queuedCount(): number {
    return this.queue.length;
  }

  private markSeen(id: string): void {
    this.seen.delete(id);
    this.seen.add(id);
    while (this.seen.size > this.dedupLimit) {
      const oldest = this.seen.values().next().value;
      if (oldest === undefined) break;
      this.seen.delete(oldest);
    }
  }

  private abortStale(keepIds: ReadonlySet<string>): void {
    for (const [id, entry] of [...this.active]) {
      if (keepIds.has(id)) continue;
      this.active.delete(id);
      entry.controller.abort();
    }
  }

  private clearTimer(): void {
    if (this.pendingTimer !== null) {
      clearTimeout(this.pendingTimer);
      this.pendingTimer = null;
    }
    this.pendingIds = null;
    this.pendingDirection = undefined;
  }

  private pump(): void {
    while (this.active.size < this.maxConcurrent && this.queue.length > 0) {
      const id = this.queue.shift()!;
      if (this.seen.has(id) || this.active.has(id)) continue;
      const controller = new AbortController();
      const gen = this.generation;
      const entry: ActivePrefetch = { controller, generation: gen };
      this.active.set(id, entry);
      let result: void | Promise<unknown>;
      try {
        result = this.onPrefetch(id, controller.signal);
      } catch {
        if (this.active.get(id) === entry) this.active.delete(id);
        continue;
      }
      if (isPromiseLike(result)) {
        Promise.resolve(result).then(
          () => {
            if (this.active.get(id) === entry) {
              this.active.delete(id);
              if (!controller.signal.aborted && this.generation === entry.generation) {
                this.markSeen(id);
              }
              this.pump();
            }
          },
          () => {
            if (this.active.get(id) === entry) {
              this.active.delete(id);
              this.pump();
            }
          },
        );
      } else {
        // Synchronous / fire-and-forget callback completes immediately.
        if (this.active.get(id) === entry) {
          this.active.delete(id);
          if (!controller.signal.aborted && this.generation === entry.generation) {
            this.markSeen(id);
          }
        }
      }
    }
  }

  private dispatchWindow(ids: readonly string[], direction?: ScrollDirection): number {
    if (direction !== undefined) this.lastDirection = direction;
    this.generation++;
    const desired = new Set<string>();
    const nextQueue: string[] = [];
    for (const id of ids) {
      if (desired.has(id)) continue;
      desired.add(id);
      if (this.seen.has(id)) {
        this.markSeen(id);
        continue;
      }
      if (this.active.has(id)) continue;
      nextQueue.push(id);
    }
    // Abort any in-flight prefetches that fell outside the new viewport window so newest
    // visible-adjacent tiles immediately reclaim concurrency slots and stop stale daemon work.
    this.abortStale(desired);
    // Keep surviving active entries aligned with the new generation so they mark seen on success.
    for (const entry of this.active.values()) {
      entry.generation = this.generation;
    }
    this.queue = nextQueue;
    this.lastDispatchAt = this.now();
    const enqueued = nextQueue.length;
    this.pump();
    return enqueued;
  }

  /** Immediately prefetches uncached IDs for the current window (used for initial warm-up). */
  warm(ids: readonly string[], direction?: ScrollDirection): number {
    this.clearTimer();
    return this.dispatchWindow(ids, direction);
  }

  /**
   * Throttled scroll-ahead prefetch with trailing flush for the latest scroll position.
   * On scroll reversal, stale prefetches from the previous direction are aborted immediately
   * and the new direction's window takes priority without waiting for the throttle interval.
   */
  schedule(ids: readonly string[], direction?: ScrollDirection): void {
    const reversed = direction !== undefined && this.lastDirection !== null && direction !== this.lastDirection;
    if (reversed) {
      this.clearTimer();
      this.dispatchWindow(ids, direction);
      return;
    }
    if (ids.length === 0) return;
    const elapsed = this.now() - this.lastDispatchAt;
    if (elapsed >= this.throttleMs) {
      this.clearTimer();
      this.dispatchWindow(ids, direction);
      return;
    }
    this.pendingIds = ids;
    this.pendingDirection = direction;
    if (this.pendingTimer === null) {
      const waitMs = Math.max(0, this.throttleMs - elapsed);
      this.pendingTimer = setTimeout(() => {
        this.pendingTimer = null;
        const latest = this.pendingIds;
        const latestDir = this.pendingDirection;
        this.pendingIds = null;
        this.pendingDirection = undefined;
        if (latest && latest.length > 0) this.dispatchWindow(latest, latestDir);
      }, waitMs);
    }
  }

  /** Cancels pending timers, clears the queue, aborts all in-flight prefetches, and clears dedup state. */
  reset(): void {
    this.cancelPending();
    this.seen.clear();
    this.lastDirection = null;
    this.lastDispatchAt = -Infinity;
  }

  /** Cancels any pending throttle timer, clears the queue, and aborts all in-flight prefetches. */
  cancelPending(): void {
    this.clearTimer();
    this.queue = [];
    this.generation++;
    for (const entry of this.active.values()) {
      entry.controller.abort();
    }
    this.active.clear();
  }
}
