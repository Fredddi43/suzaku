import { useRouteFocused } from "./useRouteFocused.ts";
import { AnimatedControlsPill, InlineAudioStage, InlinePdfStage } from "./InlineMediaStages.tsx";
import { InlineVideoStage, videoOwner, type VideoOwner } from "./InlineVideoStage.tsx";
import { commentBadgeText, layoutRegionCallout, projectRegionBox, type ItemComment } from "../comments.ts";
import { readOnlyMessage } from "../readOnly.ts";
import { resetThumbnailAvailability } from "../api.ts";
import { ViewerTitle } from "./ViewerTitle.tsx";
import { VideoCenterOverlay, VideoTransport, abLoopLabel, abLoopText, cancelVideoAbLoop, cycleVideoAbLoop, openVideoDevices, pickVideoRate, setVideoRate, stepVideoFrame, toggleVideoLoop, toggleVideoMute } from "./VideoTransport.tsx";
import { EMPTY_AB_LOOP, MIN_AB_SPAN_MS, isAwaitingAbLoopEnd, shouldHideVideoThumb, timecode } from "../videoSession.ts";
import {
  computeEdgeGestureValue,
  formatEdgeHudPercent,
  registerActiveVideoController,
  resolveViewerDragAxis,
  type CaptureFrameMode,
  type FullscreenEdgeGestureKind,
  type ViewerDragAxis,
} from "../videoPowerTools.ts";
import {
  createPrefetchDeduper,
  filmstripLayout,
  filmstripPrefetchWindow,
  neighbourOriginalOrder,
  railRatingPopoverLayout,
  resolveStableBottomInset,
  shouldPrefetchOriginal,
  viewerBottomDockMargin,
  viewerStageGeometry,
} from "./viewerLayout.ts";
import { VIDEO_RATES, videoPreferences, saveVideoPreferences, type StudioStore } from "../videoPrefs.ts";
import { pointTap, pointTapsAvailable } from "../viewer/nativePlayerAdapter.ts";
import { doubleTapFocalZoom, hitsMedia, reprojectPan } from "../viewerMath.ts";
import { addLibraryItemsToBoard, createEmptyBoard } from "../boards.ts";
import { editAvailability } from "../imageEdit.ts";
import { choose } from "../nativeBridge.ts";
import { guardInspector } from "../viewer/inspector.ts";
import {RatingScrubber} from "./RatingScrubber.tsx";
// Full-bleed viewer. Gestures update the native stage directly. React commits
// only finished zooms, page changes and explicit overlay changes.

import { useLayoutEffect, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Platform } from "nitro-ui-core";
import { GestureRecognizerState, List, PanGestureRecognizer, TapGestureRecognizer, View, ListDataSource, useSafeAreaInsets, type Animator, type ListItem, type ListRenderers, type ViewProps, type ViewRef } from "nitro-ui-renderer";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { DOUBLE_TAP_ZOOM, disambiguateFolderLabels, folderIndex, isAudioItem, isFavourite, isPdfItem, nextZoomStep } from "../logic.ts";
import { formatCount, type PhoenixFolder, type PhoenixItem } from "../protocol.ts";
import { constrainPan, dragAction, focalZoom, landingOffset, pageTranslation, showFilmstrip, SLIDE_GAP, type StageSize } from "../viewerMath.ts";
import { storage } from "../storage.ts";
import {
  getMediaVolume,
  getScreenBrightness,
  lastTouchPoint,
  presentShareSheet,
  presentVideoPlayer,
  restoreScreenBrightness,
  saveMediaToPhotos,
  setKeyCommandHandler,
  setMediaVolume,
  setPinchHandler,
  setScreenBrightness,
  setStatusBarLight,
  setSystemBarsHidden,
  subscribeBackground,
  triggerHaptic,
} from "../nativeBridge.ts";
import { useSafeFrame, HScroll, darkroomPalette, EmptyState, Label, NumericLabel, Tap, Thumb, useJump, useTheme, useToast, useUndoToast } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { AnimatedPresence, AnimatedVisibility, isReduceMotion, runSpring, runTiming } from "../motion.tsx";
import { createTapDisambiguator, type TapDisambiguator } from "../chrome/tapDisambiguation.ts";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { FrameOverlayPortal, SolidControls, useChromePrefs, useDismissOnNavigate, useFrameInfo, useScreenChrome, type ChromeAction } from "../chrome/ChromeContext.tsx";
import type { MenuAnchor } from "../chrome/ChromeMenu.tsx";
import { inspectorWidth, useActiveSheet, useSheet } from "../chrome/ContentSheet.tsx";
import { TOP_BAR_GAP, WIDE_MIN_H, WIDE_MIN_SAFE_W } from "../chrome/geometry.ts";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { tr, useT } from "../../i18n/index.ts";
import { rgba } from "../../theme.ts";
import type { ViewerSequence } from "../studioContracts.ts";
import type { RootRoutes, ViewerParams } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import { itemRef, playerHost, plugins, setPluginNotifier } from "../../plugins/index.ts";

/** Thumbnails either side of the current one in the scrollable filmstrip. */
const FILMSTRIP_REACH = 40;
const noVideoSubscription = () => () => undefined;

const VIEWER_INFO_KEY = "studio/viewerInfo/1";
function readViewerInfoOpen(): boolean {
  try { return storage.getString(VIEWER_INFO_KEY) !== "closed"; } catch { return true; }
}
function saveViewerInfoOpen(open: boolean): void {
  try { storage.set(VIEWER_INFO_KEY, open ? "open" : "closed"); } catch { /* persistence is a convenience */ }
}

interface Offset { readonly x: number; readonly y: number }
const ORIGIN: Offset = { x: 0, y: 0 };

export function ViewerScreen() {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const route = useRoute();
  const params = route.params as ViewerParams & ViewerSequence;
  const store = usePhoenix();
  const sheet = useSheet();
  const activeSheet = useActiveSheet();
  const jump = useJump();
  const t = useT();
  const { mode: themeMode } = useTheme();
  const themeModeRef = useRef(themeMode);
  themeModeRef.current = themeMode;
  const { replaceTopWorkspaceFolder, activeViewer } = useChromePrefs();
  const { toast, show } = useToast();

  const count = params.ids.length;
  const index = Math.min(Math.max(params.index, 0), Math.max(count - 1, 0));
  const id = params.ids[index];
  const prevId = index > 0 ? params.ids[index - 1] : undefined;
  const nextId = index + 1 < count ? params.ids[index + 1] : undefined;
  const item = id === undefined ? undefined : store.getItem(id);
  const prevItem = prevId === undefined ? undefined : store.getItem(prevId);
  const nextItem = nextId === undefined ? undefined : store.getItem(nextId);

  const frame = useSafeFrame();
  const focused = useRouteFocused();
  const isWide = frame.safeWidth >= WIDE_MIN_SAFE_W && frame.height >= WIDE_MIN_H;
  const infoOpen = activeSheet?.routeKey === route.key && activeSheet.kind === "info";
  const [showRating, setShowRating] = useState(false);
  const [ratingAnchor, setRatingAnchor] = useState<MenuAnchor | null>(null);
  const closeRating = useCallback(() => {
    setShowRating(false);
    setRatingAnchor(null);
  }, []);
  const storeRef = useRef(store);
  storeRef.current = store;
  const thumbPrefetcher = useRef(createPrefetchDeduper(160));
  const prevIndexRef = useRef<number | null>(null);
  const lastOriginalKeyRef = useRef("");
  const prefetchScope = [
    store.demoMode ? "demo" : store.serverUrl,
    store.folderLockRevision,
    store.libraryStats.libraryFingerprint ?? "",
    store.libraryStats.lockGeneration ?? "",
    store.connectionStatus === "connected" ? "1" : "0",
  ].join("|");
  const lastPrefetchScope = useRef(prefetchScope);
  if (lastPrefetchScope.current !== prefetchScope) {
    lastPrefetchScope.current = prefetchScope;
    thumbPrefetcher.current.clear();
  }
  const prefetchThumb = useCallback((targetId: string) => {
    if (!storeRef.current.demoMode && storeRef.current.connectionStatus !== "connected") return;
    if (!thumbPrefetcher.current.claim(targetId)) return;
    storeRef.current.prefetchMedia(targetId, "thumbnail");
  }, []);
  const autoOpenedWide = useRef(false);
  useEffect(() => {
    if (!focused || !isWide || item === undefined) {
      if (!isWide) autoOpenedWide.current = false;
      return;
    }
    if (!autoOpenedWide.current && readViewerInfoOpen()) {
      autoOpenedWide.current = true;
      void setSystemBarsHidden(false);
      sheet.ensureInfoOpen(item.id);
    }
  }, [focused, isWide, item?.id, sheet]);
  const [stripChoice, setStrip] = useState(() => videoPreferences(store as StudioStore).filmstripOpen);
  const [localSwipeRtl, setLocalSwipeRtl] = useState(() => videoPreferences(store as StudioStore).viewerSwipeRtl);
  const viewerSwipeRtl = (store as StudioStore).studioPrefs?.viewerSwipeRtl ?? localSwipeRtl;
  const toggleSwipeRtl = () => {
    const next = !viewerSwipeRtl;
    setLocalSwipeRtl(next);
    saveVideoPreferences({ viewerSwipeRtl: next }, store as StudioStore);
  };
  const [localStripLocation, setLocalStripLocation] = useState(() => videoPreferences(store as StudioStore).stripLocationOnShare);
  const stripLocationOnShare = (store as StudioStore).studioPrefs?.stripLocationOnShare ?? localStripLocation;
  const toggleStripLocationOnShare = () => {
    const next = !stripLocationOnShare;
    setLocalStripLocation(next);
    saveVideoPreferences({ stripLocationOnShare: next }, store as StudioStore);
  };
  const canShowStrip = count > 1 && frame.height >= 600;
  const strip = canShowStrip && showFilmstrip(count, frame.width, frame.height, stripChoice);
  // Above the darkroom dock and optional filmstrip.
  const undo = useUndoToast(strip ? 136 : 84);
  useEffect(()=>{
    if(!id || store.connectionStatus!=="connected")return;
    const timer=setTimeout(()=>void store.refreshImageEdit(id),400);
    return ()=>clearTimeout(timer);
  },[id,store.connectionStatus,store.serverUrl]);
  const [chromeVisible, setChromeVisible] = useState(true);
  const chromeVisibleRef = useRef(chromeVisible);
  chromeVisibleRef.current = chromeVisible;
  const [videoFullscreen, setVideoFullscreen] = useState(false);
  const videoFullscreenRef = useRef(videoFullscreen);
  videoFullscreenRef.current = videoFullscreen;
  const [zoom, setZoom] = useState(1);
  const isAudio = item !== undefined && isAudioItem(item);
  const playableInline = item?.kind === "video" || isAudio;
  const owner = useMemo(() => playableInline ? videoOwner(store as StudioStore, setChromeVisible, chromeVisibleRef.current) : undefined,
    [id,playableInline,store.serverUrl,store.demoMode]);
  // Subscribe to just the checked state. Native progress ticks stay local to the player.
  const looping = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.loop);
  const muted = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.muted ?? false);
  const rate = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.rate ?? 1);
  const canPip = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.canPip ?? false);
  const canAbLoopVideo = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => {
    const snap = owner?.session.read();
    return Boolean(snap && snap.event.seekable && snap.event.durationMs >= MIN_AB_SPAN_MS && !snap.error);
  });
  const abLoop = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().abLoop ?? EMPTY_AB_LOOP);
  const videoFirstFrame = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => Boolean(owner?.session.read().firstFrame));
  const videoSessionId = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.session ?? "");
  const videoPresentation = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => owner?.session.read().event.presentation ?? "inline");
  const videoUnavailable = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription, () => Boolean(owner && (owner.session.read().legacy || owner.session.read().error)));
  const pluginHud = useSyncExternalStore(owner?.plugins.subscribe ?? noVideoSubscription, () => owner?.plugins.read());
  const [hiddenThumbSession, setHiddenThumbSession] = useState<string | null>(null);
  useEffect(() => {
    if (item?.kind !== "video" || !videoFirstFrame || videoUnavailable || !videoSessionId) {
      setHiddenThumbSession(null);
      return;
    }
    if (isReduceMotion()) {
      setHiddenThumbSession(videoSessionId);
      return;
    }
    // Unmount the full-screen poster image once InlineVideoStage's 140ms fade-in completes so the
    // compositor doesn't keep an occluded image layer behind AVPlayerLayer during playback.
    const timer = setTimeout(() => setHiddenThumbSession(videoSessionId), 160);
    return () => clearTimeout(timer);
  }, [item?.kind, videoFirstFrame, videoUnavailable, videoSessionId]);
  const videoThumbHidden = shouldHideVideoThumb({
    isVideo: item?.kind === "video",
    firstFrame: videoFirstFrame,
    unavailable: videoUnavailable,
    sessionId: videoSessionId,
    hiddenSession: hiddenThumbSession,
  });
  const [chromeMenuOpen, setChromeMenuOpen] = useState(false);
  const [captureFrameAtMs, setCaptureFrameAtMs] = useState<number | null>(null);
  const [captureBusy, setCaptureBusy] = useState(false);
  const [resetThumbBusy, setResetThumbBusy] = useState(false);
  const captureOpenRef = useRef(false);
  captureOpenRef.current = captureFrameAtMs !== null;
  const captureBusyRef = useRef(false);
  captureBusyRef.current = captureBusy;
  const brightnessModifiedRef = useRef(false);
  const brightnessLevelRef = useRef(0.5);
  const volumeLevelRef = useRef(0.5);
  const edgeStartValueRef = useRef(0.5);
  const dragStartPointRef = useRef<{ readonly x: number; readonly y: number } | null>(null);
  const [edgeHud, setEdgeHud] = useState<{ readonly kind: FullscreenEdgeGestureKind; readonly value: number } | null>(null);
  const edgeHudTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const liveOwner = useRef(owner);
  liveOwner.current = owner;
  const itemFpsRef = useRef(item?.fps);
  itemFpsRef.current = item?.fps;
  const isVideoRef = useRef(item?.kind === "video");
  isVideoRef.current = item?.kind === "video";
  const edgeExcludeRef = useRef({ top: 48, bottom: 132 });
  edgeExcludeRef.current = {
    top: Math.max(48, frame.insets.top + 16),
    bottom: Math.max(120, viewerBottomDockMargin(frame.insets.bottom, Platform.OS === "ios") + 116),
  };
  const restoreBrightnessIfNeeded = useCallback(() => {
    if (!brightnessModifiedRef.current) return;
    brightnessModifiedRef.current = false;
    void restoreScreenBrightness();
  }, []);
  const syncEdgeBaselines = useCallback(() => {
    void getScreenBrightness().then((val) => {
      if (val !== null && axis.current !== "edge-brightness") {
        brightnessLevelRef.current = val;
      }
    });
    void getMediaVolume().then((val) => {
      if (axis.current === "edge-volume") return;
      if (val !== null) volumeLevelRef.current = val;
      else volumeLevelRef.current = liveOwner.current?.session.read().event.muted ? 0 : 1;
    });
  }, []);
  const showEdgeHud = useCallback((kind: FullscreenEdgeGestureKind, value: number, keepVisible: boolean) => {
    if (edgeHudTimerRef.current !== null) {
      clearTimeout(edgeHudTimerRef.current);
      edgeHudTimerRef.current = null;
    }
    setEdgeHud({ kind, value });
    if (!keepVisible) {
      edgeHudTimerRef.current = setTimeout(() => {
        edgeHudTimerRef.current = null;
        setEdgeHud(null);
      }, 750);
    }
  }, []);
  useEffect(() => () => {
    if (edgeHudTimerRef.current !== null) clearTimeout(edgeHudTimerRef.current);
    restoreBrightnessIfNeeded();
  }, [restoreBrightnessIfNeeded]);
  useEffect(() => {
    return subscribeBackground(() => {
      restoreBrightnessIfNeeded();
    });
  }, [restoreBrightnessIfNeeded]);
  const [ripple,setRipple] = useState<{x:number;y:number;label:string;icon:"skip-back"|"skip-forward"}>();
  useEffect(() => {
    if (!ripple) return;
    const timer = setTimeout(() => setRipple(undefined),220);
    return () => clearTimeout(timer);
  },[ripple]);
  const inputRef = useRef<ViewRef>(null);
  const stageRef = useRef<ViewRef>(null);
  const backdropRef = useRef<ViewRef>(null);

  const viewport = useRef<StageSize>({ width: 390, height: 844, aspect: 0 });
  const position = useRef({ zoom: 1, offset: ORIGIN });
  const currentPage = useRef({ index, count, params, replaceTopWorkspaceFolder, rtl: viewerSwipeRtl });
  currentPage.current = { index, count, params, replaceTopWorkspaceFolder, rtl: viewerSwipeRtl };
  useLayoutEffect(() => {
    activeViewer.current = {
      ids: params.ids,
      index,
      ...(params.sessionKey ? { sessionKey: params.sessionKey } : {}),
      ...(params.windowStart !== undefined ? { windowStart: params.windowStart } : {}),
      ...(params.total !== undefined ? { total: params.total } : {}),
      ...(params.title ? { title: params.title } : {}),
      ...(params.returnFolderId ? { returnFolderId: params.returnFolderId } : {}),
    };
  }, [activeViewer, params, index]);
  useEffect(() => () => { activeViewer.current = null; }, [activeViewer]);
  const extending = useRef<string | undefined>(undefined);
  useEffect(() => {
    const {sessionKey} = params;
    const direction = index >= count - 3 ? "next" : index < 3 ? "previous" : null;
    const collection = store as {extendSequence?(key:string,direction:"next"|"previous"):Promise<ViewerSequence|null>};
    if (!focused || !sessionKey || !direction || !collection.extendSequence || extending.current === sessionKey) return;
    extending.current = sessionKey;
    let active = true;
    void collection.extendSequence(sessionKey,direction).then(sequence => {
      const current = currentPage.current;
      if (!active || !sequence || current.params.sessionKey !== sessionKey || current.params.ids !== params.ids) return;
      const selected = current.params.ids[current.index];
      const nextIndex = selected ? sequence.ids.indexOf(selected) : -1;
      if (nextIndex >= 0) navigation.setParams({...sequence,index:nextIndex});
    }).catch(() => { /* Retain the current window if an adjacent page is unavailable. */ })
      .finally(() => { if (extending.current === sessionKey) extending.current = undefined; });
    return () => { active = false; };
  }, [focused,params.sessionKey,params.ids,index >= count - 3,index < 3,store.serverUrl,navigation]);
  const animation = useRef<Animator | null>(null);
  const dragging = useRef(false);
  const pinching = useRef(false);
  const axis = useRef<ViewerDragAxis | null>(null);
  const base = useRef<Offset>(ORIGIN);
  const incoming = useRef<{ id: string; offset: number } | null>(null);
  const tapsRef = useRef<TapDisambiguator | null>(null);
  const toggleStrip = () => {
    if (!canShowStrip) return;
    tapsRef.current?.cancel();
    setStrip(!strip);
    saveVideoPreferences({filmstripOpen:!strip},store as StudioStore);
    owner?.session.interact();
  };

  const stop = useCallback(() => {
    try { animation.current?.stopAnimation(true); } catch { /* detached stage */ }
    animation.current = null;
  }, []);
  const applyPosition = useCallback(() => {
    const { zoom: scale, offset } = position.current;
    stageRef.current?.setScale(scale, scale, 1);
    stageRef.current?.setTranslation(offset.x / scale, offset.y / scale, 0);
    if (backdropRef.current) backdropRef.current.opacity = 1;
  }, []);
  const cancelInteraction = useCallback(() => {
    tapsRef.current?.cancel();
    dragging.current = pinching.current = false;
    axis.current = null;
    dragStartPointRef.current = null;
    stop();
    applyPosition();
  }, [stop, applyPosition]);
  useDismissOnNavigate(cancelInteraction);
  useDismissOnNavigate(closeRating);
  useLayoutEffect(() => () => {
    tapsRef.current?.cancel();
    stop();
  }, [stop]);

  const onStageSize = useCallback((size: StageSize) => {
    const old = viewport.current;
    viewport.current = size;
    if (old.width === size.width && old.height === size.height && old.aspect === size.aspect) return;
    const pos = position.current;
    pos.offset = reprojectPan(pos.offset, pos.zoom, old, size);
    liveOwner.current?.session.hold("drag",false);
    cancelInteraction();
  }, [cancelInteraction]);

  const changeZoom = useCallback((scale: number, offset: Offset = ORIGIN) => {
    stop();
    position.current = { zoom: scale, offset: constrainPan(offset, scale, viewport.current) };
    if (isReduceMotion()) applyPosition();
    else animation.current = runSpring(stageRef.current, "snap", applyPosition);
    setZoom(scale);
  }, [stop, applyPosition]);

  // Change the index only at commit. Keep the keyed neighbour in the exact
  // release position while ownership passes from drag to the native animator.
  // Preserve HUD visibility (hidden stays hidden across swipes).
  useLayoutEffect(() => {
    setShowRating(false);
    setRatingAnchor(null);
    setRipple(undefined);
    const landing = incoming.current;
    incoming.current = null;
    position.current = { zoom: 1, offset: ORIGIN };
    cancelInteraction();
    setZoom(1);
    const stage = stageRef.current;
    if (stage && landing && landing.id === id && !isReduceMotion()) {
      stage.setTranslation(landing.offset, 0, 0);
      const fraction = Math.abs(landing.offset) / viewport.current.width;
      animation.current = runTiming(stage, 105 + Math.min(1, fraction) * 120, applyPosition);
    }
  }, [id, cancelInteraction, applyPosition]);

  useEffect(() => {
    if (id !== undefined) storeRef.current.markSeen(id);
    // Warm thumbnails outward around the current item (±6 when the filmstrip is open, ±3 otherwise).
    const reach = strip ? 6 : 3;
    for (let distance = 1; distance <= reach; distance++) {
      const forward = params.ids[index + distance];
      if (forward) prefetchThumb(forward);
      const backward = params.ids[index - distance];
      if (backward) prefetchThumb(backward);
    }
    // Warm originals only for immediate normal-image neighbours in LRU-preserving order
    // (promote just-visited neighbour first so the 2-away item is evicted, never the previous slide).
    const originalKey = `${prefetchScope}:${id ?? ""}`;
    if (lastOriginalKeyRef.current !== originalKey) {
      lastOriginalKeyRef.current = originalKey;
      const prevIndex = prevIndexRef.current;
      prevIndexRef.current = index;
      if (storeRef.current.demoMode || storeRef.current.connectionStatus === "connected") {
        for (const distance of neighbourOriginalOrder(index, prevIndex)) {
          const neighbourId = params.ids[index + distance];
          if (!neighbourId) continue;
          const neighbour = storeRef.current.getItem(neighbourId);
          if (shouldPrefetchOriginal(neighbour)) {
            storeRef.current.prefetchMedia(neighbourId, "original");
          }
        }
      }
    } else {
      prevIndexRef.current = index;
    }
  }, [id, index, params.ids, strip, prefetchThumb, prefetchScope]);

  useLayoutEffect(() => {
    owner?.session.setChromeHidden(!chromeVisible);
  }, [chromeVisible, owner]);

  useEffect(() => {
    if (!chromeVisible || videoFullscreen || !focused || chromeMenuOpen) closeRating();
    if (focused) void setSystemBarsHidden(videoFullscreen || !chromeVisible);
    else cancelInteraction();
  }, [chromeVisible, videoFullscreen, focused, chromeMenuOpen, cancelInteraction, closeRating]);

  useEffect(() => {
    void setStatusBarLight(true);
    const restore = () => {
      restoreBrightnessIfNeeded();
      void setSystemBarsHidden(false);
      void setStatusBarLight(themeModeRef.current === "dark");
    };
    const onFocus = () => {
      void setStatusBarLight(true);
      void setSystemBarsHidden(videoFullscreenRef.current || !chromeVisibleRef.current);
      if (videoFullscreenRef.current) syncEdgeBaselines();
    };
    const nav = navigation as unknown as { addListener?: (event: string, cb: () => void) => () => void };
    const unsubFocus = nav.addListener?.("focus", onFocus);
    const unsubBlur = nav.addListener?.("blur", restore);
    const unsubBeforeRemove = nav.addListener?.("beforeRemove", restore);
    return () => {
      unsubFocus?.();
      unsubBlur?.();
      unsubBeforeRemove?.();
      restore();
    };
  }, [navigation]);

  // Register active video controller so InfoScreen can jump to timestamps & insert current position.
  useEffect(() => {
    if (!focused || !owner || item?.kind !== "video") return;
    return registerActiveVideoController({
      itemId: item.id,
      getPositionMs: () => {
        const snap = owner.session.read();
        return snap.target ?? snap.event.positionMs;
      },
      getDurationMs: () => owner.session.read().event.durationMs || item.durationMs || 0,
      seekToMs: (ms) => owner.session.seekToMs(ms),
    });
  }, [focused, owner, item?.id, item?.kind, item?.durationMs]);

  // Hardware keyboard frame stepping (`,` back 1 frame, `.` forward 1 frame) on iPad/Android keyboards.
  useLayoutEffect(() => {
    const host = inputRef.current;
    if (!host || !focused || !owner || item?.kind !== "video") return;
    return setKeyCommandHandler(host, (key) => {
      if (captureOpenRef.current) return;
      if (key === ",") stepVideoFrame(owner.session, -1, itemFpsRef.current);
      else if (key === ".") stepVideoFrame(owner.session, 1, itemFpsRef.current);
    });
  }, [focused, owner, item?.id, item?.kind]);

  // One recognizer set survives page changes. Event callbacks consult the
  // current route so a second fast swipe can never reapply the old index.
  useLayoutEffect(() => {
    const host = inputRef.current;
    const stage = stageRef.current;
    if (!host || !stage || !focused) return;
    let mounted = true;
    let startFocus = ORIGIN;
    const off = pointTap(host,(x,y) => {
      if (mounted && !dragging.current && !pinching.current) tapsRef.current?.tap(x,y);
    });
    setPinchHandler(host, (scale, ended, x, y) => {
      if (!mounted) return;
      tapsRef.current?.cancel();
      if (!pinching.current) {
        if (ended) return;
        closeRating();
        cancelInteraction();
        pinching.current = true;
        startFocus = {x,y};
      }
      const start = position.current;
      const next = focalZoom(start.zoom, scale, { x, y }, start.offset, ended, startFocus);
      if (ended) {
        pinching.current = false;
        changeZoom(next.zoom, next.offset);
        return;
      }
      const offset = constrainPan(next.offset, next.zoom, viewport.current);
      stage.setScale(next.zoom, next.zoom, 1);
      stage.setTranslation(offset.x / next.zoom, offset.y / next.zoom, 0);
    });
    return () => { mounted = false; off(); setPinchHandler(host); tapsRef.current?.cancel(); };
  }, [focused,id,!!item,cancelInteraction,changeZoom,closeRating]);

  if (tapsRef.current === null) {
    const single = () => {
      const next = !chromeVisibleRef.current;
      chromeVisibleRef.current = next;
      liveOwner.current?.session.setChromeHidden(!next);
      liveOwner.current?.session.interact(false);
      setChromeVisible(next);
    };
    tapsRef.current = createTapDisambiguator(single,(x,y) => {
      const size = viewport.current;
      const current = position.current;
      const video = liveOwner.current?.session;
      if (video) {
        if (video.read().legacy || video.read().error) { single(); return; }
        const delta = x < size.width/3 ? -10000 : x > size.width*2/3 ? 10000 : 0;
        if (!delta) video.toggle();
        else if (video.skip(delta)) {
          void triggerHaptic("light");
          setRipple({x,y,label:tr("viewerui.skip_seconds",{seconds:10}),icon:delta < 0 ? "skip-back" : "skip-forward"});
        }
        return;
      }
      const point = {x:x-size.width/2,y:y-size.height/2};
      if (!hitsMedia(point,size,current.zoom,current.offset)) { single(); return; }
      void triggerHaptic("selection");
      const next = doubleTapFocalZoom(current.zoom,current.offset,point,size,DOUBLE_TAP_ZOOM);
      changeZoom(next.zoom,next.offset);
    });
  }

  const gestures = useMemo(() => {
    const tap = new TapGestureRecognizer();
    tap.numberOfTapsRequired = 1;
    tap.onTap = () => tapsRef.current?.tap(viewport.current.width/2,viewport.current.height/2);
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.onPan = (recognizer, view) => {
      const stage = stageRef.current;
      const state = recognizer.state;
      const isTerminal =
        state === GestureRecognizerState.Ended ||
        state === GestureRecognizerState.Cancelled ||
        state === GestureRecognizerState.Failed;
      if (isTerminal) {
        const wasDragging = dragging.current;
        const finishedAxis = axis.current;
        dragging.current = false;
        axis.current = null;
        dragStartPointRef.current = null;
        if (!wasDragging || !stage) return;
        if (finishedAxis === "edge-brightness" || finishedAxis === "edge-volume") {
          const kind: FullscreenEdgeGestureKind = finishedAxis === "edge-brightness" ? "brightness" : "volume";
          const finalVal = kind === "brightness" ? brightnessLevelRef.current : volumeLevelRef.current;
          showEdgeHud(kind, finalVal, false);
          return;
        }
        if (pinching.current || liveOwner.current?.session.scrubbing) {
          liveOwner.current?.session.hold("drag", false);
          applyPosition();
          return;
        }
        const t = recognizer.translation(view);
        const size = viewport.current;
        const { index, count, params, replaceTopWorkspaceFolder, rtl } = currentPage.current;
        const action = state === GestureRecognizerState.Ended
          ? dragAction(finishedAxis, t, recognizer.velocity(view), size, rtl) : "restore";
        if (action === "close") {
          void guardInspector(() => navigation.goBack(), () => {
            liveOwner.current?.session.hold("drag",false);
            applyPosition();
          });
          return;
        }
        if (action === "next" || action === "previous") {
          const direction = action === "next" ? 1 : -1;
          const next = index + direction;
          const nextId = params.ids[next];
          if (nextId) {
            const dx = pageTranslation(t.x, index, count, size.width, rtl);
            void guardInspector(() => {
              incoming.current = { id: nextId, offset: landingOffset(dx, direction, size.width, rtl) };
              navigation.setParams({ index: next });
            }, () => { liveOwner.current?.session.hold("drag",false); applyPosition(); });
            return;
          }
          const folder = next < 0 ? params.previousSet : params.nextSet;
          if (folder) {
            void guardInspector(() => {
              replaceTopWorkspaceFolder(folder);
              navigation.goBack();
            }, () => { liveOwner.current?.session.hold("drag", false); applyPosition(); });
            return;
          }
        }
        liveOwner.current?.session.hold("drag",false);
        if (isReduceMotion()) applyPosition();
        else animation.current = runSpring(stage, "release", applyPosition);
        return;
      }

      if (!stage || pinching.current || liveOwner.current?.session.scrubbing) return;
      const t = recognizer.translation(view);
      if (state === GestureRecognizerState.Began) {
        closeRating();
        cancelInteraction();
        dragging.current = true;
        base.current = position.current.offset;
        dragStartPointRef.current = lastTouchPoint(inputRef.current);
        if (videoFullscreenRef.current && isVideoRef.current) {
          syncEdgeBaselines();
        }
      }
      if (!dragging.current) return;
      const size = viewport.current;
      const pos = position.current;
      const { index, count, rtl } = currentPage.current;
      const prevAxis = axis.current;
      const nextAxis = resolveViewerDragAxis({
        locked: prevAxis,
        translation: t,
        velocity: recognizer.velocity(view),
        zoom: pos.zoom,
        videoFullscreen: videoFullscreenRef.current,
        isVideo: isVideoRef.current,
        pinching: pinching.current,
        scrubbing: Boolean(liveOwner.current?.session.scrubbing),
        startPoint: dragStartPointRef.current,
        stageWidth: size.width,
        stageHeight: size.height,
        topExclude: edgeExcludeRef.current.top,
        bottomExclude: edgeExcludeRef.current.bottom,
      });
      axis.current = nextAxis;
      if (prevAxis === null && (nextAxis === "edge-brightness" || nextAxis === "edge-volume")) {
        tapsRef.current?.cancel();
        edgeStartValueRef.current =
          nextAxis === "edge-brightness" ? brightnessLevelRef.current : volumeLevelRef.current;
      }
      if (nextAxis === "page" || nextAxis === "dismiss") liveOwner.current?.session.hold("drag",true);
      if (state === GestureRecognizerState.Changed || state === GestureRecognizerState.Began) {
        if (nextAxis === "edge-brightness") {
          const next = computeEdgeGestureValue(edgeStartValueRef.current, t.y, size.height);
          brightnessLevelRef.current = next;
          brightnessModifiedRef.current = true;
          void setScreenBrightness(next);
          showEdgeHud("brightness", next, true);
        } else if (nextAxis === "edge-volume") {
          const next = computeEdgeGestureValue(edgeStartValueRef.current, t.y, size.height);
          volumeLevelRef.current = next;
          void setMediaVolume(next).then((ok) => {
            if (!ok) liveOwner.current?.session.setVolume(next);
          });
          showEdgeHud("volume", next, true);
        } else if (nextAxis === "pan") {
          pos.offset = constrainPan({ x: base.current.x + t.x, y: base.current.y + t.y }, pos.zoom, size);
          applyPosition();
        } else if (nextAxis === "page") {
          stage.setTranslation(pageTranslation(t.x, index, count, size.width, rtl), 0, 0);
        } else if (nextAxis === "dismiss") {
          const y = Math.max(0, t.y);
          const scale = isReduceMotion() ? 1 : Math.max(0.88, 1 - y / 1200);
          stage.setScale(scale, scale, 1);
          stage.setTranslation(0, y * 0.85 / scale, 0);
          if (backdropRef.current) backdropRef.current.opacity = Math.max(0.3, 1 - y / size.height);
        }
      }
    };
    return pointTapsAvailable() ? [pan] : [tap,pan];
  }, [cancelInteraction, applyPosition, navigation, closeRating, showEdgeHud, syncEdgeBaselines]);

  const mediaSource = async () => {
    if (item === undefined) return null;
    const source = await store.mediaSource(item.id, "original");
    if (!navigation.isFocused() || currentPage.current.params.ids[currentPage.current.index] !== item.id) return null;
    if (source === null) show(tr("viewerui.pair_to_open_original"));
    return source;
  };
  const share = async () => {
    owner?.session.hold("menu",true);
    try {
      if (item === undefined) return;
      const resolution = await store.shareMediaSource(item, stripLocationOnShare);
      if (!navigation.isFocused() || currentPage.current.params.ids[currentPage.current.index] !== item.id) return;
      if (!resolution.ok) {
        show(resolution.detail || tr(resolution.errorKey));
        return;
      }
      const ok = await presentShareSheet(resolution.source.url, resolution.source.bearerToken, item.name);
      if (!ok) show(tr("viewerui.sharing_unavailable"));
    } finally { if (liveOwner.current === owner) owner?.session.hold("menu",false); }
  };
  const save = async () => {
    const source = await mediaSource();
    if (source === null || item === undefined) return;
    const ok = await saveMediaToPhotos(source.url, source.bearerToken, item.name, item.kind === "video");
    show(tr(ok ? "viewerui.saved_to_photos" : "viewerui.could_not_save_to_photos"));
  };
  const cycleZoom = () => {
    const next = nextZoomStep(zoom);
    void triggerHaptic("selection");
    changeZoom(next);
  };

  // Trash with Undo: the item leaves the paging list at once; Undo restores it in place.
  const moveToTrash = () => void guardInspector(() => {
    if (item === undefined) return;
    const ids = params.ids;
    const at = index;
    const trashedId = item.id;
    if (!store.trashItems([trashedId])) return;
    void triggerHaptic("success");
    const remaining = ids.filter((entry) => entry !== trashedId);
    navigation.setParams({ ids: remaining, index: Math.min(at, Math.max(0, remaining.length - 1)) });
    undo.show(tr("viewerui.moved_to_trash"), () => {
      if (!store.restoreItems([trashedId])) return;
      navigation.setParams({ ids, index: at });
    });
  });

  useEffect(() => { if (!focused) return; setPluginNotifier(show); return () => setPluginNotifier(); }, [show,focused]);
  const pluginActions = item === undefined ? [] : plugins.enabledWith("item-actions").flatMap(plugin =>
    (plugin.itemActions?.(itemRef(item), plugins.settings(plugin.manifest.id), plugins.secretReader(plugin.manifest.id)) ?? []).map(action => ({
      label: action.label,
      icon: "ellipsis" as const,
      onPress: () => void Promise.resolve(action.run()).then(message => { if (message) show(message); }, error => show(error instanceof Error ? error.message : tr("viewerui.action_failed"))),
    })));

  const canEdit = item && item.width && item.height && (store.demoMode || store.libraryStats.imageEditVersion)
    && editAvailability(item.kind,item.ext,store.demoMode || !!store.libraryStats.extendedImageEdits) === "";
  const editImage = () => void guardInspector(() => { if (item && canEdit) navigation.push("Editor",{itemId:item.id}); });
  const folderNames = useMemo(() => folderIndex(store.folders).byId, [store.folders]);
  const itemFolders = useMemo(
    () => (item?.folders ?? []).map((fid) => folderNames.get(fid)).filter((f): f is PhoenixFolder => !!f),
    [item?.folders, folderNames],
  );
  const itemFolderChoices = useMemo(
    () => disambiguateFolderLabels(itemFolders, store.folders),
    [itemFolders, store.folders],
  );
  const jumpFolder = async () => {
    if (itemFolderChoices.choices.length === 0) return;
    const pickedFolder =
      itemFolderChoices.choices.length === 1
        ? itemFolderChoices.choices[0]!.folder
        : (() => undefined)();
    let folder = pickedFolder;
    if (!folder) {
      const picked = await choose(
        tr("viewerui.jump_to_folder"),
        itemFolderChoices.choices.map((entry) => entry.label),
      );
      const matched = picked ? itemFolderChoices.byLabel.get(picked) : undefined;
      folder = matched ? folderNames.get(matched.id) ?? matched : undefined;
    }
    if (folder) void guardInspector(() => jump.folder(folder.id, folder.name));
  };
  const addToBoard = async () => {
    if (!item) return;
    const prep = await store.prepareBoardsForEdit();
    if (!prep.ok) {
      show(prep.message ?? t("boards.connect_to_edit"));
      return;
    }
    const available = prep.boards;
    const createOpt = `+ ${t("boards.new_board")}`;
    const labels = available.map((b, i) => `${i + 1} · ${b.name}`);
    const picked = await choose(t("boards.add_to_board"), [...labels, createOpt]);
    if (!picked) return;
    if (picked === createOpt) {
      const draft = addLibraryItemsToBoard(createEmptyBoard(t("boards.item_board_name", { name: item.name })), [item]);
      const result = await store.saveBoard(draft);
      if (result.ok && result.board) {
        void triggerHaptic("success");
        show(t("boards.added_to", { name: result.board.name }));
      } else {
        show(result.message ?? t("boards.add_failed"));
      }
      return;
    }
    const idx = labels.indexOf(picked);
    const board = available[idx];
    if (!board) return;
    const result = await store.addItemsToBoard(board.id, [item.id]);
    if (result.ok) {
      void triggerHaptic("success");
      show(t("boards.added_to", { name: board.name }));
    } else {
      show(result.message ?? t("boards.add_failed"));
    }
  };
  const favourite = item !== undefined && isFavourite(item);
  const toggleInfo = () => {
    if (item === undefined) return;
    if (infoOpen) {
      void guardInspector(() => {
        if (isWide) saveViewerInfoOpen(false);
        sheet.close();
      });
      return;
    }
    void setSystemBarsHidden(false);
    if (isWide) saveViewerInfoOpen(true);
    sheet.openInfo(item.id);
  };
  const toggleRating = () => {
    owner?.session.interact();
    setRatingAnchor(null);
    setShowRating((open) => !open);
  };
  const toggleRatingAt = (anchor: MenuAnchor) => {
    owner?.session.interact();
    setRatingAnchor(anchor);
    setShowRating((open) => !open);
  };
  const resetThumbState = resetThumbnailAvailability({
    demoMode: store.demoMode,
    online: store.connectionStatus === "connected",
    readOnlyMode: store.readOnlyMode,
    trashed: item?.trashed,
  });
  const actions: ChromeAction[] = item === undefined ? [] : [
    { id: "favourite", label: t(favourite ? "viewerui.remove_favorite" : "viewer.favorite"), icon: favourite ? "heart" : "heart-outline", active: favourite, tint: favourite ? darkroomPalette.heart : undefined, onPress: () => store.toggleFavourite(item.id) },
    { id: "info", label: t(infoOpen ? "viewerui.hide_info" : "viewer.info"), icon: "info", active: infoOpen, prominent: true, onPress: toggleInfo },
    ...(canEdit && frame.safeWidth >= 340 ? [{id:"edit",icon:"crop" as const,label:t("viewer.edit"),onPress:editImage}] : []),
    {
      id: "rate",
      label: item.star > 0 ? t("viewerui.rate_current", { rating: item.star }) : t("viewer.rate"),
      icon: item.star > 0 ? "star-filled" : "star",
      active: showRating,
      tint: item.star > 0 ? darkroomPalette.star : undefined,
      onPress: toggleRating,
      onPressWithAnchor: toggleRatingAt,
    },
    ...(itemFolders.length === 0 ? [] : [{
      id: "folder",
      label: itemFolders.length === 1
        ? `${t("viewerui.jump_to_folder")} · ${itemFolders[0]!.name}`
        : t("viewerui.jump_to_folder"),
      icon: "folder" as const,
      ...(itemFolders.length === 1
        ? { onPress: () => void guardInspector(() => jump.folder(itemFolders[0]!.id, itemFolders[0]!.name)) }
        : {
            onPress: () => void jumpFolder(),
            menu: itemFolderChoices.choices.map(({ folder, label }) => ({
              id: `folder:${folder.id}`,
              label,
              icon: "folder" as const,
              onPress: () => void guardInspector(() => jump.folder(folder.id, folder.name)),
            })),
          }),
    }]),
    {
      id: "more",
      label: t("viewerui.more"),
      icon: "ellipsis",
      menu: [
        ...(itemFolders.length === 0 ? [] : [{
          id: "folder",
          label: itemFolders.length === 1
            ? `${t("viewerui.jump_to_folder")} · ${itemFolders[0]!.name}`
            : t("viewerui.jump_to_folder"),
          icon: "folder" as const,
          onPress: () => void jumpFolder(),
        }]),
        { label: t(item.kind === "video" ? "viewerui.save_video_to_photos" : "viewer.save_to_photos"), icon: "plus", onPress: () => void save() },
        {label:t("viewerui.share_menu"), icon:"share", onPress:() => void share()},
        { label: t("viewerui.strip_gps_on_share"), icon: "lock" as const, active: stripLocationOnShare, onPress: toggleStripLocationOnShare },
        ...(canEdit && frame.safeWidth < 340 ? [{label:t("viewer.edit"),icon:"crop" as const,onPress:editImage}] : []),
        ...(!owner ? [{label:t("viewerui.zoom_to",{zoom:nextZoomStep(zoom)}),icon:"search" as const,onPress:cycleZoom}] : []),
        ...(count > 1 && frame.height >= 600 ? [{label:t(strip?"viewerui.hide_filmstrip":"viewerui.show_filmstrip"),onPress:toggleStrip}] : []),
        { label: t("settings.swipe_rtl"), icon: "flip" as const, active: viewerSwipeRtl, onPress: toggleSwipeRtl },
        {label:t("viewerui.find_similar"),icon:"similar",onPress:()=>void guardInspector(()=>{ store.setColorFamily(null); store.setRefine({omit:item.id}); jump.search(""); })},
        {label:t("boards.add_to_board"),icon:"shape",onPress:()=>void addToBoard()},
        {label:t("viewerui.add_tags"),icon:"tag",onPress:()=>sheet.ensureInfoOpen(item.id)},
        ...(resetThumbState.visible ? [{
          label: t(item.kind === "video" ? "viewerui.restore_original_cover" : "viewerui.reset_thumbnail"),
          icon: "restore" as const,
          disabled: resetThumbBusy || resetThumbState.reason === "offline",
          onPress: () => void runResetThumbnail(false),
        }] : []),
        ...pluginActions,
        { label: t("viewer.move_to_trash"), icon: "trash", destructive: true, onPress: moveToTrash },
      ],
    },
  ];

  const closeCaptureFrame = useCallback(() => {
    setCaptureFrameAtMs(null);
    setCaptureBusy(false);
    liveOwner.current?.session.hold("menu", false);
  }, []);
  useDismissOnNavigate(closeCaptureFrame);
  useLayoutEffect(() => {
    if (captureOpenRef.current) {
      setCaptureFrameAtMs(null);
      setCaptureBusy(false);
      liveOwner.current?.session.hold("menu", false);
    }
  }, [id]);

  const openCaptureFrame = useCallback(() => {
    if (!owner || item?.kind !== "video") return;
    if (store.demoMode || store.connectionStatus !== "connected") {
      show(tr("viewerui.connect_to_capture"));
      return;
    }
    if (store.readOnlyMode) {
      show(readOnlyMessage());
      return;
    }
    const snap = owner.session.read();
    const ms = Math.max(0, Math.round(snap.target ?? snap.event.positionMs));
    closeRating();
    owner.session.hold("menu", true);
    setCaptureFrameAtMs(ms);
  }, [owner, item?.kind, store.demoMode, store.connectionStatus, store.readOnlyMode, closeRating, show]);

  const runCaptureFrame = useCallback(async (mode: CaptureFrameMode) => {
    if (!item || captureFrameAtMs === null || captureBusy) return;
    setCaptureBusy(true);
    try {
      await store.captureVideoFrame?.(item.id, captureFrameAtMs, mode);
      void triggerHaptic("success");
      closeCaptureFrame();
      show(tr(mode === "thumbnail" ? "viewerui.poster_updated" : "viewerui.frame_saved"));
    } catch (err) {
      setCaptureBusy(false);
      void triggerHaptic("error");
      show(err instanceof Error ? err.message : tr("viewerui.could_not_capture_frame"));
    }
  }, [item, captureFrameAtMs, captureBusy, store, closeCaptureFrame, show]);

  const runResetThumbnail = useCallback(async (fromPopover = false) => {
    if (!item || resetThumbBusy || captureBusy) return;
    if (store.demoMode || item.trashed) return;
    if (store.connectionStatus !== "connected") {
      show(tr("error.connect_to_reset_thumbnail"));
      return;
    }
    if (store.readOnlyMode) {
      show(readOnlyMessage());
      return;
    }
    setResetThumbBusy(true);
    if (fromPopover) setCaptureBusy(true);
    try {
      await store.resetItemThumbnail?.(item.id);
      void triggerHaptic("success");
      if (fromPopover) closeCaptureFrame();
      show(tr(item.kind === "video" ? "viewerui.cover_restored" : "viewerui.thumbnail_reset"));
    } catch (err) {
      if (fromPopover) setCaptureBusy(false);
      void triggerHaptic("error");
      show(err instanceof Error ? err.message : tr("viewerui.could_not_reset_thumbnail"));
    } finally {
      setResetThumbBusy(false);
    }
  }, [item, resetThumbBusy, captureBusy, store, closeCaptureFrame, show]);

  const enterVideoFullscreen = useCallback(() => {
    if (item?.kind !== "video") return;
    tapsRef.current?.cancel();
    videoFullscreenRef.current = true;
    chromeVisibleRef.current = false;
    setVideoFullscreen(true);
    setChromeVisible(false);
    closeRating();
    if (infoOpen && !isWide) sheet.close();
    liveOwner.current?.session.setChromeHidden(true);
    liveOwner.current?.session.setFullscreen(true);
    syncEdgeBaselines();
  }, [item?.kind, infoOpen, isWide, sheet, closeRating, syncEdgeBaselines]);

  const exitVideoFullscreen = useCallback(() => {
    tapsRef.current?.cancel();
    videoFullscreenRef.current = false;
    chromeVisibleRef.current = true;
    setVideoFullscreen(false);
    setChromeVisible(true);
    setEdgeHud(null);
    restoreBrightnessIfNeeded();
    liveOwner.current?.session.setChromeHidden(false);
    liveOwner.current?.session.setFullscreen(false);
    liveOwner.current?.session.interact(true);
  }, [restoreBrightnessIfNeeded]);

  const toggleVideoFullscreen = useCallback(() => {
    if (videoFullscreenRef.current) exitVideoFullscreen();
    else enterVideoFullscreen();
  }, [enterVideoFullscreen, exitVideoFullscreen]);

  useLayoutEffect(() => {
    if ((item?.kind !== "video" || videoUnavailable) && videoFullscreenRef.current) {
      videoFullscreenRef.current = false;
      setVideoFullscreen(false);
      setEdgeHud(null);
      restoreBrightnessIfNeeded();
      if (videoUnavailable) {
        chromeVisibleRef.current = true;
        setChromeVisible(true);
        liveOwner.current?.session.setChromeHidden(false);
      }
    }
  }, [item?.kind, videoUnavailable, restoreBrightnessIfNeeded]);

  const prevPresentationRef = useRef({ session: videoSessionId, presentation: videoPresentation });
  useLayoutEffect(() => {
    const prev = prevPresentationRef.current;
    prevPresentationRef.current = { session: videoSessionId, presentation: videoPresentation };
    if (prev.session === videoSessionId && prev.presentation === "pip" && videoPresentation === "inline" && videoFullscreenRef.current) {
      videoFullscreenRef.current = false;
      chromeVisibleRef.current = true;
      setVideoFullscreen(false);
      setChromeVisible(true);
      setEdgeHud(null);
      restoreBrightnessIfNeeded();
      liveOwner.current?.session.setChromeHidden(false);
    }
  }, [videoSessionId, videoPresentation, restoreBrightnessIfNeeded]);

  const speedText = rate + "×";
  const canCaptureVideoFrame = !isAudio && !store.demoMode && store.connectionStatus === "connected" && !store.readOnlyMode;
  const secondaryActions: ChromeAction[] = !owner || videoUnavailable ? [] : [
    {
      id: "mute",
      label: t(muted ? "viewer.unmute" : "viewer.mute"),
      icon: muted ? "muted" : "volume",
      prominent: true,
      onPress: () => toggleVideoMute(owner.session, store as StudioStore),
    },
    {
      id: "loop",
      icon: "loop",
      label: t("video.loop"),
      active: looping,
      onPress: () => toggleVideoLoop(owner.session, store as StudioStore),
    },
    {
      id: "ab-loop",
      icon: "loop",
      label: abLoopLabel(abLoop),
      text: abLoopText(abLoop),
      active: abLoop.startMs !== null,
      tint: abLoop.startMs !== null ? darkroomPalette.accent : undefined,
      disabled: !canAbLoopVideo,
      onPress: () => { cycleVideoAbLoop(owner.session); },
    },
    ...(isAwaitingAbLoopEnd(abLoop) ? [{
      id: "ab-loop-cancel",
      icon: "xmark" as const,
      label: t("video.cancel_point_a"),
      onPress: () => { cancelVideoAbLoop(owner.session); },
    }] : []),
    ...(!isAudio ? [{
      id: "capture-frame",
      icon: "camera" as const,
      label: t(canCaptureVideoFrame ? "video.capture_frame" : "video.capture_frame_unavailable"),
      disabled: !canCaptureVideoFrame,
      onPress: openCaptureFrame,
    }] : []),
    {
      id: "speed",
      label: t("video.playback_speed") + " · " + speedText,
      icon: "clock",
      text: speedText,
      tint: rate !== 1 ? darkroomPalette.accent : undefined,
      onPress: () => void pickVideoRate(owner.session, store as StudioStore),
      menu: VIDEO_RATES.map((r) => ({
        label: r + "×",
        active: rate === r,
        onPress: () => setVideoRate(owner.session, store as StudioStore, r, false),
      })),
    },
    ...(pluginHud ? [{
      id: "devices",
      label: t("video.devices") + " · " + pluginHud.status,
      icon: "sliders" as const,
      onPress: () => void openVideoDevices(owner),
    }] : []),
    ...(!isAudio && canPip ? [{
      id: "pip",
      label: t("viewer.pip"),
      icon: "pip" as const,
      onPress: () => owner.session.command({ op: "pip", value: true }),
    }] : []),
    ...(!isAudio ? [{
      id: "fullscreen",
      label: t("viewer.fullscreen"),
      icon: "fullscreen" as const,
      onPress: enterVideoFullscreen,
    }] : []),
  ];

  const globalOrdinal = (params.windowStart ?? 0) + index + 1;
  const globalTotal = params.total ?? ((params.windowStart ?? 0) + count);

  const hideTitle = infoOpen && !isWide;
  const viewerChromeVisible = chromeVisible && !videoFullscreen;
  const chrome = useScreenChrome({
    title: hideTitle ? undefined : item?.name,
    tone: "dark",
    scopeKey: id,
    subtitle: !hideTitle && item && globalTotal > 1 ? t("count.of_total", { current: formatCount(globalOrdinal), total: formatCount(globalTotal) }) : undefined,
    onTitlePress: !hideTitle && item && canShowStrip ? toggleStrip : undefined,
    filmstripVisible: strip,
    back: true,
    hasHistory: videoFullscreen || captureFrameAtMs !== null,
    actions,
    secondaryActions,
    onMenuOpenChange: setChromeMenuOpen,
    hidden: !viewerChromeVisible,
    sections: false,
    search: false,
    sidebar: false,
    fullBleed: true,
    onDismissInfo: () => { if (isWide) saveViewerInfoOpen(false); },
    onBack: () => {
      if (captureOpenRef.current) {
        if (!captureBusyRef.current) closeCaptureFrame();
        return;
      }
      if (videoFullscreenRef.current) {
        exitVideoFullscreen();
        return;
      }
      void guardInspector(() => navigation.goBack());
    },
  });

  const filmstripEntries = useMemo(() => {
    if (!strip || !chromeVisible) return [];
    const start = Math.max(0, index - FILMSTRIP_REACH);
    const entries = params.ids
      .slice(start, Math.min(count, index + FILMSTRIP_REACH + 1))
      .map((fid, offset) => ({
        index: start + offset,
        item: store.getItem(fid),
      }))
      .filter(
        (entry): entry is { readonly index: number; readonly item: NonNullable<ReturnType<typeof store.getItem>> } =>
          entry.item !== undefined,
      );
    return viewerSwipeRtl ? entries.reverse() : entries;
  }, [strip, chromeVisible, params.ids, index, count, store.getItem, store.items, store.folderLockRevision, viewerSwipeRtl]);

  return (
    <AppFrame chrome={chrome}>
      {item === undefined ? (
        <View layout={{ flex: 1 }}>
          <EmptyState title={t(count === 0 ? "viewerui.moved_to_trash" : "viewerui.item_unavailable")} detail={t(count === 0 ? "viewerui.moved_to_trash_detail" : "viewerui.item_unavailable_detail")} />
        </View>
      ) : (
        <Stage
          item={item}
          prevItem={prevItem}
          nextItem={nextItem}
          onStageSize={onStageSize}
          zoomed={zoom > 1}
          toggleStrip={toggleStrip}
          count={count}
          globalOrdinal={globalOrdinal}
          globalTotal={globalTotal}
          filmstrip={filmstripEntries}
          swipeRtl={viewerSwipeRtl}
          previousSet={index === 0 ? params.previousSet : undefined}
          nextSet={index === count - 1 ? params.nextSet : undefined}
          openSet={folder => void guardInspector(() => {
            replaceTopWorkspaceFolder(folder);
            navigation.goBack();
          })}
          activeIndex={index}
          onJump={(targetIndex) => {
            if (targetIndex === index) return;
            void triggerHaptic("selection");
            tapsRef.current?.cancel();
            void guardInspector(() => navigation.setParams({ index: targetIndex }));
          }}
          inputRef={inputRef}
          owner={owner}
          focused={focused}
          ripple={ripple}
          stageRef={stageRef}
          backdropRef={backdropRef}
          gestures={gestures}
          chromeVisible={chromeVisible}
          videoFullscreen={videoFullscreen}
          onToggleFullscreen={toggleVideoFullscreen}
          onCaptureFrame={openCaptureFrame}
          captureFrameAtMs={captureFrameAtMs}
          captureBusy={captureBusy}
          resetThumbBusy={resetThumbBusy}
          onRunCaptureFrame={(mode) => void runCaptureFrame(mode)}
          onResetCover={() => void runResetThumbnail(true)}
          onCloseCaptureFrame={closeCaptureFrame}
          edgeHud={edgeHud}
          videoThumbHidden={videoThumbHidden}
          chromeMenuOpen={chromeMenuOpen}
          strip={strip} closeStrip={()=>setStrip(false)}
          favourite={favourite}
          onToggleFavourite={() => {
            void triggerHaptic("selection");
            store.toggleFavourite(item.id);
          }}
          onRate={(star) => {
            void triggerHaptic("selection");
            store.updateItem(item.id,{star});
            closeRating();
          }}
          showRating={showRating && !videoFullscreen}
          ratingAnchor={ratingAnchor}
          onToggleRating={() => {
            void triggerHaptic("selection");
            toggleRating();
          }}
          onCloseRating={closeRating}
          onPrefetchThumb={prefetchThumb}
          infoOpen={infoOpen}
          onOpenInfo={toggleInfo}
          onShare={() => void share()}
          onPlay={() => void play()}
        />
      )}
      {toast}
      {undo.toast}
    </AppFrame>
  );

  async function play() {
    const source = await mediaSource();
    if (source === null || item === undefined) return;
    // Enabled overlay plugins follow the player; a failing plugin never blocks playback.
    const ok = await playerHost.play(itemRef(item), source.url.startsWith("file:"),
      () => presentVideoPlayer(source.url, source.bearerToken, item.name));
    if (!ok) show(tr("viewerui.playback_needs_app"));
  }
}

interface StageProps {
  readonly onStageSize: (size: StageSize) => void;
  readonly zoomed: boolean;
  readonly toggleStrip: () => void;
  readonly count: number;
  readonly globalOrdinal: number;
  readonly globalTotal: number;
  readonly previousSet?: ViewerParams["previousSet"];
  readonly nextSet?: ViewerParams["nextSet"];
  readonly openSet: (folder: NonNullable<ViewerParams["nextSet"]>) => void;
  readonly item: NonNullable<ReturnType<ReturnType<typeof usePhoenix>["getItem"]>>;
  readonly prevItem: ReturnType<ReturnType<typeof usePhoenix>["getItem"]>;
  readonly nextItem: ReturnType<ReturnType<typeof usePhoenix>["getItem"]>;
  readonly filmstrip: readonly { readonly index: number; readonly item: NonNullable<ReturnType<ReturnType<typeof usePhoenix>["getItem"]>> }[];
  readonly swipeRtl: boolean;
  readonly activeIndex: number;
  readonly onJump: (index: number) => void;
  readonly inputRef: React.RefObject<ViewRef | null>;
  readonly focused:boolean;
  readonly owner?:VideoOwner;
  readonly ripple?:{x:number;y:number;label:string;icon:"skip-back"|"skip-forward"};
  readonly stageRef: React.RefObject<ViewRef | null>;
  readonly backdropRef: React.RefObject<ViewRef | null>;
  readonly gestures: ViewProps["gestureRecognizers"];
  readonly chromeVisible: boolean;
  readonly videoFullscreen: boolean;
  readonly onToggleFullscreen: () => void;
  readonly onCaptureFrame: () => void;
  readonly captureFrameAtMs: number | null;
  readonly captureBusy: boolean;
  readonly resetThumbBusy: boolean;
  readonly onRunCaptureFrame: (mode: CaptureFrameMode) => void;
  readonly onResetCover: () => void;
  readonly onCloseCaptureFrame: () => void;
  readonly edgeHud: { readonly kind: FullscreenEdgeGestureKind; readonly value: number } | null;
  readonly videoThumbHidden: boolean;
  readonly chromeMenuOpen: boolean;
  readonly strip: boolean; readonly closeStrip:()=>void;
  readonly favourite: boolean;
  readonly onToggleFavourite: () => void;
  /** 1..5, or 0 to clear. */
  readonly onRate: (star: number) => void;
  readonly showRating: boolean;
  readonly ratingAnchor: MenuAnchor | null;
  readonly onToggleRating: () => void;
  readonly onCloseRating: () => void;
  readonly onPrefetchThumb: (id: string) => void;
  readonly infoOpen: boolean;
  readonly onOpenInfo: () => void;
  readonly onShare: () => void;
  readonly onPlay: () => void;
}

/**
 * The three slides keep their media identity when the focused index changes.
 */
function Stage({ owner, focused, ripple, inputRef, item, onStageSize, zoomed, toggleStrip, count, globalOrdinal, globalTotal, previousSet, nextSet, openSet, prevItem, nextItem, filmstrip, swipeRtl, activeIndex, onJump, stageRef, backdropRef, gestures, chromeVisible, videoFullscreen, onToggleFullscreen, onCaptureFrame, captureFrameAtMs, captureBusy, resetThumbBusy, onRunCaptureFrame, onResetCover, onCloseCaptureFrame, edgeHud, videoThumbHidden, chromeMenuOpen, strip, closeStrip, favourite, onToggleFavourite, onRate, showRating, ratingAnchor, onToggleRating, onCloseRating, onPrefetchThumb, infoOpen, onOpenInfo, onShare, onPlay }: StageProps) {
  const { palette } = useTheme();
  const store = usePhoenix();
  const t = useT();
  const [panel, setPanel] = useState<"tags"|null>(null);
  const [animPaused, setAnimPaused] = useState(false);
  const [animReplayKey, setAnimReplayKey] = useState(0);
  const [stageComments, setStageComments] = useState<readonly ItemComment[]>([]);
  const [selectedCommentId, setSelectedCommentId] = useState<string | null>(null);
  const stageCommentItemRef = useRef<string | null>(null);
  const { loadComments, commentsRevision } = store;
  useDismissOnNavigate(() => setPanel(null));
  useLayoutEffect(() => { setPanel(null); }, [item.id, chromeVisible]);
  useLayoutEffect(() => {
    setAnimPaused(false);
    setAnimReplayKey(0);
  }, [item.id]);
  useEffect(() => {
    let alive = true;
    if (stageCommentItemRef.current !== item.id) {
      stageCommentItemRef.current = item.id;
      setSelectedCommentId(null);
    }
    void loadComments(item.id).then((list) => {
      if (alive) setStageComments(list);
    }).catch(() => {
      if (alive) setStageComments([]);
    });
    return () => { alive = false; };
  }, [item.id, loadComments, commentsRevision]);
  const toggle=(p:"tags")=>{closeStrip();setPanel(panel===p ? null : p);};
  const [attempt,retry] = useState(0);
  const key = "tags/recent/"+(store.demoMode?"sample":store.serverUrl);
  const tags = useMemo(()=>{
    let recent:string[]=[];
    try { const data=JSON.parse(storage.getString(key)??"[]"); if(Array.isArray(data)) recent=data.filter(v=>typeof v==="string"); } catch {}
    return [...new Set([...recent,...store.items.slice(0,40).flatMap(i=>i.tags)])].filter(t=>!item.tags.includes(t)).slice(0,12);
  },[key,item,store.items]);
  const frame = useFrameInfo();
  const insets = useSafeAreaInsets();
  const sheet = useActiveSheet();
  const route = useRoute();
  // The inspector sits at the right edge of the AppFrame content rect, which stops short of a
  // full-bleed viewer's window (the Duo rail strip): measure from the rect, not the window.
  const measured = (frame as {inspectorWidth?:number}).inspectorWidth;
  const viewerChromeVisible = chromeVisible && !videoFullscreen;
  const inspector = sheet?.routeKey === route.key && sheet.kind === "info" && viewerChromeVisible ? measured ?? inspectorWidth(frame.contentW) : 0;
  const wideDocked = sheet?.routeKey === route.key && sheet.kind === "info" && frame.metrics.windowClass === "wide";
  const sheets = useSheet();
  useLayoutEffect(() => { owner?.session.pinChrome(inspector > 0 || chromeMenuOpen || showRating); }, [owner, inspector, chromeMenuOpen, showRating]);
  const ownSheet = sheet?.routeKey === route.key;
  const modal = ownSheet && !wideDocked;
  const accessoriesVisible = chromeVisible && !modal;
  const videoScrubbing = useSyncExternalStore(owner?.session.subscribe ?? noVideoSubscription,
    () => !!owner?.session.read().scrubbing);
  const ratingObscured = showRating && videoScrubbing;
  useEffect(() => {
    if (measured === undefined && inspector && sheet?.kind === "info" && sheet.itemId !== item.id) sheets.ensureInfoOpen(item.id);
  },[measured,inspector,item.id,sheet,sheets]);
  const { inset, mediaWidth, mediaCenterX, chromeWidth, chromeCenterX } = viewerStageGeometry({
    windowWidth: frame.width,
    contentX: frame.contentX,
    contentW: frame.contentW,
    safeLeft: insets.left,
    safeRight: insets.right,
    inspectorWidth: inspector,
    hasMeasuredInspector: Boolean(measured),
  });
  const dock = Math.min(inset ? 284 : 340, chromeWidth - 32);
  const dockButton = dock < 304 ? compactActionSize : actionSize;
  const adjacent=nextSet??previousSet;
  const folder=adjacent && folderIndex(store.folders).byId.get(adjacent.folderId);
  const cover=folder?.coverItemId ? store.getItem(folder.coverItemId) : undefined;
  const stageHeight = frame.height;
  const slideStride = mediaWidth + SLIDE_GAP;
  const aspect = slideAspect(item);
  useLayoutEffect(() => { onStageSize({ width: mediaWidth, height: stageHeight, aspect }); }, [mediaWidth, stageHeight, aspect, onStageSize]);

  const isVideo = item.kind === "video";
  const isAudio = isAudioItem(item);
  const isPdf = isPdfItem(item);
  const isAnimated = item.kind === "animated_image";
  const rippleRef = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    const view = rippleRef.current;
    if (!ripple || !view || isReduceMotion()) return;
    view.opacity = 1;
    view.setScale(0.72,0.72,1);
    const animation = runTiming(view,220,()=>{
      view.setScale(1.12,1.12,1);
      view.opacity = 0;
    });
    return () => { try { animation?.stopAnimation(true); } catch { /* detached */ } };
  },[ripple]);
  const isRailMode = frame.mode === "rail";
  const stripObscured = isRailMode && videoScrubbing;
  // Latch the visible top and bottom safe-area insets per window size so hiding system bars
  // never makes the floating title pill or bottom dock jump vertically during fade-out or fade-in.
  const stableInsetsRef = useRef({ key: "", top: insets.top, bottom: insets.bottom });
  const sizeKey = frame.width + "x" + frame.height;
  if (stableInsetsRef.current.key !== sizeKey) {
    stableInsetsRef.current = { key: sizeKey, top: insets.top, bottom: insets.bottom };
  } else {
    if (chromeVisible && insets.top > 0) stableInsetsRef.current.top = insets.top;
    if (chromeVisible && !videoFullscreen && insets.bottom > 0) stableInsetsRef.current.bottom = insets.bottom;
  }
  const stableTopInset = insets.top > 0 ? insets.top : chromeVisible ? 0 : stableInsetsRef.current.top;
  const stableBottomInset = resolveStableBottomInset({
    liveBottom: insets.bottom,
    latchedBottom: stableInsetsRef.current.bottom,
    videoFullscreen,
  });
  const bottom = viewerBottomDockMargin(stableBottomInset, Platform.OS === "ios");
  const topBarY = stableTopInset + TOP_BAR_GAP;
  const canShowStrip = count > 1 && stageHeight >= 600;
  const titleMaxWidth = Math.min(280, chromeWidth - 32);
  const bottomDockW = Math.min(chromeWidth - 32, 620);
  const bottomDockLeft = chromeCenterX - bottomDockW / 2;
  const ratingLayoutRef = useRef(`${frame.width}x${frame.height}:${frame.mode}`);
  useLayoutEffect(() => {
    const next = `${frame.width}x${frame.height}:${frame.mode}`;
    if (ratingLayoutRef.current !== next) {
      ratingLayoutRef.current = next;
      onCloseRating();
    }
  }, [frame.width, frame.height, frame.mode, onCloseRating]);
  const hasStrip = !videoFullscreen && strip && filmstrip.length > 1;
  const hasAccessories = !!owner || isAnimated || (!isRailMode && showRating) || hasStrip || !isRailMode;
  const effectiveRatingAnchor: MenuAnchor | null = isRailMode
    ? ratingAnchor ?? {
        side: frame.metrics.railEdge ?? "right",
        inset: (frame.metrics.railEdge === "left" ? insets.left : insets.right) + 8,
        y: Math.round(frame.height * 0.42),
        align: "top",
      }
    : null;
  // Bleed the gradient under the rail even when the chrome axis is asymmetric.
  const gradientInset = bottomDockW / 2 - Math.max(chromeCenterX, mediaWidth - chromeCenterX);
  return (
    <View layout={{flex:1}} style={{background:"#000000"}}>
    <View layout={{ flex: 1, marginRight: inset, overflow: "hidden" }}>
      <View ref={backdropRef} isUserInteractionEnabled={false}
        layout={{ position:"absolute",top:0,left:0,right:0,bottom:0 }}
        style={{background:"#000000"}} />
      <View
        layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0, overflow: "hidden", justifyContent: "flex-start", alignItems: "center" }}
        ref={inputRef}
        gestureRecognizers={gestures}
      >
        <View ref={stageRef} layout={{ width: mediaWidth, height: stageHeight }}>
          {prevItem ? <Slide key={prevItem.id} item={prevItem} left={swipeRtl ? slideStride : -slideStride} width={mediaWidth} height={stageHeight} /> : null}
          <Slide key={item.id} item={item} zoomed={zoomed} left={0} width={mediaWidth} height={stageHeight} paused={animPaused} replayKey={animReplayKey} hideThumb={isVideo && videoThumbHidden}>
            {isAudio ? <InlineAudioStage item={item} owner={owner} width={mediaWidth} height={stageHeight} /> : null}
            {isPdf ? <InlinePdfStage item={item} width={mediaWidth} height={stageHeight} chromeVisible={accessoriesVisible} bottomOffset={bottom + (isRailMode ? 12 : 68) + (hasStrip ? 64 : 0) + (!isRailMode && showRating ? 48 : 0) + (!isRailMode && panel === "tags" ? 54 : 0)} /> : null}
            {owner ? <InlineVideoStage owner={owner} item={item} focused={focused} modal={modal} attempt={attempt} fullscreen={videoFullscreen}/> : null}
            {!owner && !zoomed && chromeVisible ? stageComments.map((comment) => {
              const box = projectRegionBox(comment, item.width, item.height, mediaWidth, stageHeight);
              if (!box) return null;
              const active = selectedCommentId === comment.id;
              const callout = active
                ? layoutRegionCallout(box, mediaWidth, stageHeight, {
                    topMargin: topBarY + 52,
                    bottomMargin: bottom + 80,
                  })
                : null;
              return (
                <Tap
                  key={comment.id}
                  label={t("viewerui.comment_label", { comment: comment.annotation })}
                  onTap={() => setSelectedCommentId(active ? null : comment.id)}
                  layout={{ position: "absolute", left: box.left, top: box.top, width: box.width, height: box.height }}
                  style={{ cornerRadius: 6, background: active ? "rgba(255,214,10,0.34)" : "rgba(255,214,10,0.16)" }}
                >
                  {callout ? (
                    <View layout={{
                      position: "absolute",
                      left: callout.left,
                      ...(callout.bottom !== undefined ? { bottom: callout.bottom } : { top: callout.top ?? box.height + 4 }),
                      paddingHorizontal: 8,
                      paddingVertical: 4,
                      maxWidth: callout.maxWidth,
                    }}
                      style={{ cornerRadius: 8, background: "rgba(0,0,0,0.82)" }}>
                      <Label role="meta" weight={600} color={palette.onScrim}>{commentBadgeText(comment)}</Label>
                      <Label role="meta" color={palette.onScrim}>{comment.annotation}</Label>
                    </View>
                  ) : null}
                </Tap>
              );
            }) : null}
          </Slide>
          {nextItem ? <Slide key={nextItem.id} item={nextItem} left={swipeRtl ? -slideStride : slideStride} width={mediaWidth} height={stageHeight} /> : null}
        </View>
      </View>
      {owner && chromeVisible && !modal ? (
        <View isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }}
          style={{ background: "rgba(0,0,0,0.18)" }} />
      ) : null}
      {stableTopInset > 0 && !videoFullscreen ? (
        <AnimatedVisibility visible={chromeVisible} durationMs={180} isUserInteractionEnabled={false}
          layout={{position:"absolute",top:0,left:0,right:0,height:stableTopInset+14}}>
          <View layout={{flex:1}} style={{background:{type:"linear-gradient",colors:["rgba(0,0,0,0.34)","rgba(0,0,0,0)"],start:{x:0,y:0},end:{x:0,y:1}}}}/>
        </AnimatedVisibility>
      ) : null}
      {isRailMode && !videoFullscreen ? (
        <AnimatedVisibility
          visible={accessoriesVisible}
          isUserInteractionEnabled={accessoriesVisible && canShowStrip}
          durationMs={chromeVisible ? 180 : 140}
          layout={{
            position: "absolute",
            top: topBarY,
            left: Math.round(chromeCenterX - titleMaxWidth / 2),
            width: titleMaxWidth,
            alignItems: "center",
          }}
        >
          <ViewerTitle
            name={item.name}
            ordinal={globalTotal > 1 ? t("count.of_total", { current: formatCount(globalOrdinal), total: formatCount(globalTotal) }) : undefined}
            maxWidth={titleMaxWidth}
            compact={stageHeight < 600}
            strip={strip}
            onToggle={canShowStrip ? toggleStrip : undefined}
          />
        </AnimatedVisibility>
      ) : null}
      {owner ? <VideoCenterOverlay owner={owner} chromeVisible={accessoriesVisible} centerX={mediaCenterX} stageHeight={stageHeight} onRetry={() => retry((n) => n + 1)} /> : null}
      {!isVideo && !isAudio && !isPdf && adjacent && folder && !panel && !strip && !zoomed && !showRating ? (
        <AnimatedVisibility visible={accessoriesVisible} durationMs={180}
          layout={{position:"absolute",left:chromeCenterX-dock/2,bottom:bottom+(isRailMode?62:116)}}>
          <GlassSurface dark radius={18} interactive onTap={() => openSet(adjacent)}
            layout={{height:64,width:dock,paddingHorizontal:10,flexDirection:"row",alignItems:"center"}}>
            {cover?<View layout={{width:42,marginRight:10}}><Thumb item={cover} height={44} cornerRadius={8} badges={false}/></View>:null}
            <View layout={{flex:1}}>
              <Label role="meta" color={palette.onScrim}>{t(nextSet?"viewerui.next_folder":"viewerui.previous_folder")+" · "+t("count.files",{count:formatCount(folder.recursiveItemCount)})}</Label>
              <Label role="body" weight={600} oneLine color={palette.onScrim}>{folder.name}</Label>
            </View>
            <SvgIcon name={nextSet ? (swipeRtl ? "chevron-left" : "chevron-right") : (swipeRtl ? "chevron-right" : "chevron-left")} size={16} color={palette.onScrim}/>
          </GlassSurface>
        </AnimatedVisibility>
      ) : null}
      {videoFullscreen && edgeHud ? (
        <View
          isUserInteractionEnabled={false}
          layout={{
            position: "absolute",
            top: Math.max(24, stableTopInset + 18),
            left: 0,
            right: 0,
            alignItems: "center",
          }}
        >
          <GlassSurface
            dark
            radius={18}
            tint={rgba(12, 12, 16, 0.72)}
            layout={{ height: 36, paddingHorizontal: 14, flexDirection: "row", alignItems: "center", gap: 10 }}
          >
            <SvgIcon
              name={edgeHud.kind === "brightness" ? "sun" : edgeHud.value <= 0.01 ? "muted" : "volume"}
              color={palette.onScrim}
              size={18}
            />
            <View
              layout={{ width: 76, height: 4, overflow: "hidden" }}
              style={{ cornerRadius: 2, background: "rgba(255,255,255,0.24)" }}
            >
              <View
                layout={{ width: Math.round(edgeHud.value * 76), height: 4 }}
                style={{ cornerRadius: 2, background: "#FFFFFF" }}
              />
            </View>
            <NumericLabel color={palette.onScrim} width={36}>{formatEdgeHudPercent(edgeHud.value)}</NumericLabel>
          </GlassSurface>
        </View>
      ) : null}
      {ripple ? <View ref={rippleRef} isUserInteractionEnabled={false}
        layout={{position:"absolute",top:Math.max(12,Math.min(stageHeight-64,ripple.y-26)),left:Math.max(12,Math.min(mediaWidth-104,ripple.x-46))}}>
        <GlassSurface dark radius={24} layout={{height:48,paddingHorizontal:16,flexDirection:"row",alignItems:"center",gap:6}}>
          <SvgIcon name={ripple.icon} size={20} color={palette.onScrim}/>
          <Label role="body" weight={600} oneLine color={palette.onScrim}>{ripple.label}</Label>
        </GlassSurface>
      </View> : null}
      <AnimatedVisibility
        visible={accessoriesVisible && hasAccessories}
        isUserInteractionEnabled={accessoriesVisible && hasAccessories}
        durationMs={chromeVisible ? 180 : 140}
        layout={{
          position: "absolute", width: bottomDockW, left: bottomDockLeft, bottom,
          alignItems: "center", gap: 8,
        }}
      >
        <View isUserInteractionEnabled={false}
          layout={{ position: "absolute", top: -32, bottom: -bottom, left: gradientInset, right: gradientInset }}
          style={{ background: { type: "linear-gradient", colors: ["rgba(0,0,0,0)", "rgba(0,0,0,0.52)"], start: { x: 0, y: 0 }, end: { x: 0, y: 1 } } }} />
        {hasStrip ? (
          <View isUserInteractionEnabled={!stripObscured} layout={{ alignItems: "center" }} style={{ opacity: stripObscured ? 0 : 1 }}>
            <Filmstrip
              entries={filmstrip}
              activeIndex={activeIndex}
              maxWidth={Math.min(560, bottomDockW)}
              onJump={onJump}
              onPrefetchThumb={onPrefetchThumb}
            />
          </View>
        ) : null}
        {!isRailMode && showRating ? (
          <View isUserInteractionEnabled={!ratingObscured} style={{ opacity: ratingObscured ? 0 : 1 }}>
            <RatingScrubber dark rating={item.star} onRate={onRate} />
          </View>
        ) : null}
        {owner ? <VideoTransport owner={owner} itemId={item.id} mediaAspect={aspect} fps={item.fps}
          width={bottomDockW} showRating={!isRailMode && showRating}
          hideUtilities={isRailMode && !videoFullscreen} fullscreen={videoFullscreen} allowFullscreen={!isAudio}
          onToggleFullscreen={onToggleFullscreen}
          onCaptureFrame={!isAudio ? onCaptureFrame : undefined}
          onPlay={onPlay} onInfo={onOpenInfo} onRetry={()=>retry(n=>n+1)} onShare={onShare}
          onNext={nextItem ? ()=>onJump(activeIndex+1) : undefined}/> : <>
        {isAnimated ? (
          <AnimatedControlsPill
            ext={item.ext}
            paused={animPaused}
            onTogglePause={() => setAnimPaused((p) => !p)}
            onRestart={() => {
              setAnimPaused(false);
              setAnimReplayKey((k) => k + 1);
            }}
          />
        ) : null}
        {!isRailMode && panel==="tags" ? <GlassSurface dark radius={22} layout={{width:dock,height:46}}>
          <HScroll paddingHorizontal={10}>
            {tags.map(tag=><Tap key={tag} onTap={()=>{
              if (store.addTag(item.id,tag)) storage.set(key,JSON.stringify([tag,...tags.filter(t=>t!==tag)].slice(0,8)));
            }} layout={{height:44,paddingHorizontal:10,justifyContent:"center"}}>
              <Label role="meta" color={palette.onScrim}>{"+ "+tag}</Label>
            </Tap>)}
            <Tap onTap={onOpenInfo} layout={{height:44,paddingHorizontal:12,justifyContent:"center"}}><Label role="meta" color={palette.onScrim}>{t("viewerui.more_tags")}</Label></Tap>
          </HScroll>
        </GlassSurface> : null}
        {!isRailMode ? <GlassSurface dark radius={26} interactive
          layout={{flexDirection:"row",height:52,width:dock,paddingHorizontal:8,alignItems:"center",justifyContent:"space-around"}}>
          {!inset ? <Tap pulse label={t(favourite?"viewerui.unfavorite":"viewer.favorite")} selected={favourite} onTap={onToggleFavourite} layout={dockButton}>
            <SvgIcon name={favourite?"heart":"heart-outline"} color={favourite?darkroomPalette.heart:palette.onScrim} size={23}/>
          </Tap> : null}
          {count > 1 && stageHeight >= 600 ? <Tap label={t("viewer.filmstrip")} selected={strip} onTap={toggleStrip} layout={dockButton}>
            <SvgIcon name="grid" color={strip?darkroomPalette.accent:palette.onScrim} size={22}/>
          </Tap> : null}
          <Tap label={item.star > 0 ? t("viewerui.rate_current", { rating: item.star }) : t("viewer.rate")} selected={showRating} onTap={onToggleRating} layout={dockButton}>
            <SvgIcon name={item.star > 0 ? "star-filled" : "star"} color={item.star > 0 ? darkroomPalette.star : palette.onScrim} size={22}/>
          </Tap>
          <Tap label={t("viewerui.quick_tags")} onTap={()=>toggle("tags")} layout={dockButton}>
            <SvgIcon name="tag" color={panel==="tags"?darkroomPalette.accent:palette.onScrim} size={22}/>
          </Tap>
          <Tap pulse label={t(infoOpen?"viewerui.hide_file_information":"viewerui.file_information")} selected={infoOpen} onTap={onOpenInfo} layout={dockButton}>
            <SvgIcon name="info" color={infoOpen?darkroomPalette.accent:palette.onScrim} size={23}/>
          </Tap>
          <Tap pulse label={t("viewer.share")} onTap={onShare} layout={dockButton}><SvgIcon name="share" color={palette.onScrim} size={22}/></Tap>
        </GlassSurface>:null}
        </>}
      </AnimatedVisibility>
      {isRailMode && effectiveRatingAnchor !== null ? (
        <RailRatingPopover
          show={showRating && accessoriesVisible && !videoFullscreen && !ratingObscured}
          anchor={effectiveRatingAnchor}
          rating={item.star}
          windowWidth={frame.width}
          windowHeight={frame.height}
          safeLeft={insets.left}
          safeRight={insets.right}
          safeTop={insets.top}
          safeBottom={insets.bottom}
          onRate={onRate}
          onClose={onCloseRating}
        />
      ) : null}
      <CaptureFramePopover
        show={captureFrameAtMs !== null}
        positionMs={captureFrameAtMs ?? 0}
        busy={captureBusy}
        resetting={resetThumbBusy}
        windowWidth={frame.width}
        windowHeight={frame.height}
        safeBottom={bottom}
        onPick={onRunCaptureFrame}
        onResetCover={onResetCover}
        onClose={onCloseCaptureFrame}
      />
    </View>
    </View>
  );
}

function CaptureFramePopover({
  show,
  positionMs,
  busy,
  resetting,
  windowWidth,
  windowHeight,
  safeBottom,
  onPick,
  onResetCover,
  onClose,
}: {
  readonly show: boolean;
  readonly positionMs: number;
  readonly busy: boolean;
  readonly resetting: boolean;
  readonly windowWidth: number;
  readonly windowHeight: number;
  readonly safeBottom: number;
  readonly onPick: (mode: CaptureFrameMode) => void;
  readonly onResetCover: () => void;
  readonly onClose: () => void;
}) {
  const t = useT();
  const [portalMounted, setPortalMounted] = useState(show);
  const lastMsRef = useRef(positionMs);
  if (show) lastMsRef.current = positionMs;
  useEffect(() => {
    if (show) {
      setPortalMounted(true);
      return;
    }
    if (isReduceMotion()) {
      setPortalMounted(false);
      return;
    }
    const timer = setTimeout(() => setPortalMounted(false), 140);
    return () => clearTimeout(timer);
  }, [show]);

  const cardW = Math.min(320, Math.max(240, windowWidth - 32));
  const displayMs = show ? positionMs : lastMsRef.current;

  return (
    <FrameOverlayPortal active={show || portalMounted}>
      <AnimatedPresence
        show={show}
        modal
        from="fade"
        preset="snap"
        exitMs={125}
        layout={{ position: "absolute", left: 0, top: 0, width: windowWidth, height: windowHeight }}
      >
        <Tap
          label={t("viewerui.dismiss_capture_menu")}
          disabled={busy}
          onTap={onClose}
          layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
          style={{ background: "rgba(0, 0, 0, 0.36)" }}
        >
          <View />
        </Tap>
        <AnimatedPresence
          show={show}
          from="sheet"
          preset="snap"
          exitMs={120}
          layout={{
            position: "absolute",
            left: Math.round((windowWidth - cardW) / 2),
            bottom: safeBottom + 64,
            width: cardW,
          }}
        >
          <GlassSurface
            dark
            variant="sheet"
            radius={22}
            tint={rgba(20, 20, 24, 0.86)}
            layout={{ width: cardW, overflow: "hidden" }}
          >
            <SolidControls value={true}>
              <View layout={{ paddingHorizontal: 16, paddingTop: 14, paddingBottom: 10, flexDirection: "row", alignItems: "center", justifyContent: "space-between" }}>
                <Label role="meta" weight={600} oneLine color={rgba(255, 255, 255, 0.72)}>
                  {busy ? t(resetting ? "viewerui.resetting_thumbnail" : "viewerui.capturing_frame") : `${t("viewerui.capture_frame_title")} · ${timecode(displayMs)}`}
                </Label>
                <Tap label={t("common.close")} disabled={busy} onTap={onClose} layout={{ width: 32, height: 32, alignItems: "center", justifyContent: "center" }}>
                  <SvgIcon name="xmark" color={rgba(255, 255, 255, 0.72)} size={14} />
                </Tap>
              </View>
              <View layout={{ height: 1 }} style={{ scaleY: 1 / 3, background: "rgba(255, 255, 255, 0.14)" }} />
              <Tap
                label={t("viewerui.set_as_poster")}
                disabled={busy}
                haptic="selection"
                onTap={() => onPick("thumbnail")}
                layout={{ minHeight: 54, paddingHorizontal: 16, paddingVertical: 10, flexDirection: "row", alignItems: "center", gap: 12 }}
                style={{ opacity: busy ? 0.5 : 1 }}
              >
                <SvgIcon name="photos" color={rgba(255, 255, 255)} size={20} />
                <View layout={{ flex: 1 }}>
                  <Label role="body" weight={600} oneLine color={rgba(255, 255, 255)}>{t("viewerui.set_as_poster")}</Label>
                  <Label role="meta" oneLine color={rgba(255, 255, 255, 0.65)}>{t("viewerui.set_as_poster_detail")}</Label>
                </View>
              </Tap>
              <View layout={{ height: 1, marginHorizontal: 16 }} style={{ scaleY: 1 / 3, background: "rgba(255, 255, 255, 0.12)" }} />
              <Tap
                label={t("viewerui.save_as_new_image")}
                disabled={busy}
                haptic="selection"
                onTap={() => onPick("newItem")}
                layout={{ minHeight: 54, paddingHorizontal: 16, paddingVertical: 10, flexDirection: "row", alignItems: "center", gap: 12 }}
                style={{ opacity: busy ? 0.5 : 1 }}
              >
                <SvgIcon name="camera" color={rgba(255, 255, 255)} size={20} />
                <View layout={{ flex: 1 }}>
                  <Label role="body" weight={600} oneLine color={rgba(255, 255, 255)}>{t("viewerui.save_as_new_image")}</Label>
                  <Label role="meta" oneLine color={rgba(255, 255, 255, 0.65)}>{t("viewerui.save_as_new_image_detail")}</Label>
                </View>
              </Tap>
              <View layout={{ height: 1, marginHorizontal: 16 }} style={{ scaleY: 1 / 3, background: "rgba(255, 255, 255, 0.12)" }} />
              <Tap
                label={t("viewerui.restore_original_cover")}
                disabled={busy}
                haptic="selection"
                onTap={onResetCover}
                layout={{ minHeight: 54, paddingHorizontal: 16, paddingVertical: 10, flexDirection: "row", alignItems: "center", gap: 12 }}
                style={{ opacity: busy ? 0.5 : 1 }}
              >
                <SvgIcon name="restore" color={rgba(255, 255, 255)} size={20} />
                <View layout={{ flex: 1 }}>
                  <Label role="body" weight={600} oneLine color={rgba(255, 255, 255)}>{t("viewerui.restore_original_cover")}</Label>
                  <Label role="meta" oneLine color={rgba(255, 255, 255, 0.65)}>{t("viewerui.restore_original_cover_detail")}</Label>
                </View>
              </Tap>
            </SolidControls>
          </GlassSurface>
        </AnimatedPresence>
      </AnimatedPresence>
    </FrameOverlayPortal>
  );
}

function RailRatingPopover({
  show,
  anchor,
  rating,
  windowWidth,
  windowHeight,
  safeLeft,
  safeRight,
  safeTop,
  safeBottom,
  onRate,
  onClose,
}: {
  readonly show: boolean;
  readonly anchor: MenuAnchor;
  readonly rating: number;
  readonly windowWidth: number;
  readonly windowHeight: number;
  readonly safeLeft: number;
  readonly safeRight: number;
  readonly safeTop: number;
  readonly safeBottom: number;
  readonly onRate: (star: number) => void;
  readonly onClose: () => void;
}) {
  const t = useT();
  const [portalMounted, setPortalMounted] = useState(show);
  const lastAnchorRef = useRef(anchor);
  if (show) lastAnchorRef.current = anchor;
  useEffect(() => {
    if (show) {
      setPortalMounted(true);
      return;
    }
    if (isReduceMotion()) {
      setPortalMounted(false);
      return;
    }
    const timer = setTimeout(() => setPortalMounted(false), 135);
    return () => clearTimeout(timer);
  }, [show]);

  const popover = railRatingPopoverLayout({
    anchor: show ? anchor : lastAnchorRef.current,
    windowWidth,
    windowHeight,
    safeLeft,
    safeRight,
    safeTop,
    safeBottom,
  });

  return (
    <FrameOverlayPortal active={show || portalMounted}>
      <AnimatedPresence
        show={show}
        modal
        from="fade"
        preset="snap"
        exitMs={120}
        layout={{ position: "absolute", left: 0, top: 0, width: windowWidth, height: windowHeight }}
      >
        <Tap
          label={t("viewerui.dismiss_rating")}
          onTap={onClose}
          layout={{ position: "absolute", top: 0, left: 0, right: 0, bottom: 0 }}
          style={{ background: "rgba(0, 0, 0, 0.16)" }}
        >
          <View />
        </Tap>
        <AnimatedPresence
          show={show}
          from={popover.from}
          preset="snap"
          exitMs={115}
          layout={{
            position: "absolute",
            top: popover.top,
            left: popover.left,
            width: popover.width,
            height: popover.height,
          }}
        >
          <RatingScrubber dark rating={rating} onRate={onRate} />
        </AnimatedPresence>
      </AnimatedPresence>
    </FrameOverlayPortal>
  );
}

const actionSize = {width:48,height:48,alignItems:"center",justifyContent:"center"} as const;
const compactActionSize = {width:44,height:48,alignItems:"center",justifyContent:"center"} as const;

type StripRows = {
  thumb: { readonly item: PhoenixItem; readonly index: number; readonly current: boolean };
};

const STRIP_THUMB = 48;
const STRIP_STRIDE = STRIP_THUMB + 4;
const STRIP_HEIGHT = 56;

function slideAspect(item: PhoenixItem) {
  const edit = item.imageEdit;
  const crop = edit?.crop;
  const ratio = item.width && item.height ? item.width / item.height * (crop ? crop.w / crop.h : 1) : 0;
  return ratio && edit && edit.turns % 2 ? 1 / ratio : ratio;
}

// The backdrop moves with its slide. A neighbouring preview stays mounted as
// it becomes current and the original is decoded on top of it.
function Slide({ item, left, width, height, zoomed = false, paused = false, replayKey = 0, hideThumb = false, children }: {
  item: PhoenixItem; left: number; width: number; height: number; zoomed?: boolean; paused?: boolean; replayKey?: number; hideThumb?: boolean; children?: React.ReactNode;
}) {
  return (
    <View layout={{ position:"absolute", left, top:0, width, height }} style={{ background: "#000000" }}>
      <View layout={{ flex: 1 }}>
        {!hideThumb ? <Thumb item={item} contain useOriginal={left === 0 && item.kind !== "video"} fullResolution={zoomed} cornerRadius={0} height={height} badges={false} paused={paused} replayKey={replayKey} /> : null}
        {children}
      </View>
    </View>
  );
}

/**
 * Horizontally scrolling darkroom filmstrip (up to `FILMSTRIP_REACH` thumbnails each side). The
 * current thumbnail is anchored to the middle, so it stays in view as the viewer pages.
 */
function Filmstrip({ entries, activeIndex, maxWidth, onJump, onPrefetchThumb }: {
  readonly entries: StageProps["filmstrip"];
  readonly activeIndex: number;
  readonly maxWidth: number;
  readonly onJump: (index: number) => void;
  readonly onPrefetchThumb: (id: string) => void;
}) {
  const jumpRef = useRef(onJump);
  jumpRef.current = onJump;
  const rows = useMemo<ListItem<StripRows>[]>(() => entries.map((entry) => {
    const current = entry.index === activeIndex;
    return { type: "thumb", key: entry.item.id, width: STRIP_STRIDE, height: STRIP_THUMB, data: { item: entry.item, index: entry.index, current } };
  }), [entries, activeIndex]);
  const [source] = useState(() => {
    const created = new ListDataSource<StripRows>({
      isContentEqualByType: { thumb: (a, b) => a.data.item === b.data.item && a.data.current === b.data.current && a.data.index === b.data.index },
    });
    created.replaceData(rows, false);
    return created;
  });
  useLayoutEffect(() => { source.replaceData(rows, false); }, [source, rows]);
  const renderers = useMemo<ListRenderers<StripRows>>(() => ({
    thumb: ({ item }) => {
      const current = item.data.current;
      return (
        <Tap label={item.data.item.name} selected={current} onTap={() => jumpRef.current(item.data.index)}
          layout={{ width: STRIP_STRIDE, height: STRIP_THUMB, alignItems: "center", justifyContent: "center" }}>
          <View layout={{ width: STRIP_THUMB, height: STRIP_THUMB, overflow: "hidden" }}
            style={{ cornerRadius: 8, cornerCurve: "continuous", opacity: current ? 1 : 0.82 }}>
            <Thumb item={item.data.item} height={STRIP_THUMB} cornerRadius={8} badges={false} />
            {current ? <View isUserInteractionEnabled={false}
              layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0, borderWidth: 2 }}
              style={{ cornerRadius: 8, cornerCurve: "continuous", borderColor: "#FFFFFF" }} /> : null}
          </View>
        </Tap>
      );
    },
  }), []);
  const active = entries.find((entry) => entry.index === activeIndex);
  const { width, anchorAlignment } = filmstripLayout(maxWidth, entries.length, STRIP_STRIDE);
  const entriesRef = useRef(entries);
  entriesRef.current = entries;
  const widthRef = useRef(width);
  widthRef.current = width;
  const prefetchRef = useRef(onPrefetchThumb);
  prefetchRef.current = onPrefetchThumb;
  const lastScrollRef = useRef<{ x: number; t: number; bucket: number; dir: -1 | 0 | 1 } | null>(null);

  const stripKey = `${activeIndex}:${entries.length}:${entries[0]?.item.id ?? ""}:${entries[entries.length - 1]?.item.id ?? ""}`;

  useEffect(() => {
    const currentEntries = entriesRef.current;
    const activePos = currentEntries.findIndex((entry) => entry.index === activeIndex);
    if (activePos < 0) return;
    const estimatedScrollX = Math.max(0, activePos * STRIP_STRIDE - (width - STRIP_STRIDE) * anchorAlignment);
    const plan = filmstripPrefetchWindow({
      itemCount: currentEntries.length,
      scrollX: estimatedScrollX,
      viewportWidth: width,
      stride: STRIP_STRIDE,
      direction: 0,
      trailBuffer: 6,
    });
    for (const entryIdx of plan.indices) {
      const entry = currentEntries[entryIdx];
      if (entry) prefetchRef.current(entry.item.id);
    }
    lastScrollRef.current = null;
  }, [stripKey, activeIndex, width, anchorAlignment]);

  const handleScroll = useCallback((event: { readonly contentOffset: { readonly x: number } }) => {
    const x = event.contentOffset.x;
    const now = Date.now();
    const prev = lastScrollRef.current;
    const dx = prev ? x - prev.x : 0;
    const dt = prev ? Math.max(1, now - prev.t) : 16;
    const dir: -1 | 0 | 1 = dx > 1 ? 1 : dx < -1 ? -1 : (prev?.dir ?? 0);
    const bucket = Math.floor(Math.max(0, x) / STRIP_STRIDE);
    if (prev && bucket === prev.bucket && dir === prev.dir && Math.abs(dx) < STRIP_STRIDE / 2) {
      return;
    }
    const velocity = Math.abs(dx) / (dt / 1000);
    const leadBuffer = velocity > 800 ? 20 : 14;
    lastScrollRef.current = { x, t: now, bucket, dir };
    const currentEntries = entriesRef.current;
    const plan = filmstripPrefetchWindow({
      itemCount: currentEntries.length,
      scrollX: x,
      viewportWidth: widthRef.current,
      stride: STRIP_STRIDE,
      direction: dir,
      leadBuffer,
      trailBuffer: 6,
    });
    for (const entryIdx of plan.indices) {
      const entry = currentEntries[entryIdx];
      if (entry) prefetchRef.current(entry.item.id);
    }
  }, []);

  return (
    <View layout={{ width, height: STRIP_HEIGHT, paddingVertical: 4, overflow: "hidden" }}>
      <List
        horizontal
        dataSource={source}
        renderers={renderers}
        anchorItem={active === undefined ? undefined : { type: "thumb", key: active.item.id, alignment: anchorAlignment }}
        estimatedItemSize={STRIP_STRIDE}
        showsHorizontalScrollIndicator={false}
        onScroll={handleScroll}
        layout={{ flex: 1 }}
      />
    </View>
  );
}
