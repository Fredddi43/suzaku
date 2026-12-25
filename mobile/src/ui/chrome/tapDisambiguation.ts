export const DOUBLE_TAP_WINDOW_MS = 225;

export const DOUBLE_TAP_RADIUS = 24;

type TimerHandle = unknown;

export interface TapDisambiguator {
  tap(x?: number, y?: number): void;
  /** Drops a waiting single tap (unmount). */
  cancel(): void;
  readonly waiting: boolean;
}

export function createTapDisambiguator(
  onSingle: (x: number, y: number) => void,
  onDouble: (x: number, y: number) => void,
  timers: { now?: () => number; set: (fn: () => void, ms: number) => TimerHandle; clear: (handle: TimerHandle) => void } = {
    set: (fn, ms) => setTimeout(fn, ms),
    clear: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
  },
  windowMs: number = DOUBLE_TAP_WINDOW_MS,
): TapDisambiguator {
  let pending: TimerHandle | null = null;
  let generation = 0;
  let first = {x: 0, y: 0, time: 0};
  return {
    tap(x = 0, y = 0) {
      const time = timers.now?.() ?? Date.now();
      const current = ++generation;
      if (pending !== null) {
        timers.clear(pending);
        pending = null;
        if (time - first.time <= windowMs && Math.hypot(x - first.x, y - first.y) <= DOUBLE_TAP_RADIUS) {
          onDouble(x, y);
          return;
        }
        onSingle(first.x, first.y);
        if (generation !== current) return;
      }
      first = {x, y, time};
      pending = timers.set(() => {
        if (generation !== current) return;
        pending = null;
        onSingle(x, y);
      }, windowMs);
    },
    cancel() {
      ++generation;
      if (pending !== null) timers.clear(pending);
      pending = null;
    },
    get waiting() {
      return pending !== null;
    },
  };
}
