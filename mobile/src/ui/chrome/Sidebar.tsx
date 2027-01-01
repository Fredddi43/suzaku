import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { isLiquidGlassSupported } from "nitro-ui-glass";
import { List, View, ListDataSource, type ListItem, type ListRenderers, type ViewRef } from "nitro-ui-renderer";
import type { Moodboard } from "../boards.ts";
import { useAccessibility, useTextSize } from "../accessibility.ts";
import { useT, type TranslationKey } from "../../i18n/index.ts";
import { SvgIcon, type IconName } from "../icons.tsx";
import { SearchField } from "../inputs.tsx";
import { Label, NumericLabel, Tap, css, useConnectionSummary, useTheme } from "../kit.tsx";
import { waitingForWifi } from "../nativeBridge.ts";
import { thumbnailRecord } from "../logic.ts";
import { formatCount, type PhoenixFolder } from "../protocol.ts";
import { smartFolder } from "../refine.ts";
import { readSearches, type Saved } from "../search.ts";
import { storage } from "../storage.ts";
import { usePhoenix } from "../store.tsx";
import type { SidebarCounts, SmartFolderPreset, WorkspaceIntent } from "../studioContracts.ts";
import { builtins, countText, presetLabel, readShortcuts, sampleCounts, type StudioLibrary } from "../workspace/library.ts";
import { directoryTree, flattenTree, matchingBranches, type DirectoryTree, type TreeRow } from "../workspace/tree.ts";
import { useChromePrefs, type ChromeMenuEntry } from "./ChromeContext.tsx";
import { CoverStrip } from "./CoverStrip.tsx";
import { usePanelListEdge } from "./PanelScrollEdge.tsx";
import { COLLECTIONS, TOOLS, desktopSyncLabel, destinationIntent, destinationLabel, type Destination } from "./sections.ts";

const ROW = 48;
const LABEL_ROW = 44;
const button = { width: 44, height: 44, alignItems: "center", justifyContent: "center", flexShrink: 0 } as const;
type Group = "boards" | "smart" | "pinned" | "folders";
const GROUP_KEYS: Readonly<Record<Group, TranslationKey>> = {
  boards: "nav.boards",
  smart: "nav.smart_folders",
  pinned: "nav.pinned",
  folders: "nav.folders",
};
type Rows = {
  quick: null;
  action: { entry: Destination; active: boolean; count?: number | null; divider?: boolean };
  label: { group: Group; open: boolean };
  board: { board: Moodboard; active: boolean };
  preset: { preset: SmartFolderPreset | Saved; active: boolean };
  folder: TreeRow & { active: boolean; status?: string; available?: boolean; shortcut?: boolean };
  empty: string;
};

function useMatches(tree: DirectoryTree, filter: string) {
  const [matches, setMatches] = useState<Set<string> | null>(null);
  useEffect(() => {
    if (!filter) {
      setMatches(null);
      return;
    }
    const search = matchingBranches(tree, filter);
    function advance() {
      const result = search.next();
      if (result.done) setMatches(result.value);
      else timer = setTimeout(advance, 0);
    }
    let timer = setTimeout(advance, 120);
    return () => clearTimeout(timer);
  }, [tree, filter]);
  return filter ? matches : null;
}

function HairlineRule() {
  const { palette } = useTheme();
  const ref = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    ref.current?.setScale(1, 1 / 3, 1);
  }, []);
  return <View ref={ref} layout={{ height: 1 }} style={{ background: css(palette.hair) }} />;
}

export interface SidebarProps {
  width: number;
  height: number;
  bottomInset?: number;
  activeDestination?: string;
  activeFolderId: string | null;
  docked: boolean;
  keyboard: number;
  onSearch: () => void;
  onToggle: () => void;
  onQueue: () => void;
  onMenu: (entries: readonly ChromeMenuEntry[]) => void;
  onNavigate: (intent: WorkspaceIntent) => void;
}

export const Sidebar = memo(function Sidebar({
  width,
  height,
  bottomInset = 14,
  activeDestination,
  activeFolderId,
  docked,
  keyboard,
  onSearch,
  onToggle,
  onMenu,
  onQueue,
  onNavigate,
}: SidebarProps) {
  const t = useT();
  const { mode, palette } = useTheme();
  const store = usePhoenix();
  const library = store as StudioLibrary;
  const prefs = useChromePrefs();
  const summary = useConnectionSummary();
  const size = useTextSize(16, true);
  const large = size > 19;
  const { screenReader, reduceTransparency } = useAccessibility();
  const useGlass = isLiquidGlassSupported && !reduceTransparency;
  const folderHeight = large ? Math.ceil(size * 3.5) : 52;
  const compact = width < 310 || large;
  const short = height < 560;
  const { folders, boards, pinnedFolderIds, pendingPinFolderIds, pinProgress, libraryStats, demoMode, serverUrl } = store;
  const profile = demoMode ? "sample" : serverUrl;
  const shortcutKey = "studio/shortcuts/" + profile;
  const [shortcuts, setShortcuts] = useState(() => readShortcuts(storage.getString(shortcutKey)));
  const [filter, setFilter] = useState("");
  const [closed, setClosed] = useState<ReadonlySet<Group>>(new Set());
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(new Set());
  const [counts, setCounts] = useState<SidebarCounts>();
  const readCounts = useRef(library.readCounts);
  readCounts.current = library.readCounts;
  const [failure, setFailure] = useState<{ id: string; message: string }>();
  const tree = useMemo(() => directoryTree(folders), [folders]);
  const matches = useMatches(tree, filter.trim());
  const depthCap = Math.max(width >= 252 ? 1 : 0, Math.floor((width - (large ? 284 : compact ? 254 : 284)) / 12));
  const branches = useMemo(
    () => flattenTree(tree, expanded, collapsed, activeFolderId, matches, depthCap),
    [tree, expanded, collapsed, activeFolderId, matches, depthCap],
  );
  const pins = useMemo(
    () =>
      new Set([
        ...tree.desktopPins.map((f) => f.id),
        ...shortcuts,
        ...pinnedFolderIds,
        ...pendingPinFolderIds,
        ...(pinProgress ? [pinProgress.folderId] : []),
      ]),
    [tree, shortcuts, pinnedFolderIds, pendingPinFolderIds, pinProgress?.folderId],
  );

  const indexReady = !store.indexStatus;
  const connected = store.connectionStatus === "connected";
  useEffect(() => {
    if (!readCounts.current) return;
    let live = true;
    void readCounts.current().then(
      (next) => {
        if (!live) return;
        setCounts((prev) =>
          prev &&
          prev.all === next.all &&
          prev.recent === next.recent &&
          prev.unsorted === next.unsorted &&
          prev.favorites === next.favorites &&
          prev.tags === next.tags &&
          prev.untagged === next.untagged &&
          prev.duplicates === next.duplicates &&
          prev.trash === next.trash
            ? prev
            : next,
        );
      },
      () => {
        if (live) setCounts(undefined);
      },
    );
    return () => {
      live = false;
    };
  }, [
    store.lastSyncedAt,
    store.editRevision,
    indexReady,
    connected,
    libraryStats.totalItems,
    libraryStats.totalTags,
    profile,
    store.trashedItems.length,
    store.pendingQueue.length,
  ]);
  const fallback = useMemo<Partial<SidebarCounts>>(
    () =>
      demoMode
        ? sampleCounts(store.items, store.trashedItems.length)
        : {
            all: store.lastSyncedAt || libraryStats.totalItems ? libraryStats.totalItems : null,
            tags: libraryStats.totalTags ?? null,
          },
    [demoMode, store.items, store.trashedItems.length, store.lastSyncedAt, libraryStats],
  );

  const savedRaw = storage.getString("search/saved/v1/" + profile);
  const presets = useMemo(() => {
    const saved = readSearches(savedRaw);
    if (library.smartPresets?.length) {
      const base =
        saved.length > 0
          ? library.smartPresets.filter((p) => !p.id.startsWith("local:migrated-"))
          : library.smartPresets;
      return [...base, ...saved];
    }
    return [
      ...builtins,
      ...(libraryStats.smartFolders ?? []).flatMap((raw) => smartFolder(raw) ?? []),
      ...saved,
    ];
  }, [library.smartPresets, libraryStats.smartFolders, savedRaw]);
  const toggle = useCallback((id: string, open: boolean) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (open) next.delete(id);
      else next.add(id);
      return next;
    });
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (open) next.add(id);
      else next.delete(id);
      return next;
    });
  }, []);

  const manage = (folder: PhoenixFolder) => {
    const id = folder.id;
    const local = shortcuts.includes(id);
    const offline = pinnedFolderIds.includes(id);
    const pending = pendingPinFolderIds.includes(id);
    const entries: ChromeMenuEntry[] = [
      {
        label: local ? t("chrome.remove_local_shortcut") : t("chrome.pin_shortcut"),
        icon: "bookmark",
        onPress: () => {
          const next = local ? shortcuts.filter((key) => key !== id) : [...shortcuts, id];
          storage.set(shortcutKey, JSON.stringify(next));
          setShortcuts(next);
        },
      },
    ];
    if (!demoMode)
      entries.push({
        label: pending ? t("chrome.retry_download") : offline ? t("sync.remove_offline_copy") : t("sync.keep_offline"),
        disabled: !!pinProgress,
        icon: "offline",
        onPress: () => {
          setFailure(undefined);
          const job = offline && !pending ? store.unpinFolderOffline(id) : store.pinFolderOffline(id);
          void job.catch((error: unknown) => {
            const detail = error instanceof Error && error.message.trim() ? error.message.trim() : t("chrome.download_failed");
            setFailure({ id, message: detail });
          });
        },
      });
    if (pending || offline)
      entries.push({
        label: t("chrome.manage_downloads"),
        icon: "sync",
        onPress: () => onNavigate({ kind: "openUtility", destination: "libraryHub" }),
      });
    onMenu(entries);
  };

  const stackQuick = large || compact;
  const rows = useMemo(() => {
    const list: ListItem<Rows>[] = [];
    if (short && !matches) list.push({ type: "quick", key: "quick", height: stackQuick ? 96 : ROW, data: null });
    if (!matches)
      for (const entry of [...COLLECTIONS, ...TOOLS]) {
        const divider = entry.id === "tags";
        const id = entry.id;
        const count =
          id === "assistant" || id === "randomFolder" || id === "randomImage"
            ? undefined
            : counts
              ? counts[id]
              : (fallback[id] ?? null);
        list.push({
          type: "action",
          key: "action:" + id,
          height: divider ? ROW + 11 : ROW,
          data: { entry, active: activeDestination === id, count, divider },
        });
      }
    function section(group: Group) {
      const open = !closed.has(group) || (group === "folders" && !!matches);
      list.push({ type: "label", key: "group:" + group, height: LABEL_ROW, data: { group, open } });
      return open;
    }
    if (!matches && section("boards")) {
      for (const board of boards) {
        list.push({
          type: "board",
          key: "board:" + board.id,
          height: ROW,
          data: { board, active: activeDestination === "board:" + board.id },
        });
      }
      if (!boards.length) {
        list.push({ type: "empty", key: "empty:boards", height: 44, data: t("boards.empty_title") });
      }
    }
    if (!matches && section("smart"))
      presets.forEach((preset, index) => {
        list.push({
          type: "preset",
          key: "preset:" + index + ":" + preset.name,
          height: ROW,
          data: { preset, active: "id" in preset && activeDestination === preset.id },
        });
      });
    if (!matches && section("pinned")) {
      let length = 0;
      for (const id of pins) {
        const folder = tree.byId.get(id);
        if (!folder) continue;
        const available =
          failure?.id !== id &&
          pinProgress?.folderId !== id &&
          !pendingPinFolderIds.includes(id) &&
          pinnedFolderIds.includes(id);
        const status =
          failure?.id === id
            ? failure.message
            : pinProgress?.folderId === id
              ? t("chrome.downloading_progress", { done: pinProgress.done, total: pinProgress.total })
              : pendingPinFolderIds.includes(id)
                ? waitingForWifi()
                  ? t("sync.waiting_for_wifi")
                  : t("chrome.queued")
                : available
                  ? t("chrome.available_offline")
                  : undefined;
        list.push({
          type: "folder",
          key: "pin:" + id,
          height: folderHeight,
          data: {
            folder,
            depth: 0,
            guides: [],
            hasChildren: false,
            expanded: false,
            ancestor: false,
            active: activeFolderId === id,
            shortcut: true,
            status,
            available,
          },
        });
        length++;
      }
      if (!length) list.push({ type: "empty", key: "empty:pins", height: 44, data: t("chrome.long_press_to_pin") });
    }
    if (section("folders")) {
      for (const row of branches)
        list.push({
          type: "folder",
          key: "tree:" + row.folder.id,
          height: folderHeight,
          data: { ...row, active: row.folder.id === activeFolderId },
        });
      if (!branches.length)
        list.push({ type: "empty", key: "empty:tree", height: 44, data: matches ? t("chrome.no_matches_clear") : t("empty.no_folders") });
    }
    return list;
  }, [
    short,
    activeDestination,
    counts,
    fallback,
    closed,
    matches,
    boards,
    presets,
    pins,
    tree,
    branches,
    activeFolderId,
    failure,
    pinProgress,
    pendingPinFolderIds,
    pinnedFolderIds,
    folderHeight,
    stackQuick,
    t,
  ]);

  const source = useMemo(() => {
    const ds = new ListDataSource<Rows>({
      isContentEqualByType: {
        quick: () => true,
        empty: (a, b) => a.data === b.data,
        action: (a, b) =>
          a.data.active === b.data.active && a.data.count === b.data.count && a.data.divider === b.data.divider,
        label: (a, b) => a.data.open === b.data.open,
        board: (a, b) => a.data.board === b.data.board && a.data.active === b.data.active,
        preset: (a, b) => a.data.preset === b.data.preset && a.data.active === b.data.active,
        folder: (a, b) =>
          a.data.folder === b.data.folder &&
          a.data.status === b.data.status &&
          a.data.available === b.data.available &&
          a.data.active === b.data.active &&
          a.data.depth === b.data.depth &&
          a.data.ancestor === b.data.ancestor &&
          a.data.expanded === b.data.expanded &&
          a.data.hasChildren === b.data.hasChildren &&
          a.data.guides.join() === b.data.guides.join(),
      },
    });
    ds.replaceData(rows, false);
    return ds;
  }, [folderHeight]);
  useLayoutEffect(() => source.replaceData(rows, false), [source, rows]);

  // One-shot anchor: only scroll to a newly active folder or a fresh folder-filter match,
  // never on re-renders, expand/collapse, or background count updates.
  const desiredAnchorKey = matches ? "matches" : activeFolderId ? "folder:" + activeFolderId : null;
  const lastAnchoredRef = useRef<string | null>(null);
  const [pendingAnchor, setPendingAnchor] = useState<
    { type: "label"; key: string } | { type: "folder"; key: string; alignment: number } | undefined
  >(undefined);
  useLayoutEffect(() => {
    if (desiredAnchorKey === lastAnchoredRef.current) return;
    lastAnchoredRef.current = desiredAnchorKey;
    if (matches) setPendingAnchor({ type: "label", key: "group:folders" });
    else if (activeFolderId) setPendingAnchor({ type: "folder", key: "tree:" + activeFolderId, alignment: 0.5 });
    else setPendingAnchor(undefined);
  }, [desiredAnchorKey, matches, activeFolderId]);
  useEffect(() => {
    if (!pendingAnchor) return;
    const clear = setTimeout(() => setPendingAnchor(undefined), 0);
    return () => clearTimeout(clear);
  }, [pendingAnchor]);

  const glassPillBg = mode === "dark" ? "rgba(255, 255, 255, 0.1)" : "rgba(0, 0, 0, 0.06)";
  const quick = useMemo(
    () => (
      <View
        layout={{
          marginHorizontal: 12,
          marginBottom: 4,
          flexDirection: stackQuick ? "column" : "row",
          gap: 8,
          alignItems: stackQuick ? "stretch" : "center",
          minHeight: stackQuick ? 96 : ROW,
        }}
      >
        {(["chrome.import", "chrome.quick_jump"] as const).map((labelKey, i) => (
          <Tap
            key={labelKey}
            label={t(labelKey)}
            onTap={() => onNavigate({ kind: i ? "jump" : "import" })}
            layout={{
              height: 44,
              flex: stackQuick ? undefined : 1,
              flexDirection: "row",
              alignItems: "center",
              justifyContent: "center",
              paddingHorizontal: 12,
              gap: 7,
            }}
            style={{ cornerRadius: 22, background: useGlass ? glassPillBg : css(palette.chip) }}
          >
            <SvgIcon name={i ? "jump" : "import"} size={17} color={i ? palette.text2 : palette.accent} />
            <View layout={{ flexShrink: 1 }}>
              <Label role="body" oneLine weight={500} color={palette.text}>
                {t(labelKey)}
              </Label>
            </View>
          </Tap>
        ))}
      </View>
    ),
    [onNavigate, useGlass, glassPillBg, palette.chip, palette.accent, palette.text, palette.text2, stackQuick, t],
  );
  const liveRef = useRef({
    quick,
    matches,
    onNavigate,
    onMenu,
    manage,
    toggle,
    prefs,
    store,
    library,
    counts,
    libraryStats,
    compact,
    screenReader,
    folderHeight,
  });
  liveRef.current = {
    quick,
    matches,
    onNavigate,
    onMenu,
    manage,
    toggle,
    prefs,
    store,
    library,
    counts,
    libraryStats,
    compact,
    screenReader,
    folderHeight,
  };
  const renderers = useMemo<ListRenderers<Rows>>(
    () => ({
      quick: () => liveRef.current.quick,
      empty: ({ item }) => (
        <Tap
          label={item.data}
          onTap={() => setFilter("")}
          disabled={!liveRef.current.matches}
          layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center" }}
        >
          <Label role="meta" oneLine color={palette.text3}>
            {item.data}
          </Label>
        </Tap>
      ),
      action: ({ item }) => {
        const { entry, active, count, divider } = item.data;
        const ink = active ? palette.accent : palette.text;
        const cur = liveRef.current;
        const row = (
          <Tap
            label={destinationLabel(entry, t) + (count == null ? "" : ", " + formatCount(count))}
            selected={active}
            onTap={() => cur.onNavigate(destinationIntent(entry))}
            haptic="selection"
            layout={{
              height: ROW,
              marginHorizontal: 12,
              paddingHorizontal: 10,
              gap: 10,
              flexDirection: "row",
              alignItems: "center",
            }}
            style={{ cornerRadius: 14, background: active ? css(palette.accentSoft) : "transparent" }}
          >
            <SvgIcon name={entry.icon} color={ink} size={20} />
            <View layout={{ flex: 1 }}>
              <Label role="body" oneLine weight={active ? 600 : 400} color={ink}>
                {destinationLabel(entry, t)}
              </Label>
            </View>
            {count !== undefined ? (
              <NumericLabel color={palette.text3}>
                {countText(count, cur.compact) +
                  (entry.id === "recent" && count === 5000 && (cur.counts?.all ?? cur.libraryStats.totalItems) > 5000 ? "+" : "")}
              </NumericLabel>
            ) : null}
          </Tap>
        );
        if (!divider) return row;
        return (
          <View layout={{ height: ROW + 11 }}>
            <View layout={{ height: 11, justifyContent: "center", paddingHorizontal: 16 }}>
              <HairlineRule />
            </View>
            {row}
          </View>
        );
      },
      label: ({ item }) => {
        const { group, open } = item.data;
        const title = t(GROUP_KEYS[group]);
        return (
          <View layout={{ height: LABEL_ROW, marginHorizontal: 12, flexDirection: "row", alignItems: "center" }}>
            <Tap
              label={t(open ? "chrome.collapse_named" : "chrome.expand_named", { name: title })}
              onTap={() =>
                setClosed((prev) => {
                  const next = new Set(prev);
                  if (open) next.add(group);
                  else next.delete(group);
                  return next;
                })
              }
              layout={{ height: 44, flex: 1, paddingLeft: 8, gap: 8, flexDirection: "row", alignItems: "center" }}
            >
              <SvgIcon name={open ? "chevron-down" : "chevron-right"} color={palette.text3} size={16} />
              <Label role="meta" weight={600} oneLine color={palette.text2}>
                {title}
              </Label>
            </Tap>
            {group === "boards" ? (
              <Tap
                label={t("nav.boards")}
                layout={button}
                onTap={() => liveRef.current.onNavigate({ kind: "openUtility", destination: "boards" })}
              >
                <SvgIcon name="plus" size={20} color={palette.text} />
              </Tap>
            ) : null}
            {group === "smart" ? (
              <Tap
                label={t("chrome.create_smart_folder")}
                layout={button}
                onTap={() => liveRef.current.onNavigate({ kind: "openUtility", destination: "smartFolders" })}
              >
                <SvgIcon name="plus" size={20} color={palette.text} />
              </Tap>
            ) : null}
            {group === "folders" ? (
              <Tap label={t("chrome.browse_folder_directory")} layout={button} onTap={() => liveRef.current.prefs.selectSection("folders")}>
                <SvgIcon name="library" color={palette.text} size={20} />
              </Tap>
            ) : null}
          </View>
        );
      },
      board: ({ item }) => {
        const { board, active } = item.data;
        return (
          <Tap
            label={board.name}
            selected={active}
            onTap={() =>
              liveRef.current.onNavigate({
                kind: "openUtility",
                destination: "boards",
                initialBoardId: board.id,
              })
            }
            layout={{
              height: ROW,
              marginHorizontal: 12,
              paddingHorizontal: 10,
              gap: 10,
              flexDirection: "row",
              alignItems: "center",
            }}
            style={{ cornerRadius: 14, background: active ? css(palette.accentSoft) : "transparent" }}
          >
            <SvgIcon name="shape" color={active ? palette.accent : palette.text2} size={19} />
            <View layout={{ flex: 1 }}>
              <Label role="body" oneLine color={active ? palette.accent : palette.text}>
                {board.name}
              </Label>
            </View>
            <NumericLabel color={palette.text3}>{countText(board.items.length, liveRef.current.compact)}</NumericLabel>
          </Tap>
        );
      },
      preset: ({ item }) => {
        const { preset, active } = item.data;
        const icon: IconName = "origin" in preset && preset.origin === "desktop" ? "server" : "bookmark";
        const name = "id" in preset ? presetLabel(preset, t) : preset.name;
        return (
          <Tap
            label={name}
            selected={active}
            onTap={() => {
              const cur = liveRef.current;
              if ("id" in preset) {
                if (!preset.supported) {
                  cur.onMenu([{ label: preset.unsupportedReason ?? t("chrome.open_on_desktop"), disabled: true, onPress: () => {} }]);
                  return;
                }
                const query = cur.library.smartPresets
                  ? { base: { kind: "smart" as const, presetId: preset.id }, sort: preset.query.sort }
                  : preset.query;
                cur.onNavigate({ kind: "openCollection", query, title: preset.name });
              } else {
                const folderName =
                  preset.folderName ?? (preset.folderId ? cur.store.folders.find((f) => f.id === preset.folderId)?.name : undefined);
                const scope = preset.folderId ? { folderId: preset.folderId, name: folderName ?? t("chrome.folder") } : null;
                cur.store.setAnyTags(preset.any);
                cur.store.setRefine(preset.extra ?? {});
                cur.store.setColorFamily(preset.color);
                cur.store.setSearchFolderScope(scope);
                cur.onNavigate({
                  kind: "openUtility",
                  destination: "search",
                  initialQuery: preset.query,
                  initialFolderScope: scope,
                });
              }
            }}
            layout={{
              height: ROW,
              marginHorizontal: 12,
              paddingHorizontal: 10,
              gap: 10,
              flexDirection: "row",
              alignItems: "center",
            }}
            style={{ cornerRadius: 14, background: active ? css(palette.accentSoft) : "transparent" }}
          >
            <SvgIcon name={icon} color={active ? palette.accent : palette.text2} size={20} />
            <View layout={{ flex: 1 }}>
              <Label role="body" oneLine color={active ? palette.accent : palette.text}>
                {name}
              </Label>
            </View>
          </Tap>
        );
      },
      folder: ({ item }) => {
        const { folder, active, depth, guides, ancestor, expanded: open, hasChildren, shortcut, status, available } = item.data;
        const cur = liveRef.current;
        const fh = cur.folderHeight;
        const indent = guides.length * 12;
        const ink = active ? palette.accent : palette.text;
        const label = [
          folder.name,
          t("count.items", { count: formatCount(folder.recursiveItemCount) }),
          status,
          shortcut ? t("nav.pinned") : t("chrome.tree_level", { level: depth + 1 }),
        ]
          .filter(Boolean)
          .join(", ");
        return (
          <View
            layout={{
              height: fh,
              marginHorizontal: 12,
              paddingLeft: indent,
              flexDirection: "row",
              alignItems: "center",
            }}
            style={{ background: active ? css(palette.accentSoft) : "transparent", cornerRadius: 14 }}
          >
            {guides.map((guide, i) =>
              guide === "gap" ? null : (
                <View
                  key={i}
                  isUserInteractionEnabled={false}
                  layout={{
                    position: "absolute",
                    left: 22 + i * 12,
                    width: 1,
                    top: 0,
                    height: guide === "end" ? fh / 2 : fh,
                  }}
                  style={{ background: css(palette.hairStrong) }}
                />
              ),
            )}
            {depth > guides.length ? (
              <View layout={{ position: "absolute", left: 2 }}>
                <SvgIcon name="ellipsis" size={16} color={palette.text3} />
              </View>
            ) : null}
            {shortcut ? (
              <View layout={{ ...button }}>
                <SvgIcon
                  name={status ? "offline" : "bookmark"}
                  color={status ? (available ? palette.online : palette.warn) : palette.text2}
                  size={20}
                />
              </View>
            ) : hasChildren && !cur.matches ? (
              <Tap
                layout={button}
                label={t(open ? "chrome.collapse_named" : "chrome.expand_named", { name: folder.name })}
                haptic="selection"
                onTap={() => cur.toggle(folder.id, open)}
              >
                <SvgIcon
                  name={open ? "chevron-down" : "chevron-right"}
                  color={ancestor ? palette.accent : palette.text3}
                  size={16}
                />
              </Tap>
            ) : (
              <View layout={button} />
            )}
            <Tap
              label={label}
              selected={active}
              onLongPress={() => cur.manage(folder)}
              onTap={() => cur.onNavigate({ kind: "openFolder", folderId: folder.id, name: folder.name })}
              layout={{ flex: 1, height: fh, gap: 8, paddingRight: 6, flexDirection: "row", alignItems: "center" }}
            >
              <CoverStrip size={32} cover={folder.coverItemId ? thumbnailRecord(folder.coverItemId) : undefined} />
              <View layout={{ flex: 1 }}>
                <Label role="body" oneLine weight={active ? 500 : 400} color={ink}>
                  {folder.name}
                </Label>
                {status ? (
                  <Label role="meta" oneLine color={palette.text2}>
                    {status}
                  </Label>
                ) : null}
              </View>
              <NumericLabel color={palette.text3}>{countText(folder.recursiveItemCount, cur.compact || depth > 1)}</NumericLabel>
            </Tap>
            {cur.screenReader ? (
              <Tap label={t("chrome.more_actions_for", { name: folder.name })} onTap={() => cur.manage(folder)} layout={button}>
                <SvgIcon name="ellipsis" size={18} color={palette.text2} />
              </Tap>
            ) : null}
          </View>
        );
      },
    }),
    [palette, folderHeight, t],
  );

  const label = demoMode ? t("sync.sample_library") : libraryStats.name || t("nav.library");
  const desktop = demoMode
    ? t("smart.on_this_device")
    : storage.getString("desktop/name/" + serverUrl) ||
      libraryStats.discoveryName ||
      (store.hasDesktop ? t("smart.desktop_badge") : t("chrome.pair_desktop"));
  const state = demoMode ? t("sync.sample_library") : store.needsAccessCode ? t("chrome.pair_again") : summary.short;
  const switchLibrary = () => {
    const openHub = () => onNavigate({ kind: "openUtility", destination: "libraryHub" });
    const openPair = () => prefs.openWorkspaceLibrary(true);
    if (!library.profiles?.length || !library.switchProfile) {
      openHub();
      return;
    }
    onMenu([
      ...library.profiles.map((entry) => ({
        label: entry.libraryName + " · " + entry.label,
        active: entry.active,
        icon: "server" as const,
        onPress: () => {
          if (!entry.active) void library.switchProfile!(entry.id).then(() => prefs.selectSection("files"), openHub);
          else openHub();
        },
      })),
      { label: desktopSyncLabel(t), icon: "sync", onPress: openHub },
      { label: t("sync.pair_another_desktop"), icon: "plus", onPress: openPair },
      {
        label: t("sync.sample_library"),
        icon: "grid",
        active: demoMode,
        onPress: () => {
          // biome-ignore lint/correctness/useHookAtTopLevel: a store method named like a hook.
          store.useDemo();
          prefs.selectSection("files");
        },
      },
    ]);
  };
  const listContentHeight = useMemo(
    () => 8 + 20 + rows.reduce((sum, row) => sum + (row.height ?? ROW), 0),
    [rows],
  );
  const listEdge = usePanelListEdge(listContentHeight, undefined, folderHeight);

  const dot = demoMode
    ? palette.text3
    : store.needsAccessCode || summary.tone === "danger"
      ? palette.danger
      : store.connectionStatus === "connected" && summary.tone === "success"
        ? palette.online
        : palette.warn;
  return (
    <View layout={{ width, height, overflow: "hidden" }} style={{ background: useGlass ? "transparent" : css(palette.sidebar) }}>
      <View layout={{ height: 56, paddingHorizontal: 12, gap: 4, flexDirection: "row", alignItems: "center" }}>
        <SvgIcon name="mark" size={24} color={palette.accent} />
        <View layout={{ flex: 1, paddingLeft: 4 }}>
          <Label role="title" oneLine weight={600} color={palette.text}>
            Suzaku
          </Label>
        </View>
        <View layout={{ height: 8, width: 8, marginRight: 4 }} style={{ background: css(dot), cornerRadius: 4 }} />
        <Tap label={t("toolbar.search_library")} layout={button} onTap={onSearch}>
          <SvgIcon name="search" color={palette.text} size={20} />
        </Tap>
        <Tap label={docked ? t("chrome.collapse_sidebar") : t("chrome.close_sidebar")} layout={button} onTap={onToggle}>
          <SvgIcon name={docked ? "sidebar" : "xmark"} color={palette.text} size={20} />
        </Tap>
      </View>
      {!short ? quick : null}
      <View ref={listEdge.containerRef} layout={{ flex: 1 }}>
        <List
          key={folderHeight}
          dataSource={source}
          renderers={renderers}
          anchorItem={pendingAnchor}
          onScroll={listEdge.onScroll}
          layout={{ flex: 1 }}
          estimatedItemSize={ROW}
          contentPadding={{ top: 8, bottom: 20 }}
        />
        <View
          isUserInteractionEnabled={false}
          layout={{ position: "absolute", left: 0, right: 0, bottom: 0, height: 22 }}
          style={{
            opacity: listEdge.atBottom ? 0 : 1,
            background: {
              type: "linear-gradient",
              colors:
                mode === "dark"
                  ? ["rgba(24, 24, 27, 0)", "rgba(24, 24, 27, 0.78)"]
                  : ["rgba(244, 244, 246, 0)", "rgba(244, 244, 246, 0.85)"],
              start: { x: 0, y: 0 },
              end: { x: 0, y: 1 },
            },
          }}
        />
      </View>
      <View layout={{ minHeight: 44, marginHorizontal: 12, marginTop: 12, justifyContent: "center", marginBottom: keyboard > 0 ? 8 : 0 }}>
        <SearchField embedded placeholder={t("chrome.filter_folders")} value={filter} onChange={setFilter} />
      </View>
      {keyboard > 0 ? null : (
        <View layout={{ marginTop: 12, paddingBottom: bottomInset }}>
          <View layout={{ paddingHorizontal: 16, marginBottom: 8 }}>
            <HairlineRule />
          </View>
          <View layout={{ minHeight: 56, paddingHorizontal: 16, gap: 4, flexDirection: "row", alignItems: "center" }}>
            <Tap
              label={[label, desktop, t("chrome.switch_library")].join(", ")}
              onTap={switchLibrary}
              layout={{ minHeight: 48, flex: 1, paddingRight: 8, justifyContent: "center" }}
            >
              <Label role="body" oneLine weight={600} color={palette.text}>
                {label}
              </Label>
              <Label role="meta" oneLine color={palette.text2} marginTop={1}>
                {desktop}
              </Label>
            </Tap>
            <Tap
              label={t("chrome.desktop_sync_queue", { state })}
              onTap={onQueue}
              layout={button}
            >
              <SvgIcon name="sync" size={20} color={dot} />
              {store.pendingQueue.length ? (
                <NumericLabel color={palette.text}>{store.pendingQueue.length}</NumericLabel>
              ) : null}
            </Tap>
            <Tap
              label={t("nav.settings")}
              onTap={() => onNavigate({ kind: "openUtility", destination: "settings" })}
              layout={button}
            >
              <SvgIcon name="settings" size={20} color={palette.text2} />
            </Tap>
          </View>
        </View>
      )}
    </View>
  );
});
