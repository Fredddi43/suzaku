// Persistent per-install device identity for phoenixd Paired Devices headers.
// Header names, character sanitization, and length limits match `crates/phoenixd/src/http.rs`
// (`x-suzaku-device-id`, `x-suzaku-device-name`) and `crates/phoenixd/src/server.rs`
// (`sanitize_header_text(..., 128)` for ID, `sanitize_header_text(..., 64)` for name).

import * as nativeBridge from "./nativeBridge.ts";
import { storage, type KeyValueStore } from "./storage.ts";

export const DEVICE_ID_HEADER = "X-Suzaku-Device-Id";
export const DEVICE_NAME_HEADER = "X-Suzaku-Device-Name";
export const DEVICE_ID_MAX_LEN = 128;
export const DEVICE_NAME_MAX_LEN = 64;
export const DEVICE_ID_STORAGE_KEY = "device/id/v1";
export const DEVICE_NAME_STORAGE_KEY = "device/name/v1";

export interface DeviceIdentity {
  readonly id: string;
  readonly name: string;
}

/**
 * Sanitizes a device header value to printable ASCII (`0x20..=0x7E`), stripping control
 * characters and normalizing common smart punctuation so both Rust `http::HeaderValue::to_str()`
 * and `phoenixd`'s `sanitize_header_text` accept the exact value without dropping it.
 */
export function sanitizeDeviceHeader(raw: string, maxLen: number): string {
  if (!raw || maxLen <= 0) return "";
  const normalized = raw
    .replace(/[\u2018\u2019\u2032]/g, "'")
    .replace(/[\u201C\u201D\u2033]/g, '"')
    .replace(/[\u2013\u2014]/g, "-")
    .replace(/\u00A0/g, " ");
  let ascii = "";
  for (let i = 0; i < normalized.length; i++) {
    const code = normalized.charCodeAt(i);
    if (code >= 0x20 && code <= 0x7e) {
      ascii += normalized[i]!;
    } else if (code === 0x09 || code === 0x0a || code === 0x0d) {
      ascii += " ";
    }
  }
  const collapsed = ascii.replace(/\s+/g, " ").trim();
  if (!collapsed) return "";
  return collapsed.length <= maxLen ? collapsed : collapsed.slice(0, maxLen).trim();
}

/** Generates a lowercase RFC 4122 v4 UUID for per-install device identification. */
export function generateDeviceId(): string {
  const cryptoObj = (
    globalThis as {
      crypto?: { randomUUID?: () => string; getRandomValues?: (arr: Uint8Array) => Uint8Array };
    }
  ).crypto;
  if (typeof cryptoObj?.randomUUID === "function") {
    return cryptoObj.randomUUID().toLowerCase();
  }
  const bytes = new Uint8Array(16);
  if (typeof cryptoObj?.getRandomValues === "function") {
    cryptoObj.getRandomValues(bytes);
  } else {
    for (let i = 0; i < 16; i++) bytes[i] = Math.floor(Math.random() * 256);
  }
  bytes[6] = (bytes[6]! & 0x0f) | 0x40;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function fallbackDeviceName(): string {
  const nav = (globalThis as { navigator?: { userAgent?: string; platform?: string } }).navigator;
  const ua = typeof nav?.userAgent === "string" ? nav.userAgent : "";
  const lower = ua.toLowerCase();
  if (lower.includes("ipad")) return "iPad";
  if (lower.includes("iphone")) return "iPhone";
  if (lower.includes("android")) return "Android Device";
  if (typeof nav?.platform === "string") {
    const cleaned = sanitizeDeviceHeader(nav.platform, DEVICE_NAME_MAX_LEN);
    if (cleaned) return cleaned;
  }
  return "Suzaku Mobile";
}

let cachedDefaultIdentity: DeviceIdentity | null = null;

/** Test seam: clears the in-process cached device identity. */
export function resetDeviceIdentityCacheForTests(): void {
  cachedDefaultIdentity = null;
}

/**
 * Resolves the stable per-install device identity (`id`, `name`).
 * Prefers the native bridge (`SuzakuNative.deviceIdentity()`) so JS `fetch` and native
 * Swift/Kotlin loaders send the exact same ID and readable model name, falling back to
 * persistent KV storage (`storage`) in JS-only or test runtimes.
 */
export function resolveDeviceIdentity(
  kv: KeyValueStore = storage,
  readNative: () => { readonly id?: string; readonly name?: string; readonly resolved?: boolean } | null = nativeBridge.getDeviceIdentity,
  generateId: () => string = generateDeviceId,
): DeviceIdentity {
  const isDefault = kv === storage && readNative === nativeBridge.getDeviceIdentity && generateId === generateDeviceId;
  if (isDefault && cachedDefaultIdentity) return cachedDefaultIdentity;

  const fromNative = readNative();
  let id = sanitizeDeviceHeader(fromNative?.id ?? "", DEVICE_ID_MAX_LEN);
  if (!id) {
    id = sanitizeDeviceHeader(kv.getString(DEVICE_ID_STORAGE_KEY) ?? "", DEVICE_ID_MAX_LEN);
  }
  if (!id) {
    id = sanitizeDeviceHeader(generateId(), DEVICE_ID_MAX_LEN) || generateDeviceId();
  }
  if (kv.getString(DEVICE_ID_STORAGE_KEY) !== id) {
    kv.set(DEVICE_ID_STORAGE_KEY, id);
  }

  let name = sanitizeDeviceHeader(fromNative?.name ?? "", DEVICE_NAME_MAX_LEN);
  if (!name) {
    name = sanitizeDeviceHeader(kv.getString(DEVICE_NAME_STORAGE_KEY) ?? "", DEVICE_NAME_MAX_LEN);
  }
  if (!name) {
    name = sanitizeDeviceHeader(fallbackDeviceName(), DEVICE_NAME_MAX_LEN) || "Suzaku Mobile";
  }

  const identity: DeviceIdentity = { id, name };
  // Never permanently latch a startup fallback name before iOS MainActor finishes reading UIDevice.
  if (isDefault && fromNative?.resolved !== false) cachedDefaultIdentity = identity;
  return identity;
}

/**
 * Returns `X-Suzaku-Device-Id` and `X-Suzaku-Device-Name` headers for authenticated requests
 * (non-empty bearer token), or `{}` for unauthenticated requests.
 */
export function deviceIdentityHeaders(
  token: string,
  kv: KeyValueStore = storage,
  readNative: () => { readonly id?: string; readonly name?: string; readonly resolved?: boolean } | null = nativeBridge.getDeviceIdentity,
): Record<string, string> {
  if (token.trim() === "") return {};
  const { id, name } = resolveDeviceIdentity(kv, readNative);
  const headers: Record<string, string> = {};
  if (id) headers[DEVICE_ID_HEADER] = id;
  if (name) headers[DEVICE_NAME_HEADER] = name;
  return headers;
}
