import type { MMKV } from "nitro-mmkv";
import { localizedError } from "./errorText.ts";
import * as nativeBridge from "./nativeBridge.ts";
import {
  defaultSettings,
  FILTERS,
  legacyLayoutFor,
  legacySortFrom,
  parseDisplayPrefs,
  parseStudioPrefs,
  serializeDisplayPrefs,
  serializeStudioPrefs,
  sortFromLegacy,
  STUDIO_PREFS_KEY,
  type ConnectionSettings,
  type DisplayPrefs,
  type FilterId,
} from "./logic.ts";
import { normalizeServerUrl } from "./protocol.ts";
import type { CollectionSort, DesktopProfileSummary, StudioPreferences } from "./studioContracts.ts";

export interface KeyValueStore {
  readonly durable?: boolean;
  getString(key: string): string | undefined;
  set(key: string, value: string): void;
  remove(key: string): unknown;
}

declare function require(name: string): { MMKV: new (options: { id: string }) => MMKV };
let mmkv: MMKV | undefined;
try { mmkv = new (require("nitro-mmkv").MMKV)({ id: "phoenix" }); } catch { /* JS-only runtime */ }

const volatile = new Map<string, string>();
// Keep native methods bound to their receiver. Only the native store survives a restart.
function persistentStore(db: MMKV): KeyValueStore {
  return {
    durable: true,
    getString: key => db.getString(key),
    set: (key, value) => db.set(key, value),
    remove: key => db.remove(key),
  };
}
export const storage: KeyValueStore = mmkv ? persistentStore(mmkv) : {
  durable: false,
  getString: key => volatile.get(key),
  set: (key, value) => { volatile.set(key, value); },
  remove: key => volatile.delete(key),
};

/** Display options, migrating the legacy `gridLayout` key (`natural` → justified, `square` → uniform). */
export function loadDisplayPrefs(kv: Pick<KeyValueStore, "getString"> = storage): DisplayPrefs {
  return parseDisplayPrefs(key => kv.getString(key));
}

export function loadStudioPrefs(kv: Pick<KeyValueStore, "getString"> = storage): StudioPreferences {
  return parseStudioPrefs(key => kv.getString(key));
}

export function saveStudioPrefs(prefs: StudioPreferences, kv: Pick<KeyValueStore, "set"> = storage): void {
  kv.set(STUDIO_PREFS_KEY, serializeStudioPrefs(prefs));
  // Keep legacy keys mirrored for backward compatibility with existing views and tests.
  kv.set("displayMode", prefs.displayMode);
  kv.set("gridLayout", legacyLayoutFor(prefs.displayMode));
  kv.set("columns", String(prefs.compactColumns));
  kv.set("thumbnailAspect", prefs.aspect);
  kv.set("showFilenames", String(prefs.showNames));
  kv.set("showMetadata", String(prefs.showMeta));
  kv.set("showBadges", String(prefs.showBadges));
  kv.set("showSubfoldersStrip", String(prefs.showSubfolderStrip));
}

const SORT_SPEC_KEY = "studio/sort/v1";
const VALID_SORT_KEYS = new Set(["manual", "created", "modified", "name", "size", "rating", "random"]);

export function loadCollectionSort(kv: Pick<KeyValueStore, "getString"> = storage): CollectionSort {
  const raw = kv.getString(SORT_SPEC_KEY);
  if (raw) {
    try {
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      if (parsed && typeof parsed.key === "string" && VALID_SORT_KEYS.has(parsed.key) &&
          (parsed.direction === "asc" || parsed.direction === "desc")) {
        return {
          key: parsed.key as CollectionSort["key"],
          direction: parsed.direction,
          ...(typeof parsed.seed === "number" && Number.isFinite(parsed.seed) ? { seed: parsed.seed } : {}),
        };
      }
    } catch { /* fall through to legacy sort */ }
  }
  const legacy = parseDisplayPrefs(key => kv.getString(key)).sort;
  return sortFromLegacy(legacy);
}

export function saveCollectionSort(sort: CollectionSort, kv: Pick<KeyValueStore, "set"> = storage): void {
  kv.set(SORT_SPEC_KEY, JSON.stringify(sort));
  kv.set("sort", legacySortFrom(sort));
}

export function loadPersisted() {
  const defaults = defaultSettings();
  const storedDemo = storage.getString("mode");
  const legacyFilter = storage.getString("filter");
  const studio = loadStudioPrefs();
  const sortSpec = loadCollectionSort();
  return {
    settings: { ...defaults, serverUrl: storage.getString("serverUrl") ?? defaults.serverUrl,
      demoMode: storedDemo ? storedDemo === "demo" : mmkv?.getBoolean("demoMode") ?? true },
    filter: legacyFilter === "topRated" ? "rated4" as const : FILTERS.find(f => f.id === legacyFilter)?.id ?? "all",
    display: loadDisplayPrefs(),
    studio,
    sortSpec,
  };
}

type Secrets = Pick<typeof nativeBridge, "getSecret" | "setSecret" | "deleteSecret">;

export async function migrateToken(kv: KeyValueStore, secrets: Secrets): Promise<string> {
  if (kv.getString("auth") === "none") { kv.remove("bearerToken"); return ""; }
  const legacy = kv.getString("bearerToken");
  const secure = await secrets.getSecret("bearer_token");
  if (legacy === undefined) return secure;
  if (secure) { kv.remove("bearerToken"); return secure; }
  if (!legacy) { kv.remove("bearerToken"); return ""; }
  // Only forget the plaintext copy once the Keychain/Keystore really holds it.
  let stored = false;
  try { stored = await secrets.setSecret("bearer_token", legacy); } catch { /* keep the legacy copy */ }
  if (stored) kv.remove("bearerToken");
  return legacy;
}

let pendingSave: Promise<unknown> = Promise.resolve();
export function loadBearerToken(kv = storage, secrets: Secrets = nativeBridge): Promise<string> {
  const read = pendingSave.then(() => migrateToken(kv, secrets));
  pendingSave = read.catch(() => {});
  return read;
}
export function saveSettings(settings: ConnectionSettings, kv = storage, secrets: Secrets = nativeBridge): Promise<void> {
  const save = pendingSave.then(async () => {
    // A crash during a server switch must never pair the old token with the new URL.
    kv.set("mode", "demo");
    kv.remove("serverUrl");
    kv.remove("bearerToken");
    if (settings.bearerToken) {
      if (!await secrets.setSecret("bearer_token", settings.bearerToken)) throw localizedError("error.secure_storage_unavailable");
    } else if (!await secrets.deleteSecret("bearer_token") && await secrets.getSecret("bearer_token")) {
      throw localizedError("error.clear_saved_token");
    }
    kv.set("auth", settings.bearerToken ? "bearer" : "none");
    kv.set("serverUrl", settings.serverUrl);
    kv.set("mode", settings.demoMode ? "demo" : "paired");
  });
  pendingSave = save.catch(() => {});
  return save;
}

export function savePreferences(filter: FilterId, display: DisplayPrefs, kv: Pick<KeyValueStore, "set"> = storage): void {
  kv.set("filter", filter);
  for (const [key, value] of Object.entries(serializeDisplayPrefs(display))) kv.set(key, value);
}

/* ---------------------------------------------------------------------------------------
 * Multi-desktop profile storage (non-secret metadata in MMKV; tokens strictly in Keychain/Keystore)
 * ------------------------------------------------------------------------------------- */

const PROFILES_KEY = "studio/profiles/v1";
const ACTIVE_PROFILE_KEY = "studio/profiles/active";

interface StoredProfileRecord {
  readonly id: string;
  readonly label: string;
  readonly serverUrl: string;
  readonly libraryName: string;
  readonly libraryFingerprint: string | null;
  readonly hasToken?: boolean;
}

/** Stable, non-secret profile ID derived from normalized origin. */
export function profileIdForOrigin(serverUrl: string): string {
  const normalized = normalizeServerUrl(serverUrl) ?? serverUrl.trim().toLowerCase();
  let hash = 2166136261;
  for (let i = 0; i < normalized.length; i += 1) {
    hash = Math.imul(hash ^ normalized.charCodeAt(i), 16777619) >>> 0;
  }
  return `profile-${hash.toString(16).padStart(8, "0")}`;
}

export function profileSecretKey(profileId: string): string {
  return `profile_token_${profileId}`;
}

function readStoredProfiles(kv: Pick<KeyValueStore, "getString">): StoredProfileRecord[] {
  const raw = kv.getString(PROFILES_KEY);
  if (raw) {
    try {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) {
        return parsed.filter((entry): entry is StoredProfileRecord =>
          !!entry && typeof entry === "object" &&
          typeof entry.id === "string" && !!entry.id &&
          typeof entry.serverUrl === "string" && !!entry.serverUrl &&
          typeof entry.label === "string" &&
          typeof entry.libraryName === "string",
        ).map((entry) => ({
          id: entry.id,
          label: entry.label,
          serverUrl: entry.serverUrl,
          libraryName: entry.libraryName,
          libraryFingerprint: typeof entry.libraryFingerprint === "string" ? entry.libraryFingerprint : null,
          ...(entry.hasToken === true ? { hasToken: true } : {}),
        }));
      }
    } catch { /* fall through */ }
  }
  // Migrate single legacy serverUrl if present and not in demo mode.
  const legacyUrl = kv.getString("serverUrl");
  const normalized = legacyUrl ? normalizeServerUrl(legacyUrl) : null;
  if (normalized) {
    const label = kv.getString("desktop/name/" + normalized) || normalized.replace(/^https?:\/\//, "");
    return [{
      id: profileIdForOrigin(normalized),
      label,
      serverUrl: normalized,
      libraryName: label,
      libraryFingerprint: null,
      hasToken: kv.getString("auth") !== "none",
    }];
  }
  return [];
}

export function getActiveProfileId(kv: Pick<KeyValueStore, "getString"> = storage): string | null {
  const stored = kv.getString(ACTIVE_PROFILE_KEY);
  if (stored) return stored;
  const legacyUrl = kv.getString("serverUrl");
  const normalized = legacyUrl ? normalizeServerUrl(legacyUrl) : null;
  return normalized ? profileIdForOrigin(normalized) : null;
}

export function loadProfiles(kv: Pick<KeyValueStore, "getString"> = storage): DesktopProfileSummary[] {
  const activeId = getActiveProfileId(kv);
  return readStoredProfiles(kv).map((entry) => ({
    id: entry.id,
    label: entry.label,
    serverUrl: entry.serverUrl,
    libraryName: entry.libraryName,
    libraryFingerprint: entry.libraryFingerprint,
    active: entry.id === activeId,
  }));
}

/**
 * Persists a verified desktop profile. Non-secret metadata goes to MMKV; the bearer token
 * lives strictly in Keychain/Keystore under `profile_token_<id>` and is NEVER stored in MMKV.
 */
export async function saveProfile(
  input: {
    readonly id?: string;
    readonly serverUrl: string;
    readonly label: string;
    readonly libraryName: string;
    readonly libraryFingerprint: string | null;
    readonly bearerToken: string;
    readonly activate?: boolean;
  },
  kv: KeyValueStore = storage,
  secrets: Secrets = nativeBridge,
): Promise<DesktopProfileSummary> {
  const normalized = normalizeServerUrl(input.serverUrl);
  if (!normalized) throw localizedError("error.invalid_server_address");
  const id = input.id ?? profileIdForOrigin(normalized);
  const token = input.bearerToken.trim();
  const key = profileSecretKey(id);
  if (token) {
    if (!await secrets.setSecret(key, token)) {
      throw localizedError("error.secure_storage_unavailable");
    }
  } else if (!await secrets.deleteSecret(key) && await secrets.getSecret(key)) {
    throw localizedError("error.clear_saved_token");
  }
  const existing = readStoredProfiles(kv);
  const record: StoredProfileRecord = {
    id,
    label: input.label.trim() || normalized.replace(/^https?:\/\//, ""),
    serverUrl: normalized,
    libraryName: input.libraryName.trim() || input.label.trim() || "Suzaku Library",
    libraryFingerprint: input.libraryFingerprint,
    hasToken: token !== "",
  };
  const next = [record, ...existing.filter((p) => p.id !== id && p.serverUrl !== normalized)];
  kv.set(PROFILES_KEY, JSON.stringify(next));
  const activate = input.activate !== false;
  if (activate) {
    kv.set(ACTIVE_PROFILE_KEY, id);
    await saveSettings({ serverUrl: normalized, bearerToken: token, demoMode: false }, kv, secrets);
  }
  return {
    id: record.id,
    label: record.label,
    serverUrl: record.serverUrl,
    libraryName: record.libraryName,
    libraryFingerprint: record.libraryFingerprint,
    active: activate || getActiveProfileId(kv) === id,
  };
}

/** Loads a profile's bearer token strictly from Keychain/Keystore, migrating legacy `bearer_token` if needed. */
export async function loadProfileToken(
  profileId: string,
  kv: KeyValueStore = storage,
  secrets: Secrets = nativeBridge,
): Promise<string> {
  const key = profileSecretKey(profileId);
  const direct = await secrets.getSecret(key);
  if (direct) return direct;
  const profiles = readStoredProfiles(kv);
  const target = profiles.find((p) => p.id === profileId);
  if (!target) return "";
  if (target.hasToken === false) return "";
  const legacyUrl = kv.getString("serverUrl");
  if (legacyUrl && normalizeServerUrl(legacyUrl) === target.serverUrl) {
    const migrated = await loadBearerToken(kv, secrets);
    if (migrated) {
      try { await secrets.setSecret(key, migrated); } catch { /* retain legacy copy */ }
    }
    return migrated;
  }
  return "";
}

export async function removeProfile(
  profileId: string,
  kv: KeyValueStore = storage,
  secrets: Secrets = nativeBridge,
): Promise<DesktopProfileSummary[]> {
  await secrets.deleteSecret(profileSecretKey(profileId)).catch(() => false);
  const next = readStoredProfiles(kv).filter((p) => p.id !== profileId);
  kv.set(PROFILES_KEY, JSON.stringify(next));
  if (getActiveProfileId(kv) === profileId) {
    const fallback = next[0]?.id;
    if (fallback) kv.set(ACTIVE_PROFILE_KEY, fallback);
    else kv.remove(ACTIVE_PROFILE_KEY);
  }
  return loadProfiles(kv);
}

/**
 * Checks whether a same-origin library's local path+name fingerprint changed since last verified sync.
 */
export function checkLibraryFingerprint(
  serverUrl: string,
  nextFingerprint: string | undefined,
  kv: Pick<KeyValueStore, "getString"> = storage,
): { readonly changed: boolean; readonly previous: string | null } {
  const normalized = normalizeServerUrl(serverUrl);
  if (!normalized || !nextFingerprint) return { changed: false, previous: null };
  const profile = readStoredProfiles(kv).find((p) => p.serverUrl === normalized);
  const previous = profile?.libraryFingerprint ?? null;
  if (!previous) return { changed: false, previous: null };
  return { changed: previous !== nextFingerprint, previous };
}
