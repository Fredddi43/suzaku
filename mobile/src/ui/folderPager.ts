import type { FolderPage } from "./offline.ts";
import type { PhoenixItem } from "./protocol.ts";

export type FolderWindow = {
  items: readonly PhoenixItem[];
  loading: boolean;
  hasMore: boolean;
  failed: boolean;
};

// One pager per library, folder and recursion setting. The seed is available on the
// very first render. An older request can never publish into a different folder.
export function createFolderPager(seed: readonly PhoenixItem[], fetch: (offset: number) => Promise<FolderPage>) {
  let state: FolderWindow = { items: seed, loading: true, hasMore: false, failed: false };
  let offset = 0;
  let generation = 0;
  let busy = false;
  let fromIndex = false;
  let stopped = false;
  const listeners = new Set<() => void>();
  function publish(next: FolderWindow) {
    state = next;
    for (const listener of listeners) listener();
  }
  async function load() {
    if (stopped || busy || (offset > 0 && !state.hasMore && !state.failed)) return;
    busy = true;
    const request = ++generation;
    if (!state.loading) publish({ ...state, loading: true, failed: false });
    try {
      const page = await fetch(offset);
      if (request !== generation) return;
      const rows = new Map<string, PhoenixItem>();
      if (offset > 0) for (const item of state.items) rows.set(item.id, item);
      for (const item of page.items) rows.set(item.id, item);
      // Advance by server rows, including duplicates and pending removals.
      offset += page.items.length;
      fromIndex = page.fromIndex;
      busy = false;
      publish({ items: [...rows.values()], loading: false, hasMore: page.hasMore && page.items.length > 0, failed: false });
    } catch {
      if (request !== generation) return;
      busy = false;
      publish({ ...state, loading: false, failed: true });
    }
  }
  return {
    snapshot: () => state,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
    start() {
      stopped = false;
      offset = 0;
      void load();
      return () => { stopped = true; busy = false; generation++; };
    },
    reconnect() {
      if (stopped || (!busy && !fromIndex && !state.failed)) return;
      generation++;
      busy = false;
      offset = 0;
      void load();
    },
    load,
  };
}
