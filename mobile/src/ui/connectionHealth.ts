// Pure transient network retry & offline-status grace primitives.
// Keeps brief launch / foreground-resume socket hiccups (NSURLError -1005 / -1009 / -1004,
// Tailscale/Wi-Fi wake) from flashing an offline banner while still surfacing genuine
// sustained offline states and never masking auth (401/403) or server (4xx/5xx) errors.

import { NetworkError, TransferFailure } from "./api.ts";
import { SuzakuApiError, type HealthInfo, type LibraryStats, type PhoenixFolder, type PhoenixItem } from "./protocol.ts";

/** Short silent backoff schedule before escalating a transient network hiccup. */
export const TRANSIENT_RETRY_DELAYS_MS = [350, 900] as const;

/** Grace window before transitioning from connecting/connected to visible "offline". */
export const OFFLINE_GRACE_MS = 2_000;

/** Fast `/health` probe timeout used when verifying whether a failed request means we are actually offline. */
export const HEALTH_PROBE_TIMEOUT_MS = 5_000;

export function isTransientNetworkError(error: unknown): error is NetworkError {
  return error instanceof NetworkError && !(error instanceof TransferFailure);
}

export type TimerHandle = ReturnType<typeof setTimeout>;

export interface TransientRetryOptions {
  readonly delaysMs?: readonly number[];
  /** Total elapsed budget (including attempt latency + next backoff) before giving up. Defaults to `OFFLINE_GRACE_MS`. */
  readonly maxElapsedMs?: number;
  readonly now?: () => number;
  readonly isCurrent?: () => boolean;
  readonly onRetry?: (error: NetworkError, attempt: number, delayMs: number) => void;
  readonly sleep?: (ms: number, signal?: AbortSignal) => Promise<void>;
  readonly signal?: AbortSignal;
}

export function abortableSleep(ms: number, signal?: AbortSignal): Promise<void> {
  if (ms <= 0 || signal?.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const onAbort = () => {
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

/**
 * Retries `run` on transient `NetworkError` with a short bounded backoff capped by `maxElapsedMs`.
 * Immediately rethrows non-network errors (e.g. 401/403/5xx `SuzakuApiError`, `TransferFailure`),
 * slow timeouts whose elapsed duration already meets `maxElapsedMs`, and stops cleanly if
 * `isCurrent()` becomes false or `signal` is aborted.
 */
export async function retryTransientNetwork<T>(
  run: () => Promise<T>,
  options: TransientRetryOptions = {},
): Promise<T> {
  const delays = options.delaysMs ?? TRANSIENT_RETRY_DELAYS_MS;
  const maxElapsedMs = options.maxElapsedMs ?? OFFLINE_GRACE_MS;
  const now = options.now ?? Date.now;
  const sleep = options.sleep ?? abortableSleep;
  const isCurrent = options.isCurrent ?? (() => true);
  const startedAt = now();
  let attempt = 0;
  for (;;) {
    try {
      return await run();
    } catch (error) {
      if (
        !isTransientNetworkError(error) ||
        attempt >= delays.length ||
        !isCurrent() ||
        options.signal?.aborted
      ) {
        throw error;
      }
      const delayMs = delays[attempt]!;
      const elapsedMs = Math.max(0, now() - startedAt);
      if (elapsedMs + delayMs >= maxElapsedMs) {
        throw error;
      }
      options.onRetry?.(error, attempt, delayMs);
      attempt++;
      await sleep(delayMs, options.signal);
      if (!isCurrent() || options.signal?.aborted) throw error;
    }
  }
}

export interface OfflineGraceOptions<TSession> {
  readonly graceMs?: number;
  readonly now?: () => number;
  readonly setTimer?: (fn: () => void, ms: number) => TimerHandle;
  readonly clearTimer?: (handle: TimerHandle) => void;
  readonly onCommitOffline: (session: TSession, error: unknown) => void;
}

/**
 * Debounces transitions into `"offline"` during transient network drops while clearing
 * immediately on any successful request, non-network error, or session reset.
 */
export class OfflineGraceController<TSession> {
  private readonly graceMs: number;
  private readonly now: () => number;
  private readonly setTimer: (fn: () => void, ms: number) => TimerHandle;
  private readonly clearTimer: (handle: TimerHandle) => void;
  private readonly onCommitOffline: (session: TSession, error: unknown) => void;

  private session: TSession | null = null;
  private firstFailureAt: number | null = null;
  private lastError: unknown = null;
  private timer: TimerHandle | null = null;

  constructor(options: OfflineGraceOptions<TSession>) {
    this.graceMs = options.graceMs ?? OFFLINE_GRACE_MS;
    this.now = options.now ?? Date.now;
    this.setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimer = options.clearTimer ?? ((handle) => clearTimeout(handle));
    this.onCommitOffline = options.onCommitOffline;
  }

  /**
   * Records a transient network failure for `session`.
   * If `alreadyElapsedMs` already meets/exceeds `graceMs`, commits offline immediately;
   * otherwise arms a single timer for the remaining grace duration.
   */
  noteTransientFailure(
    session: TSession,
    error: unknown,
    alreadyElapsedMs = 0,
  ): { readonly committed: boolean; readonly remainingMs: number } {
    if (this.session !== session) {
      this.cancel();
      this.session = session;
    }
    this.lastError = error;
    const currentNow = this.now();
    if (this.firstFailureAt === null) {
      this.firstFailureAt = currentNow - Math.max(0, alreadyElapsedMs);
    }
    const elapsed = Math.max(0, currentNow - this.firstFailureAt);
    const remainingMs = Math.max(0, this.graceMs - elapsed);
    if (remainingMs === 0) {
      const committedError = this.lastError;
      this.cancel();
      this.onCommitOffline(session, committedError);
      return { committed: true, remainingMs: 0 };
    }
    if (this.timer === null) {
      this.timer = this.setTimer(() => {
        if (this.session !== session) return;
        const committedError = this.lastError;
        this.cancel();
        this.onCommitOffline(session, committedError);
      }, remainingMs);
    }
    return { committed: false, remainingMs };
  }

  /** Clears any pending offline grace timer when a request on `session` succeeds. */
  recordSuccess(session?: TSession): void {
    if (session === undefined || this.session === session) {
      this.cancel();
    }
  }

  /** Cancels any pending timer (session switch, reset, unmount, or immediate non-network error). */
  cancel(): void {
    if (this.timer !== null) {
      this.clearTimer(this.timer);
      this.timer = null;
    }
    this.session = null;
    this.firstFailureAt = null;
    this.lastError = null;
  }

  isPending(session?: TSession): boolean {
    return this.timer !== null && (session === undefined || this.session === session);
  }
}

export interface HealthProbeOutcome {
  readonly reachable: boolean;
  readonly cancelled: boolean;
  readonly health?: HealthInfo;
}

export interface HealthReachabilityCallbacks {
  readonly onOffline: (error: NetworkError) => void;
  readonly onReachable?: (health: HealthInfo) => void;
}

/**
 * Verifies `/health` before committing `"offline"`, coalescing concurrent network errors onto
 * a single `/health` probe per session generation while delivering the outcome to **every**
 * coalesced caller's own callbacks.
 */
export class HealthReachabilityGate {
  private generation = 0;
  private inFlight: {
    readonly gen: number;
    readonly promise: Promise<HealthProbeOutcome>;
  } | null = null;

  /** Invalidates any in-flight `/health` probe (call when a session connects or recovers). */
  markOnline(): void {
    this.generation += 1;
    this.inFlight = null;
  }

  /** Cancels any in-flight `/health` probe (call on reset, reconnect, or unmount). */
  cancel(): void {
    this.generation += 1;
    this.inFlight = null;
  }

  /**
   * Probes `probeHealth` (coalesced across concurrent callers for the same generation).
   * - If `/health` answers `{ ok: true }`: NEVER commits `"offline"` and invokes this caller's `onReachable`.
   * - If `/health` fails or answers `ok !== true`: invokes this caller's `onOffline(error)` and returns `true`.
   * - If superseded by `markOnline()` / `cancel()`: invokes neither callback and returns `false`.
   */
  async reportNetworkError(
    error: NetworkError,
    probeHealth: () => Promise<HealthInfo>,
    callbacks: HealthReachabilityCallbacks,
  ): Promise<boolean> {
    const gen = this.generation;
    let flight = this.inFlight;
    if (!flight || flight.gen !== gen) {
      const promise = (async (): Promise<HealthProbeOutcome> => {
        try {
          const health = await probeHealth();
          if (this.generation !== gen) return { reachable: false, cancelled: true };
          if (health.ok === true) {
            return { reachable: true, cancelled: false, health };
          }
          return { reachable: false, cancelled: false };
        } catch {
          if (this.generation !== gen) return { reachable: false, cancelled: true };
          return { reachable: false, cancelled: false };
        }
      })().finally(() => {
        if (this.inFlight?.gen === gen) this.inFlight = null;
      });
      flight = { gen, promise };
      this.inFlight = flight;
    }

    const outcome = await flight.promise;
    if (outcome.cancelled || this.generation !== gen) return false;
    if (outcome.reachable && outcome.health) {
      callbacks.onReachable?.(outcome.health);
      return false;
    }
    callbacks.onOffline(error);
    return true;
  }
}

export interface DirectorySnapshot {
  readonly stats: LibraryStats;
  readonly folders: PhoenixFolder[];
}

export interface FastReadyPayload {
  readonly health: HealthInfo;
  readonly items: PhoenixItem[];
}

export interface StagedConnectOptions {
  readonly loadHealth: () => Promise<HealthInfo>;
  readonly loadFirstPage: () => Promise<PhoenixItem[]>;
  readonly loadDirectory: () => Promise<DirectorySnapshot>;
  readonly isCurrent?: () => boolean;
  readonly signal?: AbortSignal;
  /**
   * Fired immediately once `/health` AND the first page of `/api/item/list` succeed,
   * without waiting for `/api/library/info?mobile=1`.
   */
  readonly onFastOnline: (ready: FastReadyPayload) => void;
  /** Fired once `/api/library/info?mobile=1` resolves with full folders and library stats. */
  readonly onDirectory: (snap: {
    readonly health: HealthInfo;
    readonly items: PhoenixItem[];
    readonly stats: LibraryStats;
    readonly folders: PhoenixFolder[];
  }) => void | Promise<void>;
  /**
   * Fired when `/health` + first page succeeded (so the app is already online), `/api/library/info`
   * hit a transient NetworkError (e.g. timeout), and a fresh `/health` probe confirms the server is
   * still reachable. Never commits `"offline"`.
   */
  readonly onDirectoryDeferred?: (error: NetworkError) => void;
}

export type StagedConnectOutcome =
  | {
      readonly kind: "complete";
      readonly health: HealthInfo;
      readonly items: PhoenixItem[];
      readonly stats: LibraryStats;
      readonly folders: PhoenixFolder[];
    }
  | {
      readonly kind: "deferred_directory";
      readonly health: HealthInfo;
      readonly items: PhoenixItem[];
      readonly error: NetworkError;
    }
  | { readonly kind: "cancelled" };

type Settled<T> = { readonly ok: true; readonly value: T } | { readonly ok: false; readonly error: unknown };

/**
 * Runs `/health`, first page `/api/item/list`, and `/api/library/info?mobile=1` concurrently,
 * transitioning online as soon as `/health` + first page succeed so a slow directory never
 * blocks initial render or falsely marks the session offline.
 */
export async function runStagedConnect(options: StagedConnectOptions): Promise<StagedConnectOutcome> {
  const isCurrent = () => (options.isCurrent ? options.isCurrent() : true) && !options.signal?.aborted;

  const healthPromise = options.loadHealth().then((health) => {
    if (!health.ok) throw new SuzakuApiError("server answered /health but is not ready");
    return health;
  });
  const pagePromise = options.loadFirstPage();

  // Capture directory settlement early so an error on health/page never triggers an unhandled
  // rejection, and so an early 401/403 on directory can prevent a bogus fast-online flash.
  const earlyDir: { settled: Settled<DirectorySnapshot> | null } = { settled: null };
  const dirPromise: Promise<Settled<DirectorySnapshot>> = options.loadDirectory().then(
    (value): Settled<DirectorySnapshot> => {
      const result: Settled<DirectorySnapshot> = { ok: true, value };
      earlyDir.settled = result;
      return result;
    },
    (error): Settled<DirectorySnapshot> => {
      const result: Settled<DirectorySnapshot> = { ok: false, error };
      earlyDir.settled = result;
      return result;
    },
  );

  const [health, items] = await Promise.all([healthPromise, pagePromise]);
  if (!isCurrent()) return { kind: "cancelled" };

  if (earlyDir.settled !== null && !earlyDir.settled.ok && !isTransientNetworkError(earlyDir.settled.error)) {
    throw earlyDir.settled.error;
  }

  options.onFastOnline({ health, items });

  const dirOutcome = await dirPromise;
  if (!isCurrent()) return { kind: "cancelled" };

  if (dirOutcome.ok) {
    const { stats, folders } = dirOutcome.value;
    await options.onDirectory({ health, items, stats, folders });
    return { kind: "complete", health, items, stats, folders };
  }

  const dirError = dirOutcome.error;
  if (isTransientNetworkError(dirError)) {
    let reachable = false;
    try {
      const probe = await options.loadHealth();
      reachable = probe.ok === true;
    } catch {
      reachable = false;
    }
    if (!isCurrent()) return { kind: "cancelled" };
    if (reachable) {
      options.onDirectoryDeferred?.(dirError);
      return { kind: "deferred_directory", health, items, error: dirError };
    }
  }

  throw dirError;
}
