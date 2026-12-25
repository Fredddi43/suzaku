// Duplicates browser: virtualized sets of byte-identical files with representative
// preview, dimensions/size/folder comparison, cluster-only Viewer launch, and per-member Trash
// guarded by a strict final-keeper check and Undo toast.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { tr, useT } from "../../i18n/index.ts";
import { List, View, ListDataSource, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { formatBytes, formatCount, type PhoenixItem } from "../protocol.ts";
import { EmptyState, GlassButton, Label, Tap, Thumb, css, useTheme, useUndoToast } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { choose, triggerHaptic } from "../nativeBridge.ts";
import { useFrameInfo } from "../chrome/ChromeContext.tsx";
import { canTrashDuplicateMember, reconcileDuplicateClusters } from "../collections/index.ts";
import { DUPLICATES_COPY, duplicateClusterTitle, duplicateGroupCountLabel } from "../collections/browserCopy.ts";
import { usePagedBrowser } from "./usePagedBrowser.ts";
import { resolutionLabel } from "../gridLayout.ts";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import type { DuplicateCluster, WorkspaceIntent } from "../studioContracts.ts";

export { canTrashDuplicateMember, reconcileDuplicateClusters };

type DuplicateRows = {
  header: { readonly cluster: DuplicateCluster; readonly wastedBytes: number };
  member: { readonly cluster: DuplicateCluster; readonly item: PhoenixItem; readonly index: number; readonly folderName: string; readonly canTrash: boolean };
  more: { readonly loading: boolean };
  loading: { readonly text: string };
  error: { readonly text: string };
  empty: { readonly text: string };
};

const CLUSTER_HEADER_H = 72;
const MEMBER_ROW_H = 68;

export interface DuplicatesBodyProps {
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
}

export function DuplicatesBody({ onNavigate }: DuplicatesBodyProps = {}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const frame = useFrameInfo();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const undo = useUndoToast(16);
  const storeRef = useRef(store);
  storeRef.current = store;

  const [locallyTrashed, setLocallyTrashed] = useState<ReadonlySet<string>>(() => new Set());

  const browser = usePagedBrowser<DuplicateCluster>({
    fetchPage: async (cursor) => {
      const page = await storeRef.current.readDuplicatePage(cursor, 50);
      return { items: page.clusters, nextCursor: page.nextCursor };
    },
    keyOf: (cluster) => cluster.digest,
    errorText: DUPLICATES_COPY.loadError,
    sourceKey: store.demoMode ? "demo" : store.serverUrl,
    refreshKey: String(store.lastSyncedAt),
  });
  const { items: rawClusters, nextCursor, loading, showLoading } = browser;
  const loadError = browser.error === null ? null : DUPLICATES_COPY.loadError;
  const initialLoad = loading && rawClusters.length === 0;

  useEffect(() => {
    setLocallyTrashed(new Set());
  }, [store.serverUrl, store.demoMode, store.lastSyncedAt]);

  const clusters = useMemo(
    () => reconcileDuplicateClusters(rawClusters, locallyTrashed),
    [rawClusters, locallyTrashed],
  );

  const folderNames = useMemo(
    () => new Map(store.folders.map((f) => [f.id, f.name] as const)),
    [store.folders],
  );

  const openClusterViewer = useCallback((cluster: DuplicateCluster, index: number) => {
    const ids = cluster.items.map((i) => i.id);
    if (ids.length === 0) return;
    if (onNavigate) {
      onNavigate({
        kind: "openViewer",
        sequence: { ids, index, title: tr("dupes.sequence_title", { count: ids.length }) },
      });
      return;
    }
    navigation.push("Viewer", { ids, index });
  }, [navigation, onNavigate]);

  const trashMember = useCallback(async (cluster: DuplicateCluster, item: PhoenixItem) => {
    if (!canTrashDuplicateMember(cluster, locallyTrashed)) {
      await choose(tr("dupes.last_copy"), [], "", tr("dupes.keep_one_copy"), tr("common.ok"));
      return;
    }
    void triggerHaptic("warning");
    const confirmed = await choose(
      tr("dupes.confirm_trash_title", { name: item.name }),
      [tr("viewer.move_to_trash")],
      tr("viewer.move_to_trash"),
      tr("dupes.copies_will_remain", { count: formatCount(cluster.items.length - 1) }),
    );
    if (!confirmed) return;
    if (!storeRef.current.trashItems([item.id])) return;
    setLocallyTrashed((prev) => {
      const next = new Set(prev);
      next.add(item.id);
      return next;
    });
    undo.show(tr("dupes.moved_to_trash", { name: item.name }), () => {
      if (!storeRef.current.restoreItems([item.id])) return;
      setLocallyTrashed((prev) => {
        const next = new Set(prev);
        next.delete(item.id);
        return next;
      });
    });
  }, [locallyTrashed, undo]);

  const rows = useMemo<ListItem<DuplicateRows>[]>(() => {
    if (loadError && clusters.length === 0) {
      return [{ type: "error", key: "error", height: 156, data: { text: loadError } }];
    }
    if (initialLoad) {
      // Blank until the load is slow enough to deserve an indicator; never an empty state.
      return showLoading ? [{ type: "loading", key: "loading", height: 140, data: { text: DUPLICATES_COPY.loading } }] : [];
    }
    if (!loading && clusters.length === 0 && nextCursor === null) {
      return [{ type: "empty", key: "empty", height: 140, data: { text: DUPLICATES_COPY.empty } }];
    }
    const list: ListItem<DuplicateRows>[] = [];
    for (const cluster of clusters) {
      const canTrash = canTrashDuplicateMember(cluster, locallyTrashed);
      const wastedBytes = cluster.items.slice(1).reduce((sum, item) => sum + item.size, 0);
      list.push({
        type: "header",
        key: `c:${cluster.digest}`,
        height: CLUSTER_HEADER_H,
        data: { cluster, wastedBytes },
      });
      cluster.items.forEach((item, index) => {
        const folderName = item.folders.map((id) => folderNames.get(id)).filter(Boolean).join(", ") || t("nav.unsorted");
        list.push({
          type: "member",
          key: `m:${cluster.digest}:${item.id}`,
          height: MEMBER_ROW_H,
          data: { cluster, item, index, folderName, canTrash },
        });
      });
    }
    if (loadError && clusters.length > 0) {
      list.push({ type: "error", key: "error", height: 132, data: { text: loadError } });
    } else if (nextCursor !== null) {
      list.push({ type: "more", key: "more", height: 68, data: { loading } });
    }
    return list;
  }, [clusters, initialLoad, showLoading, loading, loadError, nextCursor, folderNames, locallyTrashed, t]);

  const [source] = useState(() => {
    const created = new ListDataSource<DuplicateRows>({
      isContentEqualByType: {
        header: (a, b) => a.data.cluster.digest === b.data.cluster.digest && a.data.cluster.count === b.data.cluster.count,
        member: (a, b) => a.data.item === b.data.item && a.data.canTrash === b.data.canTrash && a.data.folderName === b.data.folderName,
        more: (a, b) => a.data.loading === b.data.loading,
        loading: (a, b) => a.data.text === b.data.text,
        error: (a, b) => a.data.text === b.data.text,
        empty: (a, b) => a.data.text === b.data.text,
      },
    });
    created.replaceData(rows, false);
    return created;
  });
  useEffect(() => { source.replaceData(rows, false); }, [source, rows]);

  const openRef = useRef(openClusterViewer);
  openRef.current = openClusterViewer;
  const trashRef = useRef(trashMember);
  trashRef.current = trashMember;
  const moreRef = useRef(browser.loadMore);
  moreRef.current = browser.loadMore;
  const retryRef = useRef(browser.retry);
  retryRef.current = browser.retry;

  const renderers = useMemo<ListRenderers<DuplicateRows>>(() => ({
    header: ({ item }) => {
      const { cluster, wastedBytes } = item.data;
      const rep = cluster.items[0]!;
      return (
        <View layout={{ height: CLUSTER_HEADER_H, paddingHorizontal: 16, paddingTop: 12 }}>
          <Tap
            label={t("dupes.compare_copies_of", { count: formatCount(cluster.count), name: rep.name })}
            haptic="selection"
            onTap={() => openRef.current(cluster, 0)}
            layout={{ flex: 1, flexDirection: "row", alignItems: "center", paddingHorizontal: 12 }}
            style={{ cornerRadius: 16, cornerCurve: "continuous", background: css(palette.row) }}
          >
            <View layout={{ width: 42, height: 42, marginRight: 10, flexShrink: 0 }}>
              <Thumb item={rep} height={42} cornerRadius={8} badges={false} />
            </View>
            <View layout={{ flex: 1, marginRight: 8 }}>
              <Label role="body" weight={600} oneLine color={palette.text}>
                {duplicateClusterTitle(formatCount(cluster.count))}
              </Label>
              <Label role="meta" oneLine color={palette.text3} marginTop={1}>
                {t("dupes.recoverable", { size: formatBytes(wastedBytes) })}
              </Label>
            </View>
            <Label role="meta" weight={600} oneLine color={palette.accent}>{t("viewer.compare")}</Label>
          </Tap>
        </View>
      );
    },
    member: ({ item }) => {
      const { cluster, item: media, index, folderName, canTrash } = item.data;
      const detail = [resolutionLabel(media), formatBytes(media.size), folderName].filter(Boolean).join(" · ");
      return (
        <View layout={{ height: MEMBER_ROW_H, paddingHorizontal: 16 }}>
          <View layout={{ flex: 1, flexDirection: "row", alignItems: "center" }}>
            <Tap
              label={`${media.name}, ${detail}`}
              haptic="selection"
              onTap={() => openRef.current(cluster, index)}
              layout={{ flex: 1, height: MEMBER_ROW_H, flexDirection: "row", alignItems: "center" }}
            >
              <View layout={{ width: 48, height: 48, marginRight: 12, flexShrink: 0 }}>
                <Thumb item={media} height={48} cornerRadius={8} badges={false} />
              </View>
              <View layout={{ flex: 1, marginRight: 8 }}>
                <Label role="body" weight={500} oneLine color={palette.text}>
                  {media.name}
                </Label>
                <Label role="meta" oneLine color={palette.text3} marginTop={2}>
                  {detail}
                </Label>
              </View>
            </Tap>
            <Tap
              label={t("dupes.move_name_to_trash", { name: media.name })}
              disabled={!canTrash}
              onTap={() => void trashRef.current(cluster, media)}
              layout={{ width: 44, height: 44, justifyContent: "center", alignItems: "center" }}
              style={{ opacity: canTrash ? 1 : 0.35 }}
            >
              <SvgIcon name="trash" color={palette.danger} size={18} />
            </Tap>
          </View>
          <View layout={{ height: 1, marginLeft: 60 }} style={{ background: css(palette.hair) }} />
        </View>
      );
    },
    more: ({ item }) => (
      <View layout={{ height: 68, justifyContent: "center", alignItems: "center" }}>
        <GlassButton compact label={t(item.data.loading ? "grid.loading" : "dupes.load_more_groups")} onTap={() => moreRef.current()} />
      </View>
    ),
    loading: ({ item }) => (
      <View layout={{ height: 140, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
        <Label role="body" align="center" color={palette.text3}>{item.data.text}</Label>
      </View>
    ),
    error: ({ item }) => (
      <View layout={{ minHeight: 132, justifyContent: "center", alignItems: "center", paddingHorizontal: 24, gap: 10 }}>
        <Label role="body" align="center" color={palette.text2}>{item.data.text}</Label>
        <GlassButton compact label={t("common.retry")} onTap={() => retryRef.current()} />
      </View>
    ),
    empty: ({ item }) => (
      <View layout={{ height: 140, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
        <EmptyState title={DUPLICATES_COPY.emptyTitle} detail={item.data.text} />
      </View>
    ),
  }), [palette, t]);

  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop }} style={{ background: css(palette.bg) }}>
      {clusters.length === 0 ? null : (
        <View layout={{ paddingHorizontal: 16, paddingBottom: 8 }}>
          <Label role="meta" oneLine color={palette.text3}>
            {duplicateGroupCountLabel(clusters.length, formatCount(clusters.length))}
          </Label>
        </View>
      )}
      <List
        dataSource={source}
        renderers={renderers}
        estimatedItemSize={MEMBER_ROW_H}
        contentPadding={{ bottom: frame.scrollBottom + 24 }}
        layout={{ flex: 1 }}
      />
      {undo.toast}
    </View>
  );
}
