// One retained workspace, with independent transient drawer and persistent dock state.
import type { CollectionQuery, PaneMetrics, UtilityDestination, ViewerSequence, WorkspaceIntent } from "../studioContracts.ts";
import type { ColorFamily, Orientation } from "../logic.ts";
import type { Refine } from "../refine.ts";
import { usePhoenixCore, type PhoenixCoreStore } from "../store.tsx";
import type { PreferenceStore } from "../workspace/preferences.tsx";
import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { useUndoToast } from "../kit.tsx";
import type { IconName } from "../icons.tsx";
import type { RGBA } from "../../theme.ts";
import type { WallPreset } from "../routes.ts";
import { storage } from "../storage.ts";
import type { ContentTransitionKind } from "../motion.tsx";
import type { RailAction } from "./geometry.ts";
import type { MenuAnchor } from "./ChromeMenu.tsx";
import { watchBackground } from "../nativeBridge.ts";
import { goToSection, type SectionId, type SectionNavigation, type WorkspaceFolder } from "./sections.ts";
import { createFrameOverlayStore as createRawOverlayStore, createTransientRegistry, type Dismisser, type FrameOverlayStore as RawOverlayStore } from "./transient.ts";

export interface ChromeMenuEntry {
  readonly label: string;
  readonly icon?: IconName;
  readonly onPress: () => void;
  readonly disabled?: boolean;
  readonly active?: boolean;
  /** Drawn in the danger colour, like the native menu's destructive items. */
  readonly destructive?: boolean;
}

/** One rail / top-bar button. `menu` makes it open a menu instead of calling `onPress`. */
export interface ChromeAction extends RailAction {
  readonly badge?:number;
  readonly icon: IconName;
  /** Optional compact text glyph rendered instead of `icon` inside a rail button (e.g. `1×` speed). */
  readonly text?: string;
  readonly onPress?: () => void;
  readonly onPressWithAnchor?: (anchor: MenuAnchor) => void;
  readonly menu?: readonly ChromeMenuEntry[];
  readonly active?: boolean;
  readonly tint?: RGBA;
  readonly disabled?: boolean;
}

export interface ScreenChromeInput {
  readonly location?: readonly ChromeMenuEntry[];
  readonly stepper?: { parent: string; previous?: () => void; next?: () => void };
  readonly importMenu?: readonly ChromeMenuEntry[];
  readonly activeDestination?: string;
  readonly libraryKey?: string;
  readonly hasHistory?: boolean;
  readonly onCancelSelection?: () => void;
  readonly onDismissInfo?: () => void;
  readonly onQueue?: () => void;
  /** Changes when an action would affect a different item or workspace. */
  readonly scopeKey?: string;
  /** Screen title (top bar in horizontal modes on pushed screens; screens draw it in content otherwise). */
  readonly title?: string;
  readonly subtitle?: string;
  readonly onTitlePress?: () => void;
  readonly filmstripVisible?: boolean;
  /** A Back droplet is drawn and calls `onBack` (default: navigation.goBack). */
  readonly back?: boolean;
  readonly onBack?: () => void;
  /** The content has its own destination for a rightward drag. */
  readonly handlesRightSwipe?: boolean;
  /** Actions in priority order; the first `prominent` one folds into More last. */
  readonly actions?: readonly ChromeAction[];
  /** Optional separate rail capsule placed above `actions` (below Back), e.g. video playback controls. */
  readonly secondaryActions?: readonly ChromeAction[];
  /** Called whenever AppFrame's rail/top-bar ChromeMenu opens or closes. */
  readonly onMenuOpenChange?: (open: boolean) => void;
  /** The Viewer is "dark": clear dark glass, white ink, in both light and dark mode. */
  readonly tone?: "light" | "dark";
  /** Hide all chrome without changing the content rect (viewer tap-to-hide). */
  readonly hidden?: boolean;
  /** Section controls (default true). Pushed utility screens and the Viewer set false. */
  readonly sections?: boolean;
  /** Search control (default true). Utility screens and the Viewer set false. */
  readonly search?: boolean;
  /** Allow the docked folder sidebar on wide screens (default false). */
  readonly sidebar?: boolean;
  /** Span the entire window behind floating chrome (Viewer darkroom). */
  readonly fullBleed?: boolean;
  readonly activeSection?: SectionId | null;
  /** Currently open folder highlighted in the docked sidebar. */
  readonly activeFolderId?: string | null;
  /** Highlights the Desktop Sync footer row in the docked sidebar. */
  readonly libraryActive?: boolean;
  readonly searchActive?: boolean;
  /** Called when the Search control is tapped while the Search screen is already open. */
  readonly onSearchAgain?: () => void;
  /** Multi-select suppresses navigation gestures. */
  readonly selecting?: boolean;
  /** When true, horizontal TopBar renders only the `more` action (because a bottom thumb-zone dock carries the inline actions). */
  readonly topBarMoreOnly?: boolean;
}

export interface ScreenChrome extends ScreenChromeInput {
  readonly actions: readonly ChromeAction[];
  readonly secondaryActions: readonly ChromeAction[];
  readonly tone: "light" | "dark";
  readonly sections: boolean;
  readonly search: boolean;
  readonly sidebar: boolean;
  readonly fullBleed: boolean;
}

export interface SearchSnapshot {
  readonly searchQuery: string;
  readonly refine: Refine;
  readonly colorFamily: ColorFamily | null;
  readonly orientation: Orientation | null;
  readonly anyTags?: boolean;
  readonly searchFolderScope?: { readonly folderId: string; readonly name: string } | null;
}

export interface SearchTransition {
  readonly searchQuery?: string;
  readonly refine?: Refine;
  readonly colorFamily?: ColorFamily | null;
  readonly orientation?: Orientation | null;
  readonly anyTags?: boolean;
  readonly searchFolderScope?: { readonly folderId: string; readonly name: string } | null;
}

/** Every browsable view rendered inside the single persistent root Workspace AppFrame. */
export type WorkspaceView =
  | { readonly kind: "section"; readonly section: SectionId }
  | { readonly kind: "folder"; readonly stack: readonly WorkspaceFolder[]; readonly returnView: WorkspaceView; readonly returnViewer?: ViewerSequence; readonly returnSearches?: readonly (SearchSnapshot | undefined)[] }
  | { readonly kind: "collection"; readonly query: CollectionQuery; readonly title?: string; readonly returnView: WorkspaceView; readonly returnViewer?: ViewerSequence; readonly returnSearch?: SearchSnapshot }
  | {
      readonly kind: "utility";
      readonly destination: UtilityDestination;
      readonly initialBoardId?: string;
      readonly navSeq?: number;
      readonly returnView: WorkspaceView;
      readonly returnViewer?: ViewerSequence;
      readonly returnSearch?: SearchSnapshot;
    }
  | { readonly kind: "preset"; readonly preset: WallPreset; readonly returnTo: SectionId }
  | { readonly kind: "search"; readonly editing: boolean; readonly returnView: WorkspaceView; readonly originFolder?: WorkspaceFolder; readonly returnViewer?: ViewerSequence; readonly returnSearch?: SearchSnapshot }
  | { readonly kind: "library"; readonly returnView: WorkspaceView; readonly openPair?: boolean };

type Dispatch = (intent: WorkspaceIntent) => void;
interface ChromePrefsValue {
  readonly dispatch: Dispatch;
  readonly dispatcher: { current: Dispatch | null };
  readonly openDestination: (intent: Extract<WorkspaceIntent, {kind:"openUtility" | "openCollection"}>) => void;
  readonly sidebarOpen: boolean;
  readonly setSidebarOpen: (open: boolean) => void;
  readonly workspaceView: WorkspaceView;
  readonly transitionKind: ContentTransitionKind;
  /** Derived active top-level section for chrome highlight (null in Search / Desktop Sync). */
  readonly activeSection: SectionId | null;
  /** Active folder drill-down stack when viewing a workspace folder. */
  readonly folderStack: readonly WorkspaceFolder[];
  readonly selectSection: (id: SectionId) => void;
  readonly openWorkspaceFolder: (folder: WorkspaceFolder, mode?: "replace" | "push") => void;
  readonly replaceTopWorkspaceFolder: (folder: WorkspaceFolder) => void;
  readonly popWorkspaceFolder: () => void;
  readonly resetLibraryHistory: () => void;
  readonly openWorkspacePreset: (preset: WallPreset) => void;
  readonly openWorkspaceSearch: (editing?: boolean, next?: SearchTransition) => void;
  /** Opens Search with `tag` added to its include filter (Info and tag-chip taps). */
  readonly openWorkspaceTagSearch: (tag: string) => void;
  /** A tag handed to Search by `openWorkspaceTagSearch`; `seq` changes on every hand-off. */
  readonly pendingSearchTag: { readonly tag: string; readonly seq: number } | null;
  readonly consumeSearchTag: (seq: number) => void;
  readonly openWorkspaceLibrary: (openPair?: boolean) => void;
  readonly popWorkspaceView: () => void;
  /** The root navigator, registered by `SectionGate`. */
  readonly navigation: { current: SectionNavigation | null };
  /** Live sequence of the active pushed Viewer route, used to restore Viewer context on Back. */
  readonly activeViewer: { current: ViewerSequence | null };
  /** Registers a closer for a transient surface; see `transient.ts`. Returns the unregister function. */
  readonly registerTransient: (close: Dismisser) => () => void;
  /** Closes every registered transient surface (menus, callouts, sheets, pickers). */
  readonly dismissTransient: () => void;
}

const SIDEBAR_KEY = "chromeSidebar";

function readSidebar(): boolean {
  try { return storage.getString(SIDEBAR_KEY) !== "closed"; } catch { return true; }
}

const ChromeCtx = createContext<ChromePrefsValue | null>(null);

export function ChromeProvider({ children }: { readonly children: ReactNode }) {
  const phoenix = usePhoenixCore();
  const { studioPrefs, setStudioPrefs } = phoenix as PhoenixCoreStore & PreferenceStore;
  const searchStateRef = useRef<SearchSnapshot>({
    searchQuery: phoenix.searchQuery,
    refine: phoenix.refine,
    colorFamily: phoenix.colorFamily,
    orientation: phoenix.orientation,
    anyTags: phoenix.anyTags,
  });
  searchStateRef.current = {
    searchQuery: phoenix.searchQuery,
    refine: phoenix.refine,
    colorFamily: phoenix.colorFamily,
    orientation: phoenix.orientation,
    anyTags: phoenix.anyTags,
    searchFolderScope: phoenix.searchFolderScope,
  };
  const searchActionsRef = useRef({
    setSearchQuery: phoenix.setSearchQuery,
    setRefine: phoenix.setRefine,
    setColorFamily: phoenix.setColorFamily,
    setOrientation: phoenix.setOrientation,
    setAnyTags: phoenix.setAnyTags,
    setSearchFolderScope: phoenix.setSearchFolderScope,
  });
  searchActionsRef.current = {
    setSearchQuery: phoenix.setSearchQuery,
    setRefine: phoenix.setRefine,
    setColorFamily: phoenix.setColorFamily,
    setOrientation: phoenix.setOrientation,
    setAnyTags: phoenix.setAnyTags,
    setSearchFolderScope: phoenix.setSearchFolderScope,
  };
  const dispatcher = useRef<Dispatch | null>(null);
  const dispatch = useCallback<Dispatch>(intent => dispatcher.current?.(intent), []);
  const [localOpen, setOpen] = useState<boolean>(readSidebar);
  const sidebarOpen = studioPrefs ? !studioPrefs.wideSidebarCollapsed : localOpen;
  const [workspaceView, commitWorkspaceView] = useState<WorkspaceView>({ kind: "section", section: "files" });
  const workspaceViewRef = useRef<WorkspaceView>(workspaceView);
  workspaceViewRef.current = workspaceView;
  const [transitionKind, setTransitionKind] = useState<ContentTransitionKind>("peer");
  const navigation = useRef<SectionNavigation | null>(null);
  const activeViewer = useRef<ViewerSequence | null>(null);
  const [pendingSearchTag, setPendingSearchTag] = useState<{ readonly tag: string; readonly seq: number } | null>(null);
  const tagSeq = useRef(0);
  const utilityNavSeq = useRef(0);
  const transient = useRef(createTransientRegistry()).current;
  const registerTransient = transient.register;
  const dismissTransient = transient.dismissAll;

  // Dismiss the outgoing view before publishing its replacement. A sheet opened by the
  // destination (e.g. the Tags shortcut) must never be dismissed by the previous route.
  const setWorkspaceView = useCallback((next: Parameters<typeof commitWorkspaceView>[0]) => {
    dismissTransient();
    commitWorkspaceView(next);
  }, [dismissTransient]);

  // Leaving the foreground (app switcher, Control Centre, Home) closes them too.
  useEffect(() => {
    watchBackground(dismissTransient);
    return () => watchBackground();
  }, [dismissTransient]);

  const setSidebarOpen = useCallback((open: boolean) => {
    setOpen(open);
    setStudioPrefs?.({ wideSidebarCollapsed: !open });
    try { storage.set(SIDEBAR_KEY, open ? "open" : "closed"); } catch { /* persistence is a convenience */ }
  }, [setStudioPrefs]);

  const takeReturnViewer = useCallback((): ViewerSequence | undefined => {
    const routes = navigation.current?.getState().routes ?? [];
    if (routes.length > 1 && routes[routes.length - 1]?.name === "Viewer" && activeViewer.current) {
      return { ...activeViewer.current };
    }
    return undefined;
  }, []);

  const popToRootIfNeeded = useCallback(() => {
    const routes = navigation.current?.getState().routes ?? [];
    if (routes.length > 1) navigation.current?.popToTop();
  }, []);

  const selectSection = useCallback((id: SectionId) => {
    const live: SectionNavigation = {
      getState: () => navigation.current?.getState() ?? { routes: [] },
      popToTop: () => navigation.current?.popToTop(),
      push: (name, params) => navigation.current?.push(name, params),
    };
    searchActionsRef.current.setColorFamily(null);
    searchActionsRef.current.setOrientation(null);
    setTransitionKind("peer");
    goToSection(live, id, (next) => {
      setWorkspaceView({ kind: "section", section: next });
    });
  }, [setWorkspaceView]);

  const openDestination = useCallback<ChromePrefsValue["openDestination"]>(intent => {
    const returnViewer = takeReturnViewer();
    const returnSearch: SearchSnapshot = { ...searchStateRef.current };
    searchActionsRef.current.setColorFamily(null);
    searchActionsRef.current.setOrientation(null);
    setTransitionKind("push");
    setWorkspaceView(prev => {
      const returnView = returnViewer
        ? prev
        : (prev.kind === "collection" && intent.kind === "openCollection") ||
          (prev.kind === "utility" && intent.kind === "openUtility")
          ? prev.returnView
          : prev;
      if (intent.kind === "openCollection") {
        return {
          kind: "collection",
          query: intent.query,
          title: intent.title,
          returnView,
          returnSearch,
          ...(returnViewer ? { returnViewer } : {}),
        };
      }
      return {
        kind: "utility",
        destination: intent.destination,
        ...(intent.initialBoardId ? { initialBoardId: intent.initialBoardId } : {}),
        navSeq: ++utilityNavSeq.current,
        returnView,
        returnSearch,
        ...(returnViewer ? { returnViewer } : {}),
      };
    });
    popToRootIfNeeded();
  }, [popToRootIfNeeded, setWorkspaceView, takeReturnViewer]);

  const openWorkspaceFolder = useCallback((folder: WorkspaceFolder, mode: "replace" | "push" = "replace") => {
    const returnViewer = takeReturnViewer();
    const isPush = mode === "push" || Boolean(returnViewer);
    const snapshot: SearchSnapshot | undefined = isPush ? { ...searchStateRef.current } : undefined;
    searchActionsRef.current.setColorFamily(null);
    searchActionsRef.current.setOrientation(null);
    setTransitionKind(isPush ? "push" : "peer");
    setWorkspaceView((prev) => {
      if (returnViewer) {
        return { kind: "folder", stack: [folder], returnView: prev, returnViewer, returnSearches: [snapshot] };
      }
      if (mode === "push" && prev.kind === "folder") {
        const baseSearches = prev.returnSearches ?? prev.stack.map(() => undefined);
        return { ...prev, stack: [...prev.stack, folder], returnSearches: [...baseSearches, snapshot] };
      }
      return {
        kind: "folder",
        stack: [folder],
        returnView: prev.kind === "folder" ? prev.returnView : prev,
        returnSearches: [snapshot],
      };
    });
    popToRootIfNeeded();
  }, [popToRootIfNeeded, setWorkspaceView, takeReturnViewer]);

  const replaceTopWorkspaceFolder = useCallback((folder: WorkspaceFolder) => {
    setTransitionKind("peer");
    setWorkspaceView((prev) => {
      if (prev.kind !== "folder" || prev.stack.length === 0) return { kind: "folder", stack: [folder], returnView: prev.kind === "folder" ? prev.returnView : prev };
      return { ...prev, stack: [...prev.stack.slice(0, -1), folder] };
    });
  }, [setWorkspaceView]);

  const popWorkspaceFolder = useCallback(() => {
    const current = workspaceViewRef.current;
    const restoreSearch =
      current.kind === "folder" && current.returnSearches?.length
        ? current.returnSearches[current.returnSearches.length - 1]
        : undefined;
    setTransitionKind("pop");
    setWorkspaceView((prev) => {
      if (prev.kind !== "folder") return prev;
      const next = prev.stack.slice(0, -1);
      const nextSearches = prev.returnSearches?.slice(0, -1);
      return next.length === 0
        ? prev.returnView
        : { ...prev, stack: next, ...(nextSearches ? { returnSearches: nextSearches } : {}) };
    });
    if (restoreSearch) {
      searchActionsRef.current.setSearchQuery(restoreSearch.searchQuery);
      searchActionsRef.current.setRefine(restoreSearch.refine);
      searchActionsRef.current.setColorFamily(restoreSearch.colorFamily);
      searchActionsRef.current.setOrientation(restoreSearch.orientation);
      if (restoreSearch.anyTags !== undefined) searchActionsRef.current.setAnyTags(restoreSearch.anyTags);
      if (restoreSearch.searchFolderScope !== undefined) searchActionsRef.current.setSearchFolderScope(restoreSearch.searchFolderScope);
    }
  }, [setWorkspaceView]);

  const resetLibraryHistory = useCallback(() => {
    setPendingSearchTag(null);
    setTransitionKind("peer");
    const home = { kind: "section", section: "files" } as const;
    // Keep the pairing form and any error visible, but never go Back to a
    // folder, tag, or saved search belonging to a different desktop.
    setWorkspaceView(prev => prev.kind === "library" ? { kind: "library", returnView: home } : home);
  }, [setWorkspaceView]);

  const openWorkspacePreset = useCallback((preset: WallPreset) => {
    if (preset === "all") {
      selectSection("files");
      return;
    }
    setTransitionKind("push");
    setWorkspaceView({ kind: "preset", preset, returnTo: "files" });
    popToRootIfNeeded();
  }, [popToRootIfNeeded, selectSection, setWorkspaceView]);

  const openWorkspaceSearch = useCallback((editing = false, next?: SearchTransition) => {
    const returnViewer = takeReturnViewer();
    const returnSearch: SearchSnapshot = { ...searchStateRef.current };
    if (next) {
      if (next.colorFamily !== undefined) searchActionsRef.current.setColorFamily(next.colorFamily);
      if (next.orientation !== undefined) searchActionsRef.current.setOrientation(next.orientation);
      if (next.refine !== undefined) searchActionsRef.current.setRefine(next.refine);
      if (next.searchQuery !== undefined) searchActionsRef.current.setSearchQuery(next.searchQuery);
      if (next.anyTags !== undefined) searchActionsRef.current.setAnyTags(next.anyTags);
      if (next.searchFolderScope !== undefined) searchActionsRef.current.setSearchFolderScope(next.searchFolderScope);
    }
    setTransitionKind("push");
    setWorkspaceView((prev) => {
      if (prev.kind === "search" && !returnViewer && next === undefined) return prev;
      const returnView = returnViewer || next !== undefined ? prev : prev.kind === "library" ? prev.returnView : prev;
      const originFolder =
        prev.kind === "folder"
          ? prev.stack[prev.stack.length - 1]
          : prev.kind === "search"
            ? prev.originFolder
            : undefined;
      return {
        kind: "search",
        editing,
        returnView,
        ...(originFolder ? { originFolder } : {}),
        ...(returnViewer ? { returnViewer } : {}),
        returnSearch,
      };
    });
    popToRootIfNeeded();
  }, [popToRootIfNeeded, setWorkspaceView, takeReturnViewer]);

  const openWorkspaceTagSearch = useCallback((tag: string) => {
    tagSeq.current += 1;
    setPendingSearchTag({ tag, seq: tagSeq.current });
    openWorkspaceSearch(false, { refine: {}, colorFamily: null, searchQuery: "", anyTags: false, searchFolderScope: null });
  }, [openWorkspaceSearch]);

  const consumeSearchTag = useCallback((seq: number) => {
    setPendingSearchTag((current) => (current !== null && current.seq === seq ? null : current));
  }, []);

  const openWorkspaceLibrary = useCallback((openPair = false) => {
    setTransitionKind("peer");
    setWorkspaceView((prev) => {
      if (prev.kind === "library" && Boolean(prev.openPair) === openPair) return prev;
      const returnView = prev.kind === "library" ? prev.returnView : prev.kind === "search" ? prev.returnView : prev;
      return { kind: "library", returnView, ...(openPair ? { openPair: true } : {}) };
    });
    popToRootIfNeeded();
  }, [popToRootIfNeeded, setWorkspaceView]);

  const popWorkspaceView = useCallback(() => {
    const current = workspaceViewRef.current;
    const restoreViewer =
      current.kind === "folder"
        ? current.stack.length <= 1
          ? current.returnViewer
          : undefined
        : "returnViewer" in current
          ? current.returnViewer
          : undefined;
    const restoreSearch =
      current.kind === "folder"
        ? current.returnSearches?.length
          ? current.returnSearches[current.returnSearches.length - 1]
          : undefined
        : "returnSearch" in current
          ? current.returnSearch
          : undefined;
    setTransitionKind("pop");
    setWorkspaceView((prev) => {
      if (prev.kind === "folder") {
        const next = prev.stack.slice(0, -1);
        const nextSearches = prev.returnSearches?.slice(0, -1);
        return next.length === 0
          ? prev.returnView
          : { ...prev, stack: next, ...(nextSearches ? { returnSearches: nextSearches } : {}) };
      }
      if (prev.kind === "preset") return { kind: "section", section: prev.returnTo };
      if ("returnView" in prev) return prev.returnView;
      if (prev.kind === "section" && prev.section !== "files") return {kind:"section",section:"files"};
      return prev;
    });
    if (restoreSearch) {
      searchActionsRef.current.setSearchQuery(restoreSearch.searchQuery);
      searchActionsRef.current.setRefine(restoreSearch.refine);
      searchActionsRef.current.setColorFamily(restoreSearch.colorFamily);
      searchActionsRef.current.setOrientation(restoreSearch.orientation);
      if (restoreSearch.anyTags !== undefined) searchActionsRef.current.setAnyTags(restoreSearch.anyTags);
      if (restoreSearch.searchFolderScope !== undefined) searchActionsRef.current.setSearchFolderScope(restoreSearch.searchFolderScope);
    }
    if (restoreViewer) {
      navigation.current?.push("Viewer", restoreViewer);
    }
  }, [setWorkspaceView]);

  const activeSection: SectionId | null = workspaceView.kind === "section"
    ? workspaceView.section
    : workspaceView.kind === "folder" || workspaceView.kind === "preset"
      ? "folders"
      : null;

  const folderStack: readonly WorkspaceFolder[] = workspaceView.kind === "folder" ? workspaceView.stack : [];

  const value = useMemo(
    () => ({
      dispatch, dispatcher, openDestination,
      sidebarOpen,
      setSidebarOpen,
      workspaceView,
      transitionKind,
      activeSection,
      folderStack,
      selectSection,
      openWorkspaceFolder,
      replaceTopWorkspaceFolder,
      popWorkspaceFolder,
      resetLibraryHistory,
      openWorkspacePreset,
      openWorkspaceSearch,
      openWorkspaceTagSearch,
      pendingSearchTag,
      consumeSearchTag,
      openWorkspaceLibrary,
      popWorkspaceView,
      navigation,
      activeViewer,
      registerTransient,
      dismissTransient,
    }),
    [
      dispatch, openDestination,
      sidebarOpen,
      setSidebarOpen,
      workspaceView,
      transitionKind,
      activeSection,
      folderStack,
      selectSection,
      openWorkspaceFolder,
      replaceTopWorkspaceFolder,
      popWorkspaceFolder,
      resetLibraryHistory,
      openWorkspacePreset,
      openWorkspaceSearch,
      openWorkspaceTagSearch,
      pendingSearchTag,
      consumeSearchTag,
      openWorkspaceLibrary,
      popWorkspaceView,
      registerTransient,
      dismissTransient,
    ],
  );
  return <ChromeCtx value={value}>{children}</ChromeCtx>;
}

export function useChromePrefs(): ChromePrefsValue {
  const value = useContext(ChromeCtx);
  if (value === null) throw new Error("useChromePrefs needs a ChromeProvider");
  return value;
}

/**
 * Registers `close` as a transient surface: the shell calls it on section/route changes, when the
 * viewer opens and when the app backgrounds. Pass a function that closes the surface idempotently.
 */
export function useDismissOnNavigate(close: Dismisser): void {
  const { registerTransient } = useChromePrefs();
  const latest = useRef(close);
  latest.current = close;
  useLayoutEffect(() => registerTransient(() => latest.current()), [registerTransient]);
}

/** Switches top-level section in place via the persistent root workspace. */
export function useSectionRouter(): (id: SectionId) => void {
  return useChromePrefs().selectSection;
}

/** Declares a screen's chrome with the defaults applied. Pass the result to `<AppFrame chrome={...}>`. */
export function useScreenChrome(input: ScreenChromeInput): ScreenChrome {
  return {
    ...input,
    actions: input.actions ?? [],
    secondaryActions: input.secondaryActions ?? [],
    tone: input.tone ?? "light",
    sections: input.sections ?? true,
    search: input.search ?? true,
    sidebar: input.sidebar ?? false,
    fullBleed: input.fullBleed ?? false,
  };
}

/** What AppFrame tells its children about the room it left them. */
export interface FrameInfo {
  readonly metrics: PaneMetrics;
  readonly inspectorWidth: number;
  readonly mode: "rail" | "horizontal";
  /** Content width/height after the rail strip, side insets and a docked sidebar (or full window when fullBleed). */
  readonly width: number;
  readonly height: number;
  /**
   * The AppFrame content rect's horizontal extent in window coordinates (rail strip, side insets and
   * docked sidebar excluded). Differs from `width` only when the screen is full-bleed.
   */
  readonly contentX: number;
  readonly contentW: number;
  /** Scroll padding that clears the floating top bar (or the raw insets in rail mode). */
  readonly scrollTop: number;
  readonly scrollBottom: number;
  /** Rail and root horizontal poses draw no title in the bar: screens draw it as the first content row. */
  readonly titleInContent: boolean;
  readonly sidebarDocked: boolean;
  /** Active chrome tone ("dark" in the darkroom Viewer, "light" elsewhere). */
  readonly tone?: "light" | "dark";
}

/** Forces nested GlassSurface / GlassSheetCard instances to render opaque solid fallbacks (prevents glass-inside-glass). */
export const SolidControls = createContext(false);

const FrameToneCtx = createContext<"light" | "dark">("light");
export const FrameToneProvider = FrameToneCtx;

export function useFrameTone(): "light" | "dark" {
  return useContext(FrameToneCtx);
}

export const FrameUndoContext = createContext<ReturnType<typeof useUndoToast> | null>(null);

export function useFrameUndo() {
  const undo = useContext(FrameUndoContext);
  if (!undo) throw new Error("useFrameUndo needs a FrameUndoProvider");
  return undo;
}

const FrameCtx = createContext<FrameInfo | null>(null);
export const FrameProvider = FrameCtx;

export function useFrameInfo(): FrameInfo {
  const value = useContext(FrameCtx);
  if (value === null) throw new Error("useFrameInfo needs an AppFrame");
  return value;
}

export type FrameOverlayStore = RawOverlayStore<ReactNode>;
export function createFrameOverlayStore(): FrameOverlayStore {
  return createRawOverlayStore<ReactNode>();
}

const FrameOverlayCtx = createContext<FrameOverlayStore | null>(null);
export const FrameOverlayProvider = FrameOverlayCtx;

let nextOverlayPortalId = 1;

/**
 * Renders `children` into the enclosing `AppFrame`'s full-screen overlay host (above Rail, TopBar,
 * and docked Sidebar) so dimming scrims cover the whole screen and tapping the sidebar or rail
 * dismisses the overlay. Falls back to inline rendering when outside `AppFrame`.
 */
export function FrameOverlayPortal({ active, children }: { readonly active: boolean; readonly children: ReactNode }) {
  const controller = useContext(FrameOverlayCtx);
  const idRef = useRef<number>(0);
  if (idRef.current === 0) idRef.current = nextOverlayPortalId++;
  const mountedRef = useRef(false);

  useLayoutEffect(() => {
    if (!controller) return;
    if (active) {
      mountedRef.current = true;
      controller.set(idRef.current, children);
    } else if (mountedRef.current) {
      mountedRef.current = false;
      controller.remove(idRef.current);
    }
  });

  useLayoutEffect(() => {
    const id = idRef.current;
    return () => {
      if (controller && mountedRef.current) {
        mountedRef.current = false;
        controller.remove(id);
      }
    };
  }, [controller]);

  if (!controller) return active ? <>{children}</> : null;
  return null;
}

export function useWorkspaceDispatch() {
  return useChromePrefs().dispatch;
}

export function usePaneMetrics(): PaneMetrics {
  return useFrameInfo().metrics;
}
