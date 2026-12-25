// Default built-in mobile plugins for App Store and standard builds: none.
// Opt-in builds (SUZAKU_INCLUDE_FUNSCRIPT=1) swap this module at bundle time via
// `mobile/scripts/funscript-gate.mjs` to register optional built-in plugins.

import type { PhoenixClient } from "../ui/api.ts";
import type { PluginRegistry } from "./registry.ts";

/** What built-in plugins need from the running app; updated by the store on connect/disconnect. */
export interface BuiltInPluginSession {
  readonly client: PhoenixClient | null;
  readonly capabilities?: Readonly<Record<string, number>>;
}

export interface BuiltInPluginHandle {
  /** Extra search terms indexed under Settings → Plugins. */
  readonly searchTerms: string;
  setSession(session: BuiltInPluginSession): void;
  onItemReleased(id: string): Promise<void>;
}

export function registerBuiltInPlugins(_registry: PluginRegistry): BuiltInPluginHandle {
  return {
    searchTerms: "plugins extensions",
    setSession() {},
    async onItemReleased() {},
  };
}
