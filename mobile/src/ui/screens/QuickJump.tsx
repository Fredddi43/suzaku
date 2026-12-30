// Quick Jump: 4 segments (Folders | Tags | Smart Folders | Items) with 120ms debounce,
// ranked exact > prefix > contains matching, and ancestry / group / origin / thumbnail
// disambiguation. In `assign` mode, stays strictly focused on folder assignment.

import { useEffect, useMemo, useRef, useState } from "react";
import { tr, useT, type TranslationKey } from "../../i18n/index.ts";
import { View, useKeyboardInset } from "nitro-ui-renderer";
import { useNavigation, useRoute, type StackNavigationProp } from "nitro-ui-navigation";
import { HScroll, Label, Tap, Thumb, css, useSafeFrame, useTheme } from "../kit.tsx";
import { GlassSurface } from "../chrome/ChromeGlass.tsx";
import { RAIL_DETECT_MIN_INSET } from "../chrome/geometry.ts";
import { SearchField } from "../inputs.tsx";
import type { IconName } from "../icons.tsx";
import { useChromePrefs } from "../chrome/ChromeContext.tsx";
import { CoverStrip } from "../chrome/CoverStrip.tsx";
import { thumbnailRecord } from "../logic.ts";
import { usePhoenix } from "../store.tsx";
import { tagToken, type Saved } from "../search.ts";
import { createCollectionQuery, mergeQuickJumpSmartPresets, rankQuickJumpMatches, smartPresetName, summarizeCollectionQuery } from "../collections/index.ts";
import { resolutionLabel } from "../gridLayout.ts";
import type { RootRoutes } from "../routes.ts";
import { formatCount, type PhoenixFolder, type PhoenixItem } from "../protocol.ts";
import type { SmartFolderPreset, TagSummaryEntry } from "../studioContracts.ts";
import { Group, Row, ToolSheet, useTools } from "./ToolSheet.tsx";

export { rankQuickJumpMatches };
export type QuickJumpSegment = "folders" | "tags" | "smart" | "items";

const SEGMENTS: readonly { readonly id: QuickJumpSegment; readonly labelKey: TranslationKey; readonly icon: IconName }[] = [
  { id: "folders", labelKey: "nav.folders", icon: "folder" },
  { id: "tags", labelKey: "filter.tags", icon: "tag" },
  { id: "smart", labelKey: "nav.smart_folders", icon: "bookmark" },
  { id: "items", labelKey: "library.items", icon: "grid" },
];

export function folderPath(f: PhoenixFolder, byId: Map<string, PhoenixFolder>) {
  const visited = new Set([f.id]);
  const path = [];
  let id = f.parentId;
  while (id && !visited.has(id) && path.length < 32) {
    visited.add(id);
    const parent = byId.get(id);
    if (!parent) break;
    path.unshift(parent.name);
    id = parent.parentId;
  }
  return path.join(" › ");
}

export function FolderIcon({ folder }: { folder: PhoenixFolder }) {
  const { palette } = useTheme();
  return (
    <View>
      <CoverStrip
        size={42}
        stacked={!!folder.childCount}
        cover={folder.coverItemId ? thumbnailRecord(folder.coverItemId) : undefined}
      />
      {folder.color ? (
        <View
          layout={{ position: "absolute", bottom: 0, right: 0, width: 12, height: 12, borderWidth: 1.5 }}
          style={{ background: folder.color, borderColor: css(palette.bg), cornerRadius: 6 }}
        />
      ) : null}
    </View>
  );
}

export function QuickJump({ assign = false }: { assign?: boolean } = {}) {
  const t = useT();
  const [query, setQuery] = useState("");
  const [debounced, setDebounced] = useState("");
  const [segment, setSegment] = useState<QuickJumpSegment>("folders");
  const prefs = useChromePrefs();
  const store = usePhoenix();
  const route = useRoute();
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const saved = assign ? [] : ((route.params as RootRoutes["Jump"] | undefined)?.saved ?? []);
  const { close } = useTools();
  const { palette: p } = useTheme();
  const { height, insets } = useSafeFrame();
  const keyboard = useKeyboardInset();
  const hasRail = Math.max(insets.left, insets.right) > RAIL_DETECT_MIN_INSET && Math.abs(insets.left - insets.right) >= 24;
  // On short landscape modals (< 520pt tall), the 4-segment side rail doesn't fit cleanly inside the detent.
  const railSegmentsFit = hasRail && height >= 520;
  const showInlineSegments = !assign && (!railSegmentsFit || keyboard > 0);
  const storeRef = useRef(store);
  storeRef.current = store;

  // 120ms debounce with generation cancellation.
  useEffect(() => {
    const timer = setTimeout(() => setDebounced(query.trim()), 120);
    return () => clearTimeout(timer);
  }, [query]);

  const [tagEntries, setTagEntries] = useState<readonly TagSummaryEntry[]>([]);
  const [itemMatches, setItemMatches] = useState<readonly PhoenixItem[]>([]);
  const [loadError, setLoadError] = useState(false);

  useEffect(() => {
    if (assign) return;
    let alive = true;
    setLoadError(false);
    if (segment === "tags") {
      void storeRef.current.readTagPage(debounced, null, 40).then(
        (page) => { if (alive) setTagEntries(page.entries); },
        () => { if (alive) { setTagEntries([]); setLoadError(true); } },
      );
    } else if (segment === "items") {
      const q = createCollectionQuery({ kind: "all" }, debounced ? { searchText: debounced } : {});
      void storeRef.current.readPage(q, null, 30).then(
        (page) => { if (alive) setItemMatches(page.items); },
        () => { if (alive) { setItemMatches([]); setLoadError(true); } },
      );
    }
    return () => { alive = false; };
  }, [assign, segment, debounced]);

  const byId = useMemo(() => new Map(store.folders.map((f) => [f.id, f])), [store.folders]);

  const folders = useMemo(() => {
    if (!debounced) {
      const rows: PhoenixFolder[] = [];
      for (const id of store.pinnedFolderIds.slice(0, 8)) {
        const f = byId.get(id);
        if (f) rows.push(f);
      }
      for (const f of store.folders) {
        if (!f.parentId && !rows.includes(f)) rows.push(f);
        if (rows.length >= (assign ? 40 : 12)) break;
      }
      return rows;
    }
    return rankQuickJumpMatches(
      store.folders,
      debounced,
      (f) => f.name,
      (f) => `${folderPath(f, byId)} ${f.description ?? ""}`,
      40,
    );
  }, [debounced, byId, store.folders, store.pinnedFolderIds, assign]);

  const rankedTags = useMemo(
    () => rankQuickJumpMatches(tagEntries, debounced, (t) => t.name, (t) => [t.parent ?? "", t.group ?? ""].filter(Boolean).join(" "), 30),
    [tagEntries, debounced],
  );

  const { savedById, smartPresets } = useMemo(() => {
    const { combined, savedById: map } = mergeQuickJumpSmartPresets(store.smartPresets, saved);
    return {
      savedById: map,
      smartPresets: rankQuickJumpMatches(
        combined,
        debounced,
        smartPresetName,
        (preset) => summarizeCollectionQuery(preset.query),
        30,
      ),
    };
  }, [store.smartPresets, saved, debounced, t]);

  const rankedItems = useMemo(
    () => rankQuickJumpMatches(itemMatches, debounced, (item) => item.name, (item) => item.tags.join(" "), 30),
    [itemMatches, debounced],
  );

  const runSaved = (s: Saved) => {
    close();
    const folderName = s.folderName ?? (s.folderId ? store.folders.find((f) => f.id === s.folderId)?.name : undefined);
    prefs.openWorkspaceSearch(false, {
      anyTags: s.any,
      refine: s.extra ?? {},
      colorFamily: s.color,
      searchQuery: s.query,
      searchFolderScope: s.folderId ? { folderId: s.folderId, name: folderName ?? tr("library.folder") } : null,
    });
  };

  const openSmartPreset = (preset: SmartFolderPreset) => {
    if (!preset.supported) return;
    const savedEntry = savedById.get(preset.id);
    if (savedEntry) {
      runSaved(savedEntry);
      return;
    }
    close();
    prefs.dispatch({
      kind: "openCollection",
      title: smartPresetName(preset),
      query: createCollectionQuery({ kind: "smart", presetId: preset.id }, { sort: preset.query.sort }),
    });
  };

  const openFolder = (f: PhoenixFolder) => {
    if (assign) {
      store.batchAddToFolder(f.id);
      close();
      return;
    }
    close();
    setTimeout(() => prefs.openWorkspaceFolder({ folderId: f.id, name: f.name }, "push"), 240);
  };

  const openItem = (index: number) => {
    const ids = rankedItems.map((i) => i.id);
    if (ids.length === 0) return;
    close();
    setTimeout(() => navigation.push("Viewer", { ids, index }), 240);
  };

  const activeEmpty =
    (segment === "folders" && folders.length === 0) ||
    (!assign && segment === "tags" && rankedTags.length === 0) ||
    (!assign && segment === "smart" && smartPresets.length === 0) ||
    (!assign && segment === "items" && rankedItems.length === 0);

  return (
    <ToolSheet
      title={t(assign ? "grid.add_to_folder" : "library.quick_jump")}
      railSegments={
        assign || !railSegmentsFit
          ? undefined
          : SEGMENTS.map((seg) => ({
              id: seg.id,
              label: t(seg.labelKey),
              icon: seg.icon,
              active: segment === seg.id,
              onPress: () => setSegment(seg.id),
            }))
      }
      header={
        <View>
          <SearchField
            placeholder={t(assign ? "library.find_a_folder" : "library.quick_jump_placeholder")}
            value={query}
            onChange={setQuery}
          />
          {showInlineSegments ? (
            <View layout={{ marginTop: 8, marginHorizontal: -16 }}>
              <HScroll paddingHorizontal={16}>
                <View layout={{ flexDirection: "row", alignItems: "center", gap: 8 }}>
                  {SEGMENTS.map((seg) => {
                    const selected = segment === seg.id;
                    return (
                      <Tap
                        key={seg.id}
                        label={t(seg.labelKey)}
                        selected={selected}
                        haptic="selection"
                        onTap={() => setSegment(seg.id)}
                        layout={{ height: 44, justifyContent: "center", flexShrink: 0 }}
                      >
                        <GlassSurface
                          radius={18}
                          interactive
                          tint={selected ? p.accentSoft : undefined}
                          layout={{ height: 36, paddingHorizontal: 12, justifyContent: "center" }}
                        >
                          <Label role="meta" weight={selected ? 600 : 500} oneLine color={selected ? p.accent : p.text2}>
                            {t(seg.labelKey)}
                          </Label>
                        </GlassSurface>
                      </Tap>
                    );
                  })}
                </View>
              </HScroll>
            </View>
          ) : null}
        </View>
      }
    >
      {(assign || segment === "folders") && folders.length > 0 ? (
        <Group title={t(debounced ? "library.matching_folders" : "library.pinned_and_root_folders")}>
          {folders.map((f) => (
            <Row
              key={f.id}
              add={assign}
              title={f.name}
              leading={<FolderIcon folder={f} />}
              detail={folderPath(f, byId) || t("count.files", { count: formatCount(f.recursiveItemCount) })}
              onTap={() => openFolder(f)}
            />
          ))}
        </Group>
      ) : null}

      {!assign && segment === "tags" && rankedTags.length > 0 ? (
        <Group title={t("filter.tags")}>
          {rankedTags.map((entry) => (
            <Row
              key={`${entry.group ?? "u"}:${entry.name}`}
              title={entry.name}
              detail={[entry.parent ? `${entry.parent} ›` : null, entry.group, t("count.items", { count: formatCount(entry.count) })].filter(Boolean).join(" · ")}
              leading={
                entry.color ? (
                  <View layout={{ width: 13, height: 13 }} style={{ background: entry.color, cornerRadius: 7 }} />
                ) : undefined
              }
              icon="tag"
              onTap={() => runSaved({ query: tagToken(entry.name), name: entry.name, any: false, color: null })}
            />
          ))}
        </Group>
      ) : null}

      {!assign && segment === "smart" && smartPresets.length > 0 ? (
        <Group title={t("nav.smart_folders")}>
          {smartPresets.map((preset) => (
            <Row
              key={preset.id}
              icon="bookmark"
              title={smartPresetName(preset)}
              detail={preset.supported ? summarizeCollectionQuery(preset.query) : t("library.open_on_desktop")}
              value={preset.origin === "desktop" ? t("smart.desktop_badge") : preset.origin === "builtin" ? t("smart.built_in") : undefined}
              onTap={() => openSmartPreset(preset)}
            />
          ))}
        </Group>
      ) : null}

      {!assign && segment === "items" && rankedItems.length > 0 ? (
        <Group title={t("library.items")}>
          {rankedItems.map((item, idx) => (
            <Row
              key={item.id}
              title={item.name}
              detail={[item.ext.toUpperCase(), resolutionLabel(item)].filter(Boolean).join(" · ")}
              leading={
                <View layout={{ width: 42, height: 42 }}>
                  <Thumb item={item} height={42} cornerRadius={8} badges={false} />
                </View>
              }
              onTap={() => openItem(idx)}
            />
          ))}
        </Group>
      ) : null}

      {activeEmpty ? (
        <Label role="body" marginTop={16} color={p.text2}>
          {t(loadError ? "library.could_not_load_results" : "library.no_matches")}
        </Label>
      ) : null}
    </ToolSheet>
  );
}
