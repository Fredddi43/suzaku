// Framework-free paging controller shared by the cursor-paged collection browsers (All Tags,
// Duplicates). It owns what both screens used to hand-roll: a request-generation guard so a stale
// response can never overwrite a newer one, a delayed "Loading…" indicator so fast loads do not
// flash a spinner, and a failure state that remembers the failed request so Retry repeats exactly
// that request instead of showing a false empty library.

export interface PagedPage<T> {
  readonly items: readonly T[];
  readonly nextCursor: string | null;
}

export interface PagedSnapshot<T> {
  readonly items: readonly T[];
  readonly nextCursor: string | null;
  /** A request is in flight (first page, refresh, or append). */
  readonly loading: boolean;
  /** Initial/refresh load has been running longer than the spinner delay and there is nothing to show yet. */
  readonly showLoading: boolean;
  /** The latest request failed; user-facing copy, never the raw error. */
  readonly error: string | null;
}

export interface PagedControllerOptions<T> {
  readonly keyOf: (item: T) => string;
  /** Plain-language failure copy shown instead of the raw error message. */
  readonly errorText: string;
  /** Only show the loading indicator for loads slower than this. */
  readonly spinnerDelayMs?: number;
}

export const DEFAULT_SPINNER_DELAY_MS = 250;

/** What a screen must render for a source whose first load has not been started yet. */
export function loadingSnapshot<T>(): PagedSnapshot<T> {
  return { items: [], nextCursor: null, loading: true, showLoading: false, error: null };
}

/**
 * The snapshot a view should render. When the source (server, query…) changed during render but the
 * controller has not been reset for it yet, the controller still holds the previous source's rows or
 * empty/error state; render a clean loading state instead so that state never flashes.
 */
export function snapshotForSource<T>(
  snapshot: PagedSnapshot<T>,
  activeSource: string | null,
  sourceKey: string,
): PagedSnapshot<T> {
  return activeSource === sourceKey ? snapshot : loadingSnapshot<T>();
}

type Fetcher<T> = (cursor: string | null) => Promise<PagedPage<T>>;

export class PagedController<T> {
  private snap: PagedSnapshot<T> = loadingSnapshot<T>();
  private gen = 0;
  private failed: { readonly cursor: string | null; readonly append: boolean } | null = null;
  private fetcher: Fetcher<T> = () => Promise.resolve({ items: [], nextCursor: null });
  private readonly listeners = new Set<(snapshot: PagedSnapshot<T>) => void>();
  private startTimer: ReturnType<typeof setTimeout> | null = null;
  private slowTimer: ReturnType<typeof setTimeout> | null = null;

  private options: PagedControllerOptions<T>;

  constructor(options: PagedControllerOptions<T>) {
    this.options = options;
  }

  setFetcher(fetcher: Fetcher<T>): void {
    this.fetcher = fetcher;
  }

  /** Keep key/copy/delay options current when the owning view re-renders with new ones. */
  configure(options: PagedControllerOptions<T>): void {
    this.options = options;
  }

  getSnapshot(): PagedSnapshot<T> {
    return this.snap;
  }

  subscribe(listener: (snapshot: PagedSnapshot<T>) => void): () => void {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  }

  /** Source changed (server, query…): drop stale rows and load the first page. */
  reset(delayMs = 0): void {
    this.start(null, false, delayMs, true);
  }

  /** Same source, data may be stale: reload the first page and keep showing the old rows meanwhile. */
  refresh(delayMs = 0): void {
    this.start(null, false, delayMs);
  }

  loadMore(): void {
    const { loading, nextCursor, error } = this.snap;
    if (loading || nextCursor === null || error !== null) return;
    this.start(nextCursor, true, 0);
  }

  /** Repeat the request that failed (or the first page if nothing is recorded). */
  retry(): void {
    if (this.snap.loading) return; // a double-tap must not cancel the request the first tap started
    const failed = this.failed;
    if (failed) this.start(failed.cursor, failed.append, 0);
    else this.start(null, false, 0);
  }

  /** Invalidate everything in flight; late responses are ignored. */
  cancel(): void {
    this.gen += 1;
    this.clearTimers();
  }

  private clearTimers(): void {
    if (this.startTimer !== null) clearTimeout(this.startTimer);
    if (this.slowTimer !== null) clearTimeout(this.slowTimer);
    this.startTimer = null;
    this.slowTimer = null;
  }

  private update(patch: Partial<PagedSnapshot<T>>): void {
    this.snap = { ...this.snap, ...patch };
    for (const listener of [...this.listeners]) listener(this.snap);
  }

  private start(cursor: string | null, append: boolean, delayMs: number, clear = false): void {
    const gen = ++this.gen;
    this.clearTimers();
    this.failed = null;
    // One notification: subscribers never see a cleared-but-not-loading state.
    this.update(clear
      ? { items: [], nextCursor: null, loading: true, showLoading: false, error: null }
      : { loading: true, showLoading: false, error: null });

    if (!append && this.snap.items.length === 0) {
      this.slowTimer = setTimeout(() => {
        this.slowTimer = null;
        if (this.gen === gen && this.snap.loading) this.update({ showLoading: true });
      }, this.options.spinnerDelayMs ?? DEFAULT_SPINNER_DELAY_MS);
    }

    const run = () => {
      this.startTimer = null;
      void (async () => this.fetcher(cursor))().then(
        (page) => {
          if (this.gen !== gen) return;
          this.clearTimers();
          this.update({
            items: append ? this.merge(this.snap.items, page.items) : page.items,
            nextCursor: page.nextCursor,
            loading: false,
            showLoading: false,
            error: null,
          });
        },
        () => {
          if (this.gen !== gen) return;
          this.clearTimers();
          this.failed = { cursor, append };
          this.update({ loading: false, showLoading: false, error: this.options.errorText });
        },
      );
    };

    if (delayMs > 0) this.startTimer = setTimeout(run, delayMs);
    else run();
  }

  private merge(prev: readonly T[], incoming: readonly T[]): readonly T[] {
    const seen = new Set(prev.map(this.options.keyOf));
    const next = [...prev];
    for (const item of incoming) {
      const key = this.options.keyOf(item);
      if (!seen.has(key)) {
        seen.add(key);
        next.push(item);
      }
    }
    return next;
  }
}
