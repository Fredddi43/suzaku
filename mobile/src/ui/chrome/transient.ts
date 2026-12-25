// One place that closes every transient surface (popover menus, callouts, content sheets, filter
// pickers, the Assistant's thread list and so on). Surfaces register a closer while they are
// mounted; the shell calls `dismissAll()` when the section or the route changes, the viewer opens,
// a back swipe completes, or the app leaves the foreground. Screens never patch this per call site.

export type Dismisser = () => void;

export interface TransientRegistry {
  /** Registers `close`; the returned function unregisters it. */
  readonly register: (close: Dismisser) => () => void;
  /** Runs every registered closer once. A closer that throws never blocks the others. */
  readonly dismissAll: () => void;
  readonly size: () => number;
}

export function createTransientRegistry(): TransientRegistry {
  const closers = new Set<Dismisser>();
  return {
    register(close) {
      closers.add(close);
      return () => { closers.delete(close); };
    },
    dismissAll() {
      for (const close of [...closers]) {
        try { close(); } catch { /* one stuck surface must not keep the rest open */ }
      }
    },
    size: () => closers.size,
  };
}

/** A stable signature of the route stack: it changes on every push, pop, replace and reset. */
export function routeSignature(state: { readonly routes?: readonly { readonly key?: string; readonly name?: string }[] } | undefined): string {
  return (state?.routes ?? []).map((route) => route.key ?? route.name ?? "").join("|");
}

export interface FrameOverlayStore<T = unknown> {
  readonly set: (id: number, node: T) => void;
  readonly remove: (id: number) => void;
  readonly subscribe: (listener: () => void) => () => void;
  readonly getSnapshot: () => readonly (readonly [number, T])[];
  readonly subscribePresence: (listener: (hasAny: boolean) => void) => () => void;
  readonly hasOverlays: () => boolean;
}

const EMPTY_OVERLAYS: readonly (readonly [number, never])[] = [];

/**
 * Isolated external store for portaled overlays inside one `AppFrame`. Updating an overlay's
 * rendered node notifies only `FrameOverlayHost` (never `AppFrame` itself), while
 * `subscribePresence` fires strictly on `0 <-> >0` count transitions so `AppFrame` can block
 * drawer edge-drags without re-render loops.
 */
export function createFrameOverlayStore<T = unknown>(): FrameOverlayStore<T> {
  const entries = new Map<number, T>();
  let snapshot: readonly (readonly [number, T])[] = EMPTY_OVERLAYS;
  const listeners = new Set<() => void>();
  const presenceListeners = new Set<(hasAny: boolean) => void>();

  const emit = (prevSize: number) => {
    snapshot = entries.size === 0 ? EMPTY_OVERLAYS : [...entries.entries()];
    for (const listener of listeners) listener();
    const hadAny = prevSize > 0;
    const hasAny = entries.size > 0;
    if (hadAny !== hasAny) {
      for (const listener of presenceListeners) listener(hasAny);
    }
  };

  return {
    set(id, node) {
      if (entries.get(id) === node) return;
      const prevSize = entries.size;
      entries.set(id, node);
      emit(prevSize);
    },
    remove(id) {
      if (!entries.has(id)) return;
      const prevSize = entries.size;
      entries.delete(id);
      emit(prevSize);
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    getSnapshot() {
      return snapshot;
    },
    subscribePresence(listener) {
      presenceListeners.add(listener);
      return () => {
        presenceListeners.delete(listener);
      };
    },
    hasOverlays() {
      return entries.size > 0;
    },
  };
}
