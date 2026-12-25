// The app's plugin registry: built-in plugins (selected at compile time), wired to the phone's
// storage, the native layer and the paired desktop. UI and the viewer import from here.

import { InlinePluginHost, PlayerHost } from "./host.ts";
import { registerBuiltInPlugins, type BuiltInPluginSession } from "./builtin.ts";
import { PluginRegistry, type ItemRef } from "./registry.ts";
import * as native from "../ui/nativeBridge.ts";
import { storage } from "../ui/storage.ts";
import { pinHooks } from "../ui/offline.ts";

/** What the registry needs from the running app; set by the store when a desktop is paired. */
export type PluginSession = BuiltInPluginSession;

export const plugins = new PluginRegistry(storage, native);
const builtIn = registerBuiltInPlugins(plugins);

export const pluginSearchTerms: string = builtIn.searchTerms;
export const setPluginSession = (next: PluginSession) => { builtIn.setSession(next); };

export const playerHost = new PlayerHost({
  registry: plugins,
  setHud: (model, action) => native.setPlayerHud(model, action),
  observe: listener => native.observePlayer(listener),
  subscribeBackground: native.subscribeBackground,
  notify: message => lastNotice?.(message),
});

let lastNotice: ((message: string) => void) | undefined;
/** The viewer registers its toast here for plugin messages. */
export const setPluginNotifier = (fn?: (message: string) => void) => { lastNotice = fn; };

const itemRef = (item: { id: string; name: string; kind: string; folders: readonly string[] }): ItemRef => ({
  id: item.id,
  name: item.name,
  kind: item.kind,
  folderIds: item.folders,
});
export { itemRef };

// A pinned video lets background plugins keep sidecar data on the phone; releasing drops it.
pinHooks.pinned = async item => {
  const ref = itemRef(item);
  for (const plugin of plugins.enabledWith("background-service")) {
    await plugin.onItemPinned?.(ref, plugins.settings(plugin.manifest.id));
  }
};
pinHooks.released = id => builtIn.onItemReleased(id);

// Turning the last overlay plugin off while a player is open ends its sessions and removes the strip.
plugins.subscribe(() => {
  if (playerHost.active && plugins.enabledWith("player-overlay").length === 0) {
    void playerHost.endAll("disabled");
  }
});

export function inlinePlugins() {
  return new InlinePluginHost(plugins, message => lastNotice?.(message));
}
