import { useEffect, useMemo, useRef, useState } from "react";
import { useLocale } from "../../i18n/index.ts";
import type { BrowseOptions } from "../logic.ts";
import type { PhoenixItem } from "../protocol.ts";
import { useRouteFocused } from "./useRouteFocused.ts";
import { usePhoenixCore } from "../store.tsx";

const PAGE = 1200;
interface Cursor { scope: string; stamp: number; offset: number }
interface LoadedPage extends Cursor { items: PhoenixItem[]; more: boolean }

export interface ArchivePage {
  key: string;
  items: readonly PhoenixItem[];
  dates?: ReadonlyMap<string, string>;
  seek: (stamp: string) => void;
  retry?: () => void;
  reset?: () => void;
  previous?: () => void;
  next?: () => void;
}

// A month jump is an indexed lookup. Keep the last committed page and its controls
// together while a replacement loads. Never reuse it for a different library or filter.
export function useArchive(active: boolean, options: BrowseOptions, timeline: boolean): ArchivePage | undefined {
  const store = usePhoenixCore();
  const { locale } = useLocale();
  const source = useRef(store);
  source.current = store;
  const identity = active && !store.demoMode && store.lastSyncedAt ? store.serverUrl : "";
  const focused = useRouteFocused();
  const ready = focused && !!identity && store.indexReady;
  const scope = useMemo(() => JSON.stringify([identity, options]), [identity, options]);
  const origin = useMemo(() => ({ scope, stamp: 0, offset: 0 }), [scope]);
  const [requested, move] = useState<Cursor>(origin);
  const cursor = requested.scope === scope ? requested : origin;
  const [failed, setFailed] = useState<Cursor>();
  const [page, setPage] = useState<LoadedPage>();
  const [months, setMonths] = useState<{ identity: string; values: number[] }>();

  useEffect(() => { move(origin); }, [origin]);
  useEffect(() => {
    if (!ready || !timeline) return;
    let valid = true;
    void source.current.archiveMonths().then(values => {
      if (valid) setMonths({ identity, values });
    }).catch(() => {});
    return () => { valid = false; };
  }, [ready, identity, timeline, store.lastSyncedAt]);

  const dates = useMemo(() => {
    if (!timeline || months?.identity !== identity || months.values.length < 2) return;
    const list = options.sort === "oldest" ? [...months.values].reverse() : months.values;
    return new Map(list.map(stamp => [String(stamp), new Date(stamp).toLocaleDateString(locale === "en" ? "en-US" : locale, { month: "long", year: "numeric" })]));
  }, [identity, months, options.sort, timeline, locale]);

  useEffect(() => {
    if (!identity) { setPage(undefined); return; }
    if (!ready) return;
    let valid = true;
    const bounds = cursor.stamp ? { archiveMonth: cursor.stamp } : {};
    const fail = () => { if (valid) setFailed(cursor); };
    const read = () => {
      void source.current.archivePage({ ...options, ...bounds }, cursor.offset, PAGE + 1).then(rows => {
        if (!valid) return;
        if (!rows) { fail(); return; }
        setFailed(undefined);
        const items = rows.slice(0, PAGE);
        const more = rows.length > PAGE;
        setPage(old => old && old.scope === cursor.scope && old.offset === cursor.offset && old.stamp === cursor.stamp
          && old.more === more && old.items.length === items.length && old.items.every((row, i) => row === items[i])
          ? old : { ...cursor, items, more });
      }, fail);
    };
    // Only coalesce background updates. Explicit jumps and first pages start immediately.
    const refresh = page?.scope === scope && page.stamp === cursor.stamp && page.offset === cursor.offset;
    const timer = refresh ? setTimeout(read, 60) : undefined;
    if (!refresh) read();
    return () => { valid = false; clearTimeout(timer); };
  }, [ready, identity, cursor, options, store.items, store.pendingQueue, store.lastSyncedAt]);

  return useMemo(() => {
    if (!identity || !page || page.scope !== scope) return;
    return {
      key: page.stamp + "/" + page.offset,
      items: page.items,
      dates,
      seek: (stamp: string) => move({ scope, offset: 0, stamp: Number(stamp) }),
      retry: failed === cursor && (page.stamp !== cursor.stamp || page.offset !== cursor.offset)
        ? () => move({ ...cursor }) : undefined,
      reset: page.stamp || page.offset ? () => move(origin) : undefined,
      previous: page.offset ? () => move({ scope, stamp: page.stamp, offset: page.offset - PAGE }) : undefined,
      next: page.more ? () => move({ scope, stamp: page.stamp, offset: page.offset + PAGE }) : undefined,
    };
  }, [identity, page, scope, dates, origin, cursor, failed]);
}
