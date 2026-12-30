// All Tags Browser: sticky search bar over grouped tag sections with group color dots,
// indexed counts, tap to open filtered All Items, and secondary action to exclude a tag.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { List, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { tr, useT } from "../../i18n/index.ts";
import { formatCount } from "../protocol.ts";
import { EmptyState, GlassButton, Label, Tap, css, useTheme, useToast } from "../kit.tsx";
import { SearchField } from "../inputs.tsx";
import { SvgIcon } from "../icons.tsx";
import { choose, dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { useChromePrefs, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { buildTagBrowserSections, createCollectionQuery, type TagBrowserSection } from "../collections/index.ts";
import { usePagedBrowser } from "./usePagedBrowser.ts";
import { tagToken } from "../search.ts";
import { usePhoenix } from "../store.tsx";
import { buildTagTreeRows, tagHierarchyIndex } from "../tagHierarchy.ts";
import type { TagSummaryEntry, WorkspaceIntent } from "../studioContracts.ts";

export { buildTagBrowserSections, type TagBrowserSection };

type TagBrowserRows = {
  heading: { readonly title: string; readonly color: string | null; readonly count: number };
  tag: {
    readonly entry: TagSummaryEntry;
    readonly depth: number;
    readonly hasChildren: boolean;
    readonly collapsed: boolean;
    readonly externalParent: string | null;
    readonly canReparent: boolean;
  };
  more: { readonly loading: boolean };
  loading: { readonly text: string };
  error: { readonly text: string };
  empty: { readonly text: string };
};

const HEADING_H = 44;
const ROW_H = 48;
const TAG_PAGE_SIZE = 500;

export interface TagsBrowserBodyProps {
  readonly onNavigate?: (intent: WorkspaceIntent) => void;
}

export function TagsBrowserBody({ onNavigate }: TagsBrowserBodyProps = {}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenix();
  const prefs = useChromePrefs();
  const frame = useFrameInfo();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const [query, setQuery] = useState("");
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const { toast, show } = useToast();
  const storeRef = useRef(store);
  storeRef.current = store;
  const tagParents = store.libraryStats.tagParents;
  const canReparent = !store.demoMode && store.connectionStatus === "connected";

  const toggleCollapse = useCallback((tag: string) => {
    void triggerHaptic("selection");
    const lower = tag.toLowerCase();
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(lower)) next.delete(lower);
      else next.add(lower);
      return next;
    });
  }, []);

  const browser = usePagedBrowser<TagSummaryEntry>({
    fetchPage: async (cursor) => {
      const page = await storeRef.current.readTagPage(query, cursor, TAG_PAGE_SIZE);
      return { items: page.entries, nextCursor: page.nextCursor };
    },
    keyOf: (entry) => entry.name,
    errorText: t("tagsui.load_error"),
    sourceKey: `${store.demoMode ? "demo" : store.serverUrl}\0${query}`,
    refreshKey: `${store.editRevision}:${store.lastSyncedAt}`,
    debounceMs: query ? 120 : 0,
  });
  const { items: entries, nextCursor, loading, showLoading, error } = browser;
  const loadError = error ? t("tagsui.load_error") : null;
  const initialLoad = loading && entries.length === 0;

  const openIncluded = useCallback((tag: string) => {
    void dismissKeyboard();
    void triggerHaptic("selection");
    if (onNavigate) {
      onNavigate({
        kind: "openCollection",
        title: `#${tag}`,
        query: createCollectionQuery(
          { kind: "all" },
          { tagFilter: { include: [tag], exclude: [], rule: "and" } },
        ),
      });
      return;
    }
    storeRef.current.setSearchQuery(tagToken(tag));
    prefs.openWorkspaceSearch();
  }, [onNavigate, prefs]);

  const openExcluded = useCallback((tag: string) => {
    void dismissKeyboard();
    void triggerHaptic("selection");
    if (onNavigate) {
      onNavigate({
        kind: "openCollection",
        title: tr("searchui.without", { name: tag }),
        query: createCollectionQuery(
          { kind: "all" },
          { tagFilter: { include: [], exclude: [tag], rule: "and" } },
        ),
      });
      return;
    }
    storeRef.current.setSearchQuery(`-${tagToken(tag)}`);
    prefs.openWorkspaceSearch();
  }, [onNavigate, prefs]);

  const entriesRef = useRef(entries);
  entriesRef.current = entries;

  const reparentTag = useCallback(async (tagName: string) => {
    void dismissKeyboard();
    const s = storeRef.current;
    if (s.demoMode || s.connectionStatus !== "connected") {
      show(tr(s.demoMode ? "tagsui.reparent_requires_desktop" : "tagsui.reparent_offline"));
      return;
    }
    if (s.readOnlyMode) {
      const res = await s.setTagParent(tagName, null);
      if (res.message) show(res.message);
      return;
    }
    const hierarchy = tagHierarchyIndex(s.libraryStats.tagParents);
    const currentParent = hierarchy.parentOf(tagName);
    const currentParentLower = currentParent?.toLowerCase() ?? null;
    const rootOption = tr("tagsui.move_to_root");
    const allKnown = new Map<string, string>();
    const addCandidate = (name: string) => {
      const clean = name.trim();
      if (!clean) return;
      const lower = clean.toLowerCase();
      if (hierarchy.isDescendantOrSelf(clean, tagName)) return;
      if (currentParentLower && lower === currentParentLower) return;
      if (!allKnown.has(lower)) allKnown.set(lower, clean);
    };
    const fullPage = await s.readTagPage("", null, 10_000).catch(() => null);
    for (const entry of fullPage?.entries ?? entriesRef.current) addCandidate(entry.name);
    for (const group of s.libraryStats.tagGroups ?? []) {
      for (const name of group.tags) addCandidate(name);
    }
    for (const name of hierarchy.allNames) addCandidate(name);
    const candidates = [...allKnown.values()].sort((a, b) => a.localeCompare(b));
    const choices = currentParent ? [rootOption, ...candidates] : candidates;
    if (choices.length === 0) return;
    const picked = await choose(tr("tagsui.choose_parent_tag", { tag: tagName }), choices);
    if (!picked) return;
    const nextParent = currentParent && picked === rootOption ? null : picked;
    const result = await s.setTagParent(tagName, nextParent);
    if (result.ok) {
      void triggerHaptic("success");
      show(
        nextParent
          ? tr("tagsui.tag_moved", { tag: tagName, parent: nextParent })
          : tr("tagsui.tag_moved_to_root", { tag: tagName }),
      );
    } else if (result.message) {
      show(result.message);
    }
  }, [show]);

  const sections = useMemo(() => buildTagBrowserSections(entries), [entries]);
  const filtering = query.trim() !== "";

  const rows = useMemo<ListItem<TagBrowserRows>[]>(() => {
    if (loadError && sections.length === 0) {
      return [{ type: "error", key: "error", height: 140, data: { text: loadError } }];
    }
    if (initialLoad) {
      // Blank until the load is slow enough to deserve an indicator; never an empty state.
      return showLoading ? [{ type: "loading", key: "loading", height: 120, data: { text: t("tagsui.loading_tags") } }] : [];
    }
    if (!loading && sections.length === 0) {
      return [{ type: "empty", key: "empty", height: 120, data: { text: t(filtering ? "tagsui.no_matching_tags" : "tagsui.empty_library") } }];
    }
    const list: ListItem<TagBrowserRows>[] = [];
    for (const section of sections) {
      list.push({
        type: "heading",
        key: `h:${section.title}`,
        height: HEADING_H,
        data: { title: section.entries[0]?.group === null ? t("tagsui.ungrouped") : section.title, color: section.color, count: section.entries.length },
      });
      const treeRows = buildTagTreeRows(section.entries, tagParents, collapsed, filtering);
      for (const node of treeRows) {
        list.push({
          type: "tag",
          key: `t:${section.title}:${node.entry.name}`,
          height: ROW_H,
          data: {
            entry: node.entry,
            depth: node.depth,
            hasChildren: node.hasChildren,
            collapsed: node.collapsed,
            externalParent: node.externalParent,
            canReparent,
          },
        });
      }
    }
    if (loadError && sections.length > 0) {
      list.push({ type: "error", key: "error", height: 120, data: { text: loadError } });
    } else if (nextCursor !== null) {
      list.push({ type: "more", key: "more", height: 68, data: { loading } });
    }
    return list;
  }, [sections, initialLoad, showLoading, loading, loadError, nextCursor, filtering, tagParents, collapsed, canReparent, t]);

  const [source] = useState(() => {
    const created = new ListDataSource<TagBrowserRows>({
      isContentEqualByType: {
        heading: (a, b) => a.data.title === b.data.title && a.data.color === b.data.color && a.data.count === b.data.count,
        tag: (a, b) =>
          a.data.entry.name === b.data.entry.name &&
          a.data.entry.count === b.data.entry.count &&
          a.data.entry.color === b.data.entry.color &&
          a.data.depth === b.data.depth &&
          a.data.hasChildren === b.data.hasChildren &&
          a.data.collapsed === b.data.collapsed &&
          a.data.externalParent === b.data.externalParent &&
          a.data.canReparent === b.data.canReparent,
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

  const includeRef = useRef(openIncluded);
  includeRef.current = openIncluded;
  const excludeRef = useRef(openExcluded);
  excludeRef.current = openExcluded;
  const collapseRef = useRef(toggleCollapse);
  collapseRef.current = toggleCollapse;
  const reparentRef = useRef(reparentTag);
  reparentRef.current = reparentTag;
  const moreRef = useRef(browser.loadMore);
  moreRef.current = browser.loadMore;
  const retryRef = useRef(browser.retry);
  retryRef.current = browser.retry;

  const renderers = useMemo<ListRenderers<TagBrowserRows>>(() => ({
    heading: ({ item }) => (
      <View layout={{ height: HEADING_H, paddingHorizontal: 16, paddingTop: 10, flexDirection: "row", alignItems: "center" }}>
        {item.data.color ? (
          <View layout={{ width: 9, height: 9, marginRight: 8 }} style={{ cornerRadius: 4.5, background: item.data.color }} />
        ) : null}
        <View layout={{ flex: 1 }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>
            {item.data.title}
          </Label>
        </View>
        <Label role="meta" oneLine color={palette.text3}>
          {formatCount(item.data.count)}
        </Label>
      </View>
    ),
    tag: ({ item }) => {
      const { entry, depth, hasChildren, collapsed: isCollapsed, externalParent, canReparent: allowReparent } = item.data;
      const indent = Math.min(depth, 5) * 18;
      return (
        <View layout={{ height: ROW_H, paddingHorizontal: 16 }}>
          <View layout={{ flex: 1, flexDirection: "row", alignItems: "center", paddingLeft: indent }}>
            {hasChildren ? (
              <Tap
                label={t(isCollapsed ? "tagsui.expand_tag" : "tagsui.collapse_tag", { tag: entry.name })}
                onTap={() => collapseRef.current(entry.name)}
                layout={{ width: 32, height: 44, marginRight: 2, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name={isCollapsed ? "chevron-right" : "chevron-down"} color={palette.text3} size={14} />
              </Tap>
            ) : null}
            <Tap
              label={`${entry.name}, ${t("count.items", { count: formatCount(entry.count) })}${entry.group ? `, ${t("tagsui.in_group", { group: entry.group })}` : ""}`}
              onTap={() => includeRef.current(entry.name)}
              onLongPress={() => excludeRef.current(entry.name)}
              layout={{ flex: 1, height: ROW_H, flexDirection: "row", alignItems: "center" }}
            >
              <View layout={{ marginRight: 10 }}>
                <SvgIcon name="tag" color={palette.text2} size={17} />
              </View>
              <View layout={{ flex: 1, marginRight: 8 }}>
                <Label role="body" weight={hasChildren ? 600 : 500} oneLine color={palette.text}>
                  {entry.name}
                </Label>
                {externalParent ? (
                  <Label role="micro" oneLine color={palette.text3}>
                    {`${externalParent} ›`}
                  </Label>
                ) : null}
              </View>
              <Label role="meta" oneLine color={palette.text3}>
                {formatCount(entry.count)}
              </Label>
            </Tap>
            {allowReparent ? (
              <Tap
                label={t("tagsui.move_tag")}
                onTap={() => void reparentRef.current(entry.name)}
                layout={{ width: 40, height: 44, marginLeft: 2, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name="ellipsis" color={palette.text3} size={15} />
              </Tap>
            ) : null}
            <Tap
              label={t("tagsui.exclude_tag", { tag: entry.name })}
              onTap={() => excludeRef.current(entry.name)}
              layout={{ width: 44, height: 44, marginLeft: 2, justifyContent: "center", alignItems: "center" }}
            >
              <SvgIcon name="minus" color={palette.text3} size={15} />
            </Tap>
          </View>
          <View layout={{ height: 1, marginLeft: 27 + indent }} style={{ background: css(palette.hair) }} />
        </View>
      );
    },
    more: ({ item }) => (
      <View layout={{ height: 68, justifyContent: "center", alignItems: "center" }}>
        <GlassButton compact label={t(item.data.loading ? "tagsui.loading" : "tagsui.load_more")} onTap={() => moreRef.current()} />
      </View>
    ),
    loading: ({ item }) => (
      <View layout={{ minHeight: 120, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
        <Label role="body" align="center" color={palette.text3}>{item.data.text}</Label>
      </View>
    ),
    error: ({ item }) => (
      <View layout={{ minHeight: 120, justifyContent: "center", alignItems: "center", paddingHorizontal: 24, gap: 10 }}>
        <Label role="body" align="center" color={palette.text2}>{item.data.text}</Label>
        <GlassButton compact label={t("common.retry")} onTap={() => retryRef.current()} />
      </View>
    ),
    empty: ({ item }) => (
      <View layout={{ minHeight: 120, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
        <EmptyState title={t("filter.tags")} detail={item.data.text} />
      </View>
    ),
  }), [palette, t]);

  return (
    <View layout={{ flex: 1, paddingTop: frame.scrollTop }} style={{ background: css(palette.bg) }}>
      <View layout={{ paddingHorizontal: 16, paddingBottom: 8 }}>
        <SearchField value={query} onChange={setQuery} placeholder={t("tagsui.filter_tags_or_groups")} />
      </View>
      {entries.length === 0 ? null : (
        <View layout={{ paddingHorizontal: 16, paddingBottom: 4 }}>
          <Label role="meta" oneLine color={palette.text3}>
            {t(nextCursor !== null ? "tagsui.count_or_more" : "count.tags", { count: formatCount(entries.length) })}
          </Label>
        </View>
      )}
      <List
        dataSource={source}
        renderers={renderers}
        estimatedItemSize={ROW_H}
        contentPadding={{ bottom: keyboard > 0 ? keyboard + insets.bottom + 16 : frame.scrollBottom + 16 }}
        layout={{ flex: 1 }}
      />
      {toast}
    </View>
  );
}
