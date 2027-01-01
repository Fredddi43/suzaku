// Content-scoped animated iOS bottom sheet: renders strictly inside AppFrame's `layout.rect`,
// so on iPhone Duo it NEVER overlaps the 84pt side rail / clock / Wi-Fi ring AND NEVER overlaps
// the docked left Sidebar when unfolded. On standard iPhones it spans cleanly flush to the bottom.
// Features true full-height bottom-edge spring entrance, 1:1 interactive swipe-down attached ONLY
// to the grabber + sheet header (never competing with inner ScrollView/List vertical scrolling!),
// rubber-band upward pull resistance, drag-linked scrim opacity, and velocity-aware dismissal.

import { createContext, useCallback, useContext, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Platform } from "nitro-ui-core";
import { GestureRecognizerState, PanGestureRecognizer, View, useKeyboardInset, useSafeAreaInsets, type ViewProps, type ViewRef } from "nitro-ui-renderer";
import { isLiquidGlassSupported, LiquidGlassView } from "nitro-ui-glass";
import { useRoute } from "nitro-ui-navigation";
import { Tap, css, useTheme } from "../kit.tsx";
import { useT } from "../../i18n/index.ts";
import { useAccessibility } from "../accessibility.ts";
import { SolidControls } from "./ChromeContext.tsx";
import { GlassSurface } from "./ChromeGlass.tsx";
import {
  PanelScrollEdgeProvider,
  cornersForMask,
  panelBottomMargin,
  resolvePanelBottomChrome,
  usePanelBottomTransition,
  type LiquidGlassViewRef,
} from "./PanelScrollEdge.tsx";
import { AnimatedPresence, runSpring } from "../motion.tsx";
import { dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { isDominantAxis, rubberBand, shouldCommitDrag } from "./gestures.ts";
import { inspectorWidth, type Rect } from "./geometry.ts";

export type ActiveSheet =
  | { readonly kind: "display"; readonly routeKey: string }
  | { readonly kind: "tags"; readonly routeKey: string }
  | { readonly kind: "info"; readonly routeKey: string; readonly itemId: string }
  | null;

interface RawSheetActions {
  readonly openDisplay: (routeKey: string) => void;
  readonly openTags: (routeKey: string) => void;
  readonly openInfo: (routeKey: string, itemId: string) => void;
  readonly ensureInfoOpen: (routeKey: string, itemId: string) => void;
  readonly close: () => void;
}

export interface SheetActions {
  readonly openDisplay: () => void;
  readonly openTags: () => void;
  readonly openInfo: (itemId: string) => void;
  /** Idempotent open for automatic docked-inspector or Add-tags handoffs (never toggles closed). */
  readonly ensureInfoOpen: (itemId: string) => void;
  readonly close: () => void;
}

const SheetStateContext = createContext<ActiveSheet | undefined>(undefined);
const SheetActionsContext = createContext<RawSheetActions | null>(null);
const SheetDragContext = createContext<ViewProps["gestureRecognizers"]>(undefined);

/**
 * Returns the vertical drag-to-dismiss pan recognizer for the sheet's non-scrolling header bar
 * (undefined when the screen is presented outside `ContentSheet`). Never attach to ScrollViews.
 */
/** True when rendered inside a translucent `ContentSheet` so inner screens omit an opaque root fill. */
export function useSheetSurfaceTransparent(inSheet: boolean): boolean {
  const { reduceTransparency } = useAccessibility();
  return inSheet && isLiquidGlassSupported && !reduceTransparency;
}

export function useSheetDragGestures(): ViewProps["gestureRecognizers"] {
  return useContext(SheetDragContext);
}

export function SheetProvider({ children }: { readonly children: ReactNode }) {
  const [sheet, setSheet] = useState<ActiveSheet>(null);
  const openDisplay = useCallback((routeKey: string) => {
    void triggerHaptic("selection");
    setSheet((prev) => (prev?.kind === "display" && prev.routeKey === routeKey ? null : { kind: "display", routeKey }));
  }, []);
  const openTags = useCallback((routeKey: string) => {
    void triggerHaptic("selection");
    setSheet((prev) => (prev?.kind === "tags" && prev.routeKey === routeKey ? null : { kind: "tags", routeKey }));
  }, []);
  const openInfo = useCallback((routeKey: string, itemId: string) => {
    void triggerHaptic("selection");
    setSheet((prev) =>
      prev?.kind === "info" && prev.routeKey === routeKey && prev.itemId === itemId ? null : { kind: "info", routeKey, itemId },
    );
  }, []);
  const ensureInfoOpen = useCallback((routeKey: string, itemId: string) => {
    setSheet((prev) =>
      prev?.kind === "info" && prev.routeKey === routeKey && prev.itemId === itemId ? prev : { kind: "info", routeKey, itemId },
    );
  }, []);
  const close = useCallback(() => { void dismissKeyboard(); setSheet(null); }, []);
  const actions = useMemo<RawSheetActions>(() => ({ openDisplay, openTags, openInfo, ensureInfoOpen, close }), [openDisplay, openTags, openInfo, ensureInfoOpen, close]);
  return (
    <SheetActionsContext value={actions}>
      <SheetStateContext value={sheet}>
        {children}
      </SheetStateContext>
    </SheetActionsContext>
  );
}

export function useActiveSheet(): ActiveSheet {
  const sheet = useContext(SheetStateContext);
  if (sheet === undefined) throw new Error("useActiveSheet must be used inside SheetProvider");
  return sheet;
}

/** Bound to the caller's route key so sheets only render inside the owning screen's AppFrame rect. */
export function useSheet(): SheetActions {
  const raw = useContext(SheetActionsContext);
  if (raw === null) throw new Error("useSheet must be used inside SheetProvider");
  const route = useRoute();
  const routeKey = route.key;
  return useMemo<SheetActions>(() => ({
    openDisplay: () => raw.openDisplay(routeKey),
    openTags: () => raw.openTags(routeKey),
    openInfo: (itemId: string) => raw.openInfo(routeKey, itemId),
    ensureInfoOpen: (itemId: string) => raw.ensureInfoOpen(routeKey, itemId),
    close: raw.close,
  }), [raw, routeKey]);
}

export interface ContentSheetProps {
  readonly show: boolean;
  /** AppFrame's `layout.rect`: excludes the Duo rail AND any docked sidebar for card placement. */
  readonly rect: Rect;
  /** Full window width so the dimming scrim covers the entire screen including rail and sidebar. */
  readonly windowWidth?: number;
  /** Full window height so the dimming scrim covers the entire screen including rail and sidebar. */
  readonly windowHeight?: number;
  /** Fraction of rect height (default 0.78 for Display/Filters, 0.86 for Info). */
  readonly heightRatio?: number;
  readonly inspector?:boolean;
  readonly popover?: boolean;
  readonly onClose: () => boolean | Promise<boolean> | void;
  readonly children: ReactNode;
}

export { inspectorWidth };

export function ContentSheet({ show, rect, windowWidth, windowHeight, heightRatio = 0.78, onClose, children, inspector=false, popover=false }: ContentSheetProps) {
  const t = useT();
  const { mode, palette } = useTheme();
  const { reduceTransparency } = useAccessibility();
  const useGlassSheet = isLiquidGlassSupported && !reduceTransparency;
  const insets = useSafeAreaInsets();
  const keyboard = useKeyboardInset();
  const cardRef = useRef<ViewRef>(null);
  const glassRef = useRef<LiquidGlassViewRef>(null);
  const scrimRef = useRef<ViewRef>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const [atBottom, setAtBottom] = useState(false);
  const wasShownRef = useRef(show);

  const sheetWidth = inspector ? inspectorWidth(rect.w) : Math.min(520, rect.w);
  const topClearance = Math.max(24, insets.top + 12);
  const sheetHeight = inspector?rect.h-topClearance:Math.max(260, Math.min(Math.round(rect.h * heightRatio), Math.max(260, rect.h - topClearance)));
  const bottomMargin = panelBottomMargin(insets.bottom, { baseInset: 12, keyboard, isIos: Platform.OS === "ios" });
  const bottomChrome = resolvePanelBottomChrome({
    baseHeight: sheetHeight,
    cornerRadius: 28,
    atBottom: keyboard > 0 ? false : atBottom,
    bottomMargin,
    minHeight: 220,
  });
  const glassHeight = bottomChrome.panelHeight + bottomChrome.glassBottomExtension;
  const sheetHeightRef = useRef(bottomChrome.panelHeight);
  sheetHeightRef.current = bottomChrome.panelHeight;

  useLayoutEffect(() => {
    if (show && !wasShownRef.current) {
      setAtBottom(false);
    }
    wasShownRef.current = show;
    if (show) {
      cardRef.current?.setTranslation(0, 0, 0);
      if (scrimRef.current !== null) scrimRef.current.opacity = 1;
    }
  }, [show]);

  usePanelBottomTransition(cardRef, glassRef, bottomChrome.roundedBottom, bottomChrome.panelHeight, glassHeight);

  // Build two independent PanGestureRecognizers (UIKit requires one recognizer instance per UIView):
  // one on the top 22pt grabber bar and one provided via `useSheetDragGestures()` to the sheet's
  // 48pt header bar. The inner ScrollView/List body has NO ancestor pan recognizer, so vertical
  // scrolling inside Display / Filters / Info is never stolen.
  const { grabberGestures, headerGestures } = useMemo(() => {
    const makeDragPan = () => {
      const pan = new PanGestureRecognizer();
      pan.maximumNumberOfTouches = 1;
      pan.gestureRecognizerShouldBegin = (recognizer, view) => {
        const v = recognizer.velocity(view);
        const t = recognizer.translation(view);
        return isDominantAxis(v.x, v.y, "y", 1.15) || isDominantAxis(t.x, t.y, "y", 1.15);
      };
      pan.onPan = (recognizer, view) => {
        const t = recognizer.translation(view);
        const state = recognizer.state;
        const card = cardRef.current;
        const scrim = scrimRef.current;
        const h = sheetHeightRef.current;

        if (state === GestureRecognizerState.Changed) {
          const y = t.y >= 0 ? t.y : rubberBand(t.y, 44, 0.22);
          card?.setTranslation(0, y, 0);
          if (scrim !== null) {
            scrim.opacity = Math.max(0, Math.min(1, 1 - Math.max(0, y) / h));
          }
          return;
        }

        const restore = () => {
          runSpring(card, "release", () => {
            card?.setTranslation(0, 0, 0);
          });
          if (scrim !== null) {
            runSpring(scrim, "snap", () => {
              scrim.opacity = 1;
            });
          }
        };

        if (state === GestureRecognizerState.Ended || state === GestureRecognizerState.Cancelled || state === GestureRecognizerState.Failed) {
          const v = recognizer.velocity(view);
          if (state === GestureRecognizerState.Ended && shouldCommitDrag(t.y, v.y, h, 0.28, 620, 16)) {
            void triggerHaptic("light");
            const outcome = onCloseRef.current();
            if (outcome === false) {
              restore();
            } else if (outcome && typeof (outcome as Promise<boolean>).then === "function") {
              void (outcome as Promise<boolean>).then((closed) => {
                if (closed === false) restore();
              });
            }
            return;
          }
          restore();
        }
      };
      return [pan];
    };
    return { grabberGestures: makeDragPan(), headerGestures: makeDragPan() };
  }, []);

  const screenW = windowWidth ?? rect.x + rect.w;
  const screenH = windowHeight ?? rect.y + rect.h;

  if (popover) {
    const top = insets.top + 64;
    const popoverLeft = Math.max(rect.x + 8, rect.x + rect.w - 344 - 8);
    return <AnimatedPresence show={show} modal from="fade" preset="snap" exitMs={140}
      layout={{position:"absolute",left:0,top:0,width:screenW,height:screenH}}>
      <Tap label={t("chrome.dismiss_display_options")} onTap={onClose} layout={{position:"absolute",top:0,left:0,right:0,bottom:0}} style={{background:mode === "dark" ? "rgba(0, 0, 0, 0.24)" : "rgba(0, 0, 0, 0.14)"}}><View/></Tap>
      <GlassSurface
        variant="sheet"
        radius={22}
        layout={{position:"absolute",top,left:popoverLeft,width:344,height:Math.min(620,rect.h-top-insets.bottom-12),overflow:"hidden"}}
      >
        {children}
      </GlassSurface>
    </AnimatedPresence>;
  }

  return (
    <AnimatedPresence
      show={show}
      modal={!inspector}
      from="fade"
      preset="snap"
      exitMs={170}
      layout={{ position: "absolute", left: 0, top: 0, width: screenW, height: screenH }}
    >
      {/* Full-screen dimming scrim so the entire screen dims uniformly and tapping rail/sidebar closes the sheet */}
      <View ref={scrimRef} layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}>
        <Tap
          onTap={onClose}
          layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
          style={{ background: mode === "dark" ? "rgba(0, 0, 0, 0.48)" : "rgba(0, 0, 0, 0.26)" }}
        >
          <View />
        </Tap>
      </View>

      <AnimatedPresence
        show={show}
        from="sheet"
        preset="sheet"
        travel={sheetHeight}
        exitMs={165}
        layout={{ position: "absolute", left: rect.x, width: rect.w, bottom: 0, alignItems: inspector?"flex-end":"center" }}
      >
        <View
          ref={cardRef}
          layout={{ width: sheetWidth, height: bottomChrome.panelHeight, marginBottom: bottomChrome.bottomMargin, overflow: "hidden" }}
          style={{
            cornerRadius: 28,
            maskedCorners: cornersForMask(bottomChrome.maskedCorners),
            cornerCurve: "continuous",
            background: useGlassSheet ? "transparent" : mode === "dark" ? "#1C1C1E" : "#F2F2F7",
            boxShadow: [{ offsetX: 0, offsetY: bottomChrome.roundedBottom ? 4 : -6, blurRadius: 24, color: mode === "dark" ? "rgba(0, 0, 0, 0.55)" : "rgba(0, 0, 0, 0.16)" }],
          }}
        >
          {useGlassSheet ? (
            // When flush, extend the inner LiquidGlassView 28pt below the clipped container so
            // UIKit's rounded bottom glass corners sit off-edge; at bottom, remove the extension
            // so all four continuous 28pt corners frame the floating card cleanly.
            <LiquidGlassView
              ref={glassRef}
              animated={false}
              effect="regular"
              colorScheme={mode}
              tintColor={mode === "dark" ? "rgba(24, 24, 27, 0.72)" : "rgba(250, 250, 252, 0.78)"}
              layout={{ width: sheetWidth, height: glassHeight, paddingBottom: bottomChrome.glassBottomExtension, overflow: "hidden" }}
              style={{ cornerRadius: 28, cornerCurve: "continuous" }}
            >
              {/* Interactive grabber bar */}
              <View
                layout={{ height: 18, width: "100%", justifyContent: "center", alignItems: "center", flexShrink: 0 }}
                gestureRecognizers={grabberGestures}
              >
                <View
                  layout={{ width: 36, height: 5 }}
                  style={{ cornerRadius: 2.5, background: css(palette.ctlStrong) }}
                />
              </View>
              <View layout={{ flex: 1 }}>
                <SheetDragContext value={headerGestures}>
                  <PanelScrollEdgeProvider atBottom={atBottom} bottomMargin={bottomMargin} onAtBottomChange={setAtBottom}>
                    <SolidControls value={true}>{children}</SolidControls>
                  </PanelScrollEdgeProvider>
                </SheetDragContext>
              </View>
            </LiquidGlassView>
          ) : (
            <>
              {/* Interactive grabber bar */}
              <View
                layout={{ height: 18, width: "100%", justifyContent: "center", alignItems: "center", flexShrink: 0 }}
                gestureRecognizers={grabberGestures}
              >
                <View
                  layout={{ width: 36, height: 5 }}
                  style={{ cornerRadius: 2.5, background: css(palette.ctlStrong) }}
                />
              </View>
              <View layout={{ flex: 1 }}>
                <SheetDragContext value={headerGestures}>
                  <PanelScrollEdgeProvider atBottom={atBottom} bottomMargin={bottomMargin} onAtBottomChange={setAtBottom}>
                    <SolidControls value={true}>{children}</SolidControls>
                  </PanelScrollEdgeProvider>
                </SheetDragContext>
              </View>
            </>
          )}
        </View>
      </AnimatedPresence>
    </AnimatedPresence>
  );
}
