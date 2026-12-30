import { storage, type KeyValueStore } from "./storage.ts";
import type { StudioPreferences } from "./studioContracts.ts";

export const VIDEO_RATES = [0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2];
export type VideoPreferences = Pick<StudioPreferences, "videoAutoplay" | "videoMuted" | "videoLoop" | "videoRate" | "filmstripOpen" | "viewerSwipeRtl" | "stripLocationOnShare" | "scheme">;
export interface StudioStore {
  readonly studioPrefs?: StudioPreferences;
  setStudioPrefs?(patch: Partial<StudioPreferences>): void;
}

const key = "studio/viewer/1";
export function videoPreferences(store: StudioStore = {}, kv: KeyValueStore = storage): VideoPreferences {
  let p: Partial<VideoPreferences> = {};
  try { p = store.studioPrefs ?? JSON.parse(kv.getString(key) ?? "{}") ?? {}; } catch { /* corrupt local defaults */ }
  return {
    videoAutoplay: p.videoAutoplay !== false, videoMuted: p.videoMuted !== false,
    videoLoop: p.videoLoop !== false, videoRate: p.videoRate && VIDEO_RATES.includes(p.videoRate) ? p.videoRate : 1,
    filmstripOpen: typeof p.filmstripOpen === "boolean" ? p.filmstripOpen : undefined,
    viewerSwipeRtl: p.viewerSwipeRtl === true,
    stripLocationOnShare: p.stripLocationOnShare === true,
    scheme: p.scheme === "light" || p.scheme === "dark" ? p.scheme : "system",
  };
}

export function saveVideoPreferences(patch: Partial<VideoPreferences>, store: StudioStore = {}, kv: KeyValueStore = storage) {
  if (patch.scheme) kv.set("studio/scheme",patch.scheme);
  if (store.setStudioPrefs) store.setStudioPrefs(patch);
  else kv.set(key, JSON.stringify({...videoPreferences(store, kv), ...patch}));
}
