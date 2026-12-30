// Compose shared, virtualized grid rows here so every collection uses the same
// page, filter scope and viewer sequence. Older stores retain their native pagers.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { View } from "nitro-ui-renderer";
import { mergeCollectionQueries } from "../collections/query.ts";
import { gridScope } from "../batch.ts";
import { useChromePrefs, useDismissOnNavigate, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { useLocale, useT } from "../../i18n/index.ts";
import { headerPopoverTop } from "../gridLayout.ts";
import { Label, StatusBanner, Tap, useStatusBannerHeight, useTheme } from "../kit.tsx";
import { browseItems, childFoldersOf, thumbnailRecord, type BrowseOptions } from "../logic.ts";
import type { PhoenixFolder, PhoenixItem } from "../protocol.ts";
import { compileSearch } from "../search.ts";
import { useFolderPaging } from "../screens/FoldersScreen.tsx";
import { ItemGrid, type HeaderRow } from "../screens/Grid.tsx";
import { useArchive, type ArchivePage } from "../screens/useArchive.ts";
import { useRouteFocused } from "../screens/useRouteFocused.ts";
import { type WallFilters } from "../screens/wallFilters.tsx";
import * as wallChrome from "../screens/WallChrome.tsx";
import {
  ActiveFiltersBar,
  FILTER_STRIP_HEIGHT,
  FilterPickerPopover,
  FilterStrip,
  SUBFOLDER_STRIP_HEIGHT,
  SubfolderStrip,
  type ActiveFilterPicker,
} from "../screens/WallChrome.tsx";
import type { CollectionPage, CollectionQuery } from "../studioContracts.ts";
import { usePhoenixCore } from "../store.tsx";
import type { StudioLibrary } from "./library.ts";
import {
  applyAppendResult,
  MAX_ACCUMULATED_ITEMS,
  revalidateWindow,
  type AccumulatedPageState,
  type PageReader,
} from "./pageWindow.ts";

type Presentation = "strip" | "grid" | "collapsed";
const subfolders = wallChrome as {
  loadSubfolderPresentation?: (id: string) => Presentation;
  saveSubfolderPresentation?: (id: string, mode: Presentation) => void;
  buildSubfolderHeaderRows?: (options: {
    folders: readonly PhoenixFolder[];
    mode: Presentation;
    paneWidth: number;
    coverOf: typeof cover;
    unreadOf: (folder: PhoenixFolder) => number;
    onOpen: (folder: PhoenixFolder) => void;
    onToggleCollapse: () => void;
    onToggleExpand: () => void;
  }) => HeaderRow[];
};

const empty: readonly PhoenixItem[] = [];
const EMPTY_FOLDERS: readonly PhoenixFolder[] = [];
const EMPTY_HEADER_ROWS: readonly HeaderRow[] = [];
const EMPTY_BROWSE_OPTIONS: BrowseOptions = {};
const cover = (folder: PhoenixFolder) => (folder.coverItemId ? thumbnailRecord(folder.coverItemId) : undefined);

function useStudioPage(query: CollectionQuery | null) {
  const store = usePhoenixCore();
  const library = store as StudioLibrary;
  const live = useRef(library);
  live.current = library;
  const focused = useRouteFocused();
  const key = useMemo(
    () => JSON.stringify([store.serverUrl, store.demoMode, query]),
    [store.serverUrl, store.demoMode, query],
  );
  const [windowCursor, setWindowCursor] = useState<{ key: string; cursor: string | null; rev: number }>({
    key,
    cursor: null,
    rev: 0,
  });
  const activeWindowCursor = windowCursor.key === key ? windowCursor.cursor : null;
  const [state, setState] = useState<AccumulatedPageState & { readonly fetchedOnline?: boolean }>();
  const stateRef = useRef(state);
  stateRef.current = state;
  const [loadingMore, setLoadingMore] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const loadingMoreRef = useRef(false);
  const refreshingRef = useRef(false);
  const pendingAppendRef = useRef(false);
  const requestGenRef = useRef(0);
  const [failure, setFailure] = useState<string>();
  const enabled = !!library.readPage && !!query;
  // Flip once when background indexing completes or when desktop connection comes online,
  // instead of re-fetching on every progress tick.
  const indexReady = store.indexReady;
  const desktopOnline = !store.demoMode && store.connectionStatus === "connected";

  const appendNextPage = useRef<() => void>(() => {});

  useEffect(() => {
    if (!enabled || !focused || !query) return;
    const generation = ++requestGenRef.current;
    let current = true;
    const isCurrent = () => current && requestGenRef.current === generation;
    refreshingRef.current = true;
    setRefreshing(true);
    pendingAppendRef.current = false;
    setFailure(undefined);
    loadingMoreRef.current = false;
    setLoadingMore(false);
    const sameWindow = stateRef.current?.key === key && stateRef.current.windowStartCursor === activeWindowCursor;
    const read = live.current.readPage as PageReader;

    const commit = (next: AccumulatedPageState) => {
      const tagged = { ...next, fetchedOnline: desktopOnline };
      stateRef.current = tagged;
      setState(tagged);
      refreshingRef.current = false;
      setRefreshing(false);
      if (pendingAppendRef.current) {
        pendingAppendRef.current = false;
        appendNextPage.current();
      }
    };

    const run = async () => {
      if (sameWindow && stateRef.current && stateRef.current.items.length > 120) {
        const revalidated = await revalidateWindow(
          read,
          query,
          activeWindowCursor,
          stateRef.current.items.length,
          isCurrent,
        );
        if (!revalidated || !isCurrent()) return;
        commit({
          key,
          windowStartCursor: activeWindowCursor,
          items: revalidated.items,
          previousCursor: revalidated.previousCursor,
          nextCursor: revalidated.nextCursor,
          total: revalidated.total,
          source: revalidated.source,
          error: revalidated.error,
        });
        return;
      }
      const page = await read(query, activeWindowCursor);
      if (!isCurrent()) return;
      commit({
        key,
        windowStartCursor: activeWindowCursor,
        items: page.items,
        previousCursor: page.previousCursor,
        nextCursor: page.nextCursor,
        total: page.total,
        source: page.source,
        error: page.error,
      });
    };

    void run().catch(() => {
      if (isCurrent()) {
        refreshingRef.current = false;
        setRefreshing(false);
        pendingAppendRef.current = false;
        setFailure(key);
      }
    });
    return () => {
      current = false;
      if (requestGenRef.current === generation) {
        refreshingRef.current = false;
        setRefreshing(false);
        pendingAppendRef.current = false;
      }
    };
  }, [
    enabled,
    focused,
    key,
    activeWindowCursor,
    windowCursor.rev,
    store.editRevision,
    store.folderLockRevision,
    store.lastSyncedAt,
    indexReady,
    desktopOnline,
    store.libraryStats.totalItems,
  ]);

  const currentState = state?.key === key && state.windowStartCursor === activeWindowCursor ? state : undefined;

  const loadMore = () => {
    if (!enabled || !query || loadingMoreRef.current) return;
    if (refreshingRef.current) {
      pendingAppendRef.current = true;
      return;
    }
    const cur = stateRef.current;
    if (!cur || cur.key !== key || cur.windowStartCursor !== activeWindowCursor || !cur.nextCursor) return;
    if (cur.items.length >= MAX_ACCUMULATED_ITEMS) return;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    setFailure(undefined);
    const expectedCursor = cur.nextCursor;
    const requestGeneration = requestGenRef.current;
    void live.current.readPage!(query, expectedCursor).then(
      (nextPage) => {
        if (requestGeneration !== requestGenRef.current) return;
        loadingMoreRef.current = false;
        setLoadingMore(false);
        setState((prev) => {
          const appended = applyAppendResult(prev, {
            key,
            windowStartCursor: activeWindowCursor,
            expectedCursor,
            activeGeneration: requestGenRef.current,
            requestGeneration,
            nextPage,
          });
          return appended ? { ...appended, fetchedOnline: prev?.fetchedOnline } : appended;
        });
      },
      () => {
        if (requestGeneration !== requestGenRef.current) return;
        loadingMoreRef.current = false;
        setLoadingMore(false);
        setFailure(key);
      },
    );
  };
  appendNextPage.current = loadMore;

  const retry = () => {
    if (currentState && currentState.items.length > 0 && currentState.nextCursor) {
      loadMore();
    } else {
      setWindowCursor((prev) => ({ key, cursor: activeWindowCursor, rev: prev.rev + 1 }));
    }
  };

  const atWindowCap = !!currentState && currentState.items.length >= MAX_ACCUMULATED_ITEMS && !!currentState.nextCursor;
  const archive: ArchivePage | undefined = useMemo(
    () =>
      currentState && (currentState.previousCursor !== null || atWindowCap)
        ? {
            key: key + "/" + activeWindowCursor,
            items: currentState.items,
            seek: () => setWindowCursor((prev) => ({ key, cursor: null, rev: prev.rev + 1 })),
            previous:
              currentState.previousCursor === null
                ? undefined
                : () => setWindowCursor((prev) => ({ key, cursor: currentState.previousCursor, rev: prev.rev + 1 })),
            next: atWindowCap
              ? () => setWindowCursor((prev) => ({ key, cursor: currentState.nextCursor, rev: prev.rev + 1 }))
              : undefined,
          }
        : undefined,
    [currentState, atWindowCap, key, activeWindowCursor],
  );

  const value: CollectionPage | undefined = useMemo(
    () =>
      currentState
        ? {
            key: currentState.key,
            items: currentState.items,
            previousCursor: currentState.previousCursor,
            nextCursor: currentState.nextCursor,
            total: currentState.total,
            source: currentState.source,
            loading: false,
            error: currentState.error,
          }
        : undefined,
    [currentState],
  );

  const failed = failure === key || !!currentState?.error;
  const upgradingFromPartial =
    desktopOnline &&
    currentState?.source === "partial" &&
    !failed &&
    (refreshing || currentState.fetchedOnline !== true);

  return {
    enabled,
    value,
    archive,
    cursor: activeWindowCursor,
    hasMore: !!currentState?.nextCursor && !atWindowCap,
    loadingMore,
    loadMore,
    failed,
    upgradingFromPartial,
    retry,
  };
}

export function useGallery(query: CollectionQuery | null, filters: WallFilters) {
  const store = usePhoenixCore();
  const { items, folders, sort, colorFamily, orientation, trashedItems } = store;
  const library = store as StudioLibrary;
  const base = query?.base;
  const trash = base?.kind === "trash";
  const folder = base?.kind === "folder" ? base : null;
  const facets = filters as WallFilters &
    Partial<Pick<CollectionQuery, "rating" | "kinds" | "unseenOnly" | "favoritesOnly" | "shape">>;
  const full: CollectionQuery = useMemo(
    () => {
      if (trash && query) return query;
      const baseQuery: CollectionQuery = query ?? {
        base: base ?? { kind: "all" },
        sort: { key: "created", direction: "desc" },
      };
      const sort =
        base?.kind === "recent"
          ? { key: "modified" as const, direction: "desc" as const }
          : base?.kind === "smart" && query?.sort
            ? query.sort
            : (library.sortSpec ?? query?.sort ?? { key: "created" as const, direction: "desc" as const });
      return mergeCollectionQueries(baseQuery, {
        sort,
        ...(filters.options.tagFilter ? { tagFilter: filters.options.tagFilter } : {}),
        ...(colorFamily ? { colorFamily } : {}),
        ...(facets.shape || orientation ? { shape: facets.shape ?? orientation } : {}),
        ...(facets.unseenOnly ? { unseenOnly: true } : {}),
        ...(facets.favoritesOnly ? { favoritesOnly: true } : {}),
        ...(facets.rating && facets.rating.mode !== "any"
          ? { rating: facets.rating }
          : filters.minRating
            ? { rating: { mode: "min", stars: filters.minRating } }
            : {}),
        ...(facets.kinds?.length ? { kinds: facets.kinds } : filters.kind ? { kinds: [filters.kind] } : {}),
        ...(filters.formats.length ? { extensions: filters.formats } : {}),
      });
    },
    [base, query, library.sortSpec, filters, colorFamily, orientation, trash],
  );
  const page = useStudioPage(query ? full : null);
  const legacy = !!query && !page.enabled;
  const paging = useFolderPaging(legacy && folder ? folder.folderId : null, folder?.recursive ?? true);

  const options = useMemo<BrowseOptions>(
    () => {
      if (!legacy) return EMPTY_BROWSE_OPTIONS;
      return {
        ...(base?.kind === "unsorted" ? compileSearch("is:unsorted", folders).options : {}),
        filter:
          base?.kind === "favorites"
            ? "favourites"
            : base?.kind === "untagged"
              ? "untagged"
              : query?.unseenOnly
                ? "unseen"
                : query?.rating?.mode === "min"
                  ? "rated4"
                  : "all",
        kind: query?.kinds?.[0],
        ...Object.fromEntries(Object.entries(filters.options).filter(([, v]) => v !== undefined)),
        ...(store.libraryStats.tagParents ? { tagParents: store.libraryStats.tagParents } : {}),
        sort,
        colorFamily,
        orientation,
      };
    },
    [legacy, base, folders, query, filters.options, store.libraryStats.tagParents, sort, colorFamily, orientation],
  );
  const old = useArchive(
    legacy && !trash && !folder,
    options,
    base?.kind === "all" && !filters.active && !colorFamily && !orientation && (sort === "newest" || sort === "oldest"),
  );
  const archive = page.archive ?? old;
  const visible = useMemo(() => {
    if (!query) return empty;
    if (page.enabled) return page.value?.items ?? empty;
    if (trash) return trashedItems;
    const result = old?.items ?? browseItems(folder ? paging.resolved : items, options);
    return base?.kind === "recent" ? [...result].sort((a, b) => (b.modifiedAt ?? 0) - (a.modifiedAt ?? 0)) : result;
  }, [query, page.enabled, page.value, trash, trashedItems, old, folder, paging.resolved, items, options, base]);

  const scope = page.enabled ? visible : folder ? paging.resolved : items;
  // gridScope serializes transient filters. Never offer a server-wide edit when
  // the collection itself has predicates that would be lost in that conversion.
  const plain = query && Object.keys(query).every((key) => key === "base" || key === "sort");
  return { page, archive, visible, folder, trash, paging, scope, query: full, filters, plain };
}

export function Gallery({
  gallery,
  toggleRecursive,
  openTags,
}: {
  openTags: () => void;
  gallery: ReturnType<typeof useGallery>;
  toggleRecursive: () => void;
}) {
  const frame = useFrameInfo();
  const { palette } = useTheme();
  const store = usePhoenixCore();
  const { dispatch } = useChromePrefs();
  const t = useT();
  const { locale } = useLocale();
  const { page, archive, visible, folder, trash, paging, query, filters } = gallery;
  const library = store as StudioLibrary;
  const [picker, setPicker] = useState<ActiveFilterPicker>(null);
  useDismissOnNavigate(() => setPicker(null));
  const banner = useStatusBannerHeight();
  const scroll = useRef(0);
  const [presentation, setPresentation] = useState<Presentation>(() =>
    folder ? (subfolders.loadSubfolderPresentation?.(folder.folderId) ?? "strip") : "strip",
  );
  const folderId = folder?.folderId;
  const folderRecursive = folder?.recursive ?? false;
  const collapsed = presentation === "collapsed";
  const changePresentation = useCallback(
    (mode: Presentation) => {
      setPresentation(mode);
      if (folderId) subfolders.saveSubfolderPresentation?.(folderId, mode);
    },
    [folderId],
  );
  const openChild = useCallback(
    (child: PhoenixFolder) => dispatch({ kind: "openFolder", folderId: child.id, name: child.name }),
    [dispatch],
  );
  const toggleRecursiveRef = useRef(toggleRecursive);
  toggleRecursiveRef.current = toggleRecursive;
  const onToggleRecursive = useCallback(() => toggleRecursiveRef.current(), []);
  const children = useMemo(
    () => (folderId ? childFoldersOf(store.folders, folderId) : EMPTY_FOLDERS),
    [folderId, store.folders],
  );
  const active = !!filters.active || !!store.colorFamily || !!store.orientation;
  const clear = () => {
    filters.clear();
    store.setColorFamily(null);
    store.setOrientation(null);
  };
  const archivePrevious = archive?.previous;
  const archiveKey = archive?.key;
  const showSubfolders = !!(folderId && children.length > 0 && store.showSubfoldersStrip);
  const headerRows = useMemo<readonly HeaderRow[]>(() => {
    if (!archivePrevious && !showSubfolders) return EMPTY_HEADER_ROWS;
    const rows: HeaderRow[] = [];
    if (archivePrevious)
      rows.push({
        key: "previous",
        sig: `previous:${locale}:${archiveKey}`,
        height: 44,
        node: (
          <Tap
            onTap={archivePrevious}
            label={t("viewer.previous_page")}
            layout={{ height: 44, alignItems: "center", justifyContent: "center" }}
          >
            <Label role="body" color={palette.accent}>
              {t("viewer.previous_page")}
            </Label>
          </Tap>
        ),
      });
    if (showSubfolders) {
      const subfolderSig = `${locale}:${presentation}:${folderRecursive ? 1 : 0}:${children.map((c) => `${c.id}:${c.name}:${c.recursiveItemCount}:${c.coverItemId ?? ""}:${store.unseenByFolder.get(c.id) ?? c.unseenCount ?? 0}`).join("|")}:${frame.width}`;
      if (subfolders.buildSubfolderHeaderRows) {
        const built = subfolders.buildSubfolderHeaderRows({
          folders: children,
          mode: presentation,
          paneWidth: frame.width,
          coverOf: cover,
          onOpen: openChild,
          unreadOf: (entry) => store.unseenByFolder.get(entry.id) ?? entry.unseenCount ?? 0,
          onToggleCollapse: () => changePresentation(collapsed ? "strip" : "collapsed"),
          onToggleExpand: () => changePresentation(presentation === "grid" ? "strip" : "grid"),
        });
        rows.push(...built.map((row, idx) => ({ ...row, sig: `${subfolderSig}:${idx}` })));
      } else {
        rows.push({
          key: "subfolders",
          sig: `${subfolderSig}:hdr`,
          height: 44,
          node: (
            <View layout={{ height: 44, paddingHorizontal: 16, flexDirection: "row" }}>
              <Tap
                label={collapsed ? t("chrome.expand_subfolders") : t("chrome.collapse_subfolders")}
                onTap={() => changePresentation(collapsed ? "strip" : "collapsed")}
                layout={{ height: 44, flex: 1, justifyContent: "center" }}
              >
                <Label role="meta" weight={600} color={palette.text2}>
                  {(collapsed ? "▸ " : "▾ ") + t("chrome.subfolders") + " · " + children.length}
                </Label>
              </Tap>
              <Tap
                label={t("settings.include_subfolders")}
                selected={folderRecursive}
                onTap={onToggleRecursive}
                layout={{ height: 44, justifyContent: "center" }}
              >
                <Label role="meta" color={palette.accent}>
                  {folderRecursive ? t("chrome.recursive") : t("chrome.direct_only")}
                </Label>
              </Tap>
            </View>
          ),
        });
        if (!collapsed)
          rows.push({
            key: "children",
            sig: `${subfolderSig}:strip`,
            height: SUBFOLDER_STRIP_HEIGHT,
            node: <SubfolderStrip folders={children} coverOf={cover} paddingHorizontal={16} paneWidth={frame.width} onOpen={openChild} />,
          });
      }
    }
    return rows;
  }, [
    archivePrevious,
    archiveKey,
    showSubfolders,
    presentation,
    collapsed,
    folderRecursive,
    children,
    store.unseenByFolder,
    frame.width,
    palette.accent,
    palette.text2,
    openChild,
    changePresentation,
    onToggleRecursive,
    t,
    locale,
  ]);
  const failed = page.failed || paging.failed;
  const batch = !gallery.plain
    ? undefined
    : trash
      ? { scope: "trash" as const }
      : folder
        ? gridScope(
            filters,
            { folderId: folder.folderId, recursive: folder.recursive },
            store.colorFamily,
            store.orientation,
          )
        : query.base.kind === "all"
          ? gridScope(filters, { scope: "all" }, store.colorFamily, store.orientation)
          : undefined;
  const oldFolder = folder && !page.enabled;
  const emptyText = failed
    ? (page.value?.error ?? t("chrome.could_not_load_page"))
    : trash
      ? t("library.trash_empty")
      : active
        ? t("chrome.nothing_matches_filters")
        : folder && !folder.recursive
          ? t("chrome.no_items_directly_here")
          : t("chrome.no_items_here");
  const togglePicker = (next: Exclude<ActiveFilterPicker, null>) =>
    setPicker((prev) => (prev?.kind === next.kind ? null : next));
  const pinnedSlots = [
    ...(banner ? [{ height: banner }] : []),
    ...(!trash ? [{ height: FILTER_STRIP_HEIGHT }] : []),
  ];
  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop }}>
      {banner ? <StatusBanner /> : null}
      {!trash ? (
        <FilterStrip
          filters={filters}
          colorFamily={store.colorFamily}
          onColor={store.setColorFamily}
          onOpenTags={openTags}
          onOpenPicker={togglePicker}
          paddingHorizontal={16}
          paneWidth={frame.width}
        />
      ) : null}
      {active && !trash ? (
        <ActiveFiltersBar
          filters={filters}
          colorFamily={store.colorFamily}
          onColor={store.setColorFamily}
          onOpenPicker={(next) => setPicker((prev) => (prev?.kind === next.kind ? null : next))}
          paddingHorizontal={16}
          paneWidth={frame.width}
        />
      ) : null}
      {page.value?.source === "partial" && store.connectionStatus !== "connecting" && !page.upgradingFromPartial ? (
        <View layout={{ height: 28, paddingHorizontal: 16, justifyContent: "center" }}>
          <Label role="meta" oneLine color={palette.text2}>
            {t("chrome.indexed_items_only")}
          </Label>
        </View>
      ) : null}
      <ItemGrid
        archive={archive}
        batchScope={batch}
        onBatch={page.enabled ? page.retry : undefined}
        items={visible}
        headerRows={headerRows}
        paneWidth={frame.width}
        scrollInsets={{ top: 4, bottom: frame.scrollBottom }}
        trash={trash}
        paged={page.enabled || !!oldFolder || (!archive && !trash && !active && query.base.kind === "all")}
        onLoadMore={page.enabled ? page.loadMore : oldFolder ? paging.loadMore : undefined}
        hasMore={page.enabled ? page.hasMore : oldFolder ? paging.folderHasMore : undefined}
        loadingMore={page.enabled ? page.loadingMore : oldFolder ? paging.loadingFolderMore : undefined}
        total={page.value?.total ?? undefined}
        loading={
          !failed &&
          (page.enabled
            ? !page.value || page.value.loading
            : oldFolder
              ? paging.loadingFolderMore
              : store.connectionStatus === "connecting")
        }
        emptyText={emptyText}
        retry={page.failed ? page.retry : paging.failed ? paging.loadMore : archive?.retry}
        onClearFilters={active ? clear : undefined}
        onScrollY={(y) => {
          scroll.current = y;
        }}
        onOpen={(index) => {
          const sequence = {
            ids: visible.map((item) => item.id),
            index,
            windowStart: Number(page.cursor) || 0,
            total: page.value?.total ?? undefined,
            returnFolderId: folder?.folderId,
          };
          dispatch({
            kind: "openViewer",
            sequence:
              library.registerSequence?.(sequence, {
                query,
                previousCursor: page.value?.previousCursor ?? null,
                nextCursor: page.value?.nextCursor ?? null,
              }) ?? sequence,
          });
        }}
      />
      <FilterPickerPopover
        picker={picker}
        filters={filters}
        colorFamily={store.colorFamily}
        onColor={store.setColorFamily}
        onSelectPicker={setPicker}
        onOpenTags={openTags}
        onClose={() => setPicker(null)}
        topOffset={headerPopoverTop(
          pinnedSlots,
          banner ? 1 : 0,
          store.displayMode,
          frame.scrollTop,
          0,
        )}
      />
    </View>
  );
}
