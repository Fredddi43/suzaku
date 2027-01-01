// 2-up Side-by-Side Compare screen for evaluating variants, renders, and multi-selected items.
// Full-bleed darkroom canvas with Liquid Glass controls, linked or independent focal zoom+pan,
// quick rating/favorite/trash actions, and fast candidate cycling.

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Platform } from "nitro-ui-core";
import {
  GestureRecognizerState,
  PanGestureRecognizer,
  TapGestureRecognizer,
  View,
  type ViewRef,
} from "nitro-ui-renderer";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { tr, useT, type TranslationKey } from "../../i18n/index.ts";
import { DARKROOM, rgba } from "../../theme.ts";
import { useFrameUndo } from "../chrome/ChromeContext.tsx";
import { ChromeButton, GlassSurface, useInk } from "../chrome/ChromeGlass.tsx";
import { safeBottomPadding } from "../chrome/panelScrollEdge.ts";
import { createTapDisambiguator } from "../chrome/tapDisambiguation.ts";
import {
  CompareCandidatePrefetcher,
  applyCompareDoubleTap,
  applyComparePan,
  applyComparePinch,
  advanceComparePane,
  compareItemAspect,
  comparePanesFullResolution,
  computeCompareLayout,
  createCompareState,
  createCompareZoomState,
  cycleCompareLayoutMode,
  keepComparePane,
  pruneCompareIds,
  removeCompareId,
  reprojectCompareZoom,
  resetCompareZoom,
  setCompareLinked,
  swapComparePanes,
  swapCompareZoom,
  type CompareLayoutMode,
  type CompareSelectionState,
  type CompareSide,
  type CompareStageSizes,
  type CompareZoomState,
  type PaneTransform,
} from "../compareMath.ts";
import { resolutionLabel } from "../gridLayout.ts";
import { SvgIcon } from "../icons.tsx";
import {
  GlassButton,
  HScroll,
  Label,
  Tap,
  Thumb,
  css,
  darkroomPalette,
  useSafeFrame,
  useTheme,
} from "../kit.tsx";
import { isFavourite } from "../logic.ts";
import { setPinchHandler, setStatusBarLight, triggerHaptic } from "../nativeBridge.ts";
import { formatBytes, type PhoenixItem } from "../protocol.ts";
import type { RootRoutes } from "../routes.ts";
import { usePhoenixCore } from "../store.tsx";
import { pointTap, pointTapsAvailable } from "../viewer/nativePlayerAdapter.ts";
import type { Point } from "../viewerMath.ts";
import { RatingScrubber } from "./RatingScrubber.tsx";
import { useRouteFocused } from "./useRouteFocused.ts";
import { shouldPrefetchOriginal } from "./viewerLayout.ts";

const DOUBLE_TAP_ZOOM = 2.5;
const TOP_BAR_HEIGHT = 48;
const PANE_GAP = 6;
const PANE_BORDER = "rgba(255, 255, 255, 0.12)";
const SUBTLE_INK = rgba(255, 255, 255, 0.72);
const BRIGHT_INK = rgba(255, 255, 255, 0.96);

function layoutLabelKey(mode: CompareLayoutMode): TranslationKey {
  if (mode === "side-by-side") return "compare.layout_side";
  if (mode === "stacked") return "compare.layout_stack";
  return "compare.layout_auto";
}

function itemMetaSummary(item: PhoenixItem): string {
  const parts = [resolutionLabel(item), formatBytes(item.size)].filter(Boolean);
  return parts.join(" · ");
}

function applyNativeTransform(ref: ViewRef | null, transform: PaneTransform) {
  if (!ref) return;
  const zoom = transform.zoom;
  ref.setScale(zoom, zoom, 1);
  ref.setTranslation(transform.offset.x / zoom, transform.offset.y / zoom, 0);
}

interface ComparePaneProps {
  readonly side: CompareSide;
  readonly badge: "A" | "B";
  readonly item: PhoenixItem | undefined;
  readonly rect: { readonly x: number; readonly y: number; readonly width: number; readonly height: number };
  readonly stageRef: React.RefObject<ViewRef | null>;
  readonly fullResolution: boolean;
  readonly focused: boolean;
  readonly canAdvance: boolean;
  readonly ratingOpen: boolean;
  readonly onToggleRating: () => void;
  readonly onRate: (star: number) => void;
  readonly onToggleFavourite: () => void;
  readonly onTrash: () => void;
  readonly onKeep: () => void;
  readonly onAdvance: () => void;
  readonly onPinch: (side: CompareSide, scale: number, ended: boolean, x: number, y: number) => void;
  readonly onPinchCancel: (side: CompareSide) => void;
  readonly onPanBegin: (side: CompareSide) => void;
  readonly onPanMove: (side: CompareSide, delta: Point) => void;
  readonly onPanEnd: (side: CompareSide) => void;
  readonly onDoubleTap: (side: CompareSide, point: Point) => void;
}

function ComparePane({
  side,
  badge,
  item,
  rect,
  stageRef,
  fullResolution,
  focused,
  canAdvance,
  ratingOpen,
  onToggleRating,
  onRate,
  onToggleFavourite,
  onTrash,
  onKeep,
  onAdvance,
  onPinch,
  onPinchCancel,
  onPanBegin,
  onPanMove,
  onPanEnd,
  onDoubleTap,
}: ComparePaneProps) {
  const t = useT();
  const inputRef = useRef<ViewRef>(null);
  const rectRef = useRef(rect);
  rectRef.current = rect;
  const pinchingRef = useRef(false);
  const draggingRef = useRef(false);
  const callbacksRef = useRef({ onPinch, onPinchCancel, onPanBegin, onPanMove, onPanEnd, onDoubleTap });
  callbacksRef.current = { onPinch, onPinchCancel, onPanBegin, onPanMove, onPanEnd, onDoubleTap };

  const tapsRef = useRef<ReturnType<typeof createTapDisambiguator> | null>(null);
  if (tapsRef.current === null) {
    tapsRef.current = createTapDisambiguator(
      () => {},
      (x, y) => {
        const current = rectRef.current;
        const point = { x: x - current.width / 2, y: y - current.height / 2 };
        void triggerHaptic("selection");
        callbacksRef.current.onDoubleTap(side, point);
      },
    );
  }

  useLayoutEffect(() => {
    const host = inputRef.current;
    if (!host || !focused) return;
    let mounted = true;
    const off = pointTap(host, (x, y) => {
      if (mounted && !draggingRef.current && !pinchingRef.current) {
        tapsRef.current?.tap(x, y);
      }
    });
    setPinchHandler(host, (scale, ended, x, y) => {
      if (!mounted) return;
      tapsRef.current?.cancel();
      if (!pinchingRef.current) {
        if (ended) return;
        pinchingRef.current = true;
      }
      callbacksRef.current.onPinch(side, scale, ended, x, y);
      if (ended) {
        pinchingRef.current = false;
      }
    });
    return () => {
      mounted = false;
      pinchingRef.current = false;
      draggingRef.current = false;
      callbacksRef.current.onPinchCancel(side);
      off();
      setPinchHandler(host);
      tapsRef.current?.cancel();
    };
  }, [focused, side, item?.id]);

  const gestures = useMemo(() => {
    const tap = new TapGestureRecognizer();
    tap.numberOfTapsRequired = 1;
    tap.onTap = () => {
      const current = rectRef.current;
      tapsRef.current?.tap(current.width / 2, current.height / 2);
    };
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.onPan = (recognizer, view) => {
      if (pinchingRef.current) return;
      const state = recognizer.state;
      const t = recognizer.translation(view);
      if (state === GestureRecognizerState.Began) {
        draggingRef.current = true;
        callbacksRef.current.onPanBegin(side);
        return;
      }
      if (!draggingRef.current) return;
      if (state === GestureRecognizerState.Changed) {
        callbacksRef.current.onPanMove(side, { x: t.x, y: t.y });
        return;
      }
      if (
        state === GestureRecognizerState.Ended ||
        state === GestureRecognizerState.Cancelled ||
        state === GestureRecognizerState.Failed
      ) {
        draggingRef.current = false;
        callbacksRef.current.onPanEnd(side);
      }
    };
    return pointTapsAvailable() ? [pan] : [tap, pan];
  }, [side]);

  const favourite = item ? isFavourite(item) : false;
  const meta = item ? itemMetaSummary(item) : "";
  const compactPane = rect.width < 230;

  return (
    <View
      layout={{
        position: "absolute",
        left: rect.x,
        top: rect.y,
        width: rect.width,
        height: rect.height,
        overflow: "hidden",
        borderWidth: 0.5,
      }}
      style={{
        background: css(DARKROOM.canvas),
        borderColor: PANE_BORDER,
        cornerRadius: 12,
        cornerCurve: "continuous",
      }}
    >
      {/* Interactive media canvas */}
      <View
        ref={inputRef}
        gestureRecognizers={gestures}
        layout={{ width: rect.width, height: rect.height, overflow: "hidden" }}
      >
        <View
          ref={stageRef}
          layout={{
            width: rect.width,
            height: rect.height,
            alignItems: "center",
            justifyContent: "center",
          }}
        >
          {item ? (
            <Thumb
              item={item}
              contain
              useOriginal
              fullResolution={fullResolution}
              badges={false}
              cornerRadius={0}
              height={rect.height}
            />
          ) : (
            <Label role="meta" color={SUBTLE_INK}>
              {t("compare.unavailable")}
            </Label>
          )}
        </View>
      </View>

      {/* Top-left compact metadata pill: A/B badge + filename + resolution + file size */}
      {item ? (
        <View
          layout={{
            position: "absolute",
            left: 8,
            right: 8,
            top: 8,
            flexDirection: "row",
            alignItems: "center",
            justifyContent: "space-between",
          }}
        >
          <GlassSurface
            dark
            radius={14}
            layout={{
              flexDirection: "row",
              alignItems: "center",
              paddingHorizontal: 10,
              paddingVertical: 5,
              gap: 8,
              maxWidth: Math.max(80, rect.width - 16),
            }}
          >
            <View
              layout={{
                width: 20,
                height: 20,
                alignItems: "center",
                justifyContent: "center",
              }}
              style={{
                cornerRadius: 10,
                background: "rgba(255, 255, 255, 0.18)",
              }}
            >
              <Label role="meta" weight={600} oneLine color={BRIGHT_INK}>
                {badge}
              </Label>
            </View>
            <View layout={{ flexShrink: 1 }}>
              <Label role="meta" weight={600} oneLine color={BRIGHT_INK}>
                {item.name}
              </Label>
              {meta ? (
                <Label role="meta" oneLine color={SUBTLE_INK}>
                  {meta}
                </Label>
              ) : null}
            </View>
          </GlassSurface>
        </View>
      ) : null}

      {/* Inline dark RatingScrubber popover when rating is open on this pane */}
      {item && ratingOpen ? (
        <View
          layout={{
            position: "absolute",
            left: 0,
            right: 0,
            bottom: 60,
            alignItems: "center",
          }}
        >
          <RatingScrubber
            dark
            rating={item.star}
            onRate={(star) => {
              onRate(star);
              onToggleRating();
            }}
          />
        </View>
      ) : null}

      {/* Bottom per-pane quick actions */}
      {item ? (
        <View
          layout={{
            position: "absolute",
            left: 8,
            right: 8,
            bottom: 8,
            alignItems: "center",
          }}
        >
          <GlassSurface
            dark
            interactive
            radius={22}
            layout={{
              height: 44,
              maxWidth: Math.max(80, rect.width - 16),
              overflow: "hidden",
              justifyContent: "center",
            }}
          >
            <HScroll paddingHorizontal={compactPane ? 4 : 8}>
              <View
                layout={{
                  height: 44,
                  flexDirection: "row",
                  alignItems: "center",
                  gap: compactPane ? 2 : 4,
                }}
              >
                {/* Star rating badge / tap to rate */}
                <Tap
                  label={item.star > 0 ? t("compare.stars_tap_to_change", { count: item.star }) : t("compare.rate_item")}
                  haptic="selection"
                  onTap={onToggleRating}
                  layout={{
                    height: 44,
                    minWidth: 44,
                    paddingHorizontal: compactPane ? 6 : 8,
                    flexDirection: "row",
                    alignItems: "center",
                    justifyContent: "center",
                    gap: 4,
                  }}
                >
                  <SvgIcon
                    name={item.star > 0 ? "star-filled" : "star"}
                    color={item.star > 0 ? darkroomPalette.star : BRIGHT_INK}
                    size={19}
                  />
                  {item.star > 0 ? (
                    <Label role="meta" weight={600} oneLine color={darkroomPalette.star}>
                      {String(item.star)}
                    </Label>
                  ) : null}
                </Tap>

                {/* Favorite heart toggle */}
                <Tap
                  label={t(favourite ? "compare.remove_from_favorites" : "compare.add_to_favorites")}
                  haptic="success"
                  onTap={onToggleFavourite}
                  layout={{
                    width: 44,
                    height: 44,
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  <SvgIcon
                    name={favourite ? "heart" : "heart-outline"}
                    color={favourite ? darkroomPalette.heart : BRIGHT_INK}
                    size={20}
                  />
                </Tap>

                {/* Move to Trash */}
                <Tap
                  label={t("viewer.move_to_trash")}
                  haptic="selection"
                  onTap={onTrash}
                  layout={{
                    width: 44,
                    height: 44,
                    alignItems: "center",
                    justifyContent: "center",
                  }}
                >
                  <SvgIcon name="trash" color={darkroomPalette.danger} size={19} />
                </Tap>

                {/* Keep this pane (advances opposite candidate) & Next candidate when >2 items */}
                {canAdvance ? (
                  <>
                    <Tap
                      label={t("compare.keep_pane", { pane: badge })}
                      haptic="success"
                      onTap={onKeep}
                      layout={{
                        width: 44,
                        height: 44,
                        alignItems: "center",
                        justifyContent: "center",
                      }}
                    >
                      <SvgIcon name="check" color={darkroomPalette.accent} size={19} />
                    </Tap>
                    <Tap
                      label={t("compare.next_candidate", { pane: badge })}
                      haptic="selection"
                      onTap={onAdvance}
                      layout={{
                        height: 44,
                        minWidth: 44,
                        paddingHorizontal: compactPane ? 6 : 8,
                        flexDirection: "row",
                        alignItems: "center",
                        justifyContent: "center",
                        gap: 2,
                      }}
                    >
                      {!compactPane ? (
                        <Label role="meta" weight={600} oneLine color={BRIGHT_INK}>
                          {t("compare.next")}
                        </Label>
                      ) : null}
                      <SvgIcon name="chevron-right" color={BRIGHT_INK} size={18} />
                    </Tap>
                  </>
                ) : null}
              </View>
            </HScroll>
          </GlassSurface>
        </View>
      ) : null}
    </View>
  );
}

export function CompareScreen() {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const route = useRoute();
  const params = route.params as RootRoutes["Compare"];
  const store = usePhoenixCore();
  const undo = useFrameUndo();
  const { width, height, insets } = useSafeFrame();
  const { mode: themeMode, palette } = useTheme();
  const themeModeRef = useRef(themeMode);
  themeModeRef.current = themeMode;
  const darkInk = useInk(true);
  const focused = useRouteFocused();

  const [selection, setSelection] = useState<CompareSelectionState>(() =>
    createCompareState(params.ids, params.leftIndex ?? 0, params.rightIndex ?? 1),
  );
  const [layoutMode, setLayoutMode] = useState<CompareLayoutMode>("auto");
  const [linkedZoom, setLinkedZoom] = useState(true);
  const [paneZoomed, setPaneZoomed] = useState<{ readonly left: boolean; readonly right: boolean }>({
    left: false,
    right: false,
  });
  const zoomed = paneZoomed.left || paneZoomed.right;
  const [ratingPane, setRatingPane] = useState<CompareSide | null>(null);

  const storeRef = useRef(store);
  storeRef.current = store;
  const prefetcherRef = useRef<CompareCandidatePrefetcher | null>(null);
  if (prefetcherRef.current === null) {
    prefetcherRef.current = new CompareCandidatePrefetcher({
      getItem: (id) => storeRef.current.getItem(id),
      prefetchMedia: (id, kind, signal) => storeRef.current.prefetchMedia(id, kind, signal),
      isProtected: (id) => Boolean(storeRef.current.isItemProtected?.(id)),
      shouldPrefetchOriginal,
    });
  }

  const prefetchScope = [
    store.demoMode ? "demo" : store.serverUrl,
    store.folderLockRevision,
    store.libraryStats.libraryFingerprint ?? "",
    store.libraryStats.lockGeneration ?? "",
  ].join("|");

  useEffect(() => {
    prefetcherRef.current?.reset();
  }, [prefetchScope]);

  useEffect(() => {
    const canPrefetch = focused && !store.demoMode && store.connectionStatus === "connected";
    prefetcherRef.current?.update(selection, canPrefetch);
  }, [selection, focused, store.demoMode, store.connectionStatus, prefetchScope]);

  useEffect(() => {
    return () => {
      prefetcherRef.current?.cancel();
    };
  }, []);

  // Sync light status bar on darkroom canvas while focused, restoring the active theme polarity on blur/unmount.
  useEffect(() => {
    if (!focused) return;
    void setStatusBarLight(true);
    return () => {
      void setStatusBarLight(themeModeRef.current === "dark");
    };
  }, [focused]);

  // Prune any candidate that vanishes (e.g., when a password-protected folder is re-locked) so
  // Compare never stays stranded on an "Unavailable" pane.
  useEffect(() => {
    setSelection((prev) => pruneCompareIds(prev, (id) => store.getItem(id) !== undefined));
  }, [store, store.folderLockRevision, store.libraryStats.lockGeneration, store.items]);

  const leftId = selection.ids[selection.leftIndex];
  const rightId = selection.ids[selection.rightIndex];
  const leftItem = leftId ? store.getItem(leftId) : undefined;
  const rightItem = rightId ? store.getItem(rightId) : undefined;
  const canAdvance = selection.ids.length > 2;
  const hasTwo = selection.ids.length >= 2;

  const topChromeHeight = insets.top + TOP_BAR_HEIGHT + 12;
  const bottomInset = safeBottomPadding(insets.bottom, 8, Platform.OS === "ios");
  const horizontalInset = Math.max(insets.left, insets.right, 8);
  const stageWidth = Math.max(120, width - horizontalInset * 2);
  const stageHeight = Math.max(160, height - topChromeHeight - bottomInset);

  const layout = useMemo(
    () =>
      computeCompareLayout({
        viewportWidth: stageWidth,
        viewportHeight: stageHeight,
        mode: layoutMode,
        gap: PANE_GAP,
      }),
    [stageWidth, stageHeight, layoutMode],
  );

  const leftAspect = compareItemAspect(leftItem);
  const rightAspect = compareItemAspect(rightItem);

  const stageSizes = useMemo<CompareStageSizes>(
    () => ({
      left: {
        width: layout.left.width,
        height: layout.left.height,
        aspect: leftAspect,
      },
      right: {
        width: layout.right.width,
        height: layout.right.height,
        aspect: rightAspect,
      },
    }),
    [layout.left.width, layout.left.height, layout.right.width, layout.right.height, leftAspect, rightAspect],
  );

  const leftStageRef = useRef<ViewRef>(null);
  const rightStageRef = useRef<ViewRef>(null);
  const zoomRef = useRef<CompareZoomState>(createCompareZoomState(true));
  const sizesRef = useRef<CompareStageSizes>(stageSizes);
  const pinchStartRef = useRef<{ transform: PaneTransform; focus: Point } | null>(null);
  const panStartRef = useRef<Point>({ x: 0, y: 0 });
  const lastMasterSideRef = useRef<CompareSide>("left");

  const commitZoom = useCallback((next: CompareZoomState) => {
    zoomRef.current = next;
    applyNativeTransform(leftStageRef.current, next.left);
    applyNativeTransform(rightStageRef.current, next.right);
    const nextFullRes = comparePanesFullResolution(next);
    setPaneZoomed((prev) =>
      prev.left === nextFullRes.left && prev.right === nextFullRes.right ? prev : nextFullRes,
    );
  }, []);

  // Reproject zoom when viewport, layout mode, or item aspect changes, and re-apply transforms
  // whenever pane identities or `hasTwo` mount state changes (e.g. Trash Undo).
  useLayoutEffect(() => {
    const prevSizes = sizesRef.current;
    sizesRef.current = stageSizes;
    if (
      prevSizes.left.width !== stageSizes.left.width ||
      prevSizes.left.height !== stageSizes.left.height ||
      prevSizes.left.aspect !== stageSizes.left.aspect ||
      prevSizes.right.width !== stageSizes.right.width ||
      prevSizes.right.height !== stageSizes.right.height ||
      prevSizes.right.aspect !== stageSizes.right.aspect
    ) {
      commitZoom(reprojectCompareZoom(zoomRef.current, prevSizes, stageSizes));
    } else {
      applyNativeTransform(leftStageRef.current, zoomRef.current.left);
      applyNativeTransform(rightStageRef.current, zoomRef.current.right);
    }
  }, [stageSizes, leftId, rightId, hasTwo, commitZoom]);

  const handlePinchCancel = useCallback((_side: CompareSide) => {
    pinchStartRef.current = null;
  }, []);

  const handlePinch = useCallback(
    (side: CompareSide, scale: number, ended: boolean, x: number, y: number) => {
      lastMasterSideRef.current = side;
      if (pinchStartRef.current === null) {
        pinchStartRef.current = {
          transform: zoomRef.current[side],
          focus: { x, y },
        };
      }
      const next = applyComparePinch({
        state: zoomRef.current,
        side,
        start: pinchStartRef.current.transform,
        scale,
        focus: { x, y },
        startFocus: pinchStartRef.current.focus,
        ended,
        sizes: sizesRef.current,
      });
      commitZoom(next);
      if (ended) {
        pinchStartRef.current = null;
      }
    },
    [commitZoom],
  );

  const handlePanBegin = useCallback((side: CompareSide) => {
    lastMasterSideRef.current = side;
    panStartRef.current = zoomRef.current[side].offset;
  }, []);

  const handlePanMove = useCallback(
    (side: CompareSide, delta: Point) => {
      if (zoomRef.current[side].zoom <= 1.01) return;
      const next = applyComparePan({
        state: zoomRef.current,
        side,
        startOffset: panStartRef.current,
        delta,
        sizes: sizesRef.current,
      });
      commitZoom(next);
    },
    [commitZoom],
  );

  const handlePanEnd = useCallback((_side: CompareSide) => {}, []);

  const handleDoubleTap = useCallback(
    (side: CompareSide, stagePoint: Point) => {
      lastMasterSideRef.current = side;
      const next = applyCompareDoubleTap({
        state: zoomRef.current,
        side,
        stagePoint,
        sizes: sizesRef.current,
        targetZoom: DOUBLE_TAP_ZOOM,
      });
      commitZoom(next);
    },
    [commitZoom],
  );

  const toggleLinked = useCallback(() => {
    setLinkedZoom((prev) => {
      const nextLinked = !prev;
      commitZoom(
        setCompareLinked(zoomRef.current, nextLinked, lastMasterSideRef.current, sizesRef.current),
      );
      return nextLinked;
    });
  }, [commitZoom]);

  const handleSwap = useCallback(() => {
    setRatingPane(null);
    setSelection((prev) => swapComparePanes(prev));
    commitZoom(swapCompareZoom(zoomRef.current));
  }, [commitZoom]);

  const handleCycleLayout = useCallback(() => {
    setLayoutMode((prev) => cycleCompareLayoutMode(prev));
  }, []);

  const handleResetZoom = useCallback(() => {
    commitZoom(resetCompareZoom(zoomRef.current));
  }, [commitZoom]);

  const handleAdvance = useCallback(
    (side: CompareSide) => {
      setRatingPane(null);
      setSelection((prev) => advanceComparePane(prev, side, 1));
      if (!zoomRef.current.linked) {
        const next: CompareZoomState =
          side === "left"
            ? { ...zoomRef.current, left: { zoom: 1, offset: { x: 0, y: 0 } } }
            : { ...zoomRef.current, right: { zoom: 1, offset: { x: 0, y: 0 } } };
        commitZoom(next);
      }
    },
    [commitZoom],
  );

  const handleKeep = useCallback(
    (side: CompareSide) => {
      setRatingPane(null);
      setSelection((prev) => keepComparePane(prev, side));
      if (!zoomRef.current.linked) {
        const next: CompareZoomState =
          side === "left"
            ? { ...zoomRef.current, right: { zoom: 1, offset: { x: 0, y: 0 } } }
            : { ...zoomRef.current, left: { zoom: 1, offset: { x: 0, y: 0 } } };
        commitZoom(next);
      }
    },
    [commitZoom],
  );

  const handleTrash = useCallback(
    (item: PhoenixItem | undefined) => {
      if (!item) return;
      setRatingPane(null);
      const snapshot = selection;
      const trashedId = item.id;
      if (!store.trashItems([trashedId])) return;
      void triggerHaptic("success");
      setSelection((prev) => removeCompareId(prev, trashedId));
      undo.show(tr("viewerui.moved_to_trash"), () => {
        if (!store.restoreItems([trashedId])) return;
        setSelection(snapshot);
      });
    },
    [selection, store, undo],
  );

  const topTitle =
    selection.ids.length > 2
      ? `${t("compare.title")} · ${selection.ids.length}`
      : t("compare.title");

  return (
    <View layout={{ flex: 1 }} style={{ background: css(DARKROOM.canvas) }}>
      {/* Main 2-up compare stage (rendered first so top glass chrome floats cleanly above) */}
      {hasTwo ? (
        <View
          layout={{
            position: "absolute",
            left: horizontalInset,
            top: topChromeHeight,
            width: stageWidth,
            height: stageHeight,
          }}
        >
          <ComparePane
            side="left"
            badge="A"
            item={leftItem}
            rect={layout.left}
            stageRef={leftStageRef}
            fullResolution={paneZoomed.left}
            focused={focused}
            canAdvance={canAdvance}
            ratingOpen={ratingPane === "left"}
            onToggleRating={() => setRatingPane((prev) => (prev === "left" ? null : "left"))}
            onRate={(star) => {
              if (leftItem) store.setRating(leftItem.id, star);
            }}
            onToggleFavourite={() => {
              if (leftItem) store.toggleFavourite(leftItem.id);
            }}
            onTrash={() => handleTrash(leftItem)}
            onKeep={() => handleKeep("left")}
            onAdvance={() => handleAdvance("left")}
            onPinch={handlePinch}
            onPinchCancel={handlePinchCancel}
            onPanBegin={handlePanBegin}
            onPanMove={handlePanMove}
            onPanEnd={handlePanEnd}
            onDoubleTap={handleDoubleTap}
          />
          <ComparePane
            side="right"
            badge="B"
            item={rightItem}
            rect={layout.right}
            stageRef={rightStageRef}
            fullResolution={paneZoomed.right}
            focused={focused}
            canAdvance={canAdvance}
            ratingOpen={ratingPane === "right"}
            onToggleRating={() => setRatingPane((prev) => (prev === "right" ? null : "right"))}
            onRate={(star) => {
              if (rightItem) store.setRating(rightItem.id, star);
            }}
            onToggleFavourite={() => {
              if (rightItem) store.toggleFavourite(rightItem.id);
            }}
            onTrash={() => handleTrash(rightItem)}
            onKeep={() => handleKeep("right")}
            onAdvance={() => handleAdvance("right")}
            onPinch={handlePinch}
            onPinchCancel={handlePinchCancel}
            onPanBegin={handlePanBegin}
            onPanMove={handlePanMove}
            onPanEnd={handlePanEnd}
            onDoubleTap={handleDoubleTap}
          />
        </View>
      ) : (
        <View
          layout={{
            flex: 1,
            alignItems: "center",
            justifyContent: "center",
            padding: 24,
            gap: 16,
          }}
        >
          <Label role="title" color={BRIGHT_INK} align="center">
            {t(selection.ids.length === 1 ? "compare.one_file_left" : "compare.nothing_left")}
          </Label>
          <Label role="body" color={SUBTLE_INK} align="center">
            {selection.ids.length === 1
              ? t("compare.one_file_left_detail")
              : t("compare.nothing_left_detail")}
          </Label>
          <View layout={{ flexDirection: "row", gap: 12 }}>
            {selection.ids.length === 1 ? (
              <GlassButton
                primary
                label={t("compare.open_in_viewer")}
                onTap={() => {
                  navigation.replace("Viewer", { ids: selection.ids, index: 0 });
                }}
              />
            ) : null}
            <GlassButton label={t("common.done")} onTap={() => navigation.goBack()} />
          </View>
        </View>
      )}

      {/* Top Liquid Glass control bar */}
      <View
        layout={{
          position: "absolute",
          left: horizontalInset,
          right: horizontalInset,
          top: insets.top + 6,
          height: TOP_BAR_HEIGHT,
          flexDirection: "row",
          alignItems: "center",
          justifyContent: "space-between",
        }}
      >
        {/* Back button + title */}
        <GlassSurface
          dark
          interactive
          radius={24}
          layout={{
            height: 44,
            flexDirection: "row",
            alignItems: "center",
            paddingLeft: 4,
            paddingRight: 14,
            gap: 4,
            flexShrink: 1,
          }}
        >
          <ChromeButton
            label={t("compare.close")}
            icon="chevron-left"
            ink={darkInk}
            iconSize={22}
            onPress={() => navigation.goBack()}
          />
          <View layout={{ flexShrink: 1 }}>
            <Label role="body" weight={600} oneLine color={BRIGHT_INK}>
              {topTitle}
            </Label>
          </View>
        </GlassSurface>

        {/* Controls capsule: Link zoom, Swap A↔B, Layout toggle, optional Reset zoom */}
        <GlassSurface
          dark
          interactive
          radius={24}
          layout={{
            height: 44,
            flexDirection: "row",
            alignItems: "center",
            paddingHorizontal: 6,
            gap: 2,
          }}
        >
          <ChromeButton
            label={t(linkedZoom ? "compare.unlink_zoom" : "compare.link_zoom")}
            icon="link"
            ink={darkInk}
            active={linkedZoom}
            tint={linkedZoom ? palette.accent : undefined}
            iconSize={20}
            onPress={toggleLinked}
          />
          <ChromeButton
            label={t("compare.swap")}
            icon="flip"
            ink={darkInk}
            iconSize={20}
            disabled={!hasTwo}
            onPress={handleSwap}
          />
          <ChromeButton
            label={t("compare.layout_value", { layout: t(layoutLabelKey(layoutMode)) })}
            icon="compare"
            text={t(layoutLabelKey(layoutMode))}
            ink={darkInk}
            size={52}
            onPress={handleCycleLayout}
          />
          {zoomed ? (
            <ChromeButton
              label={t("compare.reset_zoom")}
              icon="fullscreen"
              text="1×"
              ink={darkInk}
              onPress={handleResetZoom}
            />
          ) : null}
        </GlassSurface>
      </View>
      {undo.toast}
    </View>
  );
}
