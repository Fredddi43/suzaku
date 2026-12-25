// Native 120fps motion primitives built on NitroUI's UIViewPropertyAnimator (`animateSpring` and
// `animate`). Every animated wrapper owns its own transform/opacity imperatively and NEVER sets
// conflicting opacity/scale/translate through React `style`, so React renders never clobber motion.
// Respects iOS/Android Reduce Motion by degrading springs to a crisp 140ms opacity fade.

import { useEffect, useImperativeHandle, useLayoutEffect, useRef, useState, type ReactNode, type Ref } from "react";
import { AnimationCurve, View, type Animator, type ViewProps, type ViewRef } from "nitro-ui-renderer";
import { isReduceMotionEnabled, setModal, watchMotion } from "./nativeBridge.ts";

/**
 * Spring presets `[durationSeconds, dampingRatio]`.
 * Critically damped (`1.0`) for UI entrances, sheets, and navigation; subtle bounce ONLY for
 * physical drag releases (`release`), Liquid Glass lens scrubbing (`loupe`), and heart pops (`pop`).
 */
export const SPRING = {
  snap: [0.22, 1.0] as const,
  move: [0.32, 1.0] as const,
  sheet: [0.42, 1.0] as const,
  release: [0.38, 0.86] as const,
  loupe: [0.24, 0.82] as const,
  pop: [0.30, 0.72] as const,
} as const;

export type SpringPreset = keyof typeof SPRING;

let reduceMotionCached = false;
let reduceMotionChecked = false;

/** Subscribe once to live accessibility changes. */
export function primeReduceMotion(): void {
  if (reduceMotionChecked) return;
  reduceMotionChecked = true;
  watchMotion(enabled => { reduceMotionCached = enabled; });
  void isReduceMotionEnabled().then((enabled) => {
    reduceMotionCached = enabled;
  });
}

export function isReduceMotion(): boolean {
  return reduceMotionCached;
}

/** Runs a native spring animation on a ViewRef, degrading to a short EaseOut fade under Reduce Motion. */
export function runSpring(view: ViewRef | null, preset: SpringPreset, mutations: () => void): Animator | null {
  if (view === null) return null;
  try {
    const [duration, damping] = SPRING[preset];
    const animator = reduceMotionCached
      ? view.animate(0.14, AnimationCurve.EaseOut, mutations)
      : view.animateSpring(duration, damping, mutations);
    animator.startAnimation();
    return animator;
  } catch {
    try { mutations(); } catch { /* ignore detached view */ }
    return null;
  }
}

/** Runs a timed EaseOut/EaseInOut native animation on a ViewRef. */
export function runTiming(view: ViewRef | null, durationMs: number, mutations: () => void, curve: AnimationCurve = AnimationCurve.EaseOut): Animator | null {
  if (view === null) return null;
  try {
    const animator = view.animate(durationMs / 1000, curve, mutations);
    animator.startAnimation();
    return animator;
  } catch {
    try { mutations(); } catch { /* ignore detached view */ }
    return null;
  }
}

/** Subtle tactile spring pulse on tap (never blocks scrolling inside List/ScrollView). */
export function pulseScale(view: ViewRef | null, dip = 0.96): void {
  if (view === null || reduceMotionCached) return;
  try {
    view.setScale(dip, dip, 1);
    runSpring(view, "snap", () => {
      view.setScale(1, 1, 1);
    });
  } catch {
    /* ignore detached view */
  }
}

/** Start at the peak so no delayed callback can resize a recycled control. */
export function popScale(view: ViewRef | null, peak = 1.18): void {
  if (view === null || reduceMotionCached) return;
  try {
    view.setScale(peak, peak, 1);
    runSpring(view, "pop", () => {
      view.setScale(1, 1, 1);
    });
  } catch {
    /* ignore detached view */
  }
}

export type PresenceFrom =
  | "fade"
  | "up"
  | "sheet"
  | "down"
  | "left"
  | "right"
  | "scale"
  | "scaleFromTop"
  | "scaleFromBottom"
  | "scaleFromLeft"
  | "scaleFromRight";

export interface AnimatedPresenceProps {
  readonly show: boolean;
  readonly from?: PresenceFrom;
  readonly preset?: SpringPreset;
  readonly exitMs?: number;
  readonly fadeMs?: number;
  /** Physical travel distance in points for `sheet`, `up`, `down`, `left`, `right`. */
  readonly travel?: number;
  /** When `false` and `show` starts `true`, settles immediately on first mount without animating. */
  readonly animateOnMount?: boolean;
  readonly layout?: ViewProps["layout"];
  readonly isUserInteractionEnabled?: boolean;
  /** VoiceOver ignores the rest of the screen while this is shown (full-screen overlay sheets). */
  readonly modal?: boolean;
  readonly children: ReactNode;
}

/**
 * Keeps children mounted during exit so sheets, menus, sidebars, callouts and toasts animate
 * smoothly both in (UIViewPropertyAnimator spring) and out (faster asymmetric EaseOut exit).
 */
export function AnimatedPresence({
  show,
  from = "fade",
  preset = "move",
  exitMs = 125,
  fadeMs,
  travel,
  animateOnMount = true,
  layout,
  isUserInteractionEnabled,
  modal = false,
  children,
}: AnimatedPresenceProps) {
  const [retained, setRetained] = useState(show);
  const ref = useRef<ViewRef>(null);
  const first = useRef(true);
  const rendered = show || retained;
  useEffect(primeReduceMotion, []);
  useLayoutEffect(() => {
    const view = ref.current;
    if (!modal || !show || !view) return;
    setModal(view, true);
    // Navigation can remove the overlay before a render with show=false.
    // TalkBack must regain access to its siblings on that path too.
    return () => setModal(view, false);
  }, [modal, show]);

  // The presentation is driven solely by visibility. Geometry changes (a keyboard,
  // fold or resized inspector) update layout without replaying the entrance.
  useLayoutEffect(() => {
    const initial = first.current;
    first.current = false;
    const view = ref.current;
    if (!view) return;
    let animator: Animator | null = null;
    let expiry: ReturnType<typeof setTimeout> | undefined;
    const dist = travel ?? (from === "sheet" ? 480 : from === "left" || from === "right" ? 290 : from === "up" ? 24 : 14);
    const rest = () => {
      view.opacity = 1;
      view.setTranslation(0, 0, 0);
      view.setScale(1, 1, 1);
    };
    const away = () => {
      if (from !== "sheet") view.opacity = 0;
      if (from === "sheet" || from === "up") view.setTranslation(0, dist, 0);
      else if (from === "down") view.setTranslation(0, -dist, 0);
      else if (from === "left") view.setTranslation(-dist, 0, 0);
      else if (from === "right") view.setTranslation(dist, 0, 0);
      else if (from.startsWith("scale")) {
        view.setScale(0.97, 0.97, 1);
        const dx = from === "scaleFromLeft" ? -5 : from === "scaleFromRight" ? 5 : 0;
        const dy = from === "scaleFromTop" ? -4 : from === "scaleFromBottom" ? 4 : 0;
        view.setTranslation(dx, dy, 0);
      }
    };
    if (show) {
      setRetained(true);
      if (reduceMotionCached || (initial && !animateOnMount)) rest();
      else {
        // An interrupted exit already has a presentation position. Do not
        // teleport the surface back to its offscreen launch position.
        if (!retained || initial) away();
        animator = fadeMs === undefined ? runSpring(view, preset, rest) : runTiming(view, fadeMs, rest);
      }
    } else if (reduceMotionCached || exitMs <= 0) {
      setRetained(false);
    } else {
      animator = runTiming(view, exitMs, away);
      expiry = setTimeout(() => setRetained(false), exitMs);
    }
    return () => {
      if (expiry !== undefined) clearTimeout(expiry);
      try { animator?.stopAnimation(true); } catch { /* the native view may have detached */ }
    };
  }, [show]);

  if (!rendered) return null;
  return (
    <View ref={ref} layout={layout} isUserInteractionEnabled={show && isUserInteractionEnabled !== false}>
      {children}
    </View>
  );
}

export interface AnimatedVisibilityProps {
  readonly visible: boolean;
  readonly durationMs?: number;
  readonly layout?: ViewProps["layout"];
  /** Override touch hit-testing independently of visibility (e.g. non-interactive counter pills). */
  readonly isUserInteractionEnabled?: boolean;
  readonly children: ReactNode;
}

/** Remove hidden controls from native hit testing and the accessibility tree. */
export function AnimatedVisibility({ visible, durationMs = 115, layout, isUserInteractionEnabled, children }: AnimatedVisibilityProps) {
  const duration = Math.min(125, durationMs);
  return <AnimatedPresence show={visible} from="fade" animateOnMount={false} fadeMs={duration} exitMs={duration}
    layout={layout} isUserInteractionEnabled={isUserInteractionEnabled}>{children}</AnimatedPresence>;
}

export interface CrossFadeProps {
  readonly contentKey: string;
  readonly durationMs?: number;
  readonly layout?: ViewProps["layout"];
  readonly children: ReactNode;
}

/**
 * Ultra-crisp micro-transition (0.88 -> 1 over 110ms EaseOut) when swapping peer sections or
 * sidebar folders — eliminates the jarring flash of full fade-outs while keeping swaps smooth.
 */
export function CrossFade({ contentKey, durationMs = 110, layout, children }: CrossFadeProps) {
  const ref = useRef<ViewRef>(null);
  const prev = useRef(contentKey);
  const anim = useRef<Animator | null>(null);

  useLayoutEffect(() => {
    const view = ref.current;
    if (view === null || prev.current === contentKey) return;
    prev.current = contentKey;
    try { anim.current?.stopAnimation(true); } catch { /* ignore */ }
    if (reduceMotionCached) {
      view.opacity = 1;
      return;
    }
    view.opacity = 0.88;
    anim.current = runTiming(view, durationMs, () => {
      view.opacity = 1;
    });
    return () => {
      try { anim.current?.stopAnimation(true); } catch { /* ignore */ }
      anim.current = null;
    };
  }, [contentKey, durationMs]);

  return (
    <View ref={ref} layout={layout}>
      {children}
    </View>
  );
}

export type ContentTransitionKind = "peer" | "push" | "pop";

export interface ContentStageProps {
  readonly transitionKey: string;
  readonly kind: ContentTransitionKind;
  readonly layout?: ViewProps["layout"];
  readonly children: ReactNode;
}

/**
 * Content-only transition host inside the persistent AppFrame shell:
 * - `"peer"` (tab switches, sidebar destinations, Search, Library): instant swap with zero flash
 *   or slide so the Sidebar, Rail, and TabDock stay completely steady like native iOS/iPadOS apps.
 * - `"push"` / `"pop"` (drilling into a folder or smart preset and stepping back): subtle
 *   directional slide exclusively on the detail pane, never moving surrounding chrome.
 */
export function ContentStage({ transitionKey, kind, layout, children }: ContentStageProps) {
  const ref = useRef<ViewRef>(null);
  const prev = useRef(transitionKey);
  const kindRef = useRef(kind);
  kindRef.current = kind;
  const anim = useRef<Animator | null>(null);

  useEffect(() => () => {
    try { anim.current?.stopAnimation(true); } catch { /* ignore */ }
    anim.current = null;
  }, []);

  useLayoutEffect(() => {
    const view = ref.current;
    if (view === null || prev.current === transitionKey) return;
    prev.current = transitionKey;
    try { anim.current?.stopAnimation(true); } catch { /* ignore */ }
    anim.current = null;
    const currentKind = kindRef.current;
    if (currentKind === "peer" || reduceMotionCached) {
      view.opacity = 1;
      view.setTranslation(0, 0, 0);
      return;
    }
    const startX = currentKind === "push" ? 36 : -28;
    view.opacity = 0.9;
    view.setTranslation(startX, 0, 0);
    anim.current = runSpring(view, "move", () => {
      view.opacity = 1;
      view.setTranslation(0, 0, 0);
    });
  }, [transitionKey]);

  return (
    <View ref={ref} layout={layout}>
      {children}
    </View>
  );
}

export interface SlidingIndicatorHandle {
  /** Direct 1:1 imperative finger-tracking during Liquid Glass capsule scrubbing (zero React re-renders). */
  readonly scrubTo: (offsetPx: number, lifted?: boolean) => void;
  /** Springs smoothly onto `targetIndex` (or hides if `< 0`) and drops the loupe lift scale back to 1. */
  readonly settle: (targetIndex: number) => void;
}

export interface SlidingIndicatorProps {
  /** Zero-based active slot index, or `-1` to hide the indicator cleanly. */
  readonly index: number;
  /** Step distance in points between adjacent slots (slot width for `x`, slot height for `y`). */
  readonly step: number;
  readonly axis: "x" | "y";
  readonly width: number;
  readonly height: number;
  readonly cornerRadius: number;
  readonly background: string;
  readonly borderColor?: string;
  readonly borderWidth?: number;
  readonly insetX?: number;
  readonly insetY?: number;
  /** Optional key reflecting slot composition (e.g. when a capsule gains/loses a slot on route change). */
  readonly layoutKey?: string;
  /** Magnification scale while actively dragging/scrubbing (default `1.12` for discs, `1.06` for wide pills). */
  readonly liftScale?: number;
}

/**
 * Single absolutely-positioned Liquid Glass selection lens that glides smoothly between slots via
 * native `animateSpring`, and switches to direct 1:1 imperative finger-tracking with subtle
 * magnification lift during capsule drag-scrubbing.
 */
export function SlidingIndicator({
  index,
  step,
  axis,
  width,
  height,
  cornerRadius,
  background,
  borderColor,
  borderWidth = 0,
  insetX = 0,
  insetY = 0,
  layoutKey,
  liftScale = 1.06,
  ref: forwardedRef,
}: SlidingIndicatorProps & { readonly ref?: Ref<SlidingIndicatorHandle> }) {
  // Split translation (`posRef`) and scale/opacity (`pillRef`) onto two nested views so
  // UIViewPropertyAnimator loupe-scale springs NEVER lock or fight 1:1 imperative finger tracking.
  const posRef = useRef<ViewRef>(null);
  const pillRef = useRef<ViewRef>(null);
  const initialized = useRef(false);
  const wasValid = useRef(index >= 0);
  const posAnim = useRef<Animator | null>(null);
  const pillAnim = useRef<Animator | null>(null);
  const scrubbing = useRef(false);
  const isLifted = useRef(false);

  const stopAll = () => {
    try { posAnim.current?.stopAnimation(true); } catch { /* ignore */ }
    try { pillAnim.current?.stopAnimation(true); } catch { /* ignore */ }
    posAnim.current = null;
    pillAnim.current = null;
  };

  useImperativeHandle(forwardedRef, () => ({
    scrubTo(offsetPx: number, lifted = true) {
      const pos = posRef.current;
      const pill = pillRef.current;
      if (pos === null || pill === null) return;
      scrubbing.current = true;
      try { posAnim.current?.stopAnimation(true); } catch { /* ignore */ }
      posAnim.current = null;
      pos.setTranslation(axis === "x" ? offsetPx : 0, axis === "y" ? offsetPx : 0, 0);
      pill.opacity = 1;
      if (lifted && !isLifted.current && !reduceMotionCached) {
        isLifted.current = true;
        try { pillAnim.current?.stopAnimation(true); } catch { /* ignore */ }
        pillAnim.current = runSpring(pill, "loupe", () => {
          pill.setScale(liftScale, liftScale, 1);
          pill.opacity = 1;
        });
      } else if (!lifted && isLifted.current && !reduceMotionCached) {
        isLifted.current = false;
        try { pillAnim.current?.stopAnimation(true); } catch { /* ignore */ }
        pillAnim.current = runSpring(pill, "snap", () => {
          pill.setScale(1, 1, 1);
          pill.opacity = 1;
        });
      }
    },
    settle(targetIndex: number) {
      const pos = posRef.current;
      const pill = pillRef.current;
      scrubbing.current = false;
      isLifted.current = false;
      if (pos === null || pill === null) return;
      stopAll();
      const valid = targetIndex >= 0;
      const tx = axis === "x" && valid ? targetIndex * step : 0;
      const ty = axis === "y" && valid ? targetIndex * step : 0;
      if (valid) {
        posAnim.current = runSpring(pos, "loupe", () => {
          pos.setTranslation(tx, ty, 0);
        });
      }
      pillAnim.current = runSpring(pill, "snap", () => {
        pill.setScale(1, 1, 1);
        pill.opacity = valid ? 1 : 0;
      });
    },
  }), [axis, step, liftScale]);

  useLayoutEffect(() => {
    const pos = posRef.current;
    const pill = pillRef.current;
    if (pos === null || pill === null || scrubbing.current) return;
    const valid = index >= 0;
    const tx = axis === "x" && valid ? index * step : 0;
    const ty = axis === "y" && valid ? index * step : 0;
    if (!initialized.current) {
      initialized.current = true;
      wasValid.current = valid;
      pos.setTranslation(tx, ty, 0);
      pill.setScale(1, 1, 1);
      pill.opacity = valid ? 1 : 0;
      return;
    }
    const appearing = !wasValid.current && valid;
    wasValid.current = valid;
    stopAll();
    if (valid) {
      if (appearing) {
        pos.setTranslation(tx, ty, 0);
      } else {
        posAnim.current = runSpring(pos, "move", () => {
          pos.setTranslation(tx, ty, 0);
        });
      }
    }
    pillAnim.current = runSpring(pill, "snap", () => {
      pill.setScale(1, 1, 1);
      pill.opacity = valid ? 1 : 0;
    });
    return () => {
      stopAll();
    };
  }, [index, step, axis, layoutKey]);

  return (
    <View
      ref={posRef}
      isUserInteractionEnabled={false}
      layout={{ position: "absolute", left: insetX, top: insetY, width, height }}
    >
      <View
        ref={pillRef}
        isUserInteractionEnabled={false}
        layout={{ width, height, borderWidth }}
        style={{ cornerRadius, background, borderColor }}
      />
    </View>
  );
}

/** Three gently pulsing dots for Assistant thinking state (degrades cleanly under Reduce Motion). */
export function ThinkingDots({ color }: { readonly color: string }) {
  const d0 = useRef<ViewRef>(null);
  const d1 = useRef<ViewRef>(null);
  const d2 = useRef<ViewRef>(null);

  useEffect(() => {
    const refs = [d0, d1, d2];
    if (reduceMotionCached) {
      refs.forEach((r) => { if (r.current !== null) r.current.opacity = 0.65; });
      return;
    }
    let step = 0;
    const tick = () => {
      refs.forEach((r, idx) => {
        const view = r.current;
        if (view === null) return;
        const active = idx === step % 3;
        runTiming(view, 320, () => {
          view.opacity = active ? 1 : 0.3;
          view.setScale(active ? 1.15 : 0.9, active ? 1.15 : 0.9, 1);
        }, AnimationCurve.EaseInOut);
      });
      step += 1;
    };
    tick();
    const id = setInterval(tick, 340);
    return () => clearInterval(id);
  }, []);

  const dotLayout = { width: 7, height: 7, marginRight: 6 } as const;
  return (
    <View layout={{ flexDirection: "row", alignItems: "center", height: 20 }}>
      <View ref={d0} layout={dotLayout} style={{ cornerRadius: 3.5, background: color }} />
      <View ref={d1} layout={dotLayout} style={{ cornerRadius: 3.5, background: color }} />
      <View ref={d2} layout={{ width: 7, height: 7 }} style={{ cornerRadius: 3.5, background: color }} />
    </View>
  );
}
