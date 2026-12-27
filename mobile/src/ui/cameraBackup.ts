import { cameraBackupStatus, configureCameraBackup, runCameraBackup } from "./nativeBridge.ts";
import { storage, profileIdForOrigin, type KeyValueStore } from "./storage.ts";

export interface CameraBackupConfig {
  readonly enabled: boolean;
  readonly albumIds: readonly string[];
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

export const DEFAULT_CAMERA_BACKUP_CONFIG: CameraBackupConfig = {
  enabled: false,
  albumIds: [],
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
    ? configureCameraBackup({ ...config, ...destination, wifiOnly: storage.getString("cache/wifi") === "yes" }, token)
    : configureCameraBackup(null, "");
}

// A user can revoke a previously enabled backup while the desktop is
// unreachable. Cached state never authorizes activation or an upload.
export function savedCameraBackupEnabled(url: string) {
  if (!url) return false;
  try { return JSON.parse(storage.getString(configKey(url)) ?? "{}")?.enabled === true; }
  catch { return false; }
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
  const raw = kv.getString(configKey(destination.serverUrl));
  if (!raw) return DEFAULT_CAMERA_BACKUP_CONFIG;
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (parsed.scope !== destination.scope) return DEFAULT_CAMERA_BACKUP_CONFIG;
    const albumIds = Array.isArray(parsed.albumIds)
      ? [...new Set(parsed.albumIds.filter((v): v is string => typeof v === "string" && v.trim().length > 0))]
      : [];
    const tags = Array.isArray(parsed.tags)
      ? normalizeBackupTags(parsed.tags.filter((v): v is string => typeof v === "string"))
      : [];
    const folderId = typeof parsed.folderId === "string" && parsed.folderId.trim() ? parsed.folderId.trim() : null;
    return {
      enabled: parsed.enabled === true,
      albumIds,
      chargingOnly: parsed.chargingOnly === true,
      folderId,
      tags,
    };
  } catch {
    return DEFAULT_CAMERA_BACKUP_CONFIG;
  }
}

export function saveCameraBackupConfig(destination: BackupDestination | null, config: CameraBackupConfig): boolean {
  if (!destination || destination !== active?.destination) return false;
  // Only preferences and non-secret destination metadata go into MMKV.
  const { enabled, albumIds, folderId, tags, chargingOnly } = config;
  storage.set(configKey(destination.serverUrl), JSON.stringify({
    scope: destination.scope, enabled, albumIds, folderId, tags, chargingOnly,
  }));
  return syncCameraBackup();
}

export const emptySummary = { backedUp: 0, skipped: 0, failed: 0, pending: 0 };

export async function readCameraBackupStatus(scope: string) {
  const raw = await cameraBackupStatus(scope);
  let data: Partial<CameraBackupSummary> & { pausedReason?: string; running?: boolean };
  try { data = JSON.parse(raw) ?? {}; } catch { data = {}; }
  const pausedReason: CameraBackupPauseReason = data.pausedReason === "wifi" || data.pausedReason === "charging"
    ? data.pausedReason : null;
  const { backedUp = 0, skipped = 0, failed = 0, pending = 0 } = data;
  return { summary: { backedUp, skipped, failed, pending }, pausedReason, running: data.running === true };
}
