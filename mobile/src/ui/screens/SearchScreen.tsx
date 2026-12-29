import { Platform } from "nitro-ui-core";
import { tr, useLocale, useT, type TranslationKey } from "../../i18n/index.ts";
import { filterRanking, localSimilarity } from "../similarity.ts";
import { activeRefine, fields as refineFields, hasServerOnlyGpsOperator, smartFolder, type FieldName } from "../refine.ts";
// Search across the offline index (instant) and the paired desktop (debounced): one dominant
// search field + single Refine entry, clean 44pt results toolbar, and structured empty discovery.

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { ScrollView, ScrollViewContent, View, useKeyboardInset, useSafeAreaInsets } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { compileSearch, humanQuery, readSearches, lex, fields, type Saved } from "../search.ts";
import { storage } from "../storage.ts";
import { createSearchPager, matchFolders } from "../searchPager.ts";
import { useRouteFocused } from "./useRouteFocused.ts";
import { browseItems, descendantFolderIds, folderCovers, includeTag, sortFromLegacy, tagCounts, type BrowseOptions } from "../logic.ts";
import { formatCount, type PhoenixFolder, type PhoenixItem } from "../protocol.ts";
import { Field, SearchField } from "../inputs.tsx";
import { HScroll, Label, NumericLabel, Thumb, Pill, StatusBanner, Tap, colorFamilyLabel, css, useStatusBannerHeight, useTheme } from "../kit.tsx";
import { SvgIcon, type IconName } from "../icons.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { useChromePrefs, useDismissOnNavigate, useFrameInfo, useScreenChrome } from "../chrome/ChromeContext.tsx";
import { useSheet } from "../chrome/ContentSheet.tsx";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import { ItemGrid, type HeaderRow } from "./Grid.tsx";
import { SUBFOLDER_STRIP_HEIGHT, SubfolderStrip, hasActiveWallFilters } from "./WallChrome.tsx";
import { Menu } from "./ToolSheet.tsx";
import { useQueryFilters } from "./useQueryFilters.ts";
import { useSetTagFilterSession, type useWallFilters } from "./wallFilters.tsx";

type SearchMode = "searching" | "desktop" | "phone";
const MODE_KEYS: Record<SearchMode, TranslationKey> = {
  searching: "searchui.searching",
  desktop: "smart.desktop_badge",
  phone: "searchui.on_phone",
};
type ResultsAction = "save" | "similar" | "tags" | "refine" | "scope" | "jump" | "clear";

/** Describes a search from its filters, so history rows follow the UI language. */
function searchSummary(entry: Pick<Saved, "query" | "color" | "extra" | "folderName">): string {
  return [
    humanQuery(entry.query),
    entry.color ? colorFamilyLabel(entry.color) : "",
    entry.folderName ? tr("searchui.in", { name: entry.folderName }) : "",
    activeRefine(entry.extra ?? {}) ? tr("searchui.filtered") : "",
  ].filter(Boolean).join(" · ");
}

const NO_FOLDERS: readonly PhoenixFolder[] = [];
const SMART_FOLDERS: readonly [IconName, TranslationKey, string][] = [
  ["star", "filter.top_rated", "rating:4 sort:rating"],
  ["video", "filter.unseen_videos", "kind:video is:unseen"],
  ["tag", "nav.untagged", "is:untagged"],
  ["folder", "filter.unfiled", "is:unsorted"],
];

/** Self-contained search workspace body for rendering inside the persistent Workspace AppFrame. */
export function SearchWorkspaceBody() {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const store = usePhoenix();
  const { items, folders, searchQuery, setSearchQuery, colorFamily } = store;
  const actions = useRef(store);
  actions.current = store;
  const {anyTags:any,setAnyTags:setAny}=store;
  const filters = useQueryFilters(searchQuery,setSearchQuery,any,setAny);
  const setTagSession = useSetTagFilterSession();
  const sheet = useSheet();
  // A tag tapped elsewhere (Info) arrives here and joins the include filter (`#tag ×`).
  const { pendingSearchTag, consumeSearchTag, folderStack, workspaceView } = useChromePrefs();
  const contextFolder =
    (workspaceView.kind === "search" ? workspaceView.originFolder : undefined) ??
    (folderStack.length > 0 ? folderStack[folderStack.length - 1] ?? null : null);
  const folderOnly = store.searchFolderScope !== null;
  const effectiveContextFolder = store.searchFolderScope ?? contextFolder;
  const scopedFolderId = store.searchFolderScope?.folderId;
  const scopedFolderIds = useMemo(
    () => (scopedFolderId ? descendantFolderIds(folders, scopedFolderId, store.includeSubfolders) : undefined),
    [folders, scopedFolderId, store.includeSubfolders],
  );
  const filtersRef = useRef(filters);
  filtersRef.current = filters;
  useEffect(() => {
    if (pendingSearchTag === null) return;
    const current = filtersRef.current;
    current.setTagFilter(includeTag(current.tagFilter, pendingSearchTag.tag));
    consumeSearchTag(pendingSearchTag.seq);
  }, [pendingSearchTag, consumeSearchTag]);
  const focused = useRouteFocused();
  const library = store.demoMode ? "sample" : store.serverUrl;
  const [revision,refreshResults]=useState(0);

  const query = searchQuery.trim();
  const extra=store.refine;
  const sourceId = extra.digest ? undefined : extra.omit;
  const canRank = store.connectionStatus === "connected" && !!store.libraryStats.similarVersion;
  const [answer, setAnswer] = useState<{library: string; id: string; rows?: PhoenixItem[]}>();
  useLayoutEffect(() => {
    setAnswer(undefined);
    if (!sourceId || !canRank) return;
    const controller = new AbortController();
    let live = true;
    actions.current.searchSimilar(sourceId, controller).then(
      rows => { if (live) setAnswer({ library, id: sourceId, rows }); },
      () => { if (live) setAnswer({ library, id: sourceId }); },
    );
    return () => { live = false; controller.abort(); };
  }, [sourceId, canRank, library, revision]);
  const answered = answer?.library === library && answer.id === sourceId;
  const ranking = canRank && answered ? answer.rows : undefined;
  const waiting = !!sourceId && canRank && !answered;
  const fallback = useMemo(() => sourceId && !ranking
    ? localSimilarity(actions.current.getItem(sourceId), extra) : undefined, [sourceId, ranking, extra, library]);
  const noSource = !!sourceId && !ranking && !fallback;
  const localOnly =
    activeRefine(extra) ||
    any ||
    !!colorFamily ||
    !!scopedFolderId ||
    filters.shape === "panoramic" ||
    filters.kinds.includes("other") ||
    /\bshape:panoramic\b/i.test(query) ||
    /\bkind:other\b/i.test(query);
  const remoteQuery = useMemo(()=>any ? lex(query).filter(t=>!fields.tags.test(t)).join(" ") : query,[any,query]);
  const hasExplicitSort = useMemo(() => lex(remoteQuery).some((t) => /^sort:/i.test(t)), [remoteQuery]);
  const { options, serverOnly } = useMemo(() => {
    const compiled = compileSearch(remoteQuery, folders, Date.now(), fallback?.filters ?? extra);
    const merged: BrowseOptions = {
      ...compiled.options,
      ...(hasExplicitSort ? {} : { sort: store.sort, sortSpec: store.sortSpec }),
      folderId: scopedFolderId ?? null,
      folderIds: scopedFolderIds,
      includeSubfolders: scopedFolderId ? store.includeSubfolders : undefined,
      shape: filters.shape ?? compiled.options.shape ?? undefined,
      colorFamily: colorFamily ?? fallback?.colorFamily,
      ...(fallback ? { kind: "image" as const } : {}),
      tagFilter: any ? filters.tagFilter : undefined,
    };
    return { options: merged, serverOnly: compiled.serverOnly };
  }, [remoteQuery, hasExplicitSort, store.sort, store.sortSpec, folders, scopedFolderId, scopedFolderIds, store.includeSubfolders, filters.shape, colorFamily, any, filters.tagFilter, extra, fallback]);
  const remoteSortSpec = useMemo(
    () => options.sortSpec ?? sortFromLegacy(options.sort ?? "newest"),
    [options.sortSpec, options.sort],
  );
  const active = activeRefine(extra) || query !== "" || filters.active > 0 || colorFamily !== null || Boolean(scopedFolderId);

  const scope = JSON.stringify([library, query, extra, any, colorFamily, scopedFolderId, store.includeSubfolders, filters.shape, hasExplicitSort ? null : store.sortSpec]);
  // Keep the field mounted between queries. A new pager owns the very first
  // render so even a synchronous tap can only open a result of the active query.
  const previous = useRef<{ library: string; query: string; rows: readonly PhoenixItem[] } | undefined>(undefined);
  const pager = useMemo(() => {
    const old = previous.current;
    const narrowing = !sourceId && !serverOnly && old?.library === library && old.query && query.startsWith(old.query);
    // A handful of already-visible *matching* rows can stay during the debounce,
    // without running a full in-memory sort for every key.
    return createSearchPager(narrowing ? browseItems(old.rows.slice(0, 60), options) : []);
  }, [scope]);
  const window = useSyncExternalStore(pager.subscribe, pager.snapshot, pager.snapshot);
  const { items: results, loading: searching, more, failed, needsDesktop } = window;
  useLayoutEffect(() => {
    if (results.length || !searching) previous.current = { library, query, rows: results };
  }, [library, query, results, searching]);
  useLayoutEffect(() => { actions.current.clearSelection(); }, [scope]);
  useLayoutEffect(() => {
    if (ranking) {
      pager.replace(filterRanking(ranking.map(i => actions.current.getItem(i.id) ?? i), options));
      return;
    }
    if (!active || waiting || noSource) { pager.replace([]); return; }
    const canSearchRemote =
      !localOnly &&
      !!remoteQuery &&
      store.connectionStatus === "connected" &&
      (!serverOnly || !!store.libraryStats.mobileSearchVersion);
    return pager.start({
      options,
      serverOnly,
      immediate: () => actions.current.items,
      local: (offset, limit, current) => {
        if (!offset) return actions.current.searchIndex(options, limit, current);
        if (actions.current.demoMode) return Promise.resolve(browseItems(actions.current.items, options).slice(offset, offset + limit));
        return actions.current.archivePage(options, offset, limit);
      },
      remote: canSearchRemote
        ? (offset, _limit, current) => actions.current.searchRemote(remoteQuery, offset, current, remoteSortSpec) : undefined,
      remotePaging: !!store.libraryStats.mobileSearchVersion,
    });
  }, [pager, active, ranking, waiting, noSource, options, serverOnly, localOnly, remoteQuery, remoteSortSpec, store.connectionStatus, store.libraryStats.mobileSearchVersion, !!store.indexStatus, revision]);

  // Keep later pages on return from the viewer. While it is open the source
  // stays mounted, but it need not walk thousands of rows on every mark-seen.
  useEffect(() => {
    if (focused) pager.reconcile(actions.current.getItem, options);
  }, [focused, pager, store.editRevision]);

  const openTagSheet = useCallback(() => {
    void dismissKeyboard();
    setTagSession.open("search", { items, filters });
    sheet.openTags();
  }, [items, filters, sheet, setTagSession]);
  useEffect(() => {
    setTagSession.sync("search", { items, filters });
  }, [items, filters, setTagSession]);

  const [matches, setMatches] = useState<{ folders: readonly PhoenixFolder[]; query: string; rows: PhoenixFolder[] }>();
  useEffect(() => {
    if (!query) return;
    let valid = true;
    const timer = setTimeout(() => {
      void matchFolders(folders, query, () => valid).then(rows => {
        if (valid) setMatches({ folders, query, rows });
      });
    }, 100);
    return () => { valid = false; clearTimeout(timer); };
  }, [folders, query]);
  const matchingFolders = matches?.folders === folders && matches.query === query ? matches.rows : NO_FOLDERS;
  const covers = useMemo(() => folderCovers(items, matchingFolders), [items, matchingFolders]);
  const popularTags = useMemo(() => tagCounts(items).slice(0, 14), [items]);

  const open = useCallback(
    (index: number) => {
      void dismissKeyboard();
      navigation.push("Viewer", { ids: results.map((item) => item.id), index });
    },
    [navigation, results],
  );

  return (
    <SearchBody
      key={library}
      any={any} setAny={setAny}
      query={searchQuery}
      onQuery={setSearchQuery}
      contextFolderId={effectiveContextFolder?.folderId}
      contextFolderName={effectiveContextFolder?.name}
      folderOnly={folderOnly}
      onToggleFolderOnly={effectiveContextFolder ? () => {
        if (store.searchFolderScope !== null) store.setSearchFolderScope(null);
        else store.setSearchFolderScope(effectiveContextFolder);
      } : undefined}
      onApplyFolderScope={(folder) => store.setSearchFolderScope(folder)}
      more={more} loadMore={() => void pager.more()} refresh={() => refreshResults(n => n + 1)}
      failed={failed}
      needsDesktop={Boolean(needsDesktop)}
      results={results}
      active={active}
      localOnly={localOnly}
      searching={searching || waiting}
      mode={waiting ? "searching" : ranking ? "desktop" : "phone"}
      noSource={noSource}
      filters={filters}
      folders={matchingFolders}
      popularTags={popularTags}
      covers={covers}
      onOpenTags={openTagSheet}
      onOpen={open}
    />
  );
}

export function SearchScreen() {
  const t = useT();
  const sheet = useSheet();
  const chrome = useScreenChrome({
    title: t("nav.search"),
    back: true,
    activeSection: null,
    sections: false,
    search: false,
    sidebar: false,
    searchActive: true,
    actions: [
      { id: "display", label: t("searchui.sort_and_view"), icon: "sort", prominent: true, onPress: sheet.openDisplay },
    ],
  });

  return (
    <AppFrame chrome={chrome}>
      <SearchWorkspaceBody />
    </AppFrame>
  );
}

interface SearchBodyProps {
  readonly contextFolderId?: string;
  readonly contextFolderName?: string;
  readonly folderOnly: boolean;
  readonly onToggleFolderOnly?: () => void;
  readonly onApplyFolderScope?: (folder: { readonly folderId: string; readonly name: string } | null) => void;
  readonly mode: SearchMode;
  readonly noSource: boolean;
  readonly failed: boolean;
  readonly needsDesktop: boolean;
  readonly more:boolean;
  readonly loadMore:()=>void;
  readonly refresh:()=>void;
  readonly any:boolean; readonly setAny:(v:boolean)=>void;
  readonly query: string;
  readonly onQuery: (text: string) => void;
  readonly results: readonly PhoenixItem[];
  readonly active: boolean;
  readonly localOnly: boolean;
  readonly searching: boolean;
  readonly filters: ReturnType<typeof useWallFilters>;
  readonly folders: readonly PhoenixFolder[];
  readonly popularTags: readonly { readonly tag: string; readonly count: number }[];
  readonly covers: ReadonlyMap<string, PhoenixItem>;
  readonly onOpenTags: () => void;
  readonly onOpen: (index: number) => void;
}

/** The search field stays mounted above the grid so typing never rebuilds a List row. */
function SearchBody({ contextFolderId, contextFolderName, folderOnly, onToggleFolderOnly, onApplyFolderScope, mode, noSource, failed, needsDesktop, more, loadMore, refresh, any, setAny, query, onQuery, results, active, localOnly, searching, filters, folders, popularTags, covers, onOpenTags, onOpen }: SearchBodyProps) {
  const t = useT();
  const { locale } = useLocale();
  const prefs = useChromePrefs();
  const { palette } = useTheme();
  const store = usePhoenix();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const bottom = keyboard > 0 ? keyboard + insets.bottom + 8 : frame.scrollBottom;
  const [pickingSimilar, setPickingSimilar] = useState(false);
  useDismissOnNavigate(() => setPickingSimilar(false));
  const banner = useStatusBannerHeight();
  const headerWidth = Math.min(680, frame.width);
  const key = "search/saved/v1/" + (store.demoMode ? "sample" : store.serverUrl);
  const [saved, setSaved] = useState(() => readSearches(storage.getString(key)));
  const [recent, setRecent] = useState(() => readSearches(storage.getString(key + "/recent")));
  const [name, setName] = useState<string | null>(null);
  const text = query.trim();
  const color = store.colorFamily;
  const legacy = store.connectionStatus === "connected" && !store.libraryStats.mobileSearchVersion;
  const tools = useNavigation<StackNavigationProp<RootRoutes>>();
  const extra = store.refine;
  const refined = activeRefine(extra);
  const activeFolderId = folderOnly && contextFolderId ? contextFolderId : undefined;
  const activeFolderName = folderOnly && contextFolderName ? contextFolderName : undefined;
  const summary = searchSummary({ query: text, color, extra, folderName: activeFolderName });
  const same = (s: Saved) =>
    s.query === text &&
    s.color === color &&
    s.any === any &&
    (s.folderId ?? undefined) === activeFolderId &&
    JSON.stringify(s.extra ?? {}) === JSON.stringify(extra);
  const pinned = saved.find(same);
  const save = (next: Saved[]) => { storage.set(key, JSON.stringify(next)); setSaved(next); setName(null); void dismissKeyboard(); };
  const history = (next: Saved[]) => { storage.set(key + "/recent", JSON.stringify(next)); setRecent(next); };
  const currentSavedEntry = (title: string): Saved => ({
    name: title,
    query: text,
    color,
    any,
    extra,
    ...(activeFolderId ? { folderId: activeFolderId, folderName: activeFolderName } : {}),
  });
  useEffect(() => {
    if (!summary || searching || !results.length) return;
    const t = setTimeout(() => history([currentSavedEntry(summary), ...recent.filter((s) => !same(s))].slice(0, 6)), 750);
    return () => clearTimeout(t);
  }, [text, color, any, extra, activeFolderId, activeFolderName, searching, !!results.length]);
  const run = (q: string, preset?: Saved) => {
    void dismissKeyboard();
    setName(null);
    setAny(preset?.any ?? false);
    store.setRefine(preset?.extra ?? {});
    store.setColorFamily(preset?.color ?? null);
    if (preset?.folderId) {
      const resolvedName = preset.folderName ?? store.folders.find((f) => f.id === preset.folderId)?.name ?? t("searchui.folder");
      onApplyFolderScope?.({ folderId: preset.folderId, name: resolvedName });
    } else {
      onApplyFolderScope?.(null);
    }
    onQuery(q);
  };
  const source = extra.omit ? store.getItem(extra.omit) : undefined;
  useLayoutEffect(() => {
    setName(null);
  }, [text, color, any, extra, activeFolderId]);

  const latestRef = useRef({
    selectedIds: store.selectedIds,
    saved,
    smartFolders: store.libraryStats.smartFolders,
    extra,
    pinned,
    name,
    folderOnly,
    onToggleFolderOnly,
    onOpenTags,
  });
  latestRef.current = {
    selectedIds: store.selectedIds,
    saved,
    smartFolders: store.libraryStats.smartFolders,
    extra,
    pinned,
    name,
    folderOnly,
    onToggleFolderOnly,
    onOpenTags,
  };

  // Single shared entry point: preserves unrelated refinements when setting or clearing similarity.
  const applySimilar = (itemId: string | null) => {
    void dismissKeyboard();
    void triggerHaptic("selection");
    setPickingSimilar(false);
    const curExtra = latestRef.current.extra;
    if (itemId) {
      store.clearSelection();
      store.setRefine({ ...curExtra, omit: itemId, digest: undefined });
      return;
    }
    const { omit: _omit, digest: _digest, ...rest } = curExtra;
    store.setRefine(rest);
  };

  const singleCompatibleSelectedId = useMemo(() => {
    if (store.selectedIds.length !== 1) return null;
    const item = store.getItem(store.selectedIds[0]!);
    return item && (item.kind === "image" || item.kind === "animated_image") ? item.id : null;
  }, [store.selectedIds, store]);

  const triggerFindSimilar = () => {
    void dismissKeyboard();
    void triggerHaptic("selection");
    const ids = latestRef.current.selectedIds;
    if (ids.length === 1) {
      const selected = store.getItem(ids[0]!);
      if (selected && (selected.kind === "image" || selected.kind === "animated_image")) {
        applySimilar(selected.id);
        return;
      }
    }
    setPickingSimilar((v) => !v);
  };

  const openJump = () => {
    void dismissKeyboard();
    const cur = latestRef.current;
    tools.push("Jump", { saved: [...cur.saved, ...(cur.smartFolders ?? []).flatMap((raw) => smartFolder(raw) ?? [])] });
  };

  const clearAllFilters = () => {
    void triggerHaptic("light");
    filters.clear();
    store.setRefine({});
    store.setColorFamily(null);
    store.setSearchFolderScope(null);
  };

  const similarCandidates = useMemo(
    () => (pickingSimilar ? store.items.filter((i) => i.kind === "image" || i.kind === "animated_image").slice(0, 16) : []),
    [pickingSimilar, store.items],
  );

  // Count non-text structured constraints for the compact Refine button badge.
  const refineExtraCount = useMemo(() => {
    let n = 0;
    if (color !== null) n += 1;
    if (folderOnly) n += 1;
    if (extra.scope && Object.values(extra.scope).some(Boolean)) n += 1;
    if (extra.folders?.length) n += 1;
    if (extra.rating_set) n += 1;
    if (extra.added) n += 1;
    if (extra.modified) n += 1;
    if (extra.has_note != null) n += 1;
    if (extra.has_url != null) n += 1;
    if (extra.width || extra.height || extra.size_bytes || extra.duration_ms || extra.ratio) n += 1;
    return n;
  }, [color, folderOnly, extra]);
  const totalBadgeCount = refineExtraCount + filters.active;
  const hasRefineHighlight = totalBadgeCount > 0 || Boolean(source);

  // Constraints NOT already shown in the SearchField text summary (never repeat query tokens!).
  const extraConstraintChips = useMemo(() => {
    const chips: { readonly key: string; readonly label: string; readonly onRemove: () => void }[] = [];
    if (color !== null && !source) {
      chips.push({
        key: "color",
        label: colorFamilyLabel(color),
        onRemove: () => { void triggerHaptic("selection"); store.setColorFamily(null); },
      });
    }
    if (folderOnly && contextFolderName && onToggleFolderOnly) {
      chips.push({
        key: "folder",
        label: t("searchui.this_folder", { name: contextFolderName }),
        onRemove: () => { void triggerHaptic("selection"); onToggleFolderOnly(); },
      });
    }
    if (extra.scope && Object.values(extra.scope).some(Boolean)) {
      const names = (Object.keys(refineFields) as FieldName[]).filter((k) => extra.scope?.[k]).map((k) => t(refineFields[k]));
      chips.push({
        key: "scope",
        label: t("searchui.in_fields", { fields: names.join(", ") }),
        onRemove: () => { void triggerHaptic("selection"); store.setRefine({ ...latestRef.current.extra, scope: undefined }); },
      });
    }
    if (extra.rating_set) {
      chips.push({
        key: "rating",
        label: t("searchui.rating_filter"),
        onRemove: () => { void triggerHaptic("selection"); store.setRefine({ ...latestRef.current.extra, rating_set: undefined }); },
      });
    }
    if (extra.added || extra.modified) {
      chips.push({
        key: "date",
        label: t("searchui.date_filter"),
        onRemove: () => { void triggerHaptic("selection"); store.setRefine({ ...latestRef.current.extra, added: undefined, modified: undefined }); },
      });
    }
    if (extra.folders?.length) {
      chips.push({
        key: "folders",
        label: t("count.folders", { count: extra.folders.length }),
        onRemove: () => { void triggerHaptic("selection"); store.setRefine({ ...latestRef.current.extra, folders: undefined }); },
      });
    }
    if (extra.has_note != null || extra.has_url != null || extra.width || extra.height || extra.size_bytes || extra.duration_ms || extra.ratio) {
      chips.push({
        key: "details",
        label: t("searchui.advanced_filters"),
        onRemove: () => {
          void triggerHaptic("selection");
          store.setRefine({
            ...latestRef.current.extra,
            has_note: undefined, note_text: undefined, has_url: undefined, url_text: undefined,
            width: undefined, height: undefined, size_bytes: undefined, duration_ms: undefined, ratio: undefined,
          });
        },
      });
    }
    return chips;
  }, [color, source, folderOnly, contextFolderName, onToggleFolderOnly, extra, store, t]);

  const showInlineBookmark = headerWidth >= 460;
  const hasAnyFilters = refined || hasActiveWallFilters(filters, color) || folderOnly;
  const resultsMenu = useMemo(() => {
    const items: { readonly id: ResultsAction; readonly label: string }[] = [
      { id: "save", label: t(pinned ? "searchui.edit_saved_search" : "searchui.save_search") },
      { id: "similar", label: t("viewer.find_similar") },
      { id: "tags", label: t("searchui.filter_by_tags") },
      { id: "refine", label: t("searchui.refine_filters") },
    ];
    if (contextFolderName && onToggleFolderOnly) {
      items.push({ id: "scope", label: folderOnly ? t("searchui.search_entire_library") : t("searchui.this_folder", { name: contextFolderName }) });
    }
    if (frame.mode !== "rail") items.push({ id: "jump", label: t("searchui.jump_to") });
    if (hasAnyFilters) items.push({ id: "clear", label: t("toolbar.clear_filters") });
    return items;
  }, [pinned, contextFolderName, onToggleFolderOnly, folderOnly, frame.mode, hasAnyFilters, t]);
  const resultsMenuChoices = useMemo(() => resultsMenu.map((entry) => entry.label), [resultsMenu]);

  const handleResultsMenu = (picked: string) => {
    const cur = latestRef.current;
    const action = resultsMenu.find((entry) => entry.label === picked)?.id;
    if (action === "save") {
      setName(cur.name === null ? cur.pinned?.name ?? "" : null);
    } else if (action === "similar") {
      triggerFindSimilar();
    } else if (action === "tags") {
      cur.onOpenTags();
    } else if (action === "refine") {
      void dismissKeyboard();
      tools.push("Refine");
    } else if (action === "scope") {
      cur.onToggleFolderOnly?.();
    } else if (action === "jump") {
      openJump();
    } else if (action === "clear") {
      clearAllFilters();
    }
  };

  const activeHeaderRows = useMemo<HeaderRow[]>(() => {
    if (!active) return [];
    const list: HeaderRow[] = [];
    if (source && !keyboard) {
      list.push({
        key: "source",
        height: 64,
        sig: `src:${source.id}:${mode}:${headerWidth}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center" }}>
            <View layout={{ marginHorizontal: 16, marginBottom: 6, height: 56, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 10 }} style={{ cornerRadius: 14, cornerCurve: "continuous", background: css(palette.panel) }}>
              <View layout={{ width: 40 }}><Thumb item={source} height={40} cornerRadius={8} badges={false} /></View>
              <View layout={{ flex: 1 }}>
                <Label role="body" weight={600} oneLine color={palette.text}>{t(extra.digest ? "searchui.copies_of" : "searchui.similar_to", { name: source.name })}</Label>
                <Label role="meta" color={palette.text2}>{t(MODE_KEYS[mode])}</Label>
              </View>
              <Pill small tone={mode === "desktop" ? "success" : "neutral"} label={t(MODE_KEYS[mode])} />
              <Tap label={t("searchui.clear_similar_search")} onTap={() => applySimilar(null)} layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}>
                <SvgIcon name="xmark" size={16} color={palette.text2} />
              </Tap>
            </View>
          </View>
        ),
      });
    }
    if (!keyboard && extraConstraintChips.length > 0) {
      list.push({
        key: "extra-constraints",
        height: 40,
        sig: `ec:${extraConstraintChips.map((c) => `${c.key}:${c.label}`).join("|")}:${headerWidth}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center", height: 40, justifyContent: "center" }}>
            <HScroll paddingHorizontal={16}>
              <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                {extraConstraintChips.map((chip) => (
                  <Tap
                    key={chip.key}
                    label={t("searchui.remove_named", { name: chip.label })}
                    onTap={chip.onRemove}
                    layout={{ height: 40, justifyContent: "center", flexShrink: 0 }}
                  >
                    <View
                      layout={{ height: 30, paddingLeft: 10, paddingRight: 8, flexDirection: "row", alignItems: "center", gap: 5 }}
                      style={{ cornerRadius: 15, background: css(palette.accentSoft) }}
                    >
                      <Label role="meta" weight={600} oneLine color={palette.accent}>{chip.label}</Label>
                      <SvgIcon name="xmark" color={palette.accent} size={11} />
                    </View>
                  </Tap>
                ))}
              </View>
            </HScroll>
          </View>
        ),
      });
    }
    if (banner > 0) {
      list.push({
        key: "banner",
        height: banner + 8,
        sig: `banner:${banner}`,
        node: <View layout={{ width: headerWidth, alignSelf: "center" }}><StatusBanner /></View>,
      });
    }
    if (!keyboard && (legacy || store.indexStatus)) {
      list.push({
        key: "index-status",
        height: 28,
        sig: `idx:${legacy}:${store.indexStatus}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center", paddingHorizontal: 16, justifyContent: "center", height: 28 }}>
            <Label role="meta" oneLine color={palette.text2}>{legacy ? t("searchui.update_desktop") : store.indexStatus}</Label>
          </View>
        ),
      });
    }
    if (!keyboard && pickingSimilar) {
      list.push({
        key: "similar-picker",
        height: similarCandidates.length > 0 ? 112 : 76,
        sig: `sim:${similarCandidates.map((c) => c.id).join(",")}:${headerWidth}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center", paddingTop: 4, paddingBottom: 8 }}>
            <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 16, marginBottom: 6 }}>
              <Label role="meta" weight={600} oneLine color={palette.text2}>{t("searchui.choose_reference_image")}</Label>
              <Tap label={t("searchui.close_reference_picker")} onTap={() => setPickingSimilar(false)} layout={{ height: 32, paddingHorizontal: 8, justifyContent: "center" }}>
                <Label role="meta" weight={600} color={palette.accent}>{t("common.cancel")}</Label>
              </Tap>
            </View>
            {similarCandidates.length > 0 ? (
              <View layout={{ height: 68 }}>
                <HScroll paddingHorizontal={16}>
                  <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                    {similarCandidates.map((cand) => (
                      <Tap
                        key={cand.id}
                        label={t("searchui.find_similar_to", { name: cand.name })}
                        haptic="selection"
                        onTap={() => applySimilar(cand.id)}
                        layout={{ width: 64, height: 64 }}
                      >
                        <Thumb item={cand} height={64} cornerRadius={8} badges={false} />
                      </Tap>
                    ))}
                  </View>
                </HScroll>
              </View>
            ) : (
              <View layout={{ paddingHorizontal: 16, paddingVertical: 8 }}>
                <Label role="meta" color={palette.text2}>{t("searchui.no_cached_images")}</Label>
              </View>
            )}
          </View>
        ),
      });
    }
    if (!keyboard && folders.length > 0) {
      list.push({
        key: "subfolders",
        height: SUBFOLDER_STRIP_HEIGHT,
        sig: `sf:${folders.map((f) => `${f.id}:${f.recursiveItemCount}:${f.name}`).join(",")}:${headerWidth}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center" }}>
            <SubfolderStrip paddingHorizontal={16} paneWidth={headerWidth} folders={folders} coverOf={(folder) => covers.get(folder.id)} onOpen={(folder) => prefs.openWorkspaceFolder({ folderId: folder.id, name: folder.name }, "push")} />
          </View>
        ),
      });
    }
    if (!keyboard || name !== null) {
      list.push({
        key: "match-bar",
        height: 44,
        sig: `mb:${results.length}:${searching}:${more}:${store.selectionMode}:${singleCompatibleSelectedId ?? ""}:${!!pinned}:${name !== null}:${showInlineBookmark}:${resultsMenuChoices.join("|")}:${headerWidth}`,
        node: (
          <View layout={{ width: headerWidth, alignSelf: "center", height: 44, paddingHorizontal: 16, flexDirection: "row", alignItems: "center" }}>
            <View layout={{ flex: 1 }}>
              <Label role="meta" weight={500} oneLine color={palette.text2}>
                {searching && !results.length ? "" : t(more ? "searchui.matches_or_more" : "searchui.matches", { count: formatCount(results.length) })}
              </Label>
            </View>
            {store.selectionMode && singleCompatibleSelectedId ? (
              <Tap
                label={t("viewer.find_similar")}
                onTap={() => applySimilar(singleCompatibleSelectedId)}
                layout={{ height: 44, paddingHorizontal: 10, flexDirection: "row", alignItems: "center", gap: 6 }}
              >
                <SvgIcon name="similar" color={palette.accent} size={16} />
                <Label role="body" weight={500} color={palette.accent}>{t("inspector.similar")}</Label>
              </Tap>
            ) : null}
            {results.length > 0 && !store.selectionMode ? (
              <Tap
                label={t("searchui.select_results")}
                onTap={() => { void dismissKeyboard(); store.setSelectionMode(true); }}
                layout={{ height: 44, paddingHorizontal: 10, justifyContent: "center" }}
              >
                <Label role="body" weight={500} color={palette.accent}>{t("searchui.select")}</Label>
              </Tap>
            ) : null}
            {!store.selectionMode && showInlineBookmark ? (
              <Tap
                label={t(pinned ? "searchui.edit_saved_search" : "searchui.save_search")}
                onTap={() => setName(latestRef.current.name === null ? latestRef.current.pinned?.name ?? "" : null)}
                layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}
              >
                <SvgIcon name={pinned ? "check" : "bookmark"} color={pinned ? palette.accent : palette.text2} size={18} />
              </Tap>
            ) : null}
            {!store.selectionMode ? (
              <Menu
                title={t("searchui.search_actions")}
                label={t("searchui.more_search_actions")}
                choices={resultsMenuChoices}
                destructive={hasAnyFilters ? t("toolbar.clear_filters") : undefined}
                onPick={handleResultsMenu}
                layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center", marginRight: -10 }}
              >
                <SvgIcon name="ellipsis" color={palette.text2} size={20} />
              </Menu>
            ) : null}
          </View>
        ),
      });
    }
    // Header cells only refresh when their signature changes, so it carries the language.
    return list.map((row) => ({ ...row, sig: `${row.sig}:${locale}` }));
  }, [t, locale, active, keyboard, source, mode, headerWidth, extra, extraConstraintChips, banner, legacy, store.indexStatus, pickingSimilar, similarCandidates, folders, covers, prefs, name, results.length, searching, more, store.selectionMode, singleCompatibleSelectedId, pinned, showInlineBookmark, resultsMenuChoices, hasAnyFilters, palette, store]);

  const savedSection = (entries: Saved[], kind: "saved" | "recent", change: (next: Saved[]) => void, clearAll?: () => void) =>
    entries.length ? (
      <View layout={{ marginTop: 16 }}>
        <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 4, marginBottom: 8 }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>{t(kind === "saved" ? "searchui.saved_searches" : "searchui.recent_searches")}</Label>
          {clearAll ? (
            <Tap label={t("searchui.clear_recent_searches")} onTap={clearAll} layout={{ minHeight: 32, paddingLeft: 12, justifyContent: "center" }}>
              <Label role="meta" weight={500} color={palette.accent}>{t("searchui.clear")}</Label>
            </Tap>
          ) : null}
        </View>
        <View style={{ background: css(palette.panel), cornerRadius: 16, cornerCurve: "continuous" }} layout={{ overflow: "hidden" }}>
          {entries.map((v, i) => {
            const label = kind === "recent" ? searchSummary(v) || v.name : v.name;
            return (
            <View key={kind + i}>
              {i > 0 ? <View layout={{ height: 1, marginLeft: 48 }} style={{ background: css(palette.hair) }} /> : null}
              <View layout={{ flexDirection: "row", alignItems: "center", paddingLeft: 14, paddingRight: 4 }}>
                <View layout={{ marginRight: 12 }}>
                  <SvgIcon name={kind === "saved" ? "bookmark" : "clock"} size={18} color={palette.text2} />
                </View>
                <Tap onTap={() => run(v.query, v)} layout={{ flex: 1, minHeight: 48, justifyContent: "center", paddingVertical: 6 }}>
                  <Label role="body" lines={2} color={palette.text}>{label}</Label>
                </Tap>
                <Tap label={t("searchui.remove_named", { name: label })} onTap={() => change(entries.filter((e) => e !== v))} layout={{ width: 44, height: 44, alignItems: "center", justifyContent: "center" }}>
                  <SvgIcon name="xmark" size={14} color={palette.text3} />
                </Tap>
              </View>
            </View>
            );
          })}
        </View>
      </View>
    ) : null;

  const desktopSmartFolders = useMemo(
    () => (store.libraryStats.smartFolders ?? []).map((raw) => ({ raw, preset: smartFolder(raw) })),
    [store.libraryStats.smartFolders],
  );

  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop + (frame.mode === "rail" ? 4 : 0) }}>
      <View layout={{ width: headerWidth, alignSelf: "center" }}>
        <View layout={{ flexDirection: "row", alignItems: "center", paddingHorizontal: 16, paddingBottom: 8, gap: 8 }}>
          <View layout={{ flex: 1 }}>
            <SearchField
              value={query}
              onChange={(q) => {
                if (!q) {
                  filters.clear();
                  store.setRefine({});
                  store.setColorFamily(null);
                  store.setSearchFolderScope(null);
                }
                onQuery(q);
              }}
              summary={!keyboard && humanQuery(text) !== text ? humanQuery(text) : undefined}
              placeholder={t("toolbar.search_full_placeholder")}
            />
          </View>
          <View layout={{ width: 44, height: 44, flexShrink: 0 }}>
            <Tap
              label={totalBadgeCount > 0 ? t("searchui.refine_filters_active", { count: totalBadgeCount }) : t("searchui.refine_filters")}
              selected={hasRefineHighlight}
              onTap={() => {
                void dismissKeyboard();
                tools.push("Refine");
              }}
              layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
            >
              <GlassSurface
                radius={22}
                interactive
                tint={hasRefineHighlight ? palette.accentSoft : undefined}
                layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="sliders" size={19} color={hasRefineHighlight ? palette.accent : palette.text} />
              </GlassSurface>
            </Tap>
            {totalBadgeCount > 0 ? (
              <View
                isUserInteractionEnabled={false}
                layout={{ position: "absolute", top: -2, right: -2, minWidth: 18, height: 18, paddingHorizontal: 4, alignItems: "center", justifyContent: "center" }}
                style={{ cornerRadius: 9, background: css(palette.accentFill) }}
              >
                <Label role="micro" weight={600} oneLine color={palette.onAccent}>
                  {String(totalBadgeCount)}
                </Label>
              </View>
            ) : null}
          </View>
          {keyboard > 0 && Platform.OS !== "ios" ? (
            <Tap
              label={t("searchui.dismiss_keyboard")}
              haptic="selection"
              onTap={() => void dismissKeyboard()}
              layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center", flexShrink: 0 }}
              style={{ cornerRadius: 22, background: css(palette.ctl) }}
            >
              <SvgIcon name="chevron-down" color={palette.text2} size={18} />
            </Tap>
          ) : null}
        </View>
        {name !== null && active ? (
          <View layout={{ marginHorizontal: 16, flexDirection: "row", alignItems: "center", marginBottom: 8, gap: 8 }}>
            <View layout={{ flex: 1 }}><Field inset value={name} onChange={setName} placeholder={t("searchui.search_name")} minHeight={44} /></View>
            <Tap onTap={() => save([currentSavedEntry(name.trim() || summary), ...saved.filter((v) => !same(v))])} layout={{ minWidth: 56, height: 44, alignItems: "center", justifyContent: "center" }}>
              <Label role="body" color={palette.accent} weight={600}>{t("common.save")}</Label>
            </Tap>
          </View>
        ) : null}
      </View>

      {active ? (
        <ItemGrid
          headerRows={activeHeaderRows}
          paged hasMore={more} loadingMore={searching} onLoadMore={failed && !more ? refresh : loadMore}
          retry={failed ? (more ? loadMore : refresh) : undefined}
          batchScope={!localOnly && !refined && !folderOnly && text && !any && !color ? { dsl: text } : undefined} onBatch={refresh}
          items={results}
          paneWidth={frame.width}
          scrollInsets={{ top: 0, bottom }}
          loading={searching}
          emptyText={t(
            failed
              ? "searchui.could_not_load_results"
              : needsDesktop
                ? hasServerOnlyGpsOperator(text)
                  ? "searchui.connect_to_search_location"
                  : "library.open_on_desktop"
                : noSource
                  ? "searchui.reconnect_to_compare"
                  : "searchui.no_matches",
          )}
          onClearFilters={hasAnyFilters ? clearAllFilters : undefined}
          onOpen={onOpen}
        />
      ) : (
        <View layout={{ flex: 1, overflow: "hidden" }}>
          <ScrollView key={key + ":idle"} contentInsetAdjustmentBehavior="never" layout={{ flex: 1 }}>
            <ScrollViewContent layout={{ width: headerWidth, alignSelf: "center", paddingTop: 4, paddingBottom: bottom + 20 }}>
              <StatusBanner />
              {legacy || store.indexStatus ? (
                <View layout={{ paddingHorizontal: 16, paddingVertical: 6 }}>
                  <Label role="meta" color={palette.text2}>{legacy ? t("searchui.update_desktop") : store.indexStatus}</Label>
                </View>
              ) : null}
              {!keyboard && onToggleFolderOnly && contextFolderName ? (
                <View layout={{ flexDirection: "row", alignItems: "center", paddingHorizontal: 16, paddingBottom: 4, gap: 8 }}>
                  <Tap
                    label={t("searchui.search_entire_library")}
                    selected={!folderOnly}
                    haptic="selection"
                    onTap={() => { if (folderOnly) onToggleFolderOnly(); }}
                    layout={{ height: 44, justifyContent: "center", flexShrink: 0 }}
                  >
                    <View
                      layout={{ height: 34, paddingHorizontal: 12, justifyContent: "center" }}
                      style={{ cornerRadius: 17, background: !folderOnly ? css(palette.accentSoft) : css(palette.ctl) }}
                    >
                      <Label role="meta" weight={!folderOnly ? 600 : 500} oneLine color={!folderOnly ? palette.accent : palette.text2}>{t("nav.library")}</Label>
                    </View>
                  </Tap>
                  <Tap
                    label={t("searchui.search_in_named", { name: contextFolderName })}
                    selected={folderOnly}
                    haptic="selection"
                    onTap={() => { if (!folderOnly) onToggleFolderOnly(); }}
                    layout={{ height: 44, justifyContent: "center", flexShrink: 1 }}
                  >
                    <View
                      layout={{ height: 34, paddingHorizontal: 12, justifyContent: "center" }}
                      style={{ cornerRadius: 17, background: folderOnly ? css(palette.accentSoft) : css(palette.ctl) }}
                    >
                      <Label role="meta" weight={folderOnly ? 600 : 500} oneLine color={folderOnly ? palette.accent : palette.text2}>
                        {t("searchui.this_folder", { name: contextFolderName })}
                      </Label>
                    </View>
                  </Tap>
                </View>
              ) : null}
              {pickingSimilar && !keyboard ? (
                <View layout={{ paddingVertical: 8 }}>
                  <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 16, marginBottom: 6 }}>
                    <Label role="meta" weight={600} color={palette.text2}>{t("searchui.choose_reference_image")}</Label>
                    <Tap label={t("searchui.close_reference_picker")} onTap={() => setPickingSimilar(false)} layout={{ height: 36, paddingLeft: 12, justifyContent: "center" }}>
                      <Label role="meta" weight={600} color={palette.accent}>{t("common.cancel")}</Label>
                    </Tap>
                  </View>
                  {similarCandidates.length > 0 ? (
                    <HScroll paddingHorizontal={16}>
                      <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                        {similarCandidates.map((cand) => (
                          <Tap
                            key={cand.id}
                            label={t("searchui.find_similar_to", { name: cand.name })}
                            onTap={() => applySimilar(cand.id)}
                            layout={{ width: 64, height: 64 }}
                          >
                            <Thumb item={cand} height={64} cornerRadius={8} badges={false} />
                          </Tap>
                        ))}
                      </View>
                    </HScroll>
                  ) : (
                    <View layout={{ paddingHorizontal: 16, paddingVertical: 8 }}>
                      <Label role="meta" color={palette.text2}>{t("searchui.no_cached_images")}</Label>
                    </View>
                  )}
                </View>
              ) : null}

              <View layout={{ paddingHorizontal: 16 }}>
                {savedSection(saved, "saved", save)}
                {savedSection(recent, "recent", history, () => history([]))}

                <View layout={{ marginTop: saved.length || recent.length ? 20 : 8 }}>
                  <View layout={{ paddingHorizontal: 4, marginBottom: 8 }}>
                    <Label role="meta" weight={600} oneLine color={palette.text2}>{t("nav.smart_folders")}</Label>
                  </View>
                  <View style={{ background: css(palette.panel), cornerRadius: 16, cornerCurve: "continuous" }} layout={{ overflow: "hidden" }}>
                    {SMART_FOLDERS.map(([icon, labelKey, expression], index) => {
                      const label = t(labelKey);
                      return (
                      <View key={labelKey}>
                        {index > 0 ? <View layout={{ height: 1, marginLeft: 48 }} style={{ background: css(palette.hair) }} /> : null}
                        <Tap
                          label={label}
                          onTap={() => run(expression)}
                          haptic="selection"
                          layout={{ minHeight: 48, flexDirection: "row", alignItems: "center", gap: 12, paddingHorizontal: 14 }}
                        >
                          <SvgIcon name={icon} color={index === 0 ? palette.star : index === 1 ? palette.accent : palette.text2} size={20} />
                          <View layout={{ flex: 1 }}>
                            <Label role="body" weight={500} oneLine color={palette.text}>{label}</Label>
                          </View>
                          <SvgIcon name="chevron-right" color={palette.text3} size={14} />
                        </Tap>
                      </View>
                      );
                    })}
                    {desktopSmartFolders.map(({ raw, preset }, i) => (
                      <View key={"dsf:" + i}>
                        <View layout={{ height: 1, marginLeft: 48 }} style={{ background: css(palette.hair) }} />
                        {preset ? (
                          <Tap
                            label={preset.name}
                            onTap={() => run(preset.query, preset)}
                            haptic="selection"
                            layout={{ minHeight: 48, flexDirection: "row", alignItems: "center", gap: 12, paddingHorizontal: 14 }}
                          >
                            <SvgIcon name="server" color={palette.text2} size={20} />
                            <View layout={{ flex: 1 }}>
                              <Label role="body" weight={500} oneLine color={palette.text}>{preset.name}</Label>
                            </View>
                            <SvgIcon name="chevron-right" color={palette.text3} size={14} />
                          </Tap>
                        ) : (
                          <View layout={{ minHeight: 44, justifyContent: "center", paddingHorizontal: 14 }}>
                            <Label role="meta" oneLine color={palette.text3}>{t("searchui.desktop_only", { name: (raw as { name?: string })?.name ?? t("smartui.default_name") })}</Label>
                          </View>
                        )}
                      </View>
                    ))}
                    <View layout={{ height: 1, marginLeft: 48 }} style={{ background: css(palette.hair) }} />
                    <Tap
                      label={t("viewer.find_similar")}
                      onTap={triggerFindSimilar}
                      haptic="selection"
                      layout={{ minHeight: 48, flexDirection: "row", alignItems: "center", gap: 12, paddingHorizontal: 14 }}
                    >
                      <SvgIcon name="similar" color={pickingSimilar ? palette.accent : palette.text2} size={20} />
                      <View layout={{ flex: 1 }}>
                        <Label role="body" weight={500} oneLine color={pickingSimilar ? palette.accent : palette.text}>{t("viewer.find_similar")}</Label>
                      </View>
                      <SvgIcon name="chevron-right" color={palette.text3} size={14} />
                    </Tap>
                  </View>
                </View>

                {popularTags.length > 0 ? (
                  <View layout={{ marginTop: 20 }}>
                    <View layout={{ flexDirection: "row", alignItems: "center", justifyContent: "space-between", paddingHorizontal: 4, marginBottom: 8 }}>
                      <Label role="meta" weight={600} oneLine color={palette.text2}>{t("searchui.popular_tags")}</Label>
                      <Tap label={t("searchui.browse_all_tags")} onTap={onOpenTags} layout={{ minHeight: 32, paddingLeft: 12, justifyContent: "center" }}>
                        <Label role="meta" weight={500} color={palette.accent}>{t("searchui.all_tags")}</Label>
                      </Tap>
                    </View>
                    <View style={{ background: css(palette.panel), cornerRadius: 16, cornerCurve: "continuous" }} layout={{ overflow: "hidden" }}>
                      {popularTags.slice(0, 8).map((entry, idx) => (
                        <View key={entry.tag}>
                          {idx > 0 ? <View layout={{ height: 1, marginLeft: 44 }} style={{ background: css(palette.hair) }} /> : null}
                          <Tap
                            label={`${entry.tag}, ${t("count.items", { count: formatCount(entry.count) })}`}
                            onTap={() => {
                              void triggerHaptic("selection");
                              filters.setTagFilter(includeTag(filters.tagFilter, entry.tag));
                            }}
                            layout={{ minHeight: 46, flexDirection: "row", alignItems: "center", gap: 10, paddingHorizontal: 14 }}
                          >
                            <SvgIcon name="tag" color={palette.text3} size={16} />
                            <View layout={{ flex: 1 }}>
                              <Label role="body" oneLine color={palette.text}>{entry.tag}</Label>
                            </View>
                            <NumericLabel color={palette.text3}>{formatCount(entry.count)}</NumericLabel>
                          </Tap>
                        </View>
                      ))}
                    </View>
                  </View>
                ) : (
                  <View layout={{ paddingTop: 28, alignItems: "center" }}>
                    <Label role="meta" align="center" color={palette.text3}>
                      {t("searchui.search_across_hint")}
                    </Label>
                  </View>
                )}
              </View>
            </ScrollViewContent>
          </ScrollView>
        </View>
      )}
    </View>
  );
}
