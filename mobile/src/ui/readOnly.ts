// Suzaku Desktop's Read-Only Mode: the daemon answers every write with 423, and the phone refuses
// edits itself as long as it knows the mode is on.
import { tr } from "../i18n/core.ts";
import { SuzakuApiError } from "./protocol.ts";

export const READ_ONLY_STATUS = 423;
export const READ_ONLY_MESSAGE = "Read-Only Mode is on in Suzaku Desktop.";
export const readOnlyMessage = (): string => tr("error.read_only_mode_on");

export const isReadOnlyError = (error: unknown): boolean =>
  error instanceof SuzakuApiError && error.status === READ_ONLY_STATUS;

const listeners = new Set<(text: string) => void>();

/** Calls `fn` with the text to show each time an edit was refused or has to wait. */
export function watchReadOnly(fn: (text: string) => void): () => void {
  listeners.add(fn);
  return () => { listeners.delete(fn); };
}

export function announceReadOnly(text: string = readOnlyMessage()): void {
  for (const fn of listeners) fn(text);
}

export interface ReadOnlyGuard {
  readonly isReadOnly: () => boolean;
  readonly latchReadOnly: () => void;
}

/**
 * Runs an online write guarded against Read-Only Mode: refuses immediately when Read-Only Mode is
 * already known to be on, and latches Read-Only Mode + throws `readOnlyMessage()` if the desktop
 * answers with `423 Locked`.
 */
export async function runReadOnlyGuardedWrite<T>(
  guard: ReadOnlyGuard,
  write: () => Promise<T>,
): Promise<T> {
  if (guard.isReadOnly()) throw new Error(readOnlyMessage());
  try {
    return await write();
  } catch (error) {
    if (isReadOnlyError(error)) {
      guard.latchReadOnly();
      throw new Error(readOnlyMessage());
    }
    throw error;
  }
}

/** Latches Read-Only Mode when a synced smart-folder operation reported `readOnly: true`. */
export function latchIfReadOnlyResult<T extends { readonly readOnly?: boolean }>(
  result: T,
  latchReadOnly: () => void,
): T {
  if (result.readOnly) latchReadOnly();
  return result;
}
