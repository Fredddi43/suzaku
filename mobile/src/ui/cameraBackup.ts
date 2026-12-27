import type { PendingUpload } from "./api.ts";
import {
  cameraBackupAssets,
  configureCameraBackup,
  hashCameraAsset,
  setChargingOnly,
  stageCameraAsset,
  waitingForCharging,
  waitingForWifi,
  type CameraBackupAsset,
  type CameraBackupPermissionStatus,
  type StagedCameraAsset,
} from "./nativeBridge.ts";
import { storage, type KeyValueStore } from "./storage.ts";

/** Maximum number of BLAKE3 hashes checked per `POST /api/item/check-hashes` request. */
export const CHECK_HASHES_BATCH_SIZE = 256;

export interface CameraBackupConfig {
  readonly enabled: boolean;
  readonly albumIds: readonly string[];
  readonly chargingOnly: boolean;
  readonly folderId: string | null;
  readonly tags: readonly string[];
}

export type BackupAssetStatus = "backed_up" | "skipped" | "pending" | "failed";

export interface BackupLedgerEntry {
  readonly hash: string;
  readonly status: BackupAssetStatus;
  readonly modifiedAtMs: number;
  readonly uploadKey?: number;
  readonly error?: string;
}

export type BackupLedger = Record<string, BackupLedgerEntry>;

export interface CameraBackupSummary {
  readonly backedUp: number;
  readonly pending: number;
  readonly skipped: number;
  readonly failed: number;
}

export type CameraBackupPauseReason = "wifi" | "charging" | null;

export interface CameraBackupPassResult {
  readonly scanned: number;
  readonly hashed: number;
  readonly skipped: number;
  readonly queued: number;
  readonly failed: number;
  readonly usedFallbackDedup: boolean;
  readonly pausedReason: CameraBackupPauseReason;
  readonly summary: CameraBackupSummary;
}

export interface CameraBackupDeps {
  readonly kv?: KeyValueStore;
  readonly listAssets?: (albumIds: readonly string[], sinceMs?: number, limit?: number) => Promise<CameraBackupAsset[]>;
  readonly hashAsset?: (assetId: string) => Promise<string | null>;
  readonly stageAsset?: (assetId: string) => Promise<StagedCameraAsset | null>;
  readonly checkHashes?: (hashes: readonly string[]) => Promise<Set<string> | null>;
  readonly enqueueUpload: (upload: PendingUpload) => Promise<{ readonly status: "uploaded" | "queued" | "failed"; readonly key?: number; readonly error?: string }>;
  readonly uploadStatus?: (key: number) => { readonly status: "uploaded" | "queued" | "failed"; readonly error?: string };
  readonly isWaitingForWifi?: () => boolean;
  readonly isWaitingForCharging?: () => boolean;
}

export const DEFAULT_CAMERA_BACKUP_CONFIG: CameraBackupConfig = {
  enabled: false,
  albumIds: [],
  chargingOnly: false,
  folderId: null,
  tags: [],
};

const configKey = (serverUrl: string) => `camera-backup/config/${encodeURIComponent(serverUrl)}`;
const ledgerKey = (serverUrl: string) => `camera-backup/ledger/${encodeURIComponent(serverUrl)}`;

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

export function loadCameraBackupConfig(serverUrl: string, kv: KeyValueStore = storage): CameraBackupConfig {
  if (!serverUrl) return DEFAULT_CAMERA_BACKUP_CONFIG;
  const raw = kv.getString(configKey(serverUrl));
  if (!raw) return DEFAULT_CAMERA_BACKUP_CONFIG;
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    const albumIds = Array.isArray(parsed.albumIds)
      ? [...new Set(parsed.albumIds.filter((v): v is string => typeof v === "string" && v.trim().length > 0))]
      : [];
    const tags = Array.isArray(parsed.tags)
      ? normalizeBackupTags(parsed.tags.filter((v): v is string => typeof v === "string"))
      : [];
    const folderId = typeof parsed.folderId === "string" && parsed.folderId.trim() ? parsed.folderId.trim() : null;
    return {
      enabled: Boolean(parsed.enabled),
      albumIds,
      chargingOnly: Boolean(parsed.chargingOnly),
      folderId,
      tags,
    };
  } catch {
    return DEFAULT_CAMERA_BACKUP_CONFIG;
  }
}

export function saveCameraBackupConfig(
  serverUrl: string,
  config: CameraBackupConfig,
  wifiOnly: boolean,
  kv: KeyValueStore = storage,
): CameraBackupConfig {
  const normalized: CameraBackupConfig = {
    enabled: Boolean(config.enabled),
    albumIds: [...new Set(config.albumIds.filter((id) => id.trim().length > 0))],
    chargingOnly: Boolean(config.chargingOnly),
    folderId: config.folderId && config.folderId.trim() ? config.folderId.trim() : null,
    tags: normalizeBackupTags(config.tags),
  };
  if (serverUrl) {
    kv.set(configKey(serverUrl), JSON.stringify(normalized));
  }
  setChargingOnly(normalized.chargingOnly);
  void configureCameraBackup({
    enabled: normalized.enabled && normalized.albumIds.length > 0 && Boolean(serverUrl),
    albumIds: normalized.albumIds,
    wifiOnly,
    chargingOnly: normalized.chargingOnly,
    serverUrl,
    folderId: normalized.folderId,
    tags: normalized.tags,
  });
  return normalized;
}

export function loadBackupLedger(serverUrl: string, kv: KeyValueStore = storage): BackupLedger {
  if (!serverUrl) return {};
  const raw = kv.getString(ledgerKey(serverUrl));
  if (!raw) return {};
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    const out: BackupLedger = {};
    for (const [assetId, value] of Object.entries(parsed)) {
      if (!value || typeof value !== "object") continue;
      const r = value as Record<string, unknown>;
      const status = r.status;
      if (status !== "backed_up" && status !== "skipped" && status !== "pending" && status !== "failed") continue;
      out[assetId] = {
        hash: typeof r.hash === "string" ? r.hash : "",
        status,
        modifiedAtMs: typeof r.modifiedAtMs === "number" && Number.isFinite(r.modifiedAtMs) ? r.modifiedAtMs : 0,
        ...(typeof r.uploadKey === "number" ? { uploadKey: r.uploadKey } : {}),
        ...(typeof r.error === "string" && r.error ? { error: r.error } : {}),
      };
    }
    return out;
  } catch {
    return {};
  }
}

export function saveBackupLedger(serverUrl: string, ledger: BackupLedger, kv: KeyValueStore = storage): void {
  if (!serverUrl) return;
  kv.set(ledgerKey(serverUrl), JSON.stringify(ledger));
}

export function summarizeBackupLedger(ledger: BackupLedger): CameraBackupSummary {
  let backedUp = 0;
  let pending = 0;
  let skipped = 0;
  let failed = 0;
  for (const entry of Object.values(ledger)) {
    if (entry.status === "backed_up") backedUp += 1;
    else if (entry.status === "pending") pending += 1;
    else if (entry.status === "skipped") skipped += 1;
    else if (entry.status === "failed") failed += 1;
  }
  return { backedUp, pending, skipped, failed };
}

/**
 * Reconciles `pending` ledger entries against the persistent upload queue so completed or failed
 * background transfers update live counts immediately.
 */
export function reconcileBackupLedger(
  serverUrl: string,
  uploadStatus: (key: number) => { readonly status: "uploaded" | "queued" | "failed"; readonly error?: string },
  kv: KeyValueStore = storage,
): { readonly ledger: BackupLedger; readonly summary: CameraBackupSummary; readonly changed: boolean } {
  const ledger = loadBackupLedger(serverUrl, kv);
  let changed = false;
  for (const [assetId, entry] of Object.entries(ledger)) {
    if (entry.status !== "pending" || entry.uploadKey === undefined) continue;
    const status = uploadStatus(entry.uploadKey);
    if (status.status === "uploaded") {
      ledger[assetId] = { hash: entry.hash, status: "backed_up", modifiedAtMs: entry.modifiedAtMs };
      changed = true;
    } else if (status.status === "failed") {
      ledger[assetId] = {
        hash: entry.hash,
        status: "failed",
        modifiedAtMs: entry.modifiedAtMs,
        uploadKey: entry.uploadKey,
        error: status.error,
      };
      changed = true;
    }
  }
  if (changed) saveBackupLedger(serverUrl, ledger, kv);
  return { ledger, summary: summarizeBackupLedger(ledger), changed };
}

export function currentBackupPauseReason(
  config: CameraBackupConfig,
  wifiOnly: boolean,
  isWaitingForWifi: () => boolean = waitingForWifi,
  isWaitingForCharging: () => boolean = waitingForCharging,
): CameraBackupPauseReason {
  if (!config.enabled) return null;
  if (wifiOnly && isWaitingForWifi()) return "wifi";
  if (config.chargingOnly && isWaitingForCharging()) return "charging";
  return null;
}

/**
 * Runs one incremental camera-roll backup pass for `serverUrl`:
 * 1. Enforces opt-in (`enabled`, non-empty `albumIds`, granted `authorized` or `limited` permission).
 * 2. Enforces Wi-Fi-only and charging-only gates.
 * 3. Reconciles previously queued uploads and skips already-verified assets in the per-server ledger.
 * 4. Computes streaming BLAKE3 hashes in batches of up to 256 and queries `POST /api/item/check-hashes`.
 *    If the server returns `null` (404/405 on an older `phoenixd`), falls back cleanly to upload-time dedup.
 * 5. Stages missing files directly on disk (`stageCameraAsset`, never base64) and enqueues them with
 *    the configured `folderId`, `tags`, and `requiresCharging` gate.
 */
export async function runCameraBackupPass(
  serverUrl: string,
  config: CameraBackupConfig,
  permission: CameraBackupPermissionStatus,
  wifiOnly: boolean,
  deps: CameraBackupDeps,
): Promise<CameraBackupPassResult> {
  const kv = deps.kv ?? storage;
  const listAssets = deps.listAssets ?? cameraBackupAssets;
  const hashAsset = deps.hashAsset ?? hashCameraAsset;
  const stageAsset = deps.stageAsset ?? stageCameraAsset;
  const isWaitingWifi = deps.isWaitingForWifi ?? waitingForWifi;
  const isWaitingCharge = deps.isWaitingForCharging ?? waitingForCharging;

  const reconciled = deps.uploadStatus
    ? reconcileBackupLedger(serverUrl, deps.uploadStatus, kv)
    : { ledger: loadBackupLedger(serverUrl, kv), summary: summarizeBackupLedger(loadBackupLedger(serverUrl, kv)), changed: false };
  const ledger = { ...reconciled.ledger };

  if (!serverUrl || !config.enabled || config.albumIds.length === 0 || (permission !== "authorized" && permission !== "limited")) {
    return {
      scanned: 0,
      hashed: 0,
      skipped: 0,
      queued: 0,
      failed: 0,
      usedFallbackDedup: false,
      pausedReason: null,
      summary: summarizeBackupLedger(ledger),
    };
  }

  const pausedReason = currentBackupPauseReason(config, wifiOnly, isWaitingWifi, isWaitingCharge);
  if (pausedReason) {
    return {
      scanned: 0,
      hashed: 0,
      skipped: 0,
      queued: 0,
      failed: 0,
      usedFallbackDedup: false,
      pausedReason,
      summary: summarizeBackupLedger(ledger),
    };
  }

  const assets = await listAssets(config.albumIds, 0, 500);
  const candidates: CameraBackupAsset[] = [];
  for (const asset of assets) {
    const existing = ledger[asset.id];
    if (
      existing &&
      existing.modifiedAtMs === asset.modifiedAtMs &&
      (existing.status === "backed_up" || existing.status === "skipped" || existing.status === "pending")
    ) {
      continue;
    }
    candidates.push(asset);
  }

  if (candidates.length === 0) {
    return {
      scanned: assets.length,
      hashed: 0,
      skipped: 0,
      queued: 0,
      failed: 0,
      usedFallbackDedup: false,
      pausedReason: null,
      summary: summarizeBackupLedger(ledger),
    };
  }

  const hashedItems: Array<{ readonly asset: CameraBackupAsset; readonly hash: string }> = [];
  for (const asset of candidates) {
    const pause = currentBackupPauseReason(config, wifiOnly, isWaitingWifi, isWaitingCharge);
    if (pause) {
      saveBackupLedger(serverUrl, ledger, kv);
      return {
        scanned: assets.length,
        hashed: hashedItems.length,
        skipped: 0,
        queued: 0,
        failed: 0,
        usedFallbackDedup: false,
        pausedReason: pause,
        summary: summarizeBackupLedger(ledger),
      };
    }
    const existing = ledger[asset.id];
    // Reuse stored hash if the file has not changed (e.g. retrying a previously failed upload).
    const hash =
      existing && existing.modifiedAtMs === asset.modifiedAtMs && /^[0-9a-f]{64}$/.test(existing.hash)
        ? existing.hash
        : await hashAsset(asset.id);
    if (!hash) {
      ledger[asset.id] = { hash: "", status: "failed", modifiedAtMs: asset.modifiedAtMs, error: "hash_unavailable" };
      continue;
    }
    hashedItems.push({ asset, hash });
  }

  const serverExisting = new Set<string>();
  let usedFallbackDedup = false;
  if (deps.checkHashes && hashedItems.length > 0) {
    for (let i = 0; i < hashedItems.length; i += CHECK_HASHES_BATCH_SIZE) {
      const batch = hashedItems.slice(i, i + CHECK_HASHES_BATCH_SIZE).map((entry) => entry.hash);
      const matched = await deps.checkHashes(batch);
      if (matched === null) {
        usedFallbackDedup = true;
        break;
      }
      for (const h of matched) serverExisting.add(h);
    }
  } else if (!deps.checkHashes) {
    usedFallbackDedup = true;
  }

  let skipped = 0;
  let queued = 0;
  let failed = 0;

  for (const { asset, hash } of hashedItems) {
    const pause = currentBackupPauseReason(config, wifiOnly, isWaitingWifi, isWaitingCharge);
    if (pause) {
      saveBackupLedger(serverUrl, ledger, kv);
      return {
        scanned: assets.length,
        hashed: hashedItems.length,
        skipped,
        queued,
        failed,
        usedFallbackDedup,
        pausedReason: pause,
        summary: summarizeBackupLedger(ledger),
      };
    }

    if (serverExisting.has(hash)) {
      ledger[asset.id] = { hash, status: "skipped", modifiedAtMs: asset.modifiedAtMs };
      skipped += 1;
      continue;
    }

    const staged = await stageAsset(asset.id);
    if (!staged || !staged.transferPath) {
      ledger[asset.id] = { hash, status: "failed", modifiedAtMs: asset.modifiedAtMs, error: "stage_failed" };
      failed += 1;
      continue;
    }

    const result = await deps.enqueueUpload({
      filename: staged.filename,
      mimeType: staged.mimeType,
      folderId: config.folderId,
      tags: config.tags,
      dataBase64: "",
      transferPath: staged.transferPath,
      sizeBytes: staged.sizeBytes,
      requiresCharging: config.chargingOnly,
    });

    if (result.status === "uploaded") {
      ledger[asset.id] = { hash: staged.blake3 || hash, status: "backed_up", modifiedAtMs: asset.modifiedAtMs };
      queued += 1;
    } else if (result.status === "queued") {
      ledger[asset.id] = {
        hash: staged.blake3 || hash,
        status: "pending",
        modifiedAtMs: asset.modifiedAtMs,
        ...(result.key !== undefined ? { uploadKey: result.key } : {}),
      };
      queued += 1;
    } else {
      ledger[asset.id] = {
        hash: staged.blake3 || hash,
        status: "failed",
        modifiedAtMs: asset.modifiedAtMs,
        ...(result.key !== undefined ? { uploadKey: result.key } : {}),
        ...(result.error ? { error: result.error } : {}),
      };
      failed += 1;
    }
  }

  saveBackupLedger(serverUrl, ledger, kv);
  return {
    scanned: assets.length,
    hashed: hashedItems.length,
    skipped,
    queued,
    failed,
    usedFallbackDedup,
    pausedReason: null,
    summary: summarizeBackupLedger(ledger),
  };
}
