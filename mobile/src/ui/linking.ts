// Incoming Suzaku and legacy Phoenix pairing links. NitroUI's `Linking` can only open URLs, so incoming ones come
// from the app-local `PhoenixLinking` module (Modules/PhoenixLinking). The object is created
// when this module loads, which happens at JavaScript start-up, before the first scene
// connects, so the native side can buffer the URL that launched the app.

import type { PhoenixLinking } from "app-phoenixlinking";
declare function require(name: string): typeof import("app-phoenixlinking");

let linking: PhoenixLinking | null = null;
try {
  linking = new (require("app-phoenixlinking").PhoenixLinking)();
} catch { /* JS-only runtime */ }

/** Subscribes to incoming URLs (replaying any buffered one); returns an unsubscribe. */
export function subscribeToOpenURL(listener: (url: string) => void): () => void {
  if (linking === null) return () => {};
  try {
    linking.setOpenURLListener(listener);
  } catch (error) {
    console.warn(`Suzaku deep link subscribe failed: ${String(error)}`);
    return () => {};
  }
  const active = linking;
  return () => {
    try {
      active.clearOpenURLListener();
    } catch {
      // The runtime may already be shutting down.
    }
  };
}
