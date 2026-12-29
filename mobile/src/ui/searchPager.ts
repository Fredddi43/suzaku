import { browseItems, matchesBrowse, naturalCompare, type BrowseOptions } from "./logic.ts";
import type { PhoenixFolder, PhoenixItem } from "./protocol.ts";

type Current = () => boolean;
type Fetch = (offset: number, limit: number, current: Current) => Promise<readonly PhoenixItem[] | null>;
type SearchSources = {
  options: BrowseOptions;
  local: Fetch;
  remote?: Fetch;
  remotePaging?: boolean;
  serverOnly?: boolean;
  immediate: () => readonly PhoenixItem[];
};
type Results = {
  items: readonly PhoenixItem[];
  loading: boolean;
  more: boolean;
  failed: boolean;
  needsDesktop?: boolean;
};
const LIMIT = 600;

// Each query owns its results, cursor and timers. Same-query refreshes can keep
// their rows while the phone and desktop answer in either order.
export function createSearchPager(seed: readonly PhoenixItem[] = []) {
  let state: Results = { items: seed, loading: true, more: false, failed: false };
  const listeners = new Set<() => void>();
  let generation = 0;
  let next: (() => Promise<void>) | undefined;
  const publish = (result: Results) => {
    state = result;
    for (const listener of listeners) listener();
  };
  function start({ options, immediate, local, remote, remotePaging, serverOnly }: SearchSources) {
    const mine = ++generation;
    const current = () => mine === generation;
    next = undefined;
    if (serverOnly && !remote) {
      publish({ items: [], loading: false, failed: false, more: false, needsDesktop: true });
      return () => {
        if (current()) { generation++; next = undefined; }
      };
    }
    publish({ ...state, loading: true, failed: false, more: false, needsDesktop: false });
    let pending = serverOnly ? 1 : (remote ? 2 : 1);
    let cached: readonly PhoenixItem[] = [], fresh: readonly PhoenixItem[] = [];
    const serverIds = new Set<string>();
    let successes = 0;
    let desktopFailed = false;
    const rankItems = (rows: readonly PhoenixItem[]) => {
      if (serverIds.size === 0 || !options.matches) return browseItems(rows, options);
      const baseMatches = options.matches;
      return browseItems(rows, {
        ...options,
        matches: (item) => serverIds.has(item.id) || baseMatches(item),
      });
    };
    function commit() {
      if (!current()) return;
      pending--;
      const combined = new Map(serverOnly ? [] : cached.map(item => [item.id, item]));
      for (const item of fresh) {
        serverIds.add(item.id);
        combined.set(item.id, item);
      }
      const failed = !pending && (!successes || desktopFailed);
      // The next offset is in source rows. Truncating the union here would
      // permanently skip desktop rows displaced by phone-only matches.
      const items = combined.size || (!pending && !failed)
        ? rankItems([...combined.values()]) : state.items;
      const desktop = (serverOnly || (remotePaging && fresh.length > 0)) ? remote : undefined;
      const fetch = desktop || local;
      let offset = desktop ? fresh.length : cached.length;
      const more = !pending && !failed && offset === LIMIT;
      if (more) next = async () => {
        if (!current() || state.loading || !state.more) return;
        publish({ ...state, loading: true, failed: false });
        try {
          const rows = await fetch(offset, LIMIT, current);
          if (!current()) return;
          if (!rows) { publish({ ...state, failed: true, loading: false }); return; }
          offset += rows.length;
          const all = new Map(state.items.map(item => [item.id, item]));
          for (const item of rows) {
            if (desktop) serverIds.add(item.id);
            all.set(item.id, item);
          }
          publish({ items: rankItems([...all.values()]), more: rows.length === LIMIT, loading: false, failed: false });
        } catch {
          if (current()) publish({ ...state, failed: true, loading: false });
        }
      };
      publish({ items, more, loading: pending > 0, failed, needsDesktop: false });
    }
    const phone = serverOnly ? undefined : setTimeout(async () => {
      if (!current()) return;
      if (!state.items.length) {
        const rows = browseItems(immediate(), options).slice(0, LIMIT);
        if (rows.length) publish({ ...state, items: rows });
      }
      try {
        const rows = await local(0, LIMIT, current);
        if (rows) { cached = rows; successes++; }
      } catch { /* The desktop can still answer. */ }
      commit();
    }, 45);
    const server = remote && setTimeout(async () => {
      if (!current()) return;
      try {
        const rows = await remote(0, LIMIT, current);
        if (rows) { fresh = rows; successes++; }
        else desktopFailed = true;
      } catch { desktopFailed = true; }
      commit();
    }, serverOnly ? 120 : 400);
    return () => {
      if (current()) { generation++; next = undefined; }
      clearTimeout(phone);
      clearTimeout(server);
    };
  }
  return {
    start,
    snapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    more: () => next?.(),
    replace(rows: readonly PhoenixItem[]) {
      generation++;
      next = undefined;
      publish({ items: rows, loading: false, failed: false, more: false });
    },
    reconcile(lookup: (id: string) => PhoenixItem | undefined, options: BrowseOptions) {
      const items = state.items.flatMap(row => {
        const item = lookup(row.id);
        return item && matchesBrowse(item, options) ? [item] : [];
      });
      if (items.length !== state.items.length || items.some((row, i) => row !== state.items[i])) publish({ ...state, items });
    },
  };
}

// Yield on a large directory and keep only the best 30 matches. A broad query
// must not sort the whole library or block the next keystroke.
export async function matchFolders(folders: readonly PhoenixFolder[], query: string, current: Current) {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const best: PhoenixFolder[] = [];
  if (!words.length || !current()) return best;
  let deadline = Date.now() + 5;
  for (let i = 0; i < folders.length; i++) {
    if (!(i % 128) && Date.now() >= deadline) {
      await new Promise<void>(resolve => setTimeout(resolve, 0));
      if (!current()) return [];
      deadline = Date.now() + 5;
    }
    const folder = folders[i]!;
    const name = folder.name.toLowerCase();
    if (!words.every(word => name.includes(word))) continue;
    if (best.length === 30 && naturalCompare(best[29]!.name, name) <= 0) continue;
    let lo = 0, hi = best.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (naturalCompare(best[mid]!.name, name) <= 0) lo = mid + 1;
      else hi = mid;
    }
    best.splice(lo, 0, folder);
    if (best.length > 30) best.pop();
  }
  return best;
}
