// React binding for PagedController: reload on source change (clearing stale rows) or on a refresh
// key (keeping rows), with an optional debounce for query-driven sources.

import { useCallback, useEffect, useRef, useState } from "react";
import { PagedController, snapshotForSource, type PagedPage, type PagedSnapshot } from "../collections/pagedBrowser.ts";

export interface UsePagedBrowserOptions<T> {
  readonly fetchPage: (cursor: string | null) => Promise<PagedPage<T>>;
  readonly keyOf: (item: T) => string;
  readonly errorText: string;
  /** Changing this clears the rows and loads from scratch (server, search query…). */
  readonly sourceKey: string;
  /** Changing this reloads the first page but keeps the current rows visible (sync, edits…). */
  readonly refreshKey: string;
  /** Debounce for a source change only (typing); refreshes always start immediately. */
  readonly debounceMs?: number;
  readonly spinnerDelayMs?: number;
}

export interface PagedBrowser<T> extends PagedSnapshot<T> {
  readonly loadMore: () => void;
  readonly retry: () => void;
}

export function usePagedBrowser<T>(options: UsePagedBrowserOptions<T>): PagedBrowser<T> {
  const [controller] = useState(() => new PagedController<T>({
    keyOf: options.keyOf,
    errorText: options.errorText,
    spinnerDelayMs: options.spinnerDelayMs,
  }));
  controller.configure({ keyOf: options.keyOf, errorText: options.errorText, spinnerDelayMs: options.spinnerDelayMs });
  controller.setFetcher(options.fetchPage);
  const [snapshot, setSnapshot] = useState(() => controller.getSnapshot());
  // Source the controller has actually been reset for (set in the effect, before reset()).
  const activeSource = useRef<string | null>(null);

  useEffect(() => {
    setSnapshot(controller.getSnapshot());
    return controller.subscribe(setSnapshot);
  }, [controller]);

  const { sourceKey, refreshKey, debounceMs = 0 } = options;
  useEffect(() => {
    const sourceChanged = activeSource.current !== sourceKey;
    activeSource.current = sourceKey;
    if (sourceChanged) controller.reset(debounceMs);
    else controller.refresh();
    return () => controller.cancel();
  }, [controller, sourceKey, refreshKey, debounceMs]);

  const loadMore = useCallback(() => controller.loadMore(), [controller]);
  const retry = useCallback(() => controller.retry(), [controller]);

  return { ...snapshotForSource(snapshot, activeSource.current, sourceKey), loadMore, retry };
}
