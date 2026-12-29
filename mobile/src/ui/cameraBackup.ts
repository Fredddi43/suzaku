import { cameraBackupStatus, configureCameraBackup, runCameraBackup } from "./nativeBridge.ts";
import { storage, profileIdForOrigin, type KeyValueStore } from "./storage.ts";

export interface CameraBackupConfig {
  readonly enabled: boolean;
  readonly albumIds: readonly string[];
  readonly wifiOnly: boolean;
  readonly chargingOnly: boolean;
  readonly folderId: string | null;
  readonly tags: readonly string[];
}

export interface CameraBackupSummary {
  readonly backedUp: number;
  readonly pending: number;
  readonly skipped: number;
  readonly failed: number;
}

export type CameraBackupPauseReason = "wifi" | "charging" | null;

export type CameraBackupFailureReason =
  | "too_large"
  | "storage_full"
  | "read_error"
  | "auth"
  | "library_changed"
  | "network"
  | "server_rejected"
  | "unknown";

export interface CameraBackupFailedItem {
  readonly id: string;
  readonly label: string;
  readonly reason: CameraBackupFailureReason;
  readonly failedAt: number;
}

export interface CameraBackupLastError {
  readonly reason: CameraBackupFailureReason;
  readonly at: number;
}

export interface CameraBackupStatus {
  readonly summary: CameraBackupSummary;
  readonly pausedReason: CameraBackupPauseReason;
  readonly running: boolean;
  readonly failureReasons: Readonly<Partial<Record<CameraBackupFailureReason, number>>>;
  readonly recentFailures: readonly CameraBackupFailedItem[];
  readonly lastError: CameraBackupLastError | null;
}

export const DEFAULT_CAMERA_BACKUP_CONFIG: CameraBackupConfig = {
  enabled: false,
  albumIds: [],
  wifiOnly: false,
  chargingOnly: false,
  folderId: null,
  tags: [],
};

// Only an authenticated directory response may activate a destination. The
// object identity also invalidates permission prompts from an earlier visit.
export interface BackupDestination {
  readonly serverUrl: string;
  readonly profileId: string;
  readonly backupLibraryId: string;
  readonly scope: string;
}

const VALID_FAILURE_REASONS = new Set<CameraBackupFailureReason>([
  "too_large",
  "storage_full",
  "read_error",
  "auth",
  "library_changed",
  "network",
  "server_rejected",
  "unknown",
]);

export function normalizeFailureReason(raw: unknown): CameraBackupFailureReason {
  if (typeof raw === "string" && VALID_FAILURE_REASONS.has(raw as CameraBackupFailureReason)) {
    return raw as CameraBackupFailureReason;
  }
  return "unknown";
}

let active: { destination: BackupDestination; token: string } | null = null;
const configKey = (url: string) => `camera-backup/v2/${encodeURIComponent(url)}`;

export function stopCameraBackup() {
  active = null;
  configureCameraBackup(null, "");
}

export function activateCameraBackup(serverUrl: string, token: string, backupLibraryId?: string): BackupDestination | null {
  if (!serverUrl || !token || !backupLibraryId || !/^[0-9a-f]{64}$/.test(backupLibraryId)) {
    stopCameraBackup();
    return null;
  }
  const profileId = profileIdForOrigin(serverUrl);
  const scope = JSON.stringify([serverUrl, profileId, backupLibraryId]);
  if (active?.destination.scope === scope && active.token === token) return active.destination;
  const destination = { serverUrl, profileId, backupLibraryId, scope };
  active = { destination, token };
  const config = loadCameraBackupConfig(destination);
  if (syncCameraBackup() && config.enabled && config.albumIds.length) void runCameraBackup(scope);
  return destination;
}

export function syncCameraBackup(): boolean {
  if (!active) {
    // A cold offline launch may still have a saved OS job. Revoke its old
    // network policy until the directory is verified again.
    stopCameraBackup();
    return false;
  }
  const { destination, token } = active;
  const config = loadCameraBackupConfig(destination);
  return config.enabled && config.albumIds.length > 0
    ? configureCameraBackup({ ...config, ...destination }, token)
    : configureCameraBackup(null, "");
}

// A user can revoke a previously enabled backup while the desktop is
// unreachable. Cached state never authorizes activation or an upload.
export function savedCameraBackupEnabled(url: string, kv: KeyValueStore = storage) {
  if (!url) return false;
  try { return JSON.parse(kv.getString(configKey(url)) ?? "{}")?.enabled === true; }
  catch { return false; }
}

/**
 * Stops scheduled native backup jobs and disables automatic backup while offline without
 * deleting saved albums, destination folder, tags, Wi-Fi, or charging preferences.
 * Cached state still never authorizes activation or uploads while disconnected.
 */
export function disableCameraBackupOffline(url: string, kv: KeyValueStore = storage): boolean {
  if (!active || active.destination.serverUrl === url) stopCameraBackup();
  if (!url) return false;
  const key = configKey(url);
  const raw = kv.getString(key);
  if (!raw) return false;
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object") return false;
    kv.set(key, JSON.stringify({ ...parsed, enabled: false }));
    return true;
  } catch {
    return false;
  }
}

export function forgetCameraBackup(url: string) {
  if (!active || active.destination.serverUrl === url) stopCameraBackup();
  storage.remove(configKey(url));
}

export function normalizeBackupTags(raw: readonly string[] | string): string[] {
  const list = typeof raw === "string" ? raw.split(",") : raw;
  const seen = new Set<string>();
  const out: string[] = [];
  for (const item of list) {
    const trimmed = item.trim();
    if (!trimmed) continue;
    const key = trimmed.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(trimmed);
  }
  return out;
}

export function loadCameraBackupConfig(destination: BackupDestination | null, kv: KeyValueStore = storage): CameraBackupConfig {
  if (!destination) return DEFAULT_CAMERA_BACKUP_CONFIG;
  const fallbackWifi = kv.getString("cache/wifi") === "yes";
  const raw = kv.getString(configKey(destination.serverUrl));
  if (!raw) return { ...DEFAULT_CAMERA_BACKUP_CONFIG, wifiOnly: fallbackWifi };
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (parsed.scope !== destination.scope) return { ...DEFAULT_CAMERA_BACKUP_CONFIG, wifiOnly: fallbackWifi };
    const albumIds = Array.isArray(parsed.albumIds)
      ? [...new Set(parsed.albumIds.filter((v): v is string => typeof v === "string" && v.trim().length > 0))]
      : [];
    const tags = Array.isArray(parsed.tags)
      ? normalizeBackupTags(parsed.tags.filter((v): v is string => typeof v === "string"))
      : [];
    const folderId = typeof parsed.folderId === "string" && parsed.folderId.trim() ? parsed.folderId.trim() : null;
    const hasExplicitWifi = typeof parsed.wifiOnly === "boolean";
    const wifiOnly = hasExplicitWifi ? (parsed.wifiOnly as boolean) : fallbackWifi;
    if (!hasExplicitWifi) {
      // Seed legacy configs once from cache/wifi and persist so future global Wi-Fi toggles
      // do not silently mutate camera backup.
      kv.set(configKey(destination.serverUrl), JSON.stringify({ ...parsed, wifiOnly }));
    }
    return {
      enabled: parsed.enabled === true,
      albumIds,
      wifiOnly,
      chargingOnly: parsed.chargingOnly === true,
      folderId,
      tags,
    };
  } catch {
    return { ...DEFAULT_CAMERA_BACKUP_CONFIG, wifiOnly: fallbackWifi };
  }
}

export function saveCameraBackupConfig(destination: BackupDestination | null, config: CameraBackupConfig): boolean {
  if (!destination || destination !== active?.destination) return false;
  // Only preferences and non-secret destination metadata go into MMKV.
  const { enabled, albumIds, wifiOnly, folderId, tags, chargingOnly } = config;
  storage.set(configKey(destination.serverUrl), JSON.stringify({
    scope: destination.scope, enabled, albumIds, wifiOnly: wifiOnly === true, folderId, tags, chargingOnly,
  }));
  return syncCameraBackup();
}

export const emptySummary: CameraBackupSummary = { backedUp: 0, skipped: 0, failed: 0, pending: 0 };

function nonNegativeInt(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? Math.floor(value) : 0;
}

export async function readCameraBackupStatus(scope: string): Promise<CameraBackupStatus> {
  const raw = await cameraBackupStatus(scope);
  let data: Record<string, unknown>;
  try {
    const parsed: unknown = JSON.parse(raw);
    data = parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : {};
  } catch {
    data = {};
  }
  const pausedReason: CameraBackupPauseReason = data.pausedReason === "wifi" || data.pausedReason === "charging"
    ? data.pausedReason : null;
  const summary: CameraBackupSummary = {
    backedUp: nonNegativeInt(data.backedUp),
    skipped: nonNegativeInt(data.skipped),
    failed: nonNegativeInt(data.failed),
    pending: nonNegativeInt(data.pending),
  };

  const failureReasons: Partial<Record<CameraBackupFailureReason, number>> = {};
  if (data.failureReasons && typeof data.failureReasons === "object" && !Array.isArray(data.failureReasons)) {
    for (const [key, count] of Object.entries(data.failureReasons as Record<string, unknown>)) {
      const n = nonNegativeInt(count);
      if (n <= 0) continue;
      const reason = normalizeFailureReason(key);
      failureReasons[reason] = (failureReasons[reason] ?? 0) + n;
    }
  }

  const recentFailures: CameraBackupFailedItem[] = [];
  if (Array.isArray(data.recentFailures)) {
    for (const entry of data.recentFailures) {
      if (recentFailures.length >= 20) break;
      if (!entry || typeof entry !== "object") continue;
      const r = entry as Record<string, unknown>;
      if (typeof r.id !== "string" || !r.id) continue;
      const label = typeof r.label === "string" && r.label.trim() ? r.label.trim() : r.id;
      const failedAt = typeof r.failedAt === "number" && Number.isFinite(r.failedAt) && r.failedAt >= 0
        ? Math.floor(r.failedAt)
        : 0;
      recentFailures.push({
        id: r.id,
        label,
        reason: normalizeFailureReason(r.reason),
        failedAt,
      });
    }
  }

  let lastError: CameraBackupLastError | null = null;
  if (data.lastError && typeof data.lastError === "object" && !Array.isArray(data.lastError)) {
    const err = data.lastError as Record<string, unknown>;
    if (typeof err.reason === "string") {
      const at = typeof err.at === "number" && Number.isFinite(err.at) && err.at >= 0 ? Math.floor(err.at) : 0;
      lastError = { reason: normalizeFailureReason(err.reason), at };
    }
  }

  return {
    summary,
    pausedReason,
    running: data.running === true,
    failureReasons,
    recentFailures,
    lastError,
  };
}

export interface CameraBackupPollTimers {
  setInterval(fn: () => void, ms: number): ReturnType<typeof globalThis.setInterval>;
  clearInterval(id: ReturnType<typeof globalThis.setInterval>): void;
}

/**
 * Fetches camera backup status once immediately and runs a 3-second polling interval ONLY
 * while the backup pass is actively running (detected on mount or started manually).
 * Stops polling as soon as the pass becomes idle.
 */
export function startCameraBackupStatusMonitor(
  scope: string,
  onStatus: (status: CameraBackupStatus) => void,
  options?: {
    readonly intervalMs?: number;
    readonly readStatus?: (scope: string) => Promise<CameraBackupStatus>;
    readonly timers?: CameraBackupPollTimers;
    readonly isActive?: () => boolean;
  },
) {
  const intervalMs = options?.intervalMs ?? 3000;
  const readStatus = options?.readStatus ?? readCameraBackupStatus;
  const isActive = options?.isActive;
  const timers: CameraBackupPollTimers = options?.timers ?? {
    setInterval: (fn, ms) => globalThis.setInterval(fn, ms),
    clearInterval: (id) => globalThis.clearInterval(id),
  };

  let stopped = false;
  let timer: ReturnType<typeof globalThis.setInterval> | null = null;
  let inFlight = false;

  const stopTimer = () => {
    if (timer !== null) {
      timers.clearInterval(timer);
      timer = null;
    }
  };

  const ensureTimer = () => {
    if (stopped || timer !== null) return;
    timer = timers.setInterval(() => {
      if (!inFlight) void refresh();
    }, intervalMs);
  };

  const refresh = async (): Promise<CameraBackupStatus | null> => {
    if (stopped) return null;
    inFlight = true;
    try {
      const status = await readStatus(scope);
      if (stopped) return null;
      onStatus(status);
      if (status.running || isActive?.()) ensureTimer();
      else stopTimer();
      return status;
    } finally {
      inFlight = false;
    }
  };

  const markActive = () => {
    ensureTimer();
  };

  const stop = () => {
    stopped = true;
    stopTimer();
  };

  if (isActive?.()) ensureTimer();
  void refresh();
  return { refresh, markActive, stop };
}
