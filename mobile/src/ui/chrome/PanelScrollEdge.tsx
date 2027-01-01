// React context, NitroUI scroll/list hooks, and shared panel glass shell connecting scrollable
// panel bodies (InfoScreen, DisplayOptionsSheet, TagFilterSheet, Sidebar) to their host panel
// shells (ContentSheet, docked Inspector, docked Sidebar, drawer Sidebar) so panels smoothly gain
// rounded bottom corners and a clean bottom margin when scrolled all the way down.

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  type ComponentProps,
  type ComponentType,
  type ReactNode,
  type Ref,
  type RefAttributes,
  type RefObject,
} from "react";
import {
  ScrollView,
  ScrollViewContent,
  View,
  useRootContext,
  type Animator,
  type ScrollEvent,
  type ViewProps,
  type ViewRef,
} from "nitro-ui-renderer";
import { LiquidGlassView } from "nitro-ui-glass";
import type { ThemeMode } from "../../theme.ts";
import { isReduceMotion, runSpring } from "../motion.tsx";
import { SolidControls } from "./ChromeContext.tsx";
import { nextScrollBottomState, type PanelBottomChrome, type PanelCorner } from "./panelScrollEdge.ts";

export {
  PANEL_SCROLL_ENTER_THRESHOLD,
  PANEL_SCROLL_EXIT_BUFFER,
  nextScrollBottomState,
  panelBottomMargin,
  resolvePanelBottomChrome,
  resolveSidebarBottomInset,
  resolveSidebarContentHeight,
  safeBottomPadding,
  type PanelBottomChrome,
  type PanelCorner,
  type ScrollBottomOptions,
  type ScrollBottomSample,
} from "./panelScrollEdge.ts";

type RefValueOf<C> = C extends ComponentType<infer P>
  ? P extends RefAttributes<infer R>
    ? R
    : never
  : C extends (props: infer P) => unknown
    ? P extends RefAttributes<infer R>
      ? R
      : never
    : never;

type ScrollViewNativeRef = NonNullable<ComponentProps<typeof ScrollView>["ref"]> extends Ref<infer R> ? R : never;
type ScrollViewContentNativeRef = RefValueOf<typeof ScrollViewContent>;
export type LiquidGlassViewRef = RefValueOf<typeof LiquidGlassView>;

export interface PanelScrollEdgeChannel {
  /** Reports whether the hosted scrollable body is currently at the bottom. */
  readonly reportAtBottom: (atBottom: boolean) => void;
  /** Maximum vertical margin (pt) added when `atBottom` is true, used for oscillation-proof hysteresis. */
  readonly bottomMargin: number;
  /** Current bottom state of the host panel. */
  readonly atBottom: boolean;
}

const PanelScrollEdgeContext = createContext<PanelScrollEdgeChannel | null>(null);

export function PanelScrollEdgeProvider({
  atBottom,
  bottomMargin,
  onAtBottomChange,
  children,
}: {
  readonly atBottom: boolean;
  readonly bottomMargin: number;
  readonly onAtBottomChange: (atBottom: boolean) => void;
  readonly children: ReactNode;
}) {
  const value = useMemo<PanelScrollEdgeChannel>(
    () => ({ reportAtBottom: onAtBottomChange, bottomMargin, atBottom }),
    [onAtBottomChange, bottomMargin, atBottom],
  );
  return <PanelScrollEdgeContext value={value}>{children}</PanelScrollEdgeContext>;
}

export function usePanelScrollEdge(): PanelScrollEdgeChannel | null {
  return useContext(PanelScrollEdgeContext);
}

/**
 * Tracks scroll-to-bottom state for a NitroUI `ScrollView` + `ScrollViewContent` inside a
 * panel shell. Uses `getFrame()` on both views so short content (which never emits `onScroll`)
 * and dynamically resizing content are detected accurately with zero oscillation.
 */
export function usePanelScrollViewEdge(deps: readonly unknown[] = []) {
  const channel = usePanelScrollEdge();
  const root = useRootContext();
  const scrollRef = useRef<ScrollViewNativeRef>(null);
  const contentRef = useRef<ScrollViewContentNativeRef>(null);
  const lastScrollY = useRef(0);
  const channelAtBottom = channel?.atBottom ?? false;
  const atBottomRef = useRef(channelAtBottom);
  const prevChannelAtBottom = useRef(channelAtBottom);
  if (prevChannelAtBottom.current !== channelAtBottom) {
    prevChannelAtBottom.current = channelAtBottom;
    atBottomRef.current = channelAtBottom;
  }
  const channelRef = useRef(channel);
  channelRef.current = channel;

  const evaluate = useCallback((scrollY: number) => {
    const ch = channelRef.current;
    if (ch === null) return;
    let viewportHeight = 0;
    let contentHeight = 0;
    try {
      viewportHeight = scrollRef.current?.getFrame().height ?? 0;
      contentHeight = contentRef.current?.getFrame().height ?? 0;
    } catch {
      return;
    }
    const next = nextScrollBottomState(
      atBottomRef.current,
      { scrollY, viewportHeight, contentHeight },
      { bottomMargin: ch.bottomMargin },
    );
    if (next !== atBottomRef.current) {
      atBottomRef.current = next;
      ch.reportAtBottom(next);
    }
  }, []);

  const onScroll = useCallback(
    (event: ScrollEvent) => {
      const y = event.contentOffset.y;
      lastScrollY.current = y;
      evaluate(y);
    },
    [evaluate],
  );

  // Re-evaluate synchronously on commit (so short content starts rounded on frame 1),
  // plus deferred passes for async layout settles, external host resets, and resizes.
  const hasChannel = channel !== null;
  const bottomMargin = channel?.bottomMargin ?? 0;
  useLayoutEffect(() => {
    if (!hasChannel) return;
    const run = () => evaluate(lastScrollY.current);
    run();
    const t0 = setTimeout(run, 0);
    const t1 = setTimeout(run, 60);
    const sizeSub = root.addOnSizeChangedListener(run);
    const insetSub = root.addOnSafeAreaInsetsChangedListener(run);
    return () => {
      clearTimeout(t0);
      clearTimeout(t1);
      sizeSub.remove();
      insetSub.remove();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hasChannel, bottomMargin, channelAtBottom, evaluate, root, ...deps]);

  useEffect(() => () => {
    const ch = channelRef.current;
    if (atBottomRef.current && ch !== null) {
      atBottomRef.current = false;
      ch.reportAtBottom(false);
    }
  }, []);

  return {
    scrollRef,
    contentRef,
    onScroll: hasChannel ? onScroll : undefined,
    atBottom: channel?.atBottom ?? false,
  };
}

/**
 * Tracks scroll-to-bottom state for a NitroUI `List` with known total `contentHeight`
 * (sum of row heights + top/bottom `contentPadding`).
 */
export function usePanelListEdge(
  contentHeight: number,
  externalOnScroll?: (event: ScrollEvent) => void,
  resetKey?: unknown,
) {
  const channel = usePanelScrollEdge();
  const root = useRootContext();
  const containerRef = useRef<ViewRef>(null);
  const lastScrollY = useRef(0);
  const prevResetKey = useRef(resetKey);
  if (!Object.is(prevResetKey.current, resetKey)) {
    prevResetKey.current = resetKey;
    lastScrollY.current = 0;
  }
  const channelAtBottom = channel?.atBottom ?? false;
  const atBottomRef = useRef(channelAtBottom);
  const prevChannelAtBottom = useRef(channelAtBottom);
  if (prevChannelAtBottom.current !== channelAtBottom) {
    prevChannelAtBottom.current = channelAtBottom;
    atBottomRef.current = channelAtBottom;
  }
  const contentHeightRef = useRef(contentHeight);
  contentHeightRef.current = contentHeight;
  const externalRef = useRef(externalOnScroll);
  externalRef.current = externalOnScroll;
  const channelRef = useRef(channel);
  channelRef.current = channel;

  const evaluate = useCallback((scrollY: number) => {
    const ch = channelRef.current;
    if (ch === null) return;
    let viewportHeight = 0;
    try {
      viewportHeight = containerRef.current?.getFrame().height ?? 0;
    } catch {
      return;
    }
    const next = nextScrollBottomState(
      atBottomRef.current,
      { scrollY, viewportHeight, contentHeight: contentHeightRef.current },
      { bottomMargin: ch.bottomMargin },
    );
    if (next !== atBottomRef.current) {
      atBottomRef.current = next;
      ch.reportAtBottom(next);
    }
  }, []);

  const onScroll = useCallback(
    (event: ScrollEvent) => {
      const y = event.contentOffset.y;
      lastScrollY.current = y;
      evaluate(y);
      externalRef.current?.(event);
    },
    [evaluate],
  );

  const hasChannel = channel !== null;
  const bottomMargin = channel?.bottomMargin ?? 0;
  useLayoutEffect(() => {
    if (!hasChannel) return;
    const run = () => evaluate(lastScrollY.current);
    run();
    const t0 = setTimeout(run, 0);
    const t1 = setTimeout(run, 60);
    const sizeSub = root.addOnSizeChangedListener(run);
    const insetSub = root.addOnSafeAreaInsetsChangedListener(run);
    return () => {
      clearTimeout(t0);
      clearTimeout(t1);
      sizeSub.remove();
      insetSub.remove();
    };
  }, [hasChannel, bottomMargin, channelAtBottom, contentHeight, resetKey, evaluate, root]);

  useEffect(() => () => {
    const ch = channelRef.current;
    if (atBottomRef.current && ch !== null) {
      atBottomRef.current = false;
      ch.reportAtBottom(false);
    }
  }, []);

  return {
    containerRef,
    onScroll: hasChannel || externalOnScroll !== undefined ? onScroll : undefined,
    atBottom: channel?.atBottom ?? false,
  };
}

/**
 * Smoothly animates a panel shell's bottom edge between flush and bottom-rounded states
 * using UIKit/Android native spring animation, degrading immediately under Reduce Motion.
 */
export function usePanelBottomTransition(
  outerRef: RefObject<ViewRef | null>,
  glassRef: RefObject<LiquidGlassViewRef | null>,
  roundedBottom: boolean,
  panelHeight: number,
  glassHeight: number,
) {
  const prevState = useRef<{ rounded: boolean; outerH: number; glassH: number; width: number } | null>(null);
  const animRef = useRef<Animator | null>(null);

  useEffect(() => () => {
    try { animRef.current?.stopAnimation(true); } catch { /* ignore detached view */ }
    animRef.current = null;
  }, []);

  useLayoutEffect(() => {
    const outer = outerRef.current;
    const glass = glassRef.current;
    if (outer === null) {
      prevState.current = null;
      return;
    }
    let nextOuterFrame: { x: number; y: number; width: number; height: number };
    let nextGlassFrame: { x: number; y: number; width: number; height: number } | null = null;
    try {
      nextOuterFrame = outer.getFrame();
      if (glass !== null) nextGlassFrame = glass.getFrame();
    } catch {
      return;
    }

    const prev = prevState.current;
    prevState.current = {
      rounded: roundedBottom,
      outerH: nextOuterFrame.height,
      glassH: nextGlassFrame?.height ?? glassHeight,
      width: nextOuterFrame.width,
    };

    if (
      prev === null ||
      prev.rounded === roundedBottom ||
      isReduceMotion() ||
      Math.abs(prev.width - nextOuterFrame.width) > 1 ||
      (Math.abs(prev.outerH - nextOuterFrame.height) < 0.5 && (nextGlassFrame === null || Math.abs(prev.glassH - nextGlassFrame.height) < 0.5))
    ) {
      return;
    }

    try { animRef.current?.stopAnimation(true); } catch { /* ignore */ }
    animRef.current = null;
    try {
      outer.setFrame({ ...nextOuterFrame, height: prev.outerH });
      if (glass !== null && nextGlassFrame !== null) {
        glass.setFrame({ ...nextGlassFrame, height: prev.glassH });
      }
      animRef.current = runSpring(outer, "snap", () => {
        outer.setFrame(nextOuterFrame);
        if (glass !== null && nextGlassFrame !== null) {
          glass.setFrame(nextGlassFrame);
        }
      });
    } catch {
      /* ignore detached view */
    }
  }, [outerRef, glassRef, roundedBottom, panelHeight, glassHeight]);
}

export function cornersForMask(corners: readonly PanelCorner[]): PanelCorner[] {
  return [...corners];
}

/**
 * Shared Liquid Glass panel shell for docked Sidebar and docked Inspector:
 * clips off the bottom glass corners when flush, and smoothly reveals all four continuous
 * rounded corners with a bottom margin when the hosted panel scrolls to the bottom.
 */
export function GlassPanelShell({
  width,
  chrome,
  cornerRadius,
  colorScheme,
  tintColor,
  layout,
  children,
}: {
  readonly width: number;
  readonly chrome: PanelBottomChrome;
  readonly cornerRadius: number;
  readonly colorScheme: ThemeMode;
  readonly tintColor: string;
  readonly layout?: ViewProps["layout"];
  readonly children: ReactNode;
}) {
  const outerRef = useRef<ViewRef>(null);
  const glassRef = useRef<LiquidGlassViewRef>(null);
  const glassHeight = chrome.panelHeight + chrome.glassBottomExtension;
  usePanelBottomTransition(outerRef, glassRef, chrome.roundedBottom, chrome.panelHeight, glassHeight);
  return (
    <View
      ref={outerRef}
      layout={{ ...layout, width, height: chrome.panelHeight, overflow: "hidden" }}
      style={{
        cornerRadius,
        maskedCorners: cornersForMask(chrome.maskedCorners),
        cornerCurve: "continuous",
      }}
    >
        <LiquidGlassView
          ref={glassRef}
          animated={false}
          effect="regular"
          colorScheme={colorScheme}
          tintColor={tintColor}
          layout={{ width, height: glassHeight, paddingBottom: chrome.glassBottomExtension, overflow: "hidden" }}
          style={{ cornerRadius, cornerCurve: "continuous" }}
        >
          <SolidControls value={true}>{children}</SolidControls>
        </LiquidGlassView>
    </View>
  );
}
