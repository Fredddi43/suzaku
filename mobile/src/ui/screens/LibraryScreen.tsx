import {gridScope, editMatches, supportsBatch} from "../batch.ts";
import type {ArchivePage} from "./useArchive.ts";
import { useTheme, Label, Tap } from "../kit.tsx";
// All Files (the Wall): every file in one grid. A section root (or a pushed preset such as Videos,
// Favourites, Trash). Chrome lives in AppFrame; this screen only declares it and fills the content.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { tr, useT, type TranslationKey } from "../../i18n/index.ts";
import { View } from "nitro-ui-renderer";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { browseItems, sortPillLabel, type FilterId } from "../logic.ts";
import { formatCount, type PhoenixItem } from "../protocol.ts";
import { StatusBanner, useImporter, useStatusBannerHeight, useToast } from "../kit.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { useDismissOnNavigate, useFrameInfo, useScreenChrome, type ChromeAction, type ChromeMenuEntry } from "../chrome/ChromeContext.tsx";
import { useSheet } from "../chrome/ContentSheet.tsx";
import type { RootRoutes, WallPreset } from "../routes.ts";
import { usePhoenixCore, type PhoenixCoreStore } from "../store.tsx";
import { ItemGrid, type HeaderRow } from "./Grid.tsx";
import { ACTIVE_FILTERS_HEIGHT, ActiveFiltersBar, FILTER_STRIP_HEIGHT, FilterPickerPopover, FilterStrip, HEADER_HEIGHT, ScreenHeader, hasActiveWallFilters, type ActiveFilterPicker } from "./WallChrome.tsx";
import { headerPopoverTop } from "../gridLayout.ts";
import { useSetTagFilterSession, useWallFilters } from "./wallFilters.tsx";

const PRESET_TITLE_KEYS: Record<WallPreset, TranslationKey> = {
  all: "library.all_files",
  videos: "nav.videos",
  favourites: "nav.favorites",
  tags: "library.all_files",
  trash: "nav.trash",
};

export function LibraryScreen() {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const params = useRoute().params as RootRoutes["Wall"];
  const preset: WallPreset = params?.preset ?? "all";
  const store = usePhoenixCore();
  const { items, sort, orientation, colorFamily, hasMore, selectionMode, libraryStats, folders } = store;
  const filter: FilterId = preset === "videos" ? "videos" : preset === "favourites" ? "favourites" : "all";
  const storeRef = useRef(store);
  storeRef.current = store;
  useEffect(() => () => storeRef.current.setColorFamily(null), []);
  const [pushedWithColor] = useState(() => colorFamily !== null);
  const filters = useWallFilters();
  const setTagSession = useSetTagFilterSession();
  const sheet = useSheet();
  const { toast, show } = useToast();
  const importer = useImporter(show);

  const trash = preset === "trash";
  const { trashedItems, loadTrash } = store;
  useEffect(() => { if (trash) void loadTrash(); }, [trash]); // eslint-disable-line react-hooks/exhaustive-deps
  const scope = useMemo(
    () => (trash ? [] : browseItems(items, { filter, sort, sortSpec: store.sortSpec, orientation, colorFamily })),
    [items, filter, sort, store.sortSpec, orientation, colorFamily, trash],
  );
  const visible = useMemo(
    () => (trash ? trashedItems : browseItems(scope, { ...filters.options, sort, sortSpec: store.sortSpec, tagParents: store.libraryStats.tagParents })),
    [trash, trashedItems, scope, filters.options, sort, store.sortSpec, store.libraryStats.tagParents],
  );
  const open = useCallback(
    (index: number) => navigation.push("Viewer", { ids: visible.map((item) => item.id), index }),
    [navigation, visible],
  );

  const ownerKey = `wall:${preset}`;
  const openTagSheet = useCallback(() => {
    setTagSession.open(ownerKey, { items: scope, filters });
    sheet.openTags();
  }, [ownerKey, scope, filters, sheet, setTagSession]);

  useEffect(() => {
    setTagSession.sync(ownerKey, { items: scope, filters });
  }, [ownerKey, scope, filters, setTagSession]);

  // If opened via the "Tags" shortcut preset, launch the content-scoped TagFilter sheet right after mount.
  const openedInitialTags = useRef(false);
  useEffect(() => {
    if (preset === "tags" && !openedInitialTags.current) {
      openedInitialTags.current = true;
      setTagSession.open(ownerKey, { items: scope, filters });
      sheet.openTags();
    }
    return undefined;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [preset]);

  const folderCount = Math.max(libraryStats.folderCount, folders.length);
  const filtered = filters.active > 0 || colorFamily !== null || filter !== "all";
  const total = Math.max(libraryStats.totalItems, items.length);
  const meta = trash
    ? trashMeta(store.trashedItems.length)
    : filtered
      ? t("library.matching_count", { count: formatCount(visible.length) })
      : `${t("count.files", { count: formatCount(total) })} · ${t("count.folders", { count: formatCount(folderCount) })}`;

  const actions: ChromeAction[] = [
    { id: "display", label: t("library.display_options"), icon: "sliders", prominent: true, onPress: sheet.openDisplay },
    {
      id: "more",
      label: t("library.more"),
      icon: "ellipsis",
      menu: trash ? trashMenu(store) : [
        { label: t(selectionMode ? "library.cancel_selection" : "library.select"), icon: "check", onPress: () => store.setSelectionMode(!selectionMode) },
        { label: t("library.sort_order", { order: sortPillLabel(sort) }), icon: "sort", onPress: store.cycleSort },
        { label: t(importer.busy ? "sync.importing" : "library.photos_and_videos"), icon: "photos", disabled: importer.busy, onPress: () => void importer.importMedia() },
        { label: t("library.import_files"), icon: "folder", disabled: importer.busy, onPress: () => void importer.importFile() },
      ],
    },
  ];
  const isPreset = preset !== "all" || pushedWithColor;
  const chrome = useScreenChrome({
    title: t(PRESET_TITLE_KEYS[preset]),
    back: isPreset,
    actions,
    activeSection: isPreset ? "folders" : "files",
    sections: true,
    search: true,
    sidebar: !isPreset,
    selecting: selectionMode,
  });

  return (
    <AppFrame chrome={chrome}>
      <WallBody preset={filter}
        visible={visible}
        title={t(PRESET_TITLE_KEYS[preset])}
        meta={meta}
        paged={hasMore && !filtered && !trash}
        emptyText={t(trash ? "library.trash_empty" : filtered ? "library.nothing_matches_filters" : "library.no_items_yet")}
        onOpen={open}
        filters={filters}
        onOpenTags={openTagSheet}
        trash={trash}
      />
      {toast}
    </AppFrame>
  );
}


/** `3 items in Trash · tap to select`. */
export function trashMeta(count: number): string {
  return count === 0 ? tr("library.nothing_in_trash") : tr("library.trash_count", { count: formatCount(count) });
}

/** The Trash view's More menu: select, select all, restore all. No sort or import. */
export function trashMenu(store: PhoenixCoreStore): ChromeMenuEntry[] {
  const ids = store.trashedItems.map((item) => item.id);
  return [
    { label: tr(store.selectionMode ? "library.cancel_selection" : "library.select"), icon: "check", disabled: ids.length === 0, onPress: () => store.setSelectionMode(!store.selectionMode) },
    { label: store.demoMode || supportsBatch(store) ? tr("library.restore_all") : tr("library.restore_these_files", { count: formatCount(ids.length) }), icon: "restore", disabled: !supportsBatch(store) && ids.length === 0, onPress: () => {
      if (supportsBatch(store)) void editMatches(store,{scope:"trash"});
      else if (store.restoreItems(ids)) store.clearSelection();
    } },
  ];
}

export interface WallBodyProps {
  readonly preset:FilterId;
  readonly archive?:ArchivePage;
  readonly visible: readonly PhoenixItem[];
  readonly title: string;
  readonly meta: string;
  readonly paged: boolean;
  readonly emptyText: string;
  readonly onOpen: (index: number) => void;
  readonly filters: ReturnType<typeof useWallFilters>;
  readonly onOpenTags: () => void;
  /** Showing the Trash: no filter chips, taps select, the selection bar restores. */
  readonly trash?: boolean;
}

export function WallBody({ preset, archive, visible, title, meta, paged, emptyText, onOpen, filters, onOpenTags, trash = false }: WallBodyProps) {
  const t = useT();
  const frame = useFrameInfo();
  const {palette}=useTheme();
  const store = usePhoenixCore();
  const banner = useStatusBannerHeight();
  const [picker, setPicker] = useState<ActiveFilterPicker>(null);
  useDismissOnNavigate(() => setPicker(null));
  const scrollY = useRef(0);

  const anyFiltered = !trash && hasActiveWallFilters(filters, store.colorFamily);
  const headerRows = useMemo<HeaderRow[]>(() => [
    ...(frame.titleInContent ? [{ key: "title", align: "start" as const, height: HEADER_HEIGHT, node: <ScreenHeader title={title} meta={store.selectionMode?undefined:meta} /> }] : []),
    ...(!store.selectionMode&&!frame.titleInContent?[{key:"count",height:34,node:<View layout={{height:34,paddingHorizontal:16,justifyContent:"center"}}>
      <Label role="meta" color={palette.text2} oneLine>{trash?t("library.trash_hint"):meta}</Label>
    </View>}]:[]),

    ...(banner > 0 ? [{ key: "banner", height: banner, node: <StatusBanner /> }] : []),
    ...(trash ? [{ key: "trash-gap", height: 12, node: <View layout={{ height: 12 }} /> }] : [{
      key: "chips",
      height: FILTER_STRIP_HEIGHT,
      node: <FilterStrip paneWidth={frame.width} filters={filters} colorFamily={store.colorFamily} onColor={store.setColorFamily} onOpenTags={onOpenTags} onOpenPicker={(next) => setPicker((prev) => (prev?.kind === next.kind ? null : next))} />,
    }]),
    ...(anyFiltered ? [{
      key: "active-filters",
      height: ACTIVE_FILTERS_HEIGHT,
      node: <ActiveFiltersBar paneWidth={frame.width} filters={filters} colorFamily={store.colorFamily} onColor={store.setColorFamily} onOpenPicker={(next) => setPicker((prev) => (prev?.kind === next.kind ? null : next))} />,
    }] : []),
    // eslint-disable-next-line react-hooks/exhaustive-deps
  ], [archive,store.selectionMode,palette,frame.titleInContent, title, meta, banner, anyFiltered, trash, filters, store.colorFamily, onOpenTags, t]);
  const chipsIndex = headerRows.findIndex((row) => row.key === "chips");

  return (
    <View layout={{ flex: 1 }}>
      <ItemGrid
        batchScope={trash ? {scope:"trash"} : gridScope(filters,{scope:"all",dsl:preset==="videos"?"kind:video":preset==="favourites"?"is:favorite":""},store.colorFamily,store.orientation)}
        key={archive?.key ?? "0/0"}
        loading={store.connectionStatus === "connecting" && !trash}
        archive={archive}
        items={visible}
        headerRows={headerRows}
        paneWidth={frame.width}
        scrollInsets={{ top: frame.scrollTop, bottom: frame.scrollBottom }}
        paged={paged && !archive}
        emptyText={emptyText}
        onClearFilters={anyFiltered ? () => { filters.clear(); store.setColorFamily(null); } : undefined}
        onOpen={onOpen}
        trash={trash}
        onScrollY={(y) => { scrollY.current = y; }}
      />
      {archive?.retry && !store.selectionMode ? (
        <View layout={{ position: "absolute", bottom: frame.scrollBottom + 8, alignSelf: "center" }}>
          <GlassSurface variant="nav" radius={22} interactive layout={{ height: 44, overflow: "hidden" }}>
            <Tap label={t("library.retry_loading_page")} onTap={archive.retry} layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}>
              <Label role="body" weight={600} color={palette.accent}>{`${t("library.could_not_load_page")} · ${t("common.retry")}`}</Label>
            </Tap>
          </GlassSurface>
        </View>
      ) : archive?.reset && !store.selectionMode ? (
        <View layout={{ position: "absolute", bottom: frame.scrollBottom + 8, alignSelf: "center" }}>
          <GlassSurface variant="nav" radius={22} interactive layout={{ flexDirection: "row", height: 44, overflow: "hidden" }}>
            {archive.previous ? (
              <Tap onTap={archive.previous} layout={{ height: 44, paddingHorizontal: 14, justifyContent: "center" }}>
                <Label role="meta" color={palette.text}>{t("viewer.previous_page")}</Label>
              </Tap>
            ) : null}
            <Tap onTap={archive.reset} layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}>
              <Label role="meta" weight={600} color={palette.accent}>{t(store.sort === "oldest" ? "library.earliest" : "library.latest")}</Label>
            </Tap>
          </GlassSurface>
        </View>
      ) : null}
      {trash ? null : (
        <FilterPickerPopover
          picker={picker}
          filters={filters}
          colorFamily={store.colorFamily}
          onColor={store.setColorFamily}
          onSelectPicker={setPicker}
          onOpenTags={onOpenTags}
          onClose={() => setPicker(null)}
          topOffset={headerPopoverTop(headerRows.map((row) => ({ height: row.height ?? HEADER_HEIGHT, align: row.align })), Math.max(0, chipsIndex), store.displayMode, frame.scrollTop, scrollY.current)}
        />
      )}
    </View>
  );
}
