// Polling for batch edits and their undo. The desktop answers a batch at once and applies it
// in a worker; the phone follows `GET /api/changeset/status` until the batch settles. Pure
// (no NitroUI imports) so the exact code the app ships is what the tests run.

import { tr } from "../i18n/core.ts";
import { SuzakuApiError, type ChangeSetStatus } from "./protocol.ts";

export const isBatchId = (id: string) => id.startsWith("batch-");

/** An edit is settled once it is no longer applying; an undo once it is no longer restoring. */
export const editSettled = (status: ChangeSetStatus) => status.status !== "running";
export const undoSettled = (status: ChangeSetStatus) => status.status !== "undoing" && status.status !== "running";

export interface PollOptions {
  /** First poll delay; it grows to `maxIntervalMs` while nothing moves. Default 500 ms. */
  intervalMs?: number;
  maxIntervalMs?: number;
  /** How long consecutive network errors are tolerated before giving up. Default 60 s. */
  outageMs?: number;
  /** How long a batch may report no progress at all. Default 5 min. */
  stallMs?: number;
  /** Stops polling (throws) once this is false, e.g. after the phone switched desktops. */
  alive?: () => boolean;
  /** Network failures and server errors are retried; everything else ends the poll. */
  transient?: (error: unknown) => boolean;
  sleep?: (ms: number) => Promise<void>;
  now?: () => number;
}

const defaultTransient = (error: unknown) =>
  !(error instanceof SuzakuApiError) || !error.status || error.status >= 500 || error.status === 408 || error.status === 429;
const defaultSleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/**
 * Reads a change set until `settled`. `first` is the status the request itself answered, if any.
 * `onProgress` sees every status that was read, including the first and the last. A transient
 * failure backs off (1 s doubling to 8 s) and is retried; the poll keeps going across any
 * number of them as long as one answer arrives within `outageMs`.
 */
export async function pollChangeSet(
  read: (id: string) => Promise<ChangeSetStatus | null>,
  id: string,
  settled: (status: ChangeSetStatus) => boolean,
  onProgress?: (status: ChangeSetStatus) => void,
  options: PollOptions = {},
  first?: ChangeSetStatus,
): Promise<ChangeSetStatus> {
  const sleep = options.sleep ?? defaultSleep;
  const now = options.now ?? Date.now;
  const transient = options.transient ?? defaultTransient;
  const base = options.intervalMs ?? 500;
  const ceiling = Math.max(base, options.maxIntervalMs ?? 1000);
  const outageMs = options.outageMs ?? 60_000;
  const stallMs = options.stallMs ?? 300_000;
  let status = first;
  if (status) {
    onProgress?.(status);
    if (settled(status)) return status;
  }
  let delay = base;
  let backoff = 1000;
  let failingSince: number | null = null;
  let pause: number | null = null;
  let movedAt = now();
  for (;;) {
    if (options.alive && !options.alive()) throw new SuzakuApiError(tr("batch.disconnected"));
    await sleep(pause ?? delay);
    pause = null;
    if (options.alive && !options.alive()) throw new SuzakuApiError(tr("batch.disconnected"));
    let next: ChangeSetStatus | null;
    try {
      next = await read(id);
    } catch (error) {
      if (!transient(error)) throw error;
      failingSince ??= now();
      if (now() - failingSince >= outageMs) throw error;
      pause = backoff;
      backoff = Math.min(backoff * 2, 8000);
      continue;
    }
    failingSince = null;
    backoff = 1000;
    if (!next) throw new SuzakuApiError(tr("batch.edit_unavailable"), 404);
    const moved = !status || next.done !== status.done || next.updatedAt !== status.updatedAt || next.status !== status.status;
    if (moved) {
      movedAt = now();
      delay = base;
    } else {
      if (now() - movedAt >= stallMs) throw new SuzakuApiError(tr("batch.edit_stalled"));
      delay = Math.min(ceiling, delay + 250);
    }
    status = next;
    onProgress?.(status);
    if (settled(status)) return status;
  }
}

export interface LostEdit {
  /** `rate:3`, `favorite`, … as the desktop records it. */
  action: string;
  /** Planned rows, from the preview. */
  changed?: number;
  /** When the request left the phone (phone clock, ms). */
  startedAt: number;
}

/** The desktop records a rating batch as `rate:<stars>`, every other action by name. */
export const batchActionName = (action: string | undefined, stars?: number) =>
  action === "rate" ? "rate:" + (stars ?? 0) : (action ?? "");

/** Phone and desktop clocks differ; a batch this close before the request still counts. */
const CLOCK_SLACK_MS = 120_000;

/**
 * A batch edit whose answer never arrived: a single matching batch of the same
 * action and size that the desktop created after the request began, or null.
 */
export function findLostEdit(history: readonly ChangeSetStatus[], lost: LostEdit): ChangeSetStatus | null {
  const found = history.filter(
    (row) =>
      isBatchId(row.changeSetId) &&
      (row.status === "running" || row.status === "complete" || row.status === "partial") &&
      row.action === lost.action &&
      row.createdAt >= lost.startedAt - CLOCK_SLACK_MS &&
      row.createdAt <= lost.startedAt + 10 * 60_000 &&
      (lost.changed === undefined || row.total === lost.changed || row.changed === lost.changed),
  );
  // No client identity is available in history. Never claim an ambiguous match.
  return found.length === 1 ? found[0]! : null;
}
