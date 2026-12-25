// Where a video's funscript comes from: suzakud (the resolved one, or one the user picks), the
// phone's Files, or the offline copy saved with a pinned video. Network and storage are injected.

import { FunscriptError, parseFunscript, type Script, type Tuning } from "./script.ts";
import { ft } from "./text.ts";

/** The `GET/POST /api/item/funscript` body (see the funscript server contract). */
export interface ServerFunscript {
  readonly source: "manual" | "sidecar" | "library";
  readonly name: string;
  readonly libraryItemId: string | null;
  readonly offsetMs: number;
  readonly inverted: boolean;
  readonly axes: Readonly<Record<string, unknown>>;
}

export type FunscriptPost =
  | { readonly id: string; readonly libraryItemId: string; readonly offsetMs?: number; readonly inverted?: boolean }
  | { readonly id: string; readonly name: string; readonly script: unknown; readonly axis?: string; readonly offsetMs?: number; readonly inverted?: boolean }
  | { readonly id: string; readonly clear: true }
  | { readonly id: string; readonly offsetMs?: number; readonly inverted?: boolean };

export interface FunscriptApi {
  /** Null when the server has no script for the video (404). */
  get(id: string): Promise<ServerFunscript | null>;
  post(body: FunscriptPost): Promise<ServerFunscript>;
}

export interface JsonRequestClient {
  requestJson(
    path: string,
    options?: {
      readonly method?: "GET" | "POST";
      readonly query?: Readonly<Record<string, string | number | undefined>>;
      readonly body?: object;
      readonly timeoutMs?: number;
    },
  ): Promise<unknown>;
}

/** Thin adapter for the desktop funscript contract (`GET/POST /api/item/funscript`). */
export function createFunscriptApiClient(client: JsonRequestClient): FunscriptApi {
  return {
    async get(id: string): Promise<ServerFunscript | null> {
      try {
        return normalizeServerFunscript(
          await client.requestJson("/api/item/funscript", { query: { id }, timeoutMs: 30_000 }),
        );
      } catch (error) {
        if (error && typeof error === "object" && "status" in error && (error as { status?: unknown }).status === 404) {
          return null;
        }
        throw error;
      }
    },
    async post(body: FunscriptPost): Promise<ServerFunscript> {
      return normalizeServerFunscript(
        await client.requestJson("/api/item/funscript", { method: "POST", body, timeoutMs: 60_000 }),
      );
    },
  };
}

export interface TextCache {
  read(key: string): Promise<string | null>;
  write(key: string, text: string): Promise<void>;
  remove(key: string): Promise<void>;
}

export interface LoadedScript {
  readonly script: Script;
  readonly tuning: Tuning;
  readonly name: string;
  readonly source: ServerFunscript["source"] | "cache";
  readonly fromCache: boolean;
}

const cacheKey = (id: string) => `funscripts/${id.replace(/[^A-Za-z0-9_-]/g, "_")}.json`;

export function normalizeServerFunscript(raw: unknown): ServerFunscript {
  const r = (raw && typeof raw === "object" ? raw : {}) as Record<string, unknown>;
  const body = (r["status"] === "success" && r["data"] && typeof r["data"] === "object" ? r["data"] : r) as Record<string, unknown>;
  const axes = body["axes"] && typeof body["axes"] === "object" ? (body["axes"] as Record<string, unknown>) : {};
  const source = body["source"];
  return {
    source: source === "manual" || source === "sidecar" || source === "library" ? source : "sidecar",
    name: typeof body["name"] === "string" ? body["name"] : "script.funscript",
    libraryItemId: typeof body["libraryItemId"] === "string" ? body["libraryItemId"] : null,
    offsetMs: typeof body["offsetMs"] === "number" && Number.isFinite(body["offsetMs"]) ? Math.round(body["offsetMs"]) : 0,
    inverted: body["inverted"] === true,
    axes,
  };
}

function toLoaded(server: ServerFunscript, fromCache: boolean): LoadedScript {
  if (server.axes["main"] === undefined) throw new FunscriptError(ft("plugin.funscript.no_main_axis"));
  return {
    script: parseFunscript(server.axes["main"]),
    tuning: { offsetMs: server.offsetMs, inverted: server.inverted },
    name: server.name,
    source: fromCache ? "cache" : server.source,
    fromCache,
  };
}

/** Only the main axis is kept offline: the player drives one stroke axis. */
const slim = (s: ServerFunscript): ServerFunscript => ({ ...s, axes: s.axes["main"] === undefined ? {} : { main: s.axes["main"] } });

/**
 * Resolves the funscript for a video. Returns null when there is none. A server answer refreshes the
 * offline copy when `keepOffline` (the video is stored on the phone); when the server cannot be
 * reached the offline copy, if any, is used.
 */
export async function loadScript(api: FunscriptApi | null, cache: TextCache, id: string, keepOffline: boolean): Promise<LoadedScript | null> {
  if (api) {
    let server: ServerFunscript | null | undefined;
    try { server = await api.get(id); } catch { server = undefined; }
    if (server === null) {
      if (keepOffline) await cache.remove(cacheKey(id)).catch(() => {});
      return null;
    }
    if (server) {
      if (keepOffline) await cache.write(cacheKey(id), JSON.stringify(slim(server))).catch(() => {});
      return toLoaded(server, false);
    }
  }
  const cached = await cache.read(cacheKey(id)).catch(() => null);
  if (!cached) return null;
  try { return toLoaded(normalizeServerFunscript(JSON.parse(cached)), true); } catch { return null; }
}

/** Saves a script offline with a video (pinning). Silent when the server has none or is unreachable. */
export async function keepScriptOffline(api: FunscriptApi, cache: TextCache, id: string): Promise<boolean> {
  try {
    const server = await api.get(id);
    if (!server) return false;
    await cache.write(cacheKey(id), JSON.stringify(slim(server)));
    return true;
  } catch { return false; }
}

/** Updates the offline copy's tuning (offset/invert) when the desktop cannot be reached. */
export async function updateCachedTuning(cache: TextCache, id: string, tuning: Tuning): Promise<void> {
  const text = await cache.read(cacheKey(id)).catch(() => null);
  if (!text) return;
  try {
    const server = normalizeServerFunscript(JSON.parse(text));
    await cache.write(cacheKey(id), JSON.stringify({ ...server, offsetMs: tuning.offsetMs, inverted: tuning.inverted }));
  } catch { /* leave the old copy */ }
}

export const removeCachedScript = (cache: TextCache, id: string) => cache.remove(cacheKey(id));

/** Reads UTF-8 bytes from base64 (no TextDecoder in the app runtime). */
export function utf8FromBase64(base64: string): string {
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const clean = base64.replace(/[^A-Za-z0-9+/]/g, "");
  const bytes: number[] = [];
  for (let i = 0; i < clean.length; i += 4) {
    const a = alphabet.indexOf(clean[i]!);
    const b = alphabet.indexOf(clean[i + 1] ?? "A");
    const c = i + 2 < clean.length ? alphabet.indexOf(clean[i + 2]!) : -1;
    const d = i + 3 < clean.length ? alphabet.indexOf(clean[i + 3]!) : -1;
    bytes.push((a << 2) | (b >> 4));
    if (c >= 0) bytes.push(((b & 15) << 4) | (c >> 2));
    if (d >= 0) bytes.push(((c & 3) << 6) | d);
  }
  let out = "";
  for (let i = 0; i < bytes.length;) {
    const b0 = bytes[i++]!;
    let cp: number;
    if (b0 < 0x80) cp = b0;
    else if (b0 >= 0xc0 && b0 < 0xe0) cp = ((b0 & 0x1f) << 6) | ((bytes[i++] ?? 0) & 0x3f);
    else if (b0 >= 0xe0 && b0 < 0xf0) cp = ((b0 & 0x0f) << 12) | (((bytes[i++] ?? 0) & 0x3f) << 6) | ((bytes[i++] ?? 0) & 0x3f);
    else if (b0 >= 0xf0) cp = ((b0 & 0x07) << 18) | (((bytes[i++] ?? 0) & 0x3f) << 12) | (((bytes[i++] ?? 0) & 0x3f) << 6) | ((bytes[i++] ?? 0) & 0x3f);
    else cp = 0xfffd;
    out += String.fromCodePoint(cp);
  }
  return out;
}

/** What a "Load funscript…" pick yields: the file's parsed script and the name to show. */
export function parsePickedFunscript(picked: { filename: string; base64Data: string }): { name: string; json: unknown; script: Script } {
  if (!/\.(funscript|json)$/i.test(picked.filename)) throw new FunscriptError(ft("plugin.funscript.pick_file"));
  const text = utf8FromBase64(picked.base64Data);
  const script = parseFunscript(text);
  return { name: picked.filename, json: JSON.parse(text.replace(/^﻿/, "")), script };
}

/** UTF-8 text to base64 (no TextEncoder or btoa in the app runtime). */
export function utf8ToBase64(text: string): string {
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const bytes: number[] = [];
  for (const ch of text) {
    const cp = ch.codePointAt(0)!;
    if (cp < 0x80) bytes.push(cp);
    else if (cp < 0x800) bytes.push(0xc0 | (cp >> 6), 0x80 | (cp & 0x3f));
    else if (cp < 0x10000) bytes.push(0xe0 | (cp >> 12), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
    else bytes.push(0xf0 | (cp >> 18), 0x80 | ((cp >> 12) & 0x3f), 0x80 | ((cp >> 6) & 0x3f), 0x80 | (cp & 0x3f));
  }
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const [a, b, c] = [bytes[i]!, bytes[i + 1], bytes[i + 2]];
    out += alphabet[a >> 2]! + alphabet[((a & 3) << 4) | ((b ?? 0) >> 4)]!;
    out += b === undefined ? "=" : alphabet[((b & 15) << 2) | ((c ?? 0) >> 6)]!;
    out += c === undefined ? "=" : alphabet[c & 63]!;
  }
  return out;
}
