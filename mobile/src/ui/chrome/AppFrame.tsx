// The retained workspace and pushed screens share one set of pane measurements.
import { Platform } from "nitro-ui-core";
import type { ComponentType } from "react";
import type { InspectorBodyProps, WorkspaceIntent } from "../studioContracts.ts";
import { useRouteFocused } from "../screens/useRouteFocused.ts";
import { backTarget, EDGE_WIDTH } from "../workspace/drawer.ts";
import { useDrawer, usePlatformBack } from "../workspace/useDrawer.ts";
import * as inspectorScreens from "../screens/InfoScreen.tsx";
import { usePhoenixCore } from "../store.tsx";
import { guardInspector } from "../viewer/inspector.ts";
import { BatchNotice } from "../screens/RecentChanges.tsx";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { View, useKeyboardInset } from "nitro-ui-renderer";
import { isLiquidGlassSupported, LiquidGlassView } from "nitro-ui-glass";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { Tap, css, useSafeFrame, useTheme, useUndoToast, withAlpha } from "../kit.tsx";
import { useT } from "../../i18n/index.ts";
import { useAccessibility } from "../accessibility.ts";
import { AnimatedPresence, AnimatedVisibility, primeReduceMotion } from "../motion.tsx";
import { nativeAvailable, dismissKeyboard, setEdgeDrag, setStatusBarLight, triggerHaptic } from "../nativeBridge.ts";
import type { RootRoutes } from "../routes.ts";
import { DisplayOptionsScreen } from "../screens/DisplayOptionsSheet.tsx";

import { TagFilterModalScreen } from "../screens/TagFilterSheet.tsx";
import {
  createFrameOverlayStore,
  FrameOverlayProvider,
  FrameProvider,
  FrameToneProvider,
  FrameUndoContext,
  SolidControls,
  useFrameUndo,
  useChromePrefs,
  useDismissOnNavigate,
  useSectionRouter,
  type ChromeAction,
  type ChromeMenuEntry,
  type FrameInfo,
  type FrameOverlayStore,
  type ScreenChrome,
} from "./ChromeContext.tsx";
import { ChromeCallout, useInk, type ChromeCalloutState } from "./ChromeGlass.tsx";
import { ChromeMenu, type MenuAnchor } from "./ChromeMenu.tsx";
import { ContentSheet, useActiveSheet, useSheet, type ActiveSheet } from "./ContentSheet.tsx";
import {
  GlassPanelShell,
  PanelScrollEdgeProvider,
  cornersForMask,
  panelBottomMargin,
  resolvePanelBottomChrome,
  resolveSidebarBottomInset,
  resolveSidebarContentHeight,
  usePanelBottomTransition,
  type LiquidGlassViewRef,
} from "./PanelScrollEdge.tsx";
import { Rail } from "./Rail.tsx";
import { Sidebar } from "./Sidebar.tsx";
import { StudioBar, TopBar } from "./TopBar.tsx";
import {
  contentRect,
  panelMetrics,
  planRail,
  railBounds,
  railWhileTyping,
  resolveChrome,
  type ChromeMode,
  type FrameInput,
} from "./geometry.ts";
import { SECTIONS, sectionLabel, type SectionId } from "./sections.ts";

const { InfoScreen } = inspectorScreens;
const { InspectorBody } = inspectorScreens as { InspectorBody?: ComponentType<InspectorBodyProps> };

interface OpenMenu {
  readonly entries: readonly ChromeMenuEntry[];
  readonly anchor: MenuAnchor;
  readonly id?: string;
  readonly sidebar?: boolean;
}

export interface AppFrameProps {
  readonly chrome: ScreenChrome;
  readonly children: ReactNode;
}

// Eagerly instantiate SuzakuNative at module load so iOS installs simultaneous (LongPress, Pan)
// gesture coordination BEFORE the first screen constructs its Rail gesture recognizers.
nativeAvailable();

// A viewer and its inspector can both unmount on Trash. Keep the timer above
// the stack and let only the focused frame present the action.
export function FrameUndoProvider({ children }: { readonly children: ReactNode }) {
  const { isCurrentSession } = usePhoenixCore();
  const undo = useUndoToast(84, isCurrentSession);
  return <FrameUndoContext value={undo}>{children}</FrameUndoContext>;
}

function FrameOverlayHost({
  store,
  width,
  height,
  info,
}: {
  readonly store: FrameOverlayStore;
  readonly width: number;
  readonly height: number;
  readonly info: FrameInfo;
}) {
  const entries = useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot);
  if (entries.length === 0) return null;
  return (
    <View layout={{ position: "absolute", left: 0, top: 0, width, height }}>
      <FrameProvider value={info}>
        {entries.map(([id, node]) => (
          <View key={id} layout={{ position: "absolute", left: 0, top: 0, width, height }}>
            {node}
          </View>
        ))}
      </FrameProvider>
    </View>
  );
}

export function AppFrame({ chrome, children }: AppFrameProps) {
  const t = useT();
  const undo = useFrameUndo();
  const { palette, mode: themeMode } = useTheme();
  const { reduceTransparency } = useAccessibility();
  const useGlassPanels = isLiquidGlassSupported && !reduceTransparency;
  const focused = useRouteFocused();
  useEffect(() => {
    if (!focused) return;
    void setStatusBarLight(Boolean(chrome.fullBleed) || themeMode === "dark");
  }, [focused, chrome.fullBleed, themeMode]);
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const route = useRoute();
  const prefs = useChromePrefs();
  const { dismissTransient } = prefs;
  const activeSheet = useActiveSheet();
  const sheetActions = useSheet();
  const owned = activeSheet?.routeKey === route.key ? activeSheet : null;
  const { width, height, insets } = useSafeFrame();
  // Latch the visible top inset per window geometry for full-bleed screens (Viewer) so hiding
  // the OS status bar never causes TopBar to jump vertically during its fade-out animation.
  const stableTopRef = useRef({ key: "", top: insets.top });
  const frameSizeKey = `${width}x${height}`;
  if (stableTopRef.current.key !== frameSizeKey) {
    stableTopRef.current = { key: frameSizeKey, top: insets.top };
  } else if (chrome.hidden !== true && insets.top > 0) {
    stableTopRef.current.top = insets.top;
  }
  const topBarInset = chrome.fullBleed
    ? insets.top > 0
      ? insets.top
      : chrome.hidden !== true
        ? 0
        : stableTopRef.current.top
    : insets.top;
  const frame = useMemo<FrameInput>(() => ({ width, height, insets }), [width, height, insets]);
  const chromeVisible = chrome.hidden !== true;
  const panels = panelMetrics(frame, chrome.sidebar && prefs.sidebarOpen, owned?.kind === "info" && chromeVisible);
  const wideInspectorCapable = panelMetrics(frame, false, true).inspector > 0;
  const dockedInfo = panels.inspector > 0;
  const blockingSheet = owned !== null && !(owned.kind === "info" && wideInspectorCapable);
  const infoMismatch = owned?.kind === "info" && chrome.fullBleed && owned.itemId !== chrome.scopeKey && !wideInspectorCapable;
  const ownSheet: ActiveSheet = !infoMismatch && chromeVisible ? owned : null;
  const lastSheet = useRef<ActiveSheet>(null);
  const lastScope = useRef(chrome.scopeKey);
  const scopeChanged = lastScope.current !== chrome.scopeKey;
  useLayoutEffect(() => {
    lastScope.current = chrome.scopeKey;
    if (scopeChanged || chrome.hidden || infoMismatch) {
      setMenu(null);
      setCallout(null);
      lastSheet.current = null;
      lastMenu.current = null;
    }
    if (infoMismatch || (chrome.hidden && owned && !(owned.kind === "info" && wideInspectorCapable))) sheetActions.close();
  }, [chrome.scopeKey, scopeChanged, chrome.hidden, infoMismatch, owned, wideInspectorCapable, sheetActions]);
  const keyboard = useKeyboardInset();
  const ink = useInk(chrome.tone === "dark");
  const [menu, setMenu] = useState<OpenMenu | null>(null);
  const [callout, setCallout] = useState<ChromeCalloutState | null>(null);
  const [sidebarAtBottom, setSidebarAtBottom] = useState(false);
  const [inspectorAtBottom, setInspectorAtBottom] = useState(false);
  const drawerGlassRef = useRef<LiquidGlassViewRef>(null);
  const dockedInspectorItemId =
    ownSheet?.kind === "info" ? (chrome.fullBleed ? (chrome.scopeKey ?? ownSheet.itemId) : ownSheet.itemId) : null;
  useLayoutEffect(() => {
    setInspectorAtBottom(false);
  }, [dockedInspectorItemId]);
  const overlayStore = useRef<FrameOverlayStore | null>(null);
  if (overlayStore.current === null) overlayStore.current = createFrameOverlayStore();
  const activeOverlayStore = overlayStore.current;
  const [hasPortaledOverlays, setHasPortaledOverlays] = useState(() => activeOverlayStore.hasOverlays());
  useLayoutEffect(
    () => activeOverlayStore.subscribePresence(setHasPortaledOverlays),
    [activeOverlayStore],
  );
  const onMenuOpenChangeRef = useRef(chrome.onMenuOpenChange);
  onMenuOpenChangeRef.current = chrome.onMenuOpenChange;
  const isMenuOpen = menu !== null;
  useLayoutEffect(() => {
    onMenuOpenChangeRef.current?.(isMenuOpen);
    return () => {
      if (isMenuOpen) onMenuOpenChangeRef.current?.(false);
    };
  }, [isMenuOpen]);
  const lastMenu = useRef<OpenMenu | null>(null);
  // Retain content only through an ordinary exit animation. Dismissing for navigation
  // releases captured item actions immediately, including while an exit is in progress.
  useLayoutEffect(() => {
    if (ownSheet) lastSheet.current = ownSheet;
    else if (lastSheet.current) {
      const timeout = setTimeout(() => {
        lastSheet.current = null;
      }, 175);
      return () => clearTimeout(timeout);
    }
  }, [ownSheet]);
  useLayoutEffect(() => {
    if (menu && !scopeChanged && !chrome.hidden && !blockingSheet) lastMenu.current = menu;
    else if (lastMenu.current) {
      const timeout = setTimeout(() => {
        lastMenu.current = null;
      }, 125);
      return () => clearTimeout(timeout);
    }
  }, [menu, scopeChanged, chrome.hidden, blockingSheet]);
  const sheetContent = ownSheet ?? (!scopeChanged && !chrome.hidden && !infoMismatch ? lastSheet.current : null);
  const menuContent = scopeChanged || chrome.hidden || blockingSheet ? null : (menu ?? lastMenu.current);
  useEffect(() => {
    primeReduceMotion();
  }, []);

  // A rotate or fold moves the trigger the open menu hangs from; close it instead of leaving it
  // anchored to where the button used to be.
  const lastSize = useRef({ width, height });
  useLayoutEffect(() => {
    if (lastSize.current.width === width && lastSize.current.height === height) return;
    setMenu(null);
    setCallout(null);
    // Filter pickers, Peek and the Chats sheet are placed from frames measured before the change.
    dismissTransient();
    lastSize.current = { width, height };
  }, [width, height, dismissTransient]);

  // Section / route changes, the viewer opening and the app backgrounding close this frame's menu,
  // callout and sheet through the one shell-wide registry (see transient.ts).
  useDismissOnNavigate(() => {
    setMenu(null);
    setCallout(null);
    lastMenu.current = null;
    lastSheet.current = null;
    if (
      ownSheet !== null &&
      !dockedInfo &&
      !(ownSheet.kind === "info" && (lastSize.current.width !== width || lastSize.current.height !== height))
    )
      sheetActions.close();
  });

  useLayoutEffect(() => {
    if (blockingSheet) {
      setMenu(null);
      setCallout(null);
    }
  }, [blockingSheet]);

  const canDock = chrome.sidebar && panels.canDock;
  const canOpenDrawer = chrome.sidebar && panels.canOpenDrawer;
  const resolved = resolveChrome(frame, {
    sidebarOpen: canDock && prefs.sidebarOpen,
    info: dockedInfo,
    allowRail: Platform.OS === "ios",
  });
  const sidebarDocked = resolved.sidebar === "docked";
  const railBoundsFor = resolved.kind === "rail" ? railBounds(frame, resolved) : null;
  const railActions = useMemo<readonly ChromeAction[]>(() => {
    if (resolved.kind !== "rail" || chrome.selecting) return chrome.actions;
    const list: ChromeAction[] = [...chrome.actions];
    if (chrome.stepper) {
      list.push(
        {
          id: "prev-folder",
          label: t("chrome.previous_folder"),
          icon: "chevron-up",
          disabled: !chrome.stepper.previous,
          onPress: chrome.stepper.previous,
        },
        {
          id: "next-folder",
          label: t("chrome.next_folder"),
          icon: "chevron-down",
          disabled: !chrome.stepper.next,
          onPress: chrome.stepper.next,
        },
      );
    } else if (chrome.sidebar && list.length <= 2) {
      list.push({
        id: "quick-jump",
        label: t("chrome.quick_jump"),
        icon: "jump",
        onPress: () => prefs.dispatch({ kind: "jump" }),
      });
    }
    return list;
  }, [resolved.kind, chrome.selecting, chrome.actions, chrome.stepper, chrome.sidebar, prefs, t]);

  const plan = useMemo(() => {
    if (resolved.kind !== "rail" || railBoundsFor === null) return null;
    return planRail<ChromeAction>({
      topStart: railBoundsFor.topStart,
      bottomEnd: railBoundsFor.bottomEnd,
      hasBack: chrome.back === true || !!chrome.selecting,
      actions: railActions,
      secondaryActions: chrome.selecting ? [] : chrome.secondaryActions,
      sections: [],
      showSidebarToggle: chrome.sidebar && !chrome.selecting,
      showSearch: chrome.search && !chrome.selecting,
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    resolved.kind,
    railBoundsFor?.topStart,
    railBoundsFor?.bottomEnd,
    chrome.back,
    railActions,
    chrome.secondaryActions,
    chrome.sidebar,
    chrome.selecting,
    chrome.search,
  ]);

  // When even the smallest rail does not fit, fall back to the horizontal compact layout; the strip
  // stays empty because content already pads by the side inset.
  const mode: ChromeMode =
    resolved.kind === "rail" && plan === null
      ? { kind: "horizontal", width: panels.wide ? "wide" : "compact", sidebar: resolved.sidebar }
      : resolved;
  const visiblePlan = plan && railBoundsFor ? railWhileTyping(plan, frame, railBoundsFor.topStart, keyboard) : null;
  const rail = mode.kind === "rail" && visiblePlan ? { mode, plan: visiblePlan } : null;
  useLayoutEffect(() => {
    if (keyboard <= 0) return;
    setMenu(null);
    setCallout(null);
    lastMenu.current = null;
  }, [keyboard]);

  const searchOwnsHeader = mode.kind === "rail" && chrome.searchActive === true && !chrome.selecting;
  const showTopBar =
    !searchOwnsHeader &&
    (chrome.sidebar || (mode.kind === "horizontal" && (!!chrome.back || chrome.actions.length > 0)));
  const secondLine = !rail && !!chrome.stepper && height >= 600 && panels.canvas < 600;
  const twoLineTopBar = showTopBar && !!chrome.sidebar && Boolean((chrome.stepper?.parent ?? chrome.subtitle) && !secondLine);
  const layout = contentRect(frame, mode, { topBar: showTopBar, twoLine: twoLineTopBar, info: dockedInfo, stepper: secondLine });
  const titleInContent = !showTopBar && !searchOwnsHeader;
  const { setSidebarOpen } = prefs;
  const sidebarInset = useGlassPanels ? 8 : 0;
  const keyboardLift = keyboard > 0 ? keyboard + insets.bottom : 0;
  const drawer = useDrawer(
    panels.drawer + sidebarInset,
    canOpenDrawer && focused && chromeVisible,
    !!chrome.selecting || keyboard > 0 || blockingSheet || !!menu || hasPortaledOverlays,
  );
  // On wide screens where the docked sidebar is collapsed, allow swiping from the left edge to open it too.
  const canEdgeOpenDocked =
    canDock && !sidebarDocked && focused && chromeVisible && !chrome.selecting && keyboard <= 0 && !blockingSheet && !menu && !hasPortaledOverlays;
  useLayoutEffect(() => {
    const view = drawer.host.current;
    if (!view || !canEdgeOpenDocked) return;
    let opened = false;
    return setEdgeDrag(view, "left", EDGE_WIDTH, (phase, dx, vx) => {
      if (phase === "begin") opened = false;
      if (opened) return;
      if ((phase === "change" && dx >= 48) || (phase === "end" && (dx >= 32 || vx > 480))) {
        opened = true;
        void triggerHaptic("light");
        setSidebarOpen(true);
      }
    });
  }, [canEdgeOpenDocked, drawer.host, setSidebarOpen]);
  const lastDockedSidebarW = useRef(0);
  if (layout.sidebar) lastDockedSidebarW.current = Math.max(0, layout.sidebar.w - sidebarInset * 2);
  const sidebarWidth = canDock
    ? (lastDockedSidebarW.current || Math.max(0, (panels.usable < 800 ? 264 : panels.usable < 1200 ? 280 : 300) - sidebarInset * 2))
    : Math.max(0, panels.drawer);
  // Extend the sidebar flush to the bottom edge with zero bottom margin when keyboard is closed,
  // and clear keyboard + insets.bottom (useKeyboardInset excludes insets.bottom) while typing.
  // When scrolled all the way to the bottom, round all four corners cleanly with a bottom margin.
  const isIos = Platform.OS === "ios";
  const sidebarPanelHeight = Math.max(0, height - insets.top - (useGlassPanels ? sidebarInset : 0) - keyboardLift);
  const sidebarFullHeight = Math.max(0, height - keyboardLift);
  const sidebarBottomInset = resolveSidebarBottomInset(insets.bottom, isIos);
  const sidebarBottomMargin = panelBottomMargin(insets.bottom, { baseInset: sidebarInset, keyboard, isIos });
  const sidebarChrome = resolvePanelBottomChrome({
    baseHeight: sidebarPanelHeight,
    cornerRadius: 24,
    atBottom: useGlassPanels && keyboard === 0 && sidebarAtBottom,
    bottomMargin: sidebarBottomMargin,
    minHeight: 200,
  });
  const drawerGlassHeight = sidebarChrome.panelHeight + sidebarChrome.glassBottomExtension;
  usePanelBottomTransition(
    drawer.panel,
    drawerGlassRef,
    canOpenDrawer && useGlassPanels && sidebarChrome.roundedBottom,
    sidebarChrome.panelHeight,
    drawerGlassHeight,
  );
  const onToggleSidebar = () => {
    if (chrome.selecting) return;
    if (menu) setMenu(null);
    if (callout) setCallout(null);
    if (ownSheet && !dockedInfo) sheetActions.close();
    dismissTransient();
    if (canDock) prefs.setSidebarOpen(!sidebarDocked);
    else if (drawer.presented) drawer.close();
    else {
      void dismissKeyboard();
      drawer.open();
    }
  };

  const rawOnSection: (id: SectionId) => void = useSectionRouter();
  const onSection = useCallback(
    (id: SectionId) => {
      setMenu(null);
      setCallout(null);
      sheetActions.close();
      dismissTransient();
      rawOnSection(id);
    },
    [rawOnSection, sheetActions, dismissTransient],
  );
  const onBack = useCallback(() => {
    if (chrome.onBack !== undefined) chrome.onBack();
    else navigation.goBack();
  }, [chrome.onBack, navigation]);
  const { openWorkspaceSearch, openWorkspaceLibrary } = prefs;
  const onSearch = useCallback(() => {
    setMenu(null);
    setCallout(null);
    sheetActions.close();
    dismissTransient();
    if (chrome.searchActive === true) chrome.onSearchAgain?.();
    else openWorkspaceSearch(true);
  }, [chrome.searchActive, chrome.onSearchAgain, openWorkspaceSearch, sheetActions, dismissTransient]);
  const openMenu = useCallback((entries: readonly ChromeMenuEntry[], anchor: MenuAnchor, id?: string) => {
    setCallout(null);
    setMenu((prev) => {
      if (
        prev &&
        ((id !== undefined && prev.id === id) ||
          (id === undefined && prev.anchor.side === anchor.side && Math.abs(prev.anchor.y - anchor.y) < 4))
      ) {
        return null;
      }
      return { entries, anchor, id };
    });
  }, []);
  const sectionMenu = useMemo<readonly ChromeMenuEntry[]>(
    () => [
      ...SECTIONS.map((section) => ({
        label: sectionLabel(section, t),
        icon: section.icon,
        active: chrome.activeSection === section.id,
        onPress: () => onSection(section.id),
      })),
    ],
    [chrome.activeSection, onSection, t],
  );
  const sidebarMenu = (entries: readonly ChromeMenuEntry[]) => {
    void dismissKeyboard();
    setCallout(null);
    setMenu((prev) =>
      prev?.sidebar ? null : { entries, sidebar: true, id: "sidebar", anchor: { side: "left", inset: 12, y: insets.top + 56, align: "top" } },
    );
  };
  const navigate = (intent: WorkspaceIntent) => {
    if (intent.kind === "import" && chrome.importMenu) {
      sidebarMenu(
        chrome.importMenu.map((entry) => ({
          ...entry,
          onPress: () => {
            drawer.close();
            entry.onPress();
          },
        })),
      );
      return;
    }
    drawer.close();
    void dismissKeyboard();
    prefs.dispatch(intent);
  };
  const back = backTarget({
    keyboard: keyboard > 0,
    menu: !!menu,
    drawer: drawer.presented,
    sheet: !!ownSheet,
    selecting: !!chrome.selecting && !!chrome.onCancelSelection,
    history: !!chrome.hasHistory,
  });
  const backHost = usePlatformBack(
    !focused || !back
      ? null
      : () => {
          switch (back) {
            case "keyboard":
              void dismissKeyboard();
              break;
            case "menu":
              setMenu(null);
              break;
            case "drawer":
              drawer.close();
              break;
            case "sheet":
              if (ownSheet?.kind === "info") void guardInspector(sheetActions.close);
              else sheetActions.close();
              break;
            case "selecting":
              chrome.onCancelSelection?.();
              break;
            case "history":
              onBack();
              break;
          }
        },
  );

  const contentBox = chrome.fullBleed ? { x: 0, y: 0, w: width, h: height } : layout.rect;

  const railEdge = mode.kind === "rail" ? mode.edge : null;
  const info = useMemo<FrameInfo>(() => ({
    mode: mode.kind,
    width: contentBox.w,
    height: contentBox.h,
    contentX: layout.rect.x,
    // Viewer subtracts its inspector from the full safe width once.
    contentW: layout.rect.w + (chrome.fullBleed && panels.inspector ? panels.inspector + 1 : 0),
    inspectorWidth: panels.inspector,
    metrics: {
      x: layout.rect.x,
      y: layout.rect.y,
      width: layout.rect.w,
      height: layout.rect.h,
      safeLeft: insets.left,
      safeRight: insets.right,
      safeTop: insets.top,
      safeBottom: insets.bottom,
      windowClass: panels.wide ? "wide" : "compact",
      railEdge,
      sidebarDocked,
      inspectorWidth: panels.inspector,
    },
    scrollTop: layout.scrollInsets.top,
    scrollBottom: layout.scrollInsets.bottom,
    titleInContent,
    sidebarDocked,
    tone: chrome.tone,
  }), [
    mode.kind,
    contentBox.w,
    contentBox.h,
    layout.rect.x,
    layout.rect.y,
    layout.rect.w,
    layout.rect.h,
    chrome.fullBleed,
    chrome.tone,
    panels.inspector,
    panels.wide,
    insets.left,
    insets.right,
    insets.top,
    insets.bottom,
    railEdge,
    sidebarDocked,
    layout.scrollInsets.top,
    layout.scrollInsets.bottom,
    titleInContent,
  ]);

  const background = chrome.tone === "dark" ? palette.room : palette.bg;
  const displayPopover = panels.wide && sheetContent?.kind === "display";
  const displayProps = { inFolder: !!chrome.activeFolderId };
  const sidebar = chrome.sidebar ? (
    <PanelScrollEdgeProvider
      atBottom={sidebarAtBottom}
      bottomMargin={useGlassPanels ? sidebarBottomMargin : 0}
      onAtBottomChange={setSidebarAtBottom}
    >
      <Sidebar
        key={chrome.libraryKey}
        width={sidebarWidth}
        height={resolveSidebarContentHeight({
          windowHeight: height,
          topInset: insets.top,
          keyboardLift,
          useGlassPanels,
          glassPanelHeight: sidebarChrome.panelHeight,
        })}
        bottomInset={sidebarChrome.roundedBottom ? 8 : sidebarBottomInset}
        keyboard={keyboard}
        docked={sidebarDocked}
        activeDestination={chrome.activeDestination}
        activeFolderId={chrome.activeFolderId ?? null}
        onSearch={() => {
          drawer.close();
          onSearch();
        }}
        onToggle={onToggleSidebar}
        onNavigate={navigate}
        onQueue={() => {
          drawer.close();
          (chrome.onQueue ?? openWorkspaceLibrary)();
        }}
        onMenu={sidebarMenu}
      />
    </PanelScrollEdgeProvider>
  ) : null;

  const sidebarTint = themeMode === "dark" ? "rgba(24, 24, 27, 0.76)" : "rgba(250, 250, 252, 0.84)";
  return (
    <FrameToneProvider value={chrome.tone}>
    <View
      ref={backHost}
      layout={{ flex: 1 }}
      style={{ background: css(background) }}
    >
      <View
        ref={drawer.host}
        style={{ background: css(background) }}
        layout={{ position: "absolute", left: contentBox.x, top: contentBox.y, width: contentBox.w, height: contentBox.h }}
      >
        <FrameOverlayProvider value={activeOverlayStore}>
          <FrameProvider value={info}>{children}</FrameProvider>
        </FrameOverlayProvider>
      </View>

      {/* In Liquid Glass mode, let scrolling content refract beneath the floating top bar with only a gentle edge fade. */}
      {showTopBar && chromeVisible && chrome.tone !== "dark" ? (
        <View
          isUserInteractionEnabled={false}
          layout={{
            position: "absolute",
            left: layout.rect.x,
            top: 0,
            width: layout.rect.w,
            height: layout.scrollInsets.top,
          }}
        >
          {useGlassPanels ? (
            <View
              layout={{ flex: 1 }}
              style={{
                background: {
                  type: "linear-gradient",
                  colors: [css(withAlpha(palette.bg, 0.72)), css(withAlpha(palette.bg, 0.28)), css(withAlpha(palette.bg, 0))],
                  start: { x: 0, y: 0 },
                  end: { x: 0, y: 1 },
                },
              }}
            />
          ) : (
            <>
              <View layout={{ flex: 1 }} style={{ background: css(palette.bg) }} />
              <View layout={{ height: 0.5 }} style={{ background: css(palette.hair) }} />
            </>
          )}
        </View>
      ) : null}

      {canDock ? (
        <AnimatedPresence
          show={sidebarDocked && layout.sidebar !== null}
          from="left"
          preset="move"
          travel={sidebarWidth + sidebarInset}
          animateOnMount={false}
          exitMs={160}
          layout={{
            position: "absolute",
            left: (layout.sidebar?.x ?? insets.left) + (useGlassPanels ? sidebarInset : 0),
            top: useGlassPanels ? insets.top + sidebarInset : 0,
            width: sidebarWidth,
            height: useGlassPanels ? sidebarPanelHeight : sidebarFullHeight,
            overflow: "hidden",
          }}
        >
          {useGlassPanels ? (
            <GlassPanelShell
              width={sidebarWidth}
              chrome={sidebarChrome}
              cornerRadius={24}
              colorScheme={themeMode}
              tintColor={sidebarTint}
            >
              {sidebar}
            </GlassPanelShell>
          ) : (
            <View
              layout={{
                width: sidebarWidth,
                height: sidebarFullHeight,
                paddingTop: insets.top,
              }}
              style={{ background: css(palette.sidebar) }}
            >
              {sidebar}
            </View>
          )}
        </AnimatedPresence>
      ) : null}

      {rail !== null && railBoundsFor !== null ? (
        <AnimatedVisibility
          visible={chromeVisible && !drawer.presented}
          durationMs={180}
          layout={{
            position: "absolute",
            top: 0,
            bottom: 0,
            width: rail.mode.stripWidth,
            ...(rail.mode.edge === "right" ? { right: 0 } : { left: 0 }),
          }}
        >
          <Rail
            mode={rail.mode}
            plan={rail.plan}
            chrome={chrome}
            topStart={railBoundsFor.topStart}
            bottomEnd={railBoundsFor.bottomEnd}
            sidebarDocked={sidebarDocked}
            onBack={chrome.selecting ? (chrome.onCancelSelection ?? onBack) : onBack}
            onSection={onSection}
            onSearch={onSearch}
            onToggleSidebar={onToggleSidebar}
            sectionMenu={sectionMenu}
            onMenu={openMenu}
            onCallout={setCallout}
          />
        </AnimatedVisibility>
      ) : null}

      {showTopBar ? (
        <AnimatedVisibility
          visible={chromeVisible && !drawer.presented}
          durationMs={180}
          layout={{
            position: "absolute",
            top: topBarInset + 8,
            left: layout.rect.x,
            width: layout.rect.w,
            height: secondLine ? 104 : 56,
          }}
        >
          {chrome.sidebar ? (
            <StudioBar
              chrome={chrome}
              width={layout.rect.w}
              rail={!!rail}
              secondLine={secondLine}
              onToggle={onToggleSidebar}
              onSearch={onSearch}
              onBack={onBack}
              onMenu={(entries, side, id) => openMenu(entries, { side, inset: 8, y: topBarInset + 62, align: "top" }, id)}
            />
          ) : (
            <TopBar
              chrome={chrome}
              x={0}
              top={0}
              width={layout.rect.w}
              showTitle={!titleInContent}
              showToggle={false}
              onBack={onBack}
              onToggleSidebar={onToggleSidebar}
              onMenu={openMenu}
              onCallout={setCallout}
              windowWidth={width}
              menuTop={topBarInset + 62}
              menuRightInset={width - layout.rect.x - layout.rect.w + 8}
            />
          )}
        </AnimatedVisibility>
      ) : null}

      {layout.inspector && ownSheet?.kind === "info" ? (
        (() => {
          const closeDockedInfo = () => {
            sheetActions.close();
          };
          const dismissDockedInfo = () => {
            chrome.onDismissInfo?.();
            sheetActions.close();
          };
          const inspectorInset = useGlassPanels ? 8 : 0;
          const inspectorW = Math.max(0, layout.inspector.w - inspectorInset * 2);
          const inspectorBottomMargin = panelBottomMargin(insets.bottom, { baseInset: inspectorInset, keyboard, isIos });
          const inspectorBaseHeight = Math.max(0, height - insets.top - inspectorInset);
          const inspectorChrome = resolvePanelBottomChrome({
            baseHeight: inspectorBaseHeight,
            cornerRadius: 24,
            atBottom: useGlassPanels && keyboard === 0 && inspectorAtBottom,
            bottomMargin: inspectorBottomMargin,
            minHeight: 200,
          });
          const body = (
            <FrameProvider value={info}>
              <PanelScrollEdgeProvider
                atBottom={inspectorAtBottom}
                bottomMargin={useGlassPanels ? inspectorBottomMargin : 0}
                onAtBottomChange={setInspectorAtBottom}
              >
                {InspectorBody ? (
                  <InspectorBody
                    itemId={chrome.fullBleed ? (chrome.scopeKey ?? ownSheet.itemId) : ownSheet.itemId}
                    width={inspectorW}
                    docked
                    onClose={closeDockedInfo}
                    onDismiss={dismissDockedInfo}
                    onNavigate={prefs.dispatch}
                  />
                ) : (
                  <InfoScreen
                    itemId={chrome.fullBleed ? (chrome.scopeKey ?? ownSheet.itemId) : ownSheet.itemId}
                    sheetWidth={inspectorW}
                    onClose={dismissDockedInfo}
                  />
                )}
              </PanelScrollEdgeProvider>
            </FrameProvider>
          );
          if (useGlassPanels) {
            return (
              <GlassPanelShell
                width={inspectorW}
                chrome={inspectorChrome}
                cornerRadius={24}
                colorScheme={themeMode}
                tintColor={themeMode === "dark" ? "rgba(18, 18, 22, 0.42)" : "rgba(255, 254, 252, 0.54)"}
                layout={{
                  position: "absolute",
                  top: insets.top + inspectorInset,
                  left: layout.inspector.x + inspectorInset,
                }}
              >
                {body}
              </GlassPanelShell>
            );
          }
          return (
            <View
              layout={{
                position: "absolute",
                top: 0,
                left: layout.inspector.x,
                width: layout.inspector.w,
                height,
                paddingTop: insets.top,
              }}
              style={{ background: css(palette.sidebar) }}
            >
              {body}
            </View>
          );
        })()
      ) : null}

      <FrameOverlayHost store={activeOverlayStore} width={width} height={height} info={info} />

      {sheetContent === null || (sheetContent.kind === "info" && (dockedInfo || (!ownSheet && panels.wide))) ? null : (
        <ContentSheet
          show={ownSheet !== null}
          rect={layout.rect}
          windowWidth={width}
          windowHeight={height}
          popover={displayPopover}
          key={sheetContent.kind}
          heightRatio={sheetContent.kind === "display" ? 0.88 : sheetContent.kind === "info" ? 0.86 : 0.78}
          onClose={() => {
            if (sheetContent.kind === "info") {
              return new Promise<boolean>((resolve) => {
                void guardInspector(
                  () => {
                    sheetActions.close();
                    resolve(true);
                  },
                  () => resolve(false),
                );
              });
            }
            sheetActions.close();
            return true;
          }}
        >
          {sheetContent.kind === "display" ? (
            <DisplayOptionsScreen
              {...displayProps}
              sheetWidth={displayPopover ? 344 : Math.min(520, layout.rect.w)}
              onClose={sheetActions.close}
            />
          ) : sheetContent.kind === "tags" ? (
            <TagFilterModalScreen sheetWidth={Math.min(520, layout.rect.w)} onClose={sheetActions.close} />
          ) : sheetContent.kind === "info" ? (
            <InfoScreen
              key={sheetContent.itemId}
              itemId={sheetContent.itemId}
              sheetWidth={Math.min(520, layout.rect.w)}
              onClose={sheetActions.close}
              onNavigate={prefs.dispatch}
            />
          ) : null}
        </ContentSheet>
      )}

      {chromeVisible && !chrome.fullBleed && !ownSheet && !menu ? <BatchNotice /> : null}
      {canOpenDrawer ? (
        <View
          ref={drawer.modal}
          isUserInteractionEnabled={drawer.presented}
          layout={{ position: "absolute", left: 0, top: 0, width, height, overflow: "hidden" }}
          style={{ opacity: drawer.presented ? 1 : 0 }}
        >
          <View ref={drawer.scrim} layout={{ position: "absolute", left: 0, right: 0, top: 0, bottom: 0 }}>
            <Tap
              label={t("chrome.close_sidebar")}
              onTap={drawer.close}
              layout={{ flex: 1 }}
              style={{ background: css(palette.drawerScrim) }}
            >
              <View />
            </Tap>
          </View>
          <View
            ref={drawer.panel}
            gestureRecognizers={drawer.closeGestures}
            isUserInteractionEnabled={drawer.phase === "open" || drawer.phase === "tracking"}
            layout={{
              position: "absolute",
              top: useGlassPanels ? insets.top + sidebarInset : 0,
              left: insets.left + (useGlassPanels ? sidebarInset : 0),
              width: sidebarWidth,
              height: useGlassPanels ? sidebarChrome.panelHeight : sidebarFullHeight,
              paddingTop: useGlassPanels ? 0 : insets.top,
              overflow: "hidden",
            }}
            style={
              useGlassPanels
                ? {
                    cornerRadius: 24,
                    maskedCorners: cornersForMask(sidebarChrome.maskedCorners),
                    cornerCurve: "continuous",
                  }
                : { background: css(palette.sidebar) }
            }
          >
            {useGlassPanels ? (
              <LiquidGlassView
                ref={drawerGlassRef}
                animated={false}
                effect="regular"
                colorScheme={themeMode}
                tintColor={sidebarTint}
                layout={{
                  width: sidebarWidth,
                  height: drawerGlassHeight,
                  paddingBottom: sidebarChrome.glassBottomExtension,
                  overflow: "hidden",
                }}
                style={{ cornerRadius: 24, cornerCurve: "continuous" }}
              >
                <SolidControls value={true}>{sidebar}</SolidControls>
              </LiquidGlassView>
            ) : sidebar}
          </View>
        </View>
      ) : null}

      {menuContent === null ? null : (
        <ChromeMenu
          show={menu !== null}
          entries={menuContent.entries}
          anchor={menuContent.anchor}
          bounds={{
            x: menuContent.sidebar ? insets.left : layout.rect.x,
            y: insets.top,
            w: menuContent.sidebar ? (drawer.presented ? panels.usable : sidebarWidth) : layout.rect.w,
            h: height - insets.top - insets.bottom,
          }}
          windowWidth={width}
          windowHeight={height}
          ink={ink}
          onClose={() => setMenu(null)}
        />
      )}

      <ChromeCallout
        callout={chromeVisible && !scopeChanged && !owned && !menu ? callout : null}
        windowWidth={width}
        windowHeight={height}
        topInset={insets.top}
        bottomInset={insets.bottom}
        ink={ink}
      />
      {focused ? undo.toast : null}
    </View>
    </FrameToneProvider>
  );
}
