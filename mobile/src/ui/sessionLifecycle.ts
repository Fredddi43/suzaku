import type { ConnectionSettings } from "./logic.ts";
import type { DesktopProfileSummary } from "./studioContracts.ts";

/**
 * Shared mutable lifecycle refs owned by the active desktop connection.
 * Separating `switchAbort` from `connectAbort` guarantees that probing a new
 * desktop never aborts or mutates the currently active session, and that
 * committing a switch never aborts the newly established connection.
 */
export interface SessionConnectRefs<TSession> {
  seq: number;
  active: TSession | null;
  connecting: TSession | null;
  connectAbort: AbortController | null;
  switchAbort: AbortController | null;
  retryDeferredDirectory: ((session: TSession) => void) | null;
}

export interface SessionConnectHandle {
  readonly connectAbort: AbortController;
  readonly isCommitted: () => boolean;
  readonly activeGeneration: () => number;
  readonly isCurrent: () => boolean;
  readonly commitSwitch: () => boolean;
  readonly finish: () => void;
}

/**
 * Resets active/pending session refs and aborts any in-flight connection or
 * background switch probe. Call `commitSwitch()` to hand off a live switch
 * safely before calling this so the committing controller is preserved.
 */
export function resetSessionConnectRefs<TSession>(refs: SessionConnectRefs<TSession>): void {
  refs.seq++;
  refs.connectAbort?.abort();
  refs.connectAbort = null;
  refs.switchAbort?.abort();
  refs.switchAbort = null;
  refs.active = null;
  refs.connecting = null;
}

/**
 * Coordinates abort controllers, session generations, and deferred-directory
 * retry handlers across normal connect, reconnect, and non-destructive
 * desktop switching.
 */
export function beginSessionConnect<TSession>(
  refs: SessionConnectRefs<TSession>,
  options: {
    readonly session: TSession;
    readonly switching: boolean;
    readonly reconnect: boolean;
    readonly registerDeferredRetry: (session: TSession) => void;
    readonly onPrepareReconnect: () => void;
    readonly onReset: () => void;
    readonly onBeforeSwitchReset?: () => void;
    readonly onAfterSwitchReset?: () => void;
  },
): SessionConnectHandle {
  const {
    session,
    switching,
    reconnect,
    registerDeferredRetry,
    onPrepareReconnect,
    onReset,
    onBeforeSwitchReset,
    onAfterSwitchReset,
  } = options;

  if (reconnect) {
    onPrepareReconnect();
  } else if (switching) {
    // Only abort a prior uncommitted switch attempt; keep the active session's
    // connectAbort, retryDeferredDirectory, and generation completely untouched.
    refs.switchAbort?.abort();
    refs.switchAbort = null;
  } else {
    onReset();
  }

  const generation = refs.seq;
  let activeGeneration = generation;
  let switchCommitted = !switching;
  const connectAbort = new AbortController();

  if (switching) {
    refs.switchAbort = connectAbort;
  } else {
    refs.connectAbort = connectAbort;
    refs.retryDeferredDirectory = registerDeferredRetry;
  }
  refs.connecting = session;

  const commitSwitch = (): boolean => {
    if (switchCommitted) return false;
    switchCommitted = true;
    // Detach the committing controller before `onReset()` so tearing down the old
    // session aborts only the old session's controller, never this new connection.
    if (refs.switchAbort === connectAbort) refs.switchAbort = null;
    onBeforeSwitchReset?.();
    onReset();
    refs.connectAbort = connectAbort;
    refs.connecting = session;
    refs.retryDeferredDirectory = registerDeferredRetry;
    activeGeneration = refs.seq;
    onAfterSwitchReset?.();
    return true;
  };

  const isCurrent = (): boolean =>
    !connectAbort.signal.aborted &&
    (switchCommitted
      ? refs.seq === activeGeneration
      : refs.seq === generation && refs.connecting === session);

  const finish = (): void => {
    if (refs.connecting === session) refs.connecting = null;
    if (refs.connectAbort === connectAbort) refs.connectAbort = null;
    if (refs.switchAbort === connectAbort) refs.switchAbort = null;
  };

  return {
    connectAbort,
    isCommitted: () => switchCommitted,
    activeGeneration: () => activeGeneration,
    isCurrent,
    commitSwitch,
    finish,
  };
}

/**
 * Removes a saved desktop profile. When the forgotten desktop is currently
 * active, tears down the live session and either clears persisted pairing
 * settings/token into demo mode or cleanly activates the fallback saved profile.
 */
export async function forgetDesktopProfile(options: {
  readonly profileId: string;
  readonly activeServerUrl: string | null;
  readonly pairedServerUrl: string | null;
  readonly currentSettingsServerUrl: string;
  readonly loadProfiles: () => DesktopProfileSummary[];
  readonly removeStoredProfile: (id: string) => Promise<DesktopProfileSummary[]>;
  readonly loadProfileToken: (id: string) => Promise<string>;
  readonly onForgetBackup: (serverUrl: string) => void;
  readonly onClearActiveBackup: () => void;
  readonly onPurgeBoards: (serverUrl: string) => void;
  readonly onPurgeTagMetadata?: (serverUrl: string) => void;
  readonly onProfilesUpdated: (next: DesktopProfileSummary[]) => void;
  readonly onDisconnectActive: (fallbackUrl: string | null, demo: boolean) => void;
  readonly onApplySettings: (settings: ConnectionSettings) => void;
  readonly saveSettings: (settings: ConnectionSettings) => Promise<void>;
  readonly connectFallback: (settings: ConnectionSettings) => Promise<void>;
  readonly onError?: (error: unknown) => void;
}): Promise<{
  readonly removed: DesktopProfileSummary | undefined;
  readonly wasActive: boolean;
  readonly fallback: DesktopProfileSummary | null;
  readonly profiles: DesktopProfileSummary[];
}> {
  const removed = options.loadProfiles().find((p) => p.id === options.profileId);
  const wasActive = Boolean(
    removed &&
      (options.activeServerUrl === removed.serverUrl ||
        options.pairedServerUrl === removed.serverUrl ||
        options.currentSettingsServerUrl === removed.serverUrl),
  );
  if (removed) {
    options.onForgetBackup(removed.serverUrl);
    if (options.activeServerUrl === removed.serverUrl) {
      options.onClearActiveBackup();
    }
  }
  const next = await options.removeStoredProfile(options.profileId);
  if (removed?.serverUrl) {
    options.onPurgeBoards(removed.serverUrl);
    options.onPurgeTagMetadata?.(removed.serverUrl);
  }
  options.onProfilesUpdated(next);

  if (!wasActive) {
    return { removed, wasActive: false, fallback: null, profiles: next };
  }

  const fallback = next[0] ?? null;
  if (fallback) {
    const token = await options.loadProfileToken(fallback.id);
    const fallbackSettings: ConnectionSettings = {
      serverUrl: fallback.serverUrl,
      bearerToken: token,
      demoMode: false,
    };
    options.onDisconnectActive(fallback.serverUrl, false);
    options.onApplySettings(fallbackSettings);
    try {
      await options.saveSettings(fallbackSettings);
    } catch (error) {
      options.onError?.(error);
    }
    try {
      await options.connectFallback(fallbackSettings);
    } catch (error) {
      options.onError?.(error);
    }
    return { removed, wasActive: true, fallback, profiles: next };
  }

  const cleared: ConnectionSettings = { serverUrl: "", bearerToken: "", demoMode: true };
  options.onDisconnectActive(null, true);
  options.onApplySettings(cleared);
  try {
    await options.saveSettings(cleared);
  } catch (error) {
    options.onError?.(error);
  }
  return { removed, wasActive: true, fallback: null, profiles: next };
}
