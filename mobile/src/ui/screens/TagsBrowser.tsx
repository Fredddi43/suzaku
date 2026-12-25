// All Tags Browser: sticky search bar over grouped tag sections with group color dots,
// indexed counts, tap to open filtered All Items, and secondary action to exclude a tag.

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { List, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { tr, useT } from "../../i18n/index.ts";
import { formatCount } from "../protocol.ts";
import { EmptyState, GlassButton, Label, Tap, css, useTheme } from "../kit.tsx";
import { SearchField } from "../inputs.tsx";
import { SvgIcon } from "../icons.tsx";
import { dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { useChromePrefs, useFrameInfo } from "../chrome/ChromeContext.tsx";
import { buildTagBrowserSections, createCollectionQuery, type TagBrowserSection } from "../collections/index.ts";
import { usePagedBrowser } from "./usePagedBrowser.ts";
import { tagToken } from "../search.ts";
import { usePhoenix } from "../store.tsx";
import type { TagSummaryEntry, WorkspaceIntent } from "../studioContracts.ts";

export { buildTagBrowserSections, type TagBrowserSection };

type TagBrowserRows = {
  heading: { readonly title: string; readonly color: string | null; readonly count: number };
  tag: { readonly entry: TagSummaryEntry };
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
  const storeRef = useRef(store);
  storeRef.current = store;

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

  const sections = useMemo(() => buildTagBrowserSections(entries), [entries]);

  const rows = useMemo<ListItem<TagBrowserRows>[]>(() => {
    if (loadError && sections.length === 0) {
      return [{ type: "error", key: "error", height: 140, data: { text: loadError } }];
    }
    if (initialLoad) {
      // Blank until the load is slow enough to deserve an indicator; never an empty state.
      return showLoading ? [{ type: "loading", key: "loading", height: 120, data: { text: t("tagsui.loading_tags") } }] : [];
    }
    if (!loading && sections.length === 0) {
      return [{ type: "empty", key: "empty", height: 120, data: { text: t(query.trim() ? "tagsui.no_matching_tags" : "tagsui.empty_library") } }];
    }
    const list: ListItem<TagBrowserRows>[] = [];
    for (const section of sections) {
      list.push({
        type: "heading",
        key: `h:${section.title}`,
        height: HEADING_H,
        data: { title: section.entries[0]?.group === null ? t("tagsui.ungrouped") : section.title, color: section.color, count: section.entries.length },
      });
      for (const entry of section.entries) {
        list.push({
          type: "tag",
          key: `t:${section.title}:${entry.name}`,
          height: ROW_H,
          data: { entry },
        });
      }
    }
    if (loadError && sections.length > 0) {
      list.push({ type: "error", key: "error", height: 120, data: { text: loadError } });
    } else if (nextCursor !== null) {
      list.push({ type: "more", key: "more", height: 68, data: { loading } });
    }
    return list;
  }, [sections, initialLoad, showLoading, loading, loadError, nextCursor, query, t]);

  const [source] = useState(() => {
    const created = new ListDataSource<TagBrowserRows>({
      isContentEqualByType: {
        heading: (a, b) => a.data.title === b.data.title && a.data.color === b.data.color && a.data.count === b.data.count,
        tag: (a, b) => a.data.entry.name === b.data.entry.name && a.data.entry.count === b.data.entry.count && a.data.entry.color === b.data.entry.color,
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
      const { entry } = item.data;
      return (
        <View layout={{ height: ROW_H, paddingHorizontal: 16 }}>
          <View layout={{ flex: 1, flexDirection: "row", alignItems: "center" }}>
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
                <Label role="body" weight={500} oneLine color={palette.text}>
                  {entry.name}
                </Label>
              </View>
              <Label role="meta" oneLine color={palette.text3}>
                {formatCount(entry.count)}
              </Label>
            </Tap>
            <Tap
              label={t("tagsui.exclude_tag", { tag: entry.name })}
              onTap={() => excludeRef.current(entry.name)}
              layout={{ width: 44, height: 44, marginLeft: 4, justifyContent: "center", alignItems: "center" }}
            >
              <SvgIcon name="minus" color={palette.text3} size={15} />
            </Tap>
          </View>
          <View layout={{ height: 1, marginLeft: 27 }} style={{ background: css(palette.hair) }} />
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
    </View>
  );
}
