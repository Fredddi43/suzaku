// Home retains the frame while the collection, utility body or search changes.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { useT, type TranslationKey } from "../../i18n/index.ts";
import { FocusSearch } from "../inputs.tsx";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { useChromePrefs, useScreenChrome, type ChromeAction, type ChromeMenuEntry } from "../chrome/ChromeContext.tsx";
import { useActiveSheet, useSheet } from "../chrome/ContentSheet.tsx";
import { collectionTitle, desktopSyncLabel } from "../chrome/sections.ts";
import { breadcrumbFor, childFoldersOf, folderIndex, type SortId } from "../logic.ts";
import { blockingLockedFolder, formatCount, isFolderPasswordProtectedInTree } from "../protocol.ts";
import { Label, Tap, useTheme, useImporter, useSafeFrame, useToast } from "../kit.tsx";
import { ContentStage } from "../motion.tsx";
import { dismissKeyboard, sharedFiles } from "../nativeBridge.ts";
import { smartFolder } from "../refine.ts";
import type { RootRoutes, WallPreset } from "../routes.ts";
import { readSearches } from "../search.ts";
import { storage } from "../storage.ts";
import type { CollectionQuery, CollectionSort, UtilityDestination, WorkspaceIntent } from "../studioContracts.ts";
import { usePhoenixCore } from "../store.tsx";
import { Gallery, useGallery } from "../workspace/gallery.tsx";
import { builtins, presetLabel, type StudioLibrary } from "../workspace/library.ts";
import { useSetThemeChoice, useThemeChoice, type PreferenceStore } from "../workspace/preferences.tsx";
import { LoadedDuplicates, utilityBody } from "../workspace/utilities.tsx";
import { AssistantBody, useAssistantChromeActions } from "./AssistantScreen.tsx";
import { HomeBody, LockedFolderPrompt, type DirectoryHistory } from "./FoldersScreen.tsx";
import { trashMenu } from "./LibraryScreen.tsx";
import { SearchWorkspaceBody } from "./SearchScreen.tsx";
import { ServerBody } from "./ServerScreen.tsx";
import { useSetTagFilterSession, useWallFilters } from "./wallFilters.tsx";

const titleKeys: Record<UtilityDestination | WallPreset, TranslationKey> = {
  all: "nav.all_items",
  videos: "nav.videos",
  favourites: "nav.favorites",
  tags: "nav.all_tags",
  trash: "nav.trash",
  duplicates: "nav.duplicates",
  smartFolders: "nav.smart_folders",
  boards: "nav.boards",
  assistant: "nav.assistant",
  settings: "nav.settings",
  libraryHub: "nav.desktop_sync",
  search: "nav.search",
};
function collectionSort(sort: SortId): CollectionSort {
  return {
    key: sort === "oldest" || sort === "newest" ? "created" : sort,
    direction: sort === "name" || sort === "oldest" ? "asc" : "desc",
  };
}

const EMPTY_CHROME_ACTIONS: readonly ChromeAction[] = [];

/** Subscribes to Assistant message state only while the Assistant tab is active. */
function AssistantChromeActionsBridge({
  onChange,
}: {
  readonly onChange: (actions: readonly ChromeAction[]) => void;
}) {
  const actions = useAssistantChromeActions();
  useLayoutEffect(() => {
    onChange(actions);
  }, [actions, onChange]);
  useEffect(() => () => onChange(EMPTY_CHROME_ACTIONS), [onChange]);
  return null;
}

export function WorkspaceScreen() {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const store = usePhoenixCore();
  const library = store as StudioLibrary & PreferenceStore;
  const sheet = useSheet();
  const activeSheet = useActiveSheet();
  const prefs = useChromePrefs();
  const { insets, height } = useSafeFrame();
  const { toast, show } = useToast();
  const { palette } = useTheme();
  const scheme = useThemeChoice();
  const setScheme = useSetThemeChoice();
  const {
    workspaceView: view,
    transitionKind,
    folderStack,
    openWorkspaceLibrary,
    resetLibraryHistory,
    popWorkspaceView,
    dispatch,
  } = prefs;
  const { folders, selectionMode, demoMode, serverUrl, libraryStats } = store;
  const profile = demoMode ? "sample" : serverUrl;
  const history = useMemo<DirectoryHistory>(() => new Map(), [profile]);
  const previousHistory = useRef(history);
  const [queuePage, setQueuePage] = useState(false);
  const [localRecursive, setRecursive] = useState(true);
  const recursive = library.studioPrefs?.includeSubfolders ?? localRecursive;
  const setStudioPrefs = library.setStudioPrefs;
  const toggleRecursive = useCallback(() => {
    setRecursive(!recursive);
    setStudioPrefs?.({ includeSubfolders: !recursive });
  }, [recursive, setStudioPrefs]);
  const filters = useWallFilters();
  const [assistantActions, setAssistantActions] = useState<readonly ChromeAction[]>(EMPTY_CHROME_ACTIONS);
  const [activeBoardId, setActiveBoardId] = useState<string | null>(null);
  const draft = useRef<CollectionQuery | undefined>(undefined);
  const [sharedCount, setSharedCount] = useState(0);
  useEffect(() => {
    let active = true;
    void sharedFiles().then(
      (names) => {
        if (active) setSharedCount(names.length);
      },
      () => {},
    );
    if (store.inboxRevision > 0) openWorkspaceLibrary();
    return () => {
      active = false;
    };
  }, [store.inboxRevision, openWorkspaceLibrary]);
  useLayoutEffect(() => {
    if (previousHistory.current === history) return;
    previousHistory.current = history;
    setQueuePage(false);
    resetLibraryHistory();
  }, [history, resetLibraryHistory]);
  useEffect(() => {
    if (view.kind !== "library") setQueuePage(false);
  }, [view.kind]);

  const activeFolder = folderStack[folderStack.length - 1];
  const folderId = activeFolder?.folderId;
  const folder = folderId ? folderIndex(folders).byId.get(folderId) : undefined;
  const blocker = useMemo(() => (folderId ? blockingLockedFolder(folders, folderId) : null), [folders, folderId]);
  const isProtected = useMemo(() => (folderId ? isFolderPasswordProtectedInTree(folders, folderId) : false), [folders, folderId]);
  const [unlockPassword, setUnlockPassword] = useState("");
  const [unlockError, setUnlockError] = useState("");
  const [unlockBusy, setUnlockBusy] = useState(false);
  useEffect(() => {
    setUnlockPassword("");
    setUnlockError("");
    setUnlockBusy(false);
  }, [folderId]);
  const submitUnlock = useCallback(async () => {
    if (unlockBusy || !blocker || !unlockPassword) return;
    setUnlockBusy(true);
    setUnlockError("");
    void dismissKeyboard();
    try {
      await store.unlockFolder(blocker.id, unlockPassword);
      setUnlockPassword("");
      setUnlockError("");
      show(t("foldersui.unlocked_named", { name: blocker.name }));
    } catch (error) {
      setUnlockError(error instanceof Error ? error.message : t("foldersui.incorrect_password"));
    } finally {
      setUnlockBusy(false);
    }
  }, [unlockBusy, blocker, unlockPassword, store, show, t]);
  const relockFolder = useCallback(async () => {
    if (unlockBusy || !folderId) return;
    setUnlockBusy(true);
    try {
      await store.lockFolder(folderId);
      show(t("foldersui.locked_named", { name: folder?.name ?? activeFolder?.name ?? t("chrome.folder") }));
    } catch (error) {
      show(error instanceof Error ? error.message : t("foldersui.could_not_lock"));
    } finally {
      setUnlockBusy(false);
    }
  }, [unlockBusy, folderId, store, show, t, folder?.name, activeFolder?.name]);
  const path = useMemo(() => (folderId ? breadcrumbFor(folders, folderId) : []), [folders, folderId]);
  const parent =
    path
      .slice(0, -1)
      .map((entry) => entry.name)
      .join(" › ") || t("nav.folders");
  const siblings = useMemo(() => (folder ? childFoldersOf(folders, folder.parentId) : []), [folders, folder]);
  const position = siblings.findIndex((entry) => entry.id === folderId);
  const step = (delta: number) => {
    const next = siblings[position + delta];
    if (next) prefs.replaceTopWorkspaceFolder({ folderId: next.id, name: next.name });
  };
  const importer = useImporter(show, folderId);
  const preset = view.kind === "preset" ? view.preset : null;
  const utility = view.kind === "utility" ? view.destination : null;
  const isAssistant = view.kind === "section" && view.section === "assistant";
  const isServer = view.kind === "library" || utility === "settings";
  const query = useMemo<CollectionQuery | null>(() => {
    const sort = collectionSort(store.sort);
    if (view.kind === "collection") return view.query;
    if (folderId) return blocker ? null : { base: { kind: "folder", folderId, recursive }, sort };
    if (preset === "trash") return { base: { kind: "trash" }, sort };
    if (preset === "favourites") return { base: { kind: "favorites" }, sort };
    if (preset === "videos") return { base: { kind: "all" }, kinds: ["video"], sort };
    if (preset || (view.kind === "section" && view.section === "files")) return { base: { kind: "all" }, sort };
    return null;
  }, [view, folderId, blocker, recursive, preset, store.sort]);
  const gallery = useGallery(query, filters);
  const { trashedItems, loadTrash } = store;
  const trashLegacy = gallery.trash && !gallery.page.enabled;
  useEffect(() => {
    if (trashLegacy) void loadTrash();
  }, [trashLegacy]);
  const tags = useSetTagFilterSession();
  const scope = gallery.scope;
  const openTags = useCallback(() => {
    tags.open("workspace", { items: scope, filters });
    sheet.openTags();
  }, [tags, scope, filters, sheet]);
  useEffect(() => {
    if (query) tags.sync("workspace", { items: scope, filters });
  }, [tags, scope, filters, query]);
  const viewKey =
    view.kind === "collection"
      ? JSON.stringify(view.query)
      : view.kind + ":" + (folderId ?? utility ?? preset ?? prefs.activeSection ?? "");
  const previous = useRef(viewKey);
  type SavedFilters = {
    tagFilter: typeof filters.tagFilter;
    formats: typeof filters.formats;
    rating: typeof filters.rating;
    kinds: typeof filters.kinds;
    shape: typeof filters.shape;
    unseenOnly: boolean;
    favoritesOnly: boolean;
  };
  const savedFilters = useRef(new Map<string, SavedFilters>());
  const liveFilterState = useRef<SavedFilters>({
    tagFilter: filters.tagFilter,
    formats: filters.formats,
    rating: filters.rating,
    kinds: filters.kinds,
    shape: filters.shape,
    unseenOnly: filters.unseenOnly,
    favoritesOnly: filters.favoritesOnly,
  });
  liveFilterState.current = {
    tagFilter: filters.tagFilter,
    formats: filters.formats,
    rating: filters.rating,
    kinds: filters.kinds,
    shape: filters.shape,
    unseenOnly: filters.unseenOnly,
    favoritesOnly: filters.favoritesOnly,
  };
  useLayoutEffect(() => {
    if (previous.current === viewKey) return;
    const fromKey = previous.current;
    previous.current = viewKey;
    if (transitionKind === "push") {
      savedFilters.current.set(fromKey, { ...liveFilterState.current });
      filters.clear();
    } else if (transitionKind === "pop") {
      const restored = savedFilters.current.get(viewKey);
      savedFilters.current.delete(viewKey);
      if (restored) {
        filters.setTagFilter(restored.tagFilter);
        filters.setFormats(restored.formats);
        filters.setRating(restored.rating);
        filters.setKinds(restored.kinds);
        filters.setShape(restored.shape);
        filters.setUnseenOnly(restored.unseenOnly);
        filters.setFavoritesOnly(restored.favoritesOnly);
      } else {
        filters.clear();
      }
    } else {
      savedFilters.current.clear();
      filters.clear();
    }
    store.clearSelection();
    sheet.close();
    if (preset === "tags") openTags();
  }, [viewKey, transitionKind, filters, store, sheet, preset, openTags]);

  // Clear hidden selections when gallery predicates change so batch actions never mutate filtered-out items.
  const filterPredicateKey = useMemo(
    () =>
      JSON.stringify([
        filters.tagFilter,
        filters.formats,
        filters.rating,
        filters.kinds,
        filters.shape,
        filters.unseenOnly,
        filters.favoritesOnly,
        store.colorFamily,
        store.orientation,
      ]),
    [
      filters.tagFilter,
      filters.formats,
      filters.rating,
      filters.kinds,
      filters.shape,
      filters.unseenOnly,
      filters.favoritesOnly,
      store.colorFamily,
      store.orientation,
    ],
  );
  const lastFilterPredicateKey = useRef(filterPredicateKey);
  useLayoutEffect(() => {
    if (lastFilterPredicateKey.current === filterPredicateKey) return;
    lastFilterPredicateKey.current = filterPredicateKey;
    if (store.selectionMode && query) store.clearSelection();
  }, [filterPredicateKey, store, query]);

  const currentScope = useRef("");
  currentScope.current = JSON.stringify([profile, viewKey]);
  const openQueue = () => {
    openWorkspaceLibrary();
    setQueuePage(true);
  };
  const back = queuePage ? () => setQueuePage(false) : popWorkspaceView;
  const handle = (intent: WorkspaceIntent) => {
    switch (intent.kind) {
      case "openCollection":
        if (
          intent.query.base.kind === "folder" &&
          Object.keys(intent.query).every((key) => key === "base" || key === "sort")
        ) {
          const { folderId, recursive } = intent.query.base;
          setRecursive(recursive);
          library.setStudioPrefs?.({ includeSubfolders: recursive });
          prefs.openWorkspaceFolder(
            { folderId, name: intent.title ?? folderIndex(folders).byId.get(folderId)?.name ?? t("chrome.folder") },
            "push",
          );
        } else if (
          intent.query.base.kind === "all" &&
          Object.keys(intent.query).every((key) => key === "base" || key === "sort")
        )
          prefs.selectSection("files");
        else prefs.openDestination(intent);
        break;
      case "openUtility":
        if (intent.destination === "libraryHub") {
          setQueuePage(false);
          openWorkspaceLibrary();
        } else if (intent.destination === "assistant") prefs.selectSection("assistant");
        else if (intent.destination === "search") {
          prefs.openWorkspaceSearch(
            false,
            intent.initialQuery !== undefined || intent.initialFolderScope !== undefined
              ? {
                  ...(intent.initialQuery !== undefined ? { searchQuery: intent.initialQuery } : {}),
                  ...(intent.initialFolderScope !== undefined ? { searchFolderScope: intent.initialFolderScope } : {}),
                }
              : undefined,
          );
        } else if (intent.destination === "tags" && !utilityBody("tags")) prefs.openWorkspacePreset("tags");
        else if (intent.destination === "smartFolders" && !utilityBody("smartFolders")) {
          prefs.openWorkspaceSearch();
          show(t("chrome.save_search_for_smart_folder"));
        } else {
          draft.current =
            intent.destination === "smartFolders" && query && (filters.active > 0 || store.colorFamily !== null)
              ? gallery.query
              : undefined;
          prefs.openDestination(intent);
        }
        break;
      case "openFolder": {
        const target = {
          folderId: intent.folderId,
          name: intent.name ?? folderIndex(folders).byId.get(intent.folderId)?.name ?? t("chrome.folder"),
        };
        if (intent.replace) prefs.replaceTopWorkspaceFolder(target);
        else if (intent.folderId !== folderId || navigation.getState().routes.length > 1) {
          prefs.openWorkspaceFolder(target, intent.folderId === folderId ? "replace" : "push");
        }
        break;
      }
      case "randomFolder": {
        const pool = library.randomFolder ? [] : folders.filter((entry) => entry.itemCount > 0 && entry.id !== folderId);
        const next = library.randomFolder?.(folderId) ?? pool[Math.floor(Math.random() * pool.length)];
        if (next) dispatch({ kind: "openFolder", folderId: next.id, name: next.name });
        else show(t("chrome.no_other_folder"));
        break;
      }
      case "randomImage": {
        const scope = currentScope.current;
        const choose = async () => {
          if (library.randomImage) return library.randomImage();
          const candidates = await store.searchIndex({ kind: "image", sort: "random" }, 256);
          return candidates[Math.floor(Math.random() * candidates.length)];
        };
        void choose().then(
          (item) => {
            if (currentScope.current !== scope || !navigation.isFocused()) return;
            if (item) dispatch({ kind: "openViewer", sequence: { ids: [item.id], index: 0 } });
            else show(t("chrome.no_images_available"));
          },
          () => show(t("chrome.could_not_choose_image")),
        );
        break;
      }
      case "jump": {
        const saved = readSearches(storage.getString("search/saved/v1/" + profile));
        navigation.push("Jump", {
          saved: [...saved, ...(libraryStats.smartFolders ?? []).flatMap((raw) => smartFolder(raw) ?? [])],
        });
        break;
      }
      case "import":
        void importer.importMedia();
        break;
      case "openViewer":
        navigation.push("Viewer", intent.sequence);
        break;
      case "showInfo":
        sheet.openInfo(intent.itemId);
        break;
      case "back":
        back();
        break;
    }
  };
  useLayoutEffect(() => {
    prefs.dispatcher.current = handle;
    return () => {
      prefs.dispatcher.current = null;
    };
  });

  const importMenu: ChromeMenuEntry[] = [
    ...(folder ? [{ label: t("chrome.add_to_folder", { name: folder.name }), icon: "folder" as const, disabled: true, onPress: () => {} }] : []),
    { label: t("chrome.photos_and_videos"), icon: "photos", disabled: importer.busy, onPress: () => void importer.importMedia() },
    { label: t("common.files"), icon: "folder", disabled: importer.busy, onPress: () => void importer.importFile() },
    {
      label: sharedCount ? t("chrome.shared_inbox_count", { count: sharedCount }) : t("chrome.shared_inbox"),
      icon: "import",
      onPress: openWorkspaceLibrary,
    },
  ];
  const home = () => prefs.selectSection("files");
  const location: ChromeMenuEntry[] = [{ label: t("nav.all_items"), icon: "grid", onPress: home }];
  if (folderId) {
    location.push(
      ...path.map((entry) => ({
        label:
          entry.name +
          (entry.id === folderId ? " · " + formatCount(recursive ? entry.recursiveItemCount : entry.itemCount) : ""),
        icon: "folder" as const,
        active: entry.id === folderId,
        onPress: () => dispatch({ kind: "openFolder", folderId: entry.id, name: entry.name }),
      })),
    );
    if (height < 600 && siblings.length > 1) {
      location.push(
        { label: t("chrome.previous_folder"), icon: "chevron-left", disabled: position <= 0, onPress: () => step(-1) },
        {
          label: t("chrome.next_folder"),
          icon: "chevron-right",
          disabled: position < 0 || position >= siblings.length - 1,
          onPress: () => step(1),
        },
      );
    }
    location.push({ label: t("settings.include_subfolders"), icon: "folder", active: recursive, onPress: toggleRecursive });
  }
  if (query) location.push({ label: t("chrome.quick_jump"), icon: "jump", onPress: () => dispatch({ kind: "jump" }) });
  const hasHistory = !(view.kind === "section" && view.section === "files");
  if (hasHistory) location.unshift({ label: t("chrome.back"), icon: "chevron-left", onPress: back });
  const display: ChromeAction = {
    id: "display",
    label: t("chrome.display_options"),
    icon: "sliders",
    active: activeSheet?.kind === "display",
    badge: filters.active,
    prominent: true,
    onPress: sheet.openDisplay,
  };
  const shownTitle = (query: CollectionQuery, title: string | undefined) => {
    const presets = library.smartPresets ?? builtins;
    const { base } = query;
    const preset = presets.find((entry) => (base.kind === "smart" ? entry.id === base.presetId : entry.query === query));
    return preset !== undefined && preset.name === title ? presetLabel(preset, t) : collectionTitle(title, base.kind, t);
  };
  let actions: ChromeAction[] = [];
  let title = t("nav.folders");
  if (view.kind === "search") {
    title = t("nav.search");
    actions = [display];
  } else if (isServer) {
    title = queuePage ? t("sync.uploads_and_edits") : utility === "settings" ? t("nav.settings") : desktopSyncLabel(t);
    actions = [
      {
        id: "scheme",
        label: t("settings.appearance"),
        icon: "sliders",
        menu: (["system", "dark", "light"] as const).map((name) => ({
          label: t(name === "system" ? "settings.system" : name === "dark" ? "settings.obsidian" : "settings.light"),
          active: scheme === name,
          onPress: () => setScheme(name),
        })),
      },
    ];
    if (store.hasDesktop && !store.needsAccessCode && store.connectionStatus !== "connecting") {
      const live = store.connectionStatus === "connected";
      actions.push({
        id: "sync",
        icon: "sync",
        label: live ? t("sync.sync_now") : t("sync.reconnect"),
        onPress: () => void (live ? store.syncNow() : store.connect()),
      });
    }
  } else if (isAssistant) {
    title = t("nav.assistant");
    actions = [...assistantActions];
  } else if (utility) title = t(titleKeys[utility]);
  else if (folderId && blocker) {
    title = folder?.name ?? activeFolder?.name ?? blocker.name;
    actions = [];
  } else if (query) {
    title = folder?.name ?? activeFolder?.name ?? (view.kind === "collection" ? shownTitle(view.query, view.title) : t(titleKeys[preset ?? "all"]));
    actions = gallery.trash
      ? [
          {
            id: "more",
            icon: "ellipsis",
            label: t("chrome.trash_actions"),
            disabled: trashLegacy && !trashedItems.length,
            menu: trashMenu(trashLegacy ? store : { ...store, trashedItems: [...gallery.visible] }),
          },
        ]
      : [
          display,
          ...(folderId && isProtected
            ? [{
                id: "lock",
                label: t("foldersui.lock_folder"),
                icon: "lock" as const,
                disabled: unlockBusy || store.connectionStatus !== "connected",
                onPress: () => void relockFolder(),
              }]
            : []),
          { id: "select", label: t("chrome.select"), icon: "select", onPress: () => store.setSelectionMode(true) },
        ];
  }
  const selecting = selectionMode && (!!query || view.kind === "search");
  if (selecting) {
    title = t("count.selected", { count: formatCount(store.selectedIds.length) });
    const compareAction: ChromeAction[] =
      store.selectedIds.length >= 2
        ? [
            {
              id: "compare",
              icon: "compare",
              label: t("viewer.compare"),
              prominent: true,
              onPress: () => navigation.push("Compare", { ids: [...store.selectedIds] }),
            },
          ]
        : [];
    actions = query
      ? [
          ...compareAction,
          {
            id: "page",
            icon: "select",
            label: t("chrome.select_page"),
            onPress: () => store.selectAllVisible(gallery.visible.map((item) => item.id)),
          },
        ]
      : compareAction;
  }
  const activeDestination =
    utility === "boards" && activeBoardId
      ? `board:${activeBoardId}`
      : (utility ??
        (isAssistant
          ? "assistant"
          : view.kind === "collection"
            ? view.query.base.kind === "smart"
              ? view.query.base.presetId
              : ((library.smartPresets ?? builtins).find((entry) => entry.query === view.query)?.id ?? view.query.base.kind)
            : preset === "tags"
              ? "tags"
              : query?.base.kind));
  const chrome = useScreenChrome({
    scopeKey: JSON.stringify([profile, viewKey, queuePage, selecting]),
    title,
    actions,
    sidebar: true,
    libraryKey: profile,
    search: view.kind !== "search",
    searchActive: view.kind === "search",
    onSearchAgain: popWorkspaceView,
    back: hasHistory,
    hasHistory,
    onBack: back,
    activeSection: prefs.activeSection,
    activeFolderId: folderId ?? null,
    activeDestination,
    location: selecting ? undefined : location,
    subtitle: folderId && !selecting ? parent : undefined,
    stepper:
      !selecting && height >= 600 && position >= 0 && siblings.length > 1
        ? {
            parent,
            previous: position > 0 ? () => step(-1) : undefined,
            next: position + 1 < siblings.length ? () => step(1) : undefined,
          }
        : undefined,
    selecting,
    onCancelSelection: store.clearSelection,
    importMenu,
    onQueue: openQueue,
  });
  const Body =
    utility === "tags" || utility === "smartFolders" || utility === "duplicates" || utility === "boards"
      ? utilityBody(utility)
      : undefined;
  const initialBoardId = view.kind === "utility" ? view.initialBoardId : undefined;
  const boardNavSeq = view.kind === "utility" ? view.navSeq : undefined;
  return (
    <AppFrame chrome={chrome}>
      <ContentStage transitionKey={viewKey} kind={transitionKind} layout={{ flex: 1 }}>
        {view.kind === "search" ? (
          <FocusSearch value={view.editing && transitionKind !== "pop"}>
            <SearchWorkspaceBody />
          </FocusSearch>
        ) : isServer ? (
          <ServerBody queuePage={queuePage} openQueue={openQueue} initialPair={view.kind === "library" && view.openPair === true} toast={null} show={show} />
        ) : isAssistant ? (
          <AssistantBody key={profile} />
        ) : Body ? (
          <Body
            initialDraftQuery={draft.current}
            initialBoardId={initialBoardId}
            boardNavSeq={boardNavSeq}
            onActiveBoardChange={setActiveBoardId}
            onNavigate={dispatch}
            onClose={back}
          />
        ) : utility === "duplicates" ? (
          <LoadedDuplicates />
        ) : folderId && blocker ? (
          <LockedFolderPrompt
            blocker={blocker}
            password={unlockPassword}
            onChangePassword={(next) => {
              setUnlockPassword(next);
              if (unlockError) setUnlockError("");
            }}
            error={unlockError}
            busy={unlockBusy}
            online={store.connectionStatus === "connected"}
            onSubmit={() => void submitUnlock()}
          />
        ) : query ? (
          <Gallery key={viewKey} gallery={gallery} openTags={openTags} toggleRecursive={toggleRecursive} />
        ) : (
          <HomeBody key={profile} history={history} filter onToast={show} />
        )}
      </ContentStage>
      {importer.error ? (
        <Tap
          onTap={importer.clearError}
          label={t("chrome.dismiss_import_error")}
          layout={{ position: "absolute", bottom: insets.bottom + 12, left: 16, right: 16 }}
        >
          <GlassSurface variant="sheet" radius={20} layout={{ padding: 16, overflow: "hidden" }}>
            <Label role="body" color={palette.danger} weight={600}>
              {t("chrome.import_failed")}
            </Label>
            <Label role="meta" lines={4} color={palette.text}>
              {importer.error}
            </Label>
            <Label role="meta" color={palette.accent} marginTop={8}>
              {t("chrome.dismiss")}
            </Label>
          </GlassSurface>
        </Tap>
      ) : null}
      {isAssistant ? <AssistantChromeActionsBridge onChange={setAssistantActions} /> : null}
      {toast}
    </AppFrame>
  );
}
