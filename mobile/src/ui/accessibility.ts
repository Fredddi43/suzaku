import * as bridge from "./nativeBridge.ts";
import type { AccessibilitySnapshot } from "./studioContracts.ts";

import { useSyncExternalStore } from "react";
import { observeTextScale } from "./nativeBridge.ts";

let scale = 1;
const listeners = new Set<() => void>();
function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

export function followTextSize() {
  observeTextScale(value => {
    if (!Number.isFinite(value) || value <= 0 || value === scale) return;
    scale = value;
    for (const update of listeners) update();
  });
  return () => observeTextScale();
}

/** Fixed list rows can grow less than wrapping text in sheets and conversations. */
export function useTextSize(base: number, fixed: boolean) {
  const factor = useSyncExternalStore(subscribe, () => scale);
  return Math.round(base * (fixed ? Math.min(1.6,factor) : Math.min(2.7, factor > 2 ? 2+(factor-2)*0.6 : factor)));
}

let access: AccessibilitySnapshot = { screenReader: false, reduceTransparency: false, reduceMotion: false };
export function followAccessibility() {
  const { observeAccess } = bridge as {
    observeAccess?: (callback?: (value: AccessibilitySnapshot | string) => void) => void | (() => void);
  };
  if (typeof observeAccess !== "function") return;
  const stop = observeAccess(value => {
    try {
      const next = typeof value === "string" ? JSON.parse(value) : value;
      access = { screenReader: !!next.screenReader, reduceTransparency: !!next.reduceTransparency, reduceMotion: !!next.reduceMotion };
      for (const update of listeners) update();
    } catch { /* Older hosts may not publish an accessibility snapshot. */ }
  });
  return typeof stop === "function" ? stop : () => observeAccess();
}

export function useAccessibility() {
  return useSyncExternalStore(subscribe, () => access);
}
