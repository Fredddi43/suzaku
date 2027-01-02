// Opt-in built-in mobile plugin registration (bundled only when SUZAKU_INCLUDE_FUNSCRIPT=1).
// Default / App Store builds never import this module; see `mobile/scripts/funscript-gate.mjs`.

import type { WebSocket as NitroWebSocket } from "nitro-networking";
import * as native from "../ui/nativeBridge.ts";
import type { BuiltInPluginHandle, BuiltInPluginSession } from "./builtin.ts";
import { createFunscriptPlugin, type FunscriptEnv } from "./funscript/plugin.ts";
import {
  createFunscriptApiClient,
  removeCachedScript,
  utf8FromBase64,
  utf8ToBase64,
  type FunscriptApi,
  type TextCache,
} from "./funscript/source.ts";
import { ft } from "./funscript/text.ts";
import type { SocketLike } from "./funscript/intiface.ts";
import type { ItemRef, PluginRegistry } from "./registry.ts";

// Rolldown resolves the literal package in the app bundle; Node (the tests) never calls this.
declare function require(name: string): { WebSocket: new (url: string) => NitroWebSocket };

function openSocket(url: string): SocketLike {
  const socket = new (require("nitro-networking").WebSocket)(url);
  let messageListener: ((data: string) => void) | null = null;
  let closeListener: (() => void) | null = null;
  const opened = new Promise<void>((resolve, reject) => {
    const open = socket.addOnOpenedListener(() => { open.remove(); resolve(); });
    const failed = socket.addOnErrorListener(() => { reject(new Error("socket error")); });
    const closed = socket.addOnClosedListener(() => { reject(new Error("closed")); closeListener?.(); failed.remove(); closed.remove(); });
  });
  socket.addOnMessageReceivedListener((data: unknown) => { if (typeof data === "string") messageListener?.(data); });
  return {
    opened,
    send: data => socket.send(data),
    close: () => socket.close(),
    onMessage: listener => { messageListener = listener; },
    onClose: listener => { closeListener = listener; },
  };
}

export function registerBuiltInPlugins(registry: PluginRegistry): BuiltInPluginHandle {
  let session: BuiltInPluginSession = { client: null };

  const cache: TextCache = {
    read: async key => {
      const base64 = await native.readCacheFile(key).catch(() => "");
      return base64 ? utf8FromBase64(base64) : null;
    },
    write: async (key, text) => { await native.writeCacheFile(key, utf8ToBase64(text)); },
    remove: async key => { await native.deleteCacheFile(key); },
  };

  const api = (): FunscriptApi | null => {
    const client = session.client;
    if (!client || (session.capabilities?.["funscriptVersion"] ?? 0) < 1) return null;
    return createFunscriptApiClient(client);
  };

  const env: FunscriptEnv = {
    api,
    cache,
    http: async request => {
      const response = await fetch(request.url, { method: request.method, headers: { ...request.headers }, body: request.body });
      return { status: response.status, json: () => response.json() };
    },
    openSocket,
    now: () => Date.now(),
    setTimer: (fn, ms) => setTimeout(fn, ms),
    clearTimer: handle => clearTimeout(handle as ReturnType<typeof setTimeout>),
    pickFile: async () => {
      const file = await native.pickDocumentFile();
      if (!file) return null;
      if (file.base64Data) return { filename: file.filename, base64Data: file.base64Data };
      // Both native pickers stage the file. Read the small script and drop the staged copy.
      if (!file.transferPath) return null;
      if (file.sizeBytes > 16 * 1024 * 1024) {
        await native.rollbackTransfer(file.transferPath);
        throw new Error(ft("plugin.funscript.file_too_large"));
      }
      const base64Data = await native.readCacheFile(file.transferPath);
      await native.rollbackTransfer(file.transferPath);
      return { filename: file.filename, base64Data };
    },
    choose: async (title, choices) => native.choose(title, choices),
    libraryScripts: async (_item: ItemRef) => {
      const client = session.client;
      if (!client) return [];
      try {
        const raw = await client.requestJson("/api/funscript/pool", { timeoutMs: 30_000 });
        const envelope = (raw && typeof raw === "object" ? raw : {}) as Record<string, unknown>;
        const data = (envelope["status"] === "success" && envelope["data"] && typeof envelope["data"] === "object"
          ? envelope["data"]
          : envelope) as Record<string, unknown>;
        const scripts = Array.isArray(data["scripts"]) ? data["scripts"] : [];
        return scripts
          .filter((entry): entry is Record<string, unknown> => Boolean(entry && typeof entry === "object"))
          .map(entry => ({
            id: typeof entry["id"] === "string" ? entry["id"] : "",
            name: typeof entry["name"] === "string" ? entry["name"] : "",
          }))
          .filter(entry => entry.id.length > 0 && entry.name.length > 0);
      } catch {
        return [];
      }
    },
  };

  registry.register(createFunscriptPlugin(env));

  return {
    searchTerms: "plugins extensions devices funscript intiface handy connection key heatmap",
    setSession(next) { session = next; },
    onItemReleased(id) { return removeCachedScript(cache, id); },
  };
}
