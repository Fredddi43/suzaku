import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { GestureRecognizerState, PanGestureRecognizer, type Animator, type ViewRef } from "nitro-ui-renderer";
import * as bridge from "../nativeBridge.ts";
import { isReduceMotion, runSpring, SPRING } from "../motion.tsx";
import { useDismissOnNavigate } from "../chrome/ChromeContext.tsx";
import { drawerProgress, EDGE_WIDTH, horizontalDrag, settleDrawer, type DrawerPhase } from "./drawer.ts";

type Drag = (phase: string, dx: number, velocityX: number) => void;
const platform = bridge as {
  setEdgeDrag?: (view: ViewRef, edge: string, width: number, change?: Drag) => void | (() => void);
  setBackHandler?: (view: ViewRef, onBack?: () => void) => void | (() => void);
};

export function usePlatformBack(onBack: (() => void) | null) {
  const host = useRef<ViewRef>(null);
  const latest = useRef(onBack);
  latest.current = onBack;
  const enabled = onBack !== null;
  useLayoutEffect(() => {
    const view = host.current;
    if (!view || !enabled || typeof platform.setBackHandler !== "function") return;
    const stop = platform.setBackHandler(view, () => latest.current?.());
    return typeof stop === "function" ? stop : () => platform.setBackHandler?.(view);
  }, [enabled]);
  return host;
}

export function useDrawer(width: number, enabled: boolean, blocked: boolean) {
  const host = useRef<ViewRef>(null);
  const panel = useRef<ViewRef>(null);
  const scrim = useRef<ViewRef>(null);
  const modal = useRef<ViewRef>(null);
  const [phase, setPhase] = useState<DrawerPhase>("closed");
  const state = useRef({ open: false, tracking: false, start: 0, progress: 0 });
  const animations = useRef<(Animator | null)[]>([]);
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  const stop = useCallback(() => {
    clearTimeout(timer.current);
    for (const animator of animations.current) {
      try {
        animator?.stopAnimation(true);
      } catch {
        /* host detached */
      }
    }
    animations.current = [];
  }, []);
  const draw = useCallback(
    (progress: number) => {
      state.current.progress = progress;
      panel.current?.setTranslation((progress - 1) * width, 0, 0);
      if (scrim.current) scrim.current.opacity = progress;
    },
    [width],
  );

  const settle = useCallback(
    (open: boolean) => {
      stop();
      const s = state.current;
      if (open && !s.open) void bridge.triggerHaptic("light");
      s.open = open;
      s.tracking = false;
      const progress = Number(open);
      const finish = () => {
        draw(progress);
        setPhase(open ? "open" : "closed");
      };
      if (isReduceMotion() || !panel.current || !scrim.current || s.progress === progress) return finish();
      setPhase("settling");
      const wrap = panel.current;
      const shade = scrim.current;
      animations.current = [
        runSpring(wrap, "release", () => wrap.setTranslation((progress - 1) * width, 0, 0)),
        runSpring(shade, "release", () => {
          shade.opacity = progress;
        }),
      ];
      timer.current = setTimeout(finish, SPRING.release[0] * 1000);
    },
    [draw, stop, width],
  );

  const close = useCallback(() => {
    if (state.current.open || state.current.tracking) settle(false);
  }, [settle]);
  useDismissOnNavigate(close);
  useLayoutEffect(() => {
    stop();
    state.current.open = state.current.tracking = false;
    draw(0);
    setPhase("closed");
    return stop;
  }, [draw, enabled, stop]);
  const presented = enabled && phase !== "closed";
  useLayoutEffect(() => {
    const view = modal.current;
    if (!view || !presented) return;
    bridge.setModal(view, true);
    return () => bridge.setModal(view, false);
  }, [presented]);

  const drag = useCallback<Drag>(
    (event, dx, velocity) => {
      const s = state.current;
      if (event === "begin") {
        stop();
        s.start = s.progress;
        s.tracking = true;
        setPhase("tracking");
      }
      if (!s.tracking) return;
      const p = drawerProgress(s.start, dx, width);
      draw(p);
      if (event === "end" || event === "cancel") settle(settleDrawer(s.open, p, dx, velocity, event === "cancel"));
    },
    [draw, settle, stop, width],
  );

  // Keep the recognizer attached throughout its own tracking sequence.
  const register = enabled && !blocked && (phase === "closed" || (phase === "tracking" && !state.current.open));
  useLayoutEffect(() => {
    const view = host.current;
    if (!view || !register || typeof platform.setEdgeDrag !== "function") return;
    const stopDrag = platform.setEdgeDrag(view, "left", EDGE_WIDTH, drag);
    return typeof stopDrag === "function" ? stopDrag : () => platform.setEdgeDrag?.(view, "left", EDGE_WIDTH);
  }, [register, drag]);
  useLayoutEffect(() => {
    if (blocked && state.current.tracking && !state.current.open) close();
  }, [blocked, close]);

  const closeGestures = useMemo(() => {
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.gestureRecognizerShouldBegin = (recognizer, view) => {
      const { x, y } = recognizer.translation(view);
      return state.current.open && x < 0 && horizontalDrag(x, y);
    };
    pan.onPan = (recognizer, view) => {
      const { state: gesture } = recognizer;
      const event =
        gesture === GestureRecognizerState.Began
          ? "begin"
          : gesture === GestureRecognizerState.Changed
            ? "change"
            : gesture === GestureRecognizerState.Ended
              ? "end"
              : "cancel";
      drag(event, recognizer.translation(view).x, recognizer.velocity(view).x);
    };
    return [pan];
  }, [drag]);
  return { host, modal, panel, scrim, phase, closeGestures, presented, close, open: () => settle(true) };
}
