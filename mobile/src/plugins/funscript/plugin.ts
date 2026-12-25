// The funscript plugin: heatmap and device sync for videos that have a funscript.

import type { ItemRef, Plugin, PluginAction, PluginManifest, PlayerContext, PlayerSession, SecretReader, SettingsValues } from "../registry.ts";
import { DeviceError, type DeviceDriver } from "./devices.ts";
import { HandyDriver, cleanConnectionKey, type Http, type HandyConfig } from "./handy.ts";
import { IntifaceDriver, intifaceUrl, type SocketLike } from "./intiface.ts";
import { FunscriptError, type Script, type Tuning } from "./script.ts";
import { getActiveLocale } from "../../i18n/core.ts";
import { ft } from "./text.ts";
import { FunscriptSession } from "./session.ts";
import { keepScriptOffline, loadScript, normalizeServerFunscript, parsePickedFunscript, removeCachedScript, updateCachedTuning, type FunscriptApi, type LoadedScript, type TextCache } from "./source.ts";

export const FUNSCRIPT_PLUGIN_ID = "funscript";

export interface FunscriptEnv {
  /** The desktop client, or null when no desktop is paired or it does not advertise funscript support. */
  api(): FunscriptApi | null;
  readonly cache: TextCache;
  readonly http: Http;
  readonly openSocket: (url: string) => SocketLike;
  readonly now: () => number;
  readonly setTimer: (fn: () => void, ms: number) => unknown;
  readonly clearTimer: (handle: unknown) => void;
  pickFile(): Promise<{ filename: string; base64Data: string } | null>;
  choose(title: string, choices: readonly string[]): Promise<string>;
  /** Funscript files in the library next to this video. */
  libraryScripts(item: ItemRef): Promise<readonly { id: string; name: string }[]>;
}

/** Texts are getters: they follow the app language each time the settings screen draws. */
export const funscriptManifest: PluginManifest = {
  id: FUNSCRIPT_PLUGIN_ID,
  name: "Funscript",
  get description() { return ft("plugin.funscript.description"); },
  version: "1.0.0",
  capabilities: ["player-overlay", "item-actions", "settings-panel", "background-service"],
  defaultEnabled: false,
  get settings(): PluginManifest["settings"] {
    return [
      { key: "useHandy", kind: "toggle", label: ft("plugin.funscript.use_handy"), default: true },
      { key: "handyKey", kind: "secret", label: ft("plugin.funscript.handy_key"), help: ft("plugin.funscript.handy_key_help"), placeholder: ft("plugin.funscript.connection_key") },
      { key: "handyApi", kind: "choice", label: ft("plugin.funscript.handy_api"), default: "v2", options: [{ value: "v2", label: ft("plugin.funscript.api_v2") }, { value: "v3", label: ft("plugin.funscript.api_v3") }] },
      { key: "handyAppKey", kind: "secret", label: ft("plugin.funscript.handy_app_key"), placeholder: ft("plugin.funscript.app_key") },
      { key: "handyBase", kind: "text", label: ft("plugin.funscript.handy_address"), default: "", placeholder: ft("plugin.funscript.handy_address_placeholder"), help: ft("plugin.funscript.handy_address_help") },
      { key: "useIntiface", kind: "toggle", label: ft("plugin.funscript.use_intiface"), default: false },
      { key: "intifaceAddress", kind: "text", label: ft("plugin.funscript.intiface_address"), default: "", placeholder: "127.0.0.1:12345", help: ft("plugin.funscript.intiface_address_help") },
      { key: "allowBackground", kind: "toggle", label: ft("plugin.funscript.allow_background"), default: false, help: ft("plugin.funscript.allow_background_help") },
    ];
  },
};

type Cfg = ReturnType<typeof readConfig>;

function readConfig(s: SettingsValues) {
  return {
    useHandy: s["useHandy"] === true,
    api: s["handyApi"] === "v3" ? ("v3" as const) : ("v2" as const),
    base: typeof s["handyBase"] === "string" && s["handyBase"].trim() ? s["handyBase"].trim() : undefined,
    useIntiface: s["useIntiface"] === true,
    address: typeof s["intifaceAddress"] === "string" ? s["intifaceAddress"] : "",
    allowBackground: s["allowBackground"] === true,
  };
}

export function createFunscriptPlugin(env: FunscriptEnv): Plugin {
  let status = { text: "", locale: getActiveLocale() };

  async function drivers(cfg: Cfg, secrets: SecretReader): Promise<DeviceDriver[]> {
    const out: DeviceDriver[] = [];
    if (cfg.useHandy) {
      const key = (await secrets.get("handyKey")).trim();
      if (key) {
        const config: HandyConfig = { connectionKey: cleanConnectionKey(key), version: cfg.api, baseUrl: cfg.base, hostingUrl: cfg.base ? `${cfg.base.replace(/\/+$/, "")}/hosting` : undefined, apiKey: cfg.api === "v3" ? await secrets.get("handyAppKey") : undefined };
        out.push(new HandyDriver(config, { http: env.http, now: env.now }));
      }
    }
    if (cfg.useIntiface) {
      const url = intifaceUrl(cfg.address);
      if (url) out.push(new IntifaceDriver(url, { open: env.openSocket, now: env.now, setTimer: env.setTimer, clearTimer: env.clearTimer }));
    }
    return out;
  }

  async function chooseOther(item: ItemRef): Promise<{ script: Script; tuning: Tuning } | null> {
    const api = env.api();
    if (!api) throw new FunscriptError(ft("plugin.funscript.needs_desktop"));
    const sources = [ft("plugin.funscript.from_files"), ft("plugin.funscript.from_library"), ft("plugin.funscript.automatic_match")];
    const pick = sources.indexOf(await env.choose(ft("plugin.funscript.load_title"), sources));
    if (pick < 0) return null;
    const toResult = async (server: ReturnType<typeof normalizeServerFunscript>) => {
      const loaded = await loadFrom(server);
      return { script: loaded.script, tuning: loaded.tuning };
    };
    if (pick === 0) {
      const file = await env.pickFile();
      if (!file) return null;
      const picked = parsePickedFunscript(file);
      return toResult(await api.post({ id: item.id, name: picked.name, script: picked.json }));
    }
    if (pick === 1) {
      const scripts = await env.libraryScripts(item);
      if (scripts.length === 0) throw new FunscriptError(ft("plugin.funscript.none_in_library"));
      const names = scripts.slice(0, 12).map(s => s.name);
      const name = await env.choose(ft("plugin.funscript.in_library"), names);
      const chosen = scripts.find(s => s.name === name);
      return chosen ? toResult(await api.post({ id: item.id, libraryItemId: chosen.id })) : null;
    }
    await api.post({ id: item.id, clear: true });
    const resolved = await api.get(item.id);
    if (!resolved) throw new FunscriptError(ft("plugin.funscript.no_match"));
    return toResult(resolved);
  }

  async function loadFrom(server: ReturnType<typeof normalizeServerFunscript>): Promise<LoadedScript> {
    const loaded = await loadScript({ get: async () => server, post: async () => server }, env.cache, "", false);
    if (!loaded) throw new FunscriptError(ft("plugin.funscript.that_no_actions"));
    return loaded;
  }

  return {
    manifest: funscriptManifest,

    // A result from before a language change is dropped rather than shown in the old language.
    settingsStatus: () => (status.locale === getActiveLocale() ? status.text : ""),

    itemActions(item): readonly PluginAction[] {
      if (item.kind !== "video" || !env.api()) return [];
      return [{
        id: "funscript-load",
        label: "Funscript…",
        icon: "ellipsis",
        run: async () => {
          try {
            const result = await chooseOther(item);
            return result ? ft("plugin.funscript.saved_for_video") : undefined;
          } catch (error) { return error instanceof Error ? error.message : ft("plugin.funscript.could_not_load"); }
        },
      }];
    },

    async startPlayer(ctx: PlayerContext, settings, secrets): Promise<PlayerSession | null> {
      const cfg = readConfig(settings);
      const loaded = await loadScript(env.api(), env.cache, ctx.item.id, ctx.offline);
      if (!loaded) return null;
      let list: DeviceDriver[] = [];
      if (!ctx.inline) try { list = await drivers(cfg, secrets); } catch (error) { ctx.notify(error instanceof Error ? error.message : ft("plugin.funscript.check_handy_key")); }
      const id = ctx.item.id;
      const session = new FunscriptSession({
        script: loaded.script,
        tuning: loaded.tuning,
        drivers: list,
        connect: ctx.inline ? () => drivers(cfg, secrets) : undefined,
        allowBackground: !ctx.inline && cfg.allowBackground,
        now: env.now,
        setHud: ctx.setHud,
        notify: ctx.notify,
        setTimer: env.setTimer,
        clearTimer: env.clearTimer,
        store: {
          save: async tuning => {
            const api = env.api();
            await updateCachedTuning(env.cache, id, tuning);
            if (!api) throw new Error("offline");
            await api.post({ id, offsetMs: tuning.offsetMs, inverted: tuning.inverted });
          },
        },
        loadOther: () => chooseOther(ctx.item),
      });
      if (!ctx.inline) void session.start();
      return session;
    },

    settingsActions(settings, secrets): readonly PluginAction[] {
      const cfg = readConfig(settings);
      return [
        { id: "test-handy", label: ft("plugin.funscript.test_handy"), run: async () => testDriver(async () => (await drivers({ ...cfg, useHandy: true, useIntiface: false }, secrets))[0], ft("plugin.funscript.add_handy_key")) },
        { id: "test-intiface", label: ft("plugin.funscript.test_intiface"), run: async () => testDriver(async () => (await drivers({ ...cfg, useHandy: false, useIntiface: true }, secrets))[0], ft("plugin.funscript.enter_intiface_address")) },
      ];
    },

    async onItemPinned(item) {
      const api = env.api();
      if (api && item.kind === "video") await keepScriptOffline(api, env.cache, item.id);
    },
  };

  async function testDriver(make: () => Promise<DeviceDriver | undefined>, missing: string): Promise<string> {
    try {
      const driver = await make();
      if (!driver) return missing;
      if (driver.probe) await driver.probe();
      else await driver.prepare({ actions: [{ at: 0, pos: 0 }, { at: 1000, pos: 100 }], durationMs: 1000 }, { offsetMs: 0, inverted: false });
      await driver.dispose();
      status = { text: ft("plugin.funscript.test_connected", { device: driver.label }), locale: getActiveLocale() };
      return ft("plugin.funscript.test_reachable", { device: driver.label });
    } catch (error) {
      const text = error instanceof Error ? error.message : ft("plugin.funscript.connection_failed");
      status = { text, locale: getActiveLocale() };
      return text;
    }
  }
}

export { removeCachedScript, DeviceError };
