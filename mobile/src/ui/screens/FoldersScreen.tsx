import { Platform } from "nitro-ui-core";
import { useT, type TranslateFn, type TranslationKey } from "../../i18n/index.ts";
import { storage } from "../storage.ts";
// Keep each directory level anchored while navigating. The viewer and file grid use the same
// library, but edits to individual files should not replace every visible directory cell.

import { gridScope } from "../batch.ts";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createFolderPager } from "../folderPager.ts";
import { GestureRecognizerState, PanGestureRecognizer, List, View, useKeyboardInset, ListDataSource, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { folderIndex, browseItems, childFoldersOf, itemsInFolder, sortPillLabel } from "../logic.ts";
import { blockingLockedFolder, formatBytes, formatCount, isFolderPasswordProtectedInTree, type PhoenixFolder, type PhoenixItem } from "../protocol.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { EmptyState, Label, ProgressBar, StatusBanner, Tap, Thumb, css, useImporter, useStatusBannerHeight, useTheme, useToast } from "../kit.tsx";
import { AppFrame } from "../chrome/AppFrame.tsx";
import { siblingStep } from "../chrome/gestures.ts";
import { Field, SearchField } from "../inputs.tsx";
import {Menu} from "./ToolSheet.tsx";
import { dismissKeyboard } from "../nativeBridge.ts";
import { useTextSize } from "../accessibility.ts";
import { level, folderTotals, orders } from "../directory.ts";
import { thumbnailRecord } from "../logic.ts";
import { CoverStrip } from "../chrome/CoverStrip.tsx";
import { useChromePrefs, useDismissOnNavigate, useFrameInfo, useScreenChrome, type ChromeAction } from "../chrome/ChromeContext.tsx";
import { useSheet } from "../chrome/ContentSheet.tsx";
import { desktopSyncLabel } from "../chrome/sections.ts";
import { useQrPairing } from "./ServerScreen.tsx";
import type { RootRoutes, WallPreset } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import { ItemGrid, type HeaderRow } from "./Grid.tsx";
import {
  ACTIVE_FILTERS_HEIGHT,
  ActiveFiltersBar,
  FILTER_STRIP_HEIGHT,
  FilterPickerPopover,
  FilterStrip,
  HEADER_HEIGHT,
  ScreenHeader,
  buildSubfolderHeaderRows,
  hasActiveWallFilters,
  loadSubfolderPresentation,
  saveSubfolderPresentation,
  type ActiveFilterPicker,
  type SubfolderPresentation,
} from "./WallChrome.tsx";
import { headerPopoverTop } from "../gridLayout.ts";
import { useSetTagFilterSession, useWallFilters } from "./wallFilters.tsx";

const PROGRESS_HEIGHT = 40;
const PIN_ERROR_HEIGHT = 60;
export interface DirectoryPosition {
  query: string;
  order: number;
  grid: boolean;
  onlyPins: boolean;
  firstId?: string;
}
export type DirectoryHistory = Map<string | null, DirectoryPosition>;

const FILE_ICON: Record<WallPreset, IconName> = { all: "grid", videos: "video", favourites: "heart", tags: "tag", trash: "trash" };

function LibraryLink({ scanning, onScan, onPair }: { scanning: boolean; onScan: () => void; onPair: () => void }) {
  const t = useT();
  const { palette } = useTheme();
  const { demoMode, serverUrl, libraryStats, connectionStatus } = usePhoenix();
  const name = demoMode ? t("sync.sample_library") : storage.getString("desktop/name/" + serverUrl) || libraryStats.name || "Suzaku Desktop";
  const connecting = !demoMode && connectionStatus === "connecting";
  const large = useTextSize(15, false) > 19;
  return (
    <View layout={{ height: 44, flexDirection: "row", alignItems: "center" }}>
      <Tap label={demoMode ? t("settings.pair_desktop") : desktopSyncLabel(t) + ", " + name + (connecting ? ", " + t("sync.connecting") : "")} onTap={onPair}
        layout={{ flex: 1, height: 44, flexDirection: "row", alignItems: "center", gap: 8 }}>
        <SvgIcon name="server" size={18} color={demoMode ? palette.text3 : connectionStatus === "connected" ? palette.online : palette.warn} />
        <View layout={{ flex: 1 }}>
          <Label role="meta" weight={500} oneLine color={palette.text2}>{name}</Label>
        </View>
        {demoMode ? <Label role="meta" weight={600} oneLine color={palette.accent}>{large ? t("settings.pair_desktop") : t("settings.pair_desktop")}</Label>
          : connecting ? <Label role="meta" oneLine color={palette.text3}>{t("sync.connecting")}</Label>
          : <SvgIcon name="chevron-right" size={14} color={palette.text3} />}
      </Tap>
      {demoMode ? <Tap label={t("settings.scan_qr_code")} haptic="light" onTap={() => { if (!scanning) onScan(); }}
        layout={{ height: 44, width: 44, justifyContent: "center", alignItems: "center" }}>
        <SvgIcon name="qrcode" color={palette.accent} size={21} />
      </Tap> : null}
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Shared folder-paging hook (used by FolderDetailScreen)
 * ------------------------------------------------------------------------------------- */

export function useFolderPaging(folderId: string | null, recursive: boolean) {
  const store = usePhoenix();
  const { items, folders, pinnedFolderIds, pinProgress, pendingQueue, folderLockRevision } = store;
  const storeRef = useRef(store);
  storeRef.current = store;

  const locked = useMemo(() => blockingLockedFolder(folders, folderId) !== null, [folders, folderId]);
  const protectedFolder = useMemo(() => isFolderPasswordProtectedInTree(folders, folderId), [folders, folderId]);
  const live = store.connectionStatus === "connected";
  const pager = useMemo(() => {
    const current = storeRef.current;
    const seed = folderId === null || locked ? [] : itemsInFolder(current.items, current.folders, folderId, recursive);
    return createFolderPager(seed, offset => storeRef.current.loadFolderPage(folderId!, {
      includeSubfolders: recursive, offset, sort: storeRef.current.sortSpec,
    }));
  }, [folderId, recursive, locked, folderLockRevision, store.serverUrl, store.demoMode, store.sortSpec]);
  const page = useSyncExternalStore(pager.subscribe, pager.snapshot, pager.snapshot);
  const previous = useRef({ pager, live });
  useEffect(() => {
    if (folderId !== null && !locked) return pager.start();
  }, [pager, folderId, locked]);
  useEffect(() => {
    if (previous.current.pager === pager && !previous.current.live && live && folderId !== null && !locked) pager.reconnect();
    previous.current = { pager, live };
  }, [pager, folderId, live, locked]);
  const folderItems = locked ? ([] as readonly PhoenixItem[]) : page.items;
  const loadMore = useCallback(() => { if (folderId !== null && !locked) void pager.load(); }, [folderId, locked, pager]);

  const pinned = folderId !== null && !protectedFolder && pinnedFolderIds.includes(folderId);
  const resync = useRef(false);
  useEffect(() => {
    if (folderId === null || locked || protectedFolder || !pinned || !live || resync.current || pinProgress !== null) return;
    resync.current = true;
    void storeRef.current.pinFolderOffline(folderId).catch(() => {}).finally(() => { resync.current = false; });
  }, [pinned, live, folderId, locked, protectedFolder, pinProgress]);

  const byId = useMemo(() => new Map(items.map((entry) => [entry.id, entry])), [items]);
  const resolved = useMemo(() => {
    if (folderId === null) return [] as readonly PhoenixItem[];
    const list: PhoenixItem[] = [];
    for (const entry of folderItems) {
      const latest = byId.get(entry.id) ?? storeRef.current.getItem(entry.id);
      if (latest && !latest.trashed) list.push(latest);
    }
    return list;
    // pendingQueue: edits to items outside the library window are overlaid by getItem.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [folderId, folderItems, byId, pendingQueue]);

  return { resolved, folderHasMore: page.hasMore, loadingFolderMore: page.loading, failed: page.failed, loadMore, pinned, folders };
}


/* ---------------------------------------------------------------------------------------
 * Home (Folders section root)
 * ------------------------------------------------------------------------------------- */

type DirectoryCell = { folder: PhoenixFolder; unread: number; pinned: boolean };
type LevelRows = { line: { entries: readonly DirectoryCell[]; width: number; grid: boolean; height: number } };

function sameLine(a: LevelRows["line"], b: LevelRows["line"]) {
  return a.grid === b.grid && a.width === b.width && a.height === b.height && a.entries.length === b.entries.length &&
    a.entries.every(({ folder, pinned, unread }, i) => {
      const next = b.entries[i]!;
      return next.folder === folder && next.unread === unread && next.pinned === pinned;
    });
}

const shortcuts: { id: WallPreset; labelKey: TranslationKey }[] = [
  { id: "favourites", labelKey: "nav.favorites" },
  { id: "videos", labelKey: "nav.videos" },
  { id: "tags", labelKey: "filter.tags" },
  { id: "trash", labelKey: "nav.trash" },
];

const ORDER_KEYS: Record<(typeof orders)[number], TranslationKey> = {
  Name: "sort.name",
  Recent: "nav.recent",
  Unseen: "filter.unseen",
  Files: "common.files",
};

export function HomeBody({ onToast, parent = null, onBrowse, filter = true, history }: {
  history?: DirectoryHistory;
  filter?: boolean;
  onToast?: (text: string) => void; parent?: PhoenixFolder | null; onBrowse?: () => void;
} = {}) {
  const t = useT();
  const store = usePhoenix();
  const { folders, items, pinnedFolderIds, demoMode, trashedItems, unseenByFolder } = store;
  const { palette } = useTheme();
  const frame = useFrameInfo();
  const prefs = useChromePrefs();
  const localToast = useToast();
  const qr = useQrPairing(onToast ?? localToast.show, prefs.openWorkspaceLibrary);
  const levelId = parent?.id ?? null;
  const initial = history?.get(levelId);
  const [query, setQuery] = useState(() => filter ? initial?.query ?? "" : "");
  const [order, setOrder] = useState(() => initial?.order ?? 0);
  const [grid, setGrid] = useState(() => initial?.grid ?? false);
  const [onlyPins, setOnlyPins] = useState(() => !parent && !!initial?.onlyPins && pinnedFolderIds.length > 0);
  const [anchor, setAnchor] = useState(() => initial?.firstId);
  const firstId = useRef(anchor);
  const resetPosition = () => { firstId.current = undefined; setAnchor(undefined); };
  useLayoutEffect(() => {
    if (!filter && query) { setQuery(""); resetPosition(); void dismissKeyboard(); }
    if (onlyPins && !pinnedFolderIds.length) { setOnlyPins(false); resetPosition(); }
  }, [filter, query, onlyPins, pinnedFolderIds.length]);
  useLayoutEffect(() => () => {
    if (!history) return;
    history.delete(levelId);
    history.set(levelId, { query, order, grid, onlyPins, firstId: firstId.current });
    // In-memory navigation history only. Never accumulate a record for the entire library.
    if (history.size > 64) history.delete(history.keys().next().value!);
  }, [history, levelId, query, order, grid, onlyPins]);
  const keyboard = useKeyboardInset();
  const scale = useTextSize(15,false)/15;
  const large = scale > 1.25;
  const pins = useMemo(() => new Set(pinnedFolderIds),[pinnedFolderIds]);
  const complete = store.indexedFiles >= store.libraryStats.totalItems;
  const serverCounts = useMemo(() => demoMode || !folders.some(f => f.unseenCount !== undefined)
    ? undefined : new Map(folders.map(f => [f.id, f.unseenCount ?? 0])), [folders, demoMode]);
  const direct = demoMode ? undefined : complete && unseenByFolder.size ? unseenByFolder :
    serverCounts ?? (unseenByFolder.size ? unseenByFolder : undefined);
  const localItems = direct ? undefined : items;
  const counts = useMemo(() => folderTotals(folders, localItems ?? [], direct), [folders, localItems, direct]);
  const visible = useMemo(() => level(folders,parent?.id ?? null,query,orders[order]!,counts,onlyPins ? pins : undefined),
    [folders,parent,query,order,counts,onlyPins,pins]);
  const letters = useMemo(() => {
    const map = new Map<string,number>();
    if (order || visible.length < 22 || large) return map;
    visible.forEach((entry,index) => {
      const first = entry.name[0]?.toUpperCase() ?? "#";
      const key = /[A-Z]/.test(first) ? first : "#";
      if (!map.has(key)) map.set(key,index);
    });
    return map;
  },[order,visible,large]);
  // The A-Z strip is 15pt per letter; in a short window (closed Duo in landscape) it would run
  // up over the filter field and the sort menu, so it only shows when the whole strip fits.
  const indexed = letters.size > 2 && letters.size * 15 + 8 <= frame.height - frame.scrollBottom - 210;
  const columns = large ? 1 : grid ? Math.max(2,Math.floor(frame.width/140)) : frame.width >= 750 ? 2 : 1;
  const width = Math.floor((frame.width - 32 - (indexed ? 21 : 0) - (columns-1)*12)/columns);
  const height = grid && !large ? Math.round(width*0.7)+62 : large ? Math.ceil(93*scale) : 68;
  const countColumn = !large && !grid && columns === 1 && width >= 292;
  const hasUnseen = countColumn && visible.some(folder => (counts.get(folder.id) ?? 0) > 0);
  const rows = useMemo<ListItem<LevelRows>[]>(() => {
    const result: ListItem<LevelRows>[] = [];
    for(let i=0;i<visible.length;i+=columns) {
      result.push({type:"line",key:visible[i]!.id,height,data:{entries:visible.slice(i,i+columns).map(folder => ({ folder, unread: counts.get(folder.id) ?? 0, pinned: pins.has(folder.id) })),width,grid:grid && !large,height}});
    }
    return result;
  },[columns,width,visible,counts,pins,grid,large,height]);
  const source = useMemo(() => {
    const list = new ListDataSource<LevelRows>({ isContentEqualByType:{line:(a,b)=>sameLine(a.data,b.data)} });
    list.replaceData(rows,false);
    return list;
  },[height,width]);
  useLayoutEffect(() => { source.replaceData(rows, false); }, [source, rows]);
  const target = useMemo(() => anchor && rows.find(row => row.data.entries.some(entry => entry.folder.id === anchor))?.key, [rows, anchor]);
  const open = useRef(prefs.openWorkspaceFolder);
  open.current = prefs.openWorkspaceFolder;
  const renderers = useMemo<ListRenderers<LevelRows>>(() => ({
    line: ({item}) => <View layout={{flexDirection:"row",paddingHorizontal:16,height:item.data.height}}>
      {item.data.entries.map(({folder, unread, pinned}, index) => {
        const {grid,width,height} = item.data;
        const locked = folder.isLocked === true;
        const info = [folder.childCount ? t("count.folders", { count: formatCount(folder.childCount) }) : "", locked ? t("foldersui.locked") : t("count.files", { count: formatCount(folder.recursiveItemCount) })].filter(Boolean).join(large?"\n":"  ·  ");
        const cover = !locked && folder.coverItemId ? thumbnailRecord(folder.coverItemId) : undefined;
        const label = folder.name + ", " + info + (!locked && unread ? ", " + t("foldersui.count_unseen", { count: formatCount(unread) }) : "") + (pinned ? ", " + t("foldersui.offline") : "");
        return <Tap key={folder.id} label={label} haptic="selection" onTap={()=>{
          void dismissKeyboard();
          open.current({folderId:folder.id,name:folder.name},"push");
        }} layout={{width,height,marginLeft:index?12:0,flexDirection:grid?"column":"row",alignItems:grid?"stretch":"center"}}>
          <View layout={grid ? {height:height-62} : {}}>
          {grid && cover ? <Thumb item={cover} height={height-62} badges={false} cornerRadius={10}/> :
            <CoverStrip cover={cover} stacked={!!folder.childCount} size={large?Math.round(36*scale):50}/>}
          {locked && grid ? <View layout={{position:"absolute",top:8,right:8,paddingHorizontal:8,paddingVertical:5}}
            style={{cornerRadius:12,background:css(palette.panel)}}>
            <SvgIcon name="lock" size={14} color={palette.accent}/>
          </View> : null}
          {folder.color && grid ? <View layout={{position:"absolute",bottom:6,left:6,width:10,height:10,borderWidth:1}}
            style={{cornerRadius:5,background:folder.color,borderColor:css(palette.panel)}}/>:null}
          </View>
          <View layout={{flex:1,marginLeft:grid?0:12,marginTop:grid?6:0,justifyContent:"center"}}>
            <Label role="body" weight={600} lines={large?2:1} oneLine={!large} color={palette.text}>{folder.name}</Label>
            <View layout={{flexDirection:"row",alignItems:"center",marginTop:3}}>
              {folder.color && !grid ? <View layout={{width:7,height:7,marginRight:6}} style={{cornerRadius:4,background:folder.color}}/> : null}
              {locked ? <View layout={{marginRight:5}}><SvgIcon name="lock" size={12} color={palette.accent}/></View> : null}
              <View layout={{flex:1}}><Label role="meta" weight={locked ? 500 : 400} oneLine={!large} lines={large?2:1} color={locked ? palette.text2 : palette.text3}>{info}</Label></View>
            </View>
            {!locked && large && unread ? <Label role="meta" oneLine color={palette.text2}>{t("foldersui.count_unseen", { count: formatCount(unread) })}</Label>:null}
          </View>
          {!grid && locked ? <View layout={{marginLeft:6}}><SvgIcon name="lock" size={15} color={palette.accent}/></View> : null}
          {!grid && !locked && pinned ? <SvgIcon name="offline" size={15} color={palette.text3}/> : null}
          {!locked && unread && !large ? <View layout={grid
            ? {position:"absolute",top:8,right:8,paddingHorizontal:8,paddingVertical:3}
            : {marginLeft:6,paddingHorizontal:8,paddingVertical:3}}
            style={{cornerRadius:12,background:css(grid ? palette.panel : palette.ctl)}}>
            <Label role="meta" oneLine weight={500} color={palette.text2}>{countColumn ? formatCount(unread) : t("foldersui.count_unseen", { count: formatCount(unread) })}</Label>
          </View>:null}
          {!grid ? <View layout={{marginLeft:6}}><SvgIcon name="chevron-right" size={14} color={palette.text3}/></View> : null}
          {!grid ? <View layout={{position:"absolute",bottom:0,left:62,right:0,height:1}} style={{background:css(palette.hair)}}/>:null}
        </Tap>;
      })}
    </View>
  }),[palette,large,indexed,scale,countColumn,t]);
  const stacked = !large && frame.width < 515;
  const tight = frame.height - frame.scrollTop - frame.scrollBottom < 375;
  const link = !parent && (!frame.sidebarDocked || demoMode);
  const layouts=large?[]:[t(grid?"foldersui.show_as_list":"foldersui.show_as_grid")];
  const pin=t(onlyPins?"foldersui.show_all_folders":"foldersui.pinned_only");
  const sorts=[t("sort.name"),t("foldersui.sort_recently_modified"),t("foldersui.sort_most_unseen"),t("foldersui.sort_most_files")];
  const preset = (preset: WallPreset) => prefs.openWorkspacePreset(preset);
  const jump = (i: number) => {
    const id = rows[Math.floor(i/columns)]?.key;
    if (id) setAnchor(id);
  };
  return <View layout={{flex:1,paddingTop:frame.scrollTop}}>
    {frame.titleInContent ? <View layout={{marginHorizontal:16,height:large?70:54,justifyContent:"center"}}>
      <Label role={parent && parent.name.length > 22 ? "title" : "hero"} oneLine color={palette.text}>{parent?.name ?? t("nav.folders")}</Label>
    </View>:null}
    <StatusBanner/>
    {link && !keyboard && !filter ? <View layout={{marginHorizontal:16}}>
      <LibraryLink scanning={qr.scanning} onScan={()=>void qr.scan()} onPair={prefs.openWorkspaceLibrary}/>
    </View>:null}
    {!parent && !keyboard && !filter ? <>
      <View layout={{marginHorizontal:16,marginTop:4,marginBottom:4,overflow:"hidden"}}
        style={{background:css(palette.panel),cornerRadius:16,cornerCurve:"continuous"}}>
        {(!large || frame.width>700 ? [shortcuts] : [shortcuts.slice(0,2),shortcuts.slice(2)]).map((row,n)=>
          <View key={n} layout={{flexDirection:"row",alignItems:"center"}}>
            {row.map(({id,labelKey},j)=>{const label=t(labelKey);return <Tap key={id} label={label+(id==="trash"?", "+trashedItems.length:"")} onTap={()=>preset(id)}
              layout={{flex:1,height:large?54:tight?44:stacked?62:48,paddingHorizontal:3,gap:stacked?5:7,flexDirection:stacked?"column":"row",alignItems:"center",justifyContent:"center"}}>
              {j ? <View layout={{position:"absolute",left:0,top:12,bottom:12,width:1}} style={{background:css(palette.hair)}}/> : null}
              <SvgIcon name={FILE_ICON[id]} size={20} color={id==="favourites"?palette.heart:palette.text2}/>
              <Label role="meta" weight={500} oneLine color={palette.text}>{label}</Label>
            </Tap>;})}
          </View>)}
      </View>
    </>:null}
    {parent?.description?<View layout={{marginHorizontal:16}}><Label role="meta" lines={3} color={palette.text2}>{parent.description}</Label></View>:null}
    {parent ? <Tap label={t("foldersui.browse_all_files")} onTap={()=>onBrowse?.()} layout={{marginHorizontal:16,minHeight:48,flexDirection:"row",alignItems:"center"}}>
      <View layout={{marginRight:8}}><SvgIcon name="photos" size={19} color={palette.accent}/></View>
      <Label role="meta" weight={600} color={palette.accent}>{t("foldersui.view_files", { count: formatCount(parent.recursiveItemCount) })}</Label>
    </Tap>:null}
    {filter ? <View layout={{marginHorizontal:16,flexDirection:"row",alignItems:"center"}}>
      <View layout={{flex:1}}>
        <SearchField value={query} onChange={q=>{ setQuery(q); resetPosition(); }} placeholder={t(parent?"foldersui.filter_this_folder":"foldersui.filter_folders")}/>
      </View>
      {!parent && !keyboard ? <Tap label={t("nav.boards")} haptic="selection"
        onTap={() => prefs.dispatch({ kind: "openUtility", destination: "boards" })}
        layout={{height:44,paddingHorizontal:10,marginLeft:4,flexDirection:"row",alignItems:"center",gap:5}}
        style={{cornerRadius:14,background:css(palette.ctl)}}>
        <SvgIcon name="shape" size={16} color={palette.accent}/>
        <Label role="meta" weight={500} oneLine color={palette.text}>{t("nav.boards")}</Label>
      </Tap> : null}
      {(keyboard ? Platform.OS !== "ios" : link) ? <Tap label={keyboard ? t("searchui.dismiss_keyboard") : desktopSyncLabel(t)}
        onTap={() => keyboard ? void dismissKeyboard() : prefs.openWorkspaceLibrary()}
        layout={{height:44,width:44,marginLeft:4,justifyContent:"center",alignItems:"center"}}>
        <SvgIcon name={keyboard ? "chevron-down" : "server"} size={21} color={palette.text2}/>
      </Tap> : null}
    </View> : null}
    <View layout={{height:44,marginLeft:16,marginRight:16,flexDirection:"row",alignItems:"center"}}>
      <View layout={{flex:1}}><Label role="meta" oneLine weight={600} color={palette.text2}>{t("count.folders", { count: formatCount(visible.length) })}</Label></View>
      <Menu title={t("toolbar.sort")} selected={sorts[order]} choices={[...sorts,...layouts,...(!parent&&pins.size?[pin]:[])]} onPick={picked=>{
        if(!picked)return;
        if(picked===pin)setOnlyPins(!onlyPins);
        else if(layouts.includes(picked))setGrid(!grid);
        else setOrder(sorts.indexOf(picked));
        resetPosition();
      }} layout={{height:44,flexDirection:"row",alignItems:"center"}}>
        <SvgIcon name={grid?"grid":"sort"} color={palette.text2} size={16}/>
        <View layout={{marginLeft:6}}><Label role="meta" weight={500} oneLine color={palette.text}>{onlyPins?t("nav.pinned"):t(ORDER_KEYS[orders[order]!])}</Label></View>
        <View layout={{marginLeft:4}}><SvgIcon name="chevron-down" size={12} color={palette.text3}/></View>
      </Menu>
      {hasUnseen ? <View layout={{marginLeft:16,marginRight:indexed?41:20}}>
        <Label role="meta" weight={500} color={palette.text3}>{t("filter.unseen")}</Label>
      </View> : null}
    </View>
    <View layout={{flex:1,paddingBottom:keyboard>0?keyboard+frame.metrics.safeBottom:0}}>
      {rows.length ? <List key={width+":"+height} dataSource={source} renderers={renderers} estimatedItemSize={height}
        anchorItem={target ? {type:"line",key:target,alignment:0} : undefined}
        showsVerticalScrollIndicator={!indexed}
        onScroll={event=>{
          const index = Math.max(0, Math.floor(event.contentOffset.y / height));
          firstId.current = rows[index]?.key ?? firstId.current;
        }} contentPadding={{bottom:frame.scrollBottom}} layout={{flex:1}}/>:
        store.connectionStatus==="connecting" ? null : <EmptyState title={onlyPins?t("empty.no_pinned_folders"):t("empty.no_matching_folders")} detail={t(query?"foldersui.try_another_name":"foldersui.add_folder_on_desktop")}/>}
      {indexed && !keyboard ? <View layout={{position:"absolute",right:0,top:0,bottom:frame.scrollBottom,width:32,justifyContent:"center"}}>
        {[...letters].map(([letter,i])=><Tap key={letter} label={t("foldersui.jump_to_letter", { letter })} onTap={()=>jump(i)} haptic="selection"
          layout={{height:15,alignItems:"center",justifyContent:"center"}}><Label role="micro" weight={600} color={palette.text2}>{letter}</Label></Tap>)}
      </View>:null}
    </View>
    {localToast.toast}
  </View>;
}
/* ---------------------------------------------------------------------------------------
 * Folder detail pushed from Home, the sidebar or Search
 * ------------------------------------------------------------------------------------- */

export function LockedFolderPrompt({
  blocker,
  password,
  onChangePassword,
  error,
  busy,
  online,
  onSubmit,
}: {
  readonly blocker: PhoenixFolder;
  readonly password: string;
  readonly onChangePassword: (next: string) => void;
  readonly error: string;
  readonly busy: boolean;
  readonly online: boolean;
  readonly onSubmit: () => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop + 20, paddingBottom: (keyboard > 0 ? keyboard + frame.metrics.safeBottom : frame.scrollBottom) + 20, paddingHorizontal: 20, justifyContent: "center", alignItems: "center" }}>
      <View
        layout={{ width: Math.min(380, Math.max(260, frame.width - 40)), padding: 20, gap: 12 }}
        style={{ background: css(palette.panel), cornerRadius: 20, cornerCurve: "continuous" }}
      >
        <View layout={{ flexDirection: "row", alignItems: "center", gap: 10 }}>
          <SvgIcon name="lock" size={20} color={palette.accent} />
          <View layout={{ flex: 1 }}>
            <Label role="title" weight={600} lines={2} color={palette.text}>{`${t("lock.locked_folder")} · ${blocker.name}`}</Label>
          </View>
        </View>
        <Label role="meta" lines={3} color={palette.text2}>
          {online
            ? t("foldersui.enter_folder_password")
            : t("foldersui.connect_to_unlock")}
        </Label>
        {blocker.passwordTips ? (
          <Label role="meta" lines={2} color={palette.text3}>{t("foldersui.password_hint", { hint: blocker.passwordTips })}</Label>
        ) : null}
        {online ? (
          <>
            <Field
              secure
              inset
              value={password}
              onChange={onChangePassword}
              placeholder={t("lock.enter_password")}
              onSubmit={busy ? undefined : onSubmit}
            />
            {error ? (
              <Label role="meta" lines={2} color={palette.danger}>{error}</Label>
            ) : null}
            <Tap
              label={busy ? t("foldersui.checking_password") : t("lock.unlock")}
              disabled={busy || password.length === 0}
              haptic="selection"
              onTap={onSubmit}
              layout={{ minHeight: 44, justifyContent: "center", alignItems: "center", paddingHorizontal: 16 }}
              style={{ background: css(busy || password.length === 0 ? palette.ctl : palette.accent), cornerRadius: 14, cornerCurve: "continuous" }}
            >
              <Label role="body" weight={600} oneLine color={busy || password.length === 0 ? palette.text3 : palette.onAccent}>
                {busy ? t("foldersui.checking") : t("lock.unlock")}
              </Label>
            </Tap>
          </>
        ) : null}
      </View>
    </View>
  );
}

function folderMeta(t: TranslateFn, count: string, folderCount: number): string {
  return folderCount > 0 ? `${count} · ${t("count.folders", { count: formatCount(folderCount) })}` : count;
}

export function FolderDetailScreen() {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const store = usePhoenix();
  const { folderId, name: routeName } = useRoute().params as RootRoutes["FolderDetail"];
  const { folders, sort, colorFamily, selectionMode } = store;
  const filters = useWallFilters();
  const setTagSession = useSetTagFilterSession();
  const sheet = useSheet();
  const [recursive, setRecursive] = useState(true);
  const [pinError, setPinError] = useState("");
  const [pinBusy, setPinBusy] = useState(false);
  const [unlockPassword, setUnlockPassword] = useState("");
  const [unlockError, setUnlockError] = useState("");
  const [unlockBusy, setUnlockBusy] = useState(false);
  const { toast, show } = useToast();
  const importer = useImporter(show);
  const { pinProgress } = store;

  useEffect(() => {
    setUnlockPassword("");
    setUnlockError("");
    setUnlockBusy(false);
    setPinError("");
  }, [folderId]);

  const folder = useMemo(() => folderIndex(folders).byId.get(folderId), [folders, folderId]);
  const blocker = useMemo(() => blockingLockedFolder(folders, folderId), [folders, folderId]);
  const isProtected = useMemo(() => isFolderPasswordProtectedInTree(folders, folderId), [folders, folderId]);
  const children = useMemo(() => childFoldersOf(folders, folderId), [folders, folderId]);
  const siblings = useMemo(() => childFoldersOf(folders, folder?.parentId ?? null), [folders, folder?.parentId]);
  const siblingIndex = siblings.findIndex((entry) => entry.id === folderId);
  const progress = pinProgress !== null && pinProgress.folderId === folderId ? pinProgress : null;
  const paging = useFolderPaging(folderId, recursive);
  const { resolved, pinned } = paging;

  const visible = useMemo(
    () => browseItems(resolved, { ...filters.options, sort, sortSpec: store.sortSpec, colorFamily, tagParents: store.libraryStats.tagParents }),
    [resolved, filters.options, sort, store.sortSpec, colorFamily, store.libraryStats.tagParents],
  );

  const togglePin = async () => {
    setPinError("");
    setPinBusy(true);
    try {
      if (pinned) await store.unpinFolderOffline(folderId);
      else await store.pinFolderOffline(folderId);
    } catch (error) {
      setPinError(error instanceof Error ? error.message : String(error));
    } finally { setPinBusy(false); }
  };

  const submitUnlock = async () => {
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
  };

  const relockFolder = async () => {
    if (unlockBusy) return;
    setUnlockBusy(true);
    try {
      await store.lockFolder(folderId);
      show(t("foldersui.locked_named", { name: folder?.name ?? routeName }));
    } catch (error) {
      show(error instanceof Error ? error.message : t("foldersui.could_not_lock"));
    } finally {
      setUnlockBusy(false);
    }
  };

  const total = folder?.recursiveItemCount ?? visible.length;
  const filtered = filters.active > 0 || colorFamily !== null;
  const meta = blocker
    ? folderMeta(t, t("foldersui.locked"), children.length)
    : folderMeta(t, t(filtered ? "foldersui.count_matching" : "count.files", { count: formatCount(filtered ? visible.length : total) }), children.length);
  const stepTo = (delta: number) => {
    const next = siblings[siblingIndex + delta];
    if (next !== undefined) navigation.setParams({ folderId: next.id, name: next.name });
  };
  const hasSiblings = siblings.length > 1 && siblingIndex >= 0;

  const ownerKey = `folder:${folderId}`;
  const openTagSheet = useCallback(() => {
    setTagSession.open(ownerKey, { items: resolved, filters });
    sheet.openTags();
  }, [ownerKey, resolved, filters, sheet, setTagSession]);
  useEffect(() => {
    setTagSession.sync(ownerKey, { items: resolved, filters });
  }, [ownerKey, resolved, filters, setTagSession]);

  const actions: ChromeAction[] = [
    ...(blocker ? [] : [{ id: "display", label: t("foldersui.display_options"), icon: "sliders" as const, prominent: true, onPress: sheet.openDisplay }]),
    {
      id: "more",
      label: t("foldersui.more"),
      icon: "ellipsis",
      menu: [
        ...(!blocker ? [
          { label: t(selectionMode ? "foldersui.cancel_selection" : "searchui.select"), icon: "check" as const, onPress: () => store.setSelectionMode(!selectionMode) },
          { label: t("foldersui.sort_by", { sort: sortPillLabel(sort) }), icon: "sort" as const, onPress: store.cycleSort },
        ] : []),
        ...(hasSiblings ? [
          { label: t("foldersui.previous_folder"), icon: "chevron-left" as const, disabled: siblingIndex <= 0, onPress: () => stepTo(-1) },
          { label: t("foldersui.next_folder"), icon: "chevron-right" as const, disabled: siblingIndex >= siblings.length - 1, onPress: () => stepTo(1) },
        ] : []),
        ...(!blocker && isProtected ? [
          { label: t("foldersui.lock_folder"), icon: "lock" as const, disabled: unlockBusy || store.connectionStatus !== "connected", onPress: () => void relockFolder() },
        ] : []),
        ...(!isProtected ? [
          { label: t(store.demoMode ? "foldersui.available_offline" : pinned ? "sync.remove_offline_copy" : pinBusy || progress !== null ? "foldersui.pinning" : "sync.keep_offline"), icon: "offline" as const, disabled: store.demoMode || pinBusy || progress !== null, onPress: () => void togglePin() },
        ] : []),
        ...(!blocker ? [
          { label: t(importer.busy ? "sync.importing" : "foldersui.photos_and_videos"), icon: "photos" as const, disabled: importer.busy, onPress: () => void importer.importMedia() },
          { label: t("foldersui.import_files"), icon: "folder" as const, disabled: importer.busy, onPress: () => void importer.importFile() },
        ] : []),
      ],
    },
  ];
  const chrome = useScreenChrome({
    title: folder?.name ?? routeName,
    back: true,
    handlesRightSwipe: siblingIndex > 0,
    actions,
    activeSection: "folders",
    sections: true,
    search: !blocker,
    sidebar: false,
    selecting: selectionMode && !blocker,
  });

  return (
    <AppFrame chrome={chrome}>
      {blocker ? (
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
      ) : (
        <FolderBody folderId={folderId}
          title={folder?.name ?? routeName}
          meta={meta}
          visible={visible}
          subfolders={children}
          recursive={recursive}
          onRecursive={() => setRecursive((value) => !value)}
          filters={filters}
          onOpenTags={openTagSheet}
          paging={paging}
          total={recursive ? folder?.recursiveItemCount : undefined}
          progress={progress}
          pinError={pinError}
          position={siblingIndex} count={siblings.length} step={stepTo}
        />
      )}
      {toast}
    </AppFrame>
  );
}

export interface FolderBodyProps {
  readonly folderId:string;
  readonly title: string;
  readonly meta: string;
  readonly visible: readonly PhoenixItem[];
  readonly subfolders: readonly PhoenixFolder[];
  readonly recursive: boolean;
  readonly onRecursive: () => void;
  readonly filters: ReturnType<typeof useWallFilters>;
  readonly onOpenTags: () => void;
  readonly paging: ReturnType<typeof useFolderPaging>;
  readonly total: number | undefined;
  readonly progress: { readonly done: number; readonly total: number; readonly bytes: number } | null;
  readonly pinError: string;
  readonly previousSet?: PhoenixFolder;
  readonly nextSet?: PhoenixFolder;
  readonly position: number; readonly count: number; readonly step: (delta: number) => void;
}

export function FolderBody({ folderId, title, meta, visible, subfolders: children, recursive, onRecursive, filters, onOpenTags, paging, total, progress, pinError, position, count, step, previousSet, nextSet }: FolderBodyProps) {
  const t = useT();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const { mode, palette } = useTheme();
  const store = usePhoenix();
  const prefs = useChromePrefs();
  const frame = useFrameInfo();
  const [subfolderMode, setSubfolderMode] = useState<SubfolderPresentation>(() => loadSubfolderPresentation(folderId));
  useEffect(() => { setSubfolderMode(loadSubfolderPresentation(folderId)); }, [folderId]);
  const setAndSaveSubfolderMode = useCallback((next: SubfolderPresentation) => {
    setSubfolderMode(next);
    saveSubfolderPresentation(folderId, next);
  }, [folderId]);
  const toggleSubfolderCollapse = useCallback(() => {
    setAndSaveSubfolderMode(subfolderMode === "collapsed" ? "strip" : "collapsed");
  }, [subfolderMode, setAndSaveSubfolderMode]);
  const toggleSubfolderExpand = useCallback(() => {
    setAndSaveSubfolderMode(subfolderMode === "grid" ? "strip" : "grid");
  }, [subfolderMode, setAndSaveSubfolderMode]);
  const openSubfolder = useCallback((child: PhoenixFolder) => {
    prefs.openWorkspaceFolder({ folderId: child.id, name: child.name }, "push");
  }, [prefs]);
  const coverOf = useCallback((child: PhoenixFolder) =>
    child.coverItemId ? (store.getItem(child.coverItemId) ?? thumbnailRecord(child.coverItemId)) : undefined,
  [store]);
  const unreadOf = useCallback((child: PhoenixFolder) =>
    store.unseenByFolder.get(child.id) ?? child.unseenCount ?? 0,
  [store.unseenByFolder]);
  const current = useRef({ step, position, count });
  current.current = { step, position, count };
  const swipe = useMemo(() => {
    const pan = new PanGestureRecognizer();
    pan.maximumNumberOfTouches = 1;
    pan.gestureRecognizerShouldBegin = (g,view) => {
      const { position, count } = current.current;
      const t = g.translation(view);
      const { x, y } = t.x || t.y ? t : g.velocity(view);
      return siblingStep(position, count, x, y) !== 0;
    };
    pan.onPan = (g,view) => {
      if (g.state !== GestureRecognizerState.Ended) return;
      const { step, position, count } = current.current;
      const { x, y } = g.translation(view);
      const delta = siblingStep(position, count, x, y);
      if (delta && Math.abs(x) > 52) step(delta);
    };
    return [pan];
  }, []);
  const banner = useStatusBannerHeight();
  const [picker, setPicker] = useState<ActiveFilterPicker>(null);
  useDismissOnNavigate(() => setPicker(null));
  const scrollY = useRef(0);
  const ambientColor = useMemo(() => {
    const swatch = visible[0]?.palettes[0];
    if (swatch === undefined) return undefined;
    const [r, g, b] = swatch.color;
    return `rgba(${r}, ${g}, ${b}, ${mode === "dark" ? 0.10 : 0.06})`;
  }, [visible, mode]);
  const anyFiltered = hasActiveWallFilters(filters, store.colorFamily);
  const subfolderRows = useMemo<HeaderRow[]>(() => {
    if (children.length === 0 || !store.showSubfoldersStrip) return [];
    return buildSubfolderHeaderRows({
      folders: children,
      mode: subfolderMode,
      paneWidth: frame.width,
      coverOf,
      unreadOf,
      onOpen: openSubfolder,
      onToggleCollapse: toggleSubfolderCollapse,
      onToggleExpand: toggleSubfolderExpand,
    });
  }, [children, store.showSubfoldersStrip, subfolderMode, frame.width, coverOf, unreadOf, openSubfolder, toggleSubfolderCollapse, toggleSubfolderExpand]);

  const headerRows = useMemo<HeaderRow[]>(() => [
    ...(frame.titleInContent ? [{ key: "title", align: "start" as const, height: HEADER_HEIGHT, node: <ScreenHeader title={title} meta={meta} ambientColor={ambientColor} /> }] : []),
    ...(banner > 0 ? [{ key: "banner", height: banner, node: <StatusBanner /> }] : []),
    {
      key: "chips",
      height: FILTER_STRIP_HEIGHT,
      node: <FilterStrip paneWidth={frame.width} filters={filters} colorFamily={store.colorFamily} onColor={store.setColorFamily} onOpenTags={onOpenTags} onOpenPicker={(next) => setPicker((prev) => (prev?.kind === next.kind ? null : next))} />,
    },
    ...(anyFiltered ? [{
      key: "active-filters",
      height: ACTIVE_FILTERS_HEIGHT,
      node: <ActiveFiltersBar paneWidth={frame.width} filters={filters} colorFamily={store.colorFamily} onColor={store.setColorFamily} onOpenPicker={(next) => setPicker((prev) => (prev?.kind === next.kind ? null : next))} />,
    }] : []),
    ...(!frame.titleInContent && title.length > 23 ? [{
      key: "full-name", height: 56,
      node: <View layout={{marginHorizontal:16, height:56, justifyContent:"center"}}>
        <Label role="body" lines={2} weight={600} color={palette.text}>{title}</Label>
      </View>,
    }] : []),
    ...(count > 1 && position >= 0 ? [{
      key: "sets", height: 44,
      node: <View layout={{ height: 44, marginHorizontal: 16, flexDirection: "row", alignItems: "center" }}>
        <View layout={{ flex: 1 }}><Label role="meta" oneLine color={palette.text2}>{t("foldersui.folder_position", { current: position + 1, total: count }) + "  ·  " + meta}</Label></View>
        {[-1, 1].map(delta => <Tap key={delta} label={t(delta < 0 ? "foldersui.previous_folder" : "foldersui.next_folder")} haptic="selection"
          disabled={position + delta < 0 || position + delta >= count} onTap={() => current.current.step(delta)}
          layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}>
          <SvgIcon name={delta < 0 ? "chevron-left" : "chevron-right"} color={position + delta < 0 || position + delta >= count ? palette.text3 : palette.text} size={17} />
        </Tap>)}
      </View>,
    }] : []),
    ...(children.length ? [{
      key: "scope", height: 44,
      node: <Tap label={t("settings.include_subfolders")} onTap={onRecursive} layout={{ height: 44, marginHorizontal: 16, flexDirection: "row", alignItems: "center" }}>
        <SvgIcon name={recursive ? "check" : "folder"} size={16} color={recursive ? palette.accent : palette.text2} />
        <View layout={{ marginLeft: 8 }}><Label role="body" color={palette.text}>{t("settings.include_subfolders")}</Label></View>
      </Tap>,
    }] : []),
    ...subfolderRows,
    ...(progress !== null ? [{
      key: "progress",
      height: PROGRESS_HEIGHT,
      node: (
        <View layout={{ height: PROGRESS_HEIGHT, paddingHorizontal: 16 }}>
          <ProgressBar value={progress.total > 0 ? progress.done / progress.total : 0} />
          <Label role="meta" weight={400} oneLine color={palette.text2} marginTop={4}>
            {`${t("foldersui.downloading", { done: formatCount(progress.done), total: formatCount(progress.total) })} · ${formatBytes(progress.bytes)}`}
          </Label>
        </View>
      ),
    }] : []),
    ...(pinError === "" ? [] : [{
      key: "error",
      height: PIN_ERROR_HEIGHT,
      node: (
        <View layout={{ height: PIN_ERROR_HEIGHT, paddingHorizontal: 16 }}>
          <Label role="meta" weight={400} lines={3} color={palette.danger}>
            {pinError}
          </Label>
        </View>
      ),
    }]),
    // eslint-disable-next-line react-hooks/exhaustive-deps
  ], [visible.length, total, anyFiltered, frame.titleInContent, title, meta, ambientColor, banner, children, recursive, position, count, progress, pinError, store.colorFamily, filters, palette, onOpenTags, subfolderRows, t]);
  return (
    <View layout={{ flex: 1 }} gestureRecognizers={store.selectionMode || count < 2 ? undefined : swipe}>
      <ItemGrid batchScope={gridScope(filters,{folderId,recursive},store.colorFamily)}
        items={visible}
        headerRows={headerRows}
        paneWidth={frame.width}
        scrollInsets={{ top: frame.scrollTop, bottom: frame.scrollBottom }}
        loading={paging.loadingFolderMore}
        retry={paging.failed ? paging.loadMore : undefined}
        emptyText={t(paging.failed ? "foldersui.could_not_load" : anyFiltered ? "foldersui.nothing_matches" : children.length > 0 && !recursive ? "foldersui.no_items_directly_here" : "foldersui.no_files")}
        onClearFilters={anyFiltered ? () => { filters.clear(); store.setColorFamily(null); } : children.length > 0 && !recursive ? onRecursive : undefined}
        paged
        onLoadMore={paging.loadMore}
        hasMore={paging.folderHasMore}
        loadingMore={paging.loadingFolderMore}
        total={total}
        onOpen={(index) => navigation.push("Viewer", {
          ids: visible.map((item) => item.id), index,
          previousSet: previousSet && { folderId:previousSet.id, name:previousSet.name },
          nextSet: !paging.folderHasMore && !paging.loadingFolderMore && nextSet
            ? { folderId:nextSet.id, name:nextSet.name } : undefined,
        })}
        onScrollY={(y) => { scrollY.current = y; }}
      />
      <FilterPickerPopover
        picker={picker}
        filters={filters}
        colorFamily={store.colorFamily}
        onColor={store.setColorFamily}
        onSelectPicker={setPicker}
        onOpenTags={onOpenTags}
        onClose={() => setPicker(null)}
        topOffset={headerPopoverTop(headerRows.map((row) => ({ height: row.height ?? HEADER_HEIGHT, align: row.align })), Math.max(0, headerRows.findIndex((row) => row.key === "chips")), store.displayMode, frame.scrollTop, scrollY.current)}
      />
    </View>
  );
}
