// Native iOS Filter Sheet (Tags & Formats): single-column native modal sheet with grabber,
// Duo-safe header insets, sliding segmented control [Tags | Formats], removable active-filter
// chips with inline [Match all | Match any], and a virtualized List supporting thousands of tags
// with a three-state control for including, excluding and clearing a tag.

import { useEffect, useMemo, useRef, useState } from "react";
import { List, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { useNavigation, type StackNavigationProp } from "nitro-ui-navigation";
import { useT } from "../../i18n/index.ts";
import { browseItems, cycleTag, formatCounts, tagCounts } from "../logic.ts";
import { formatCount, type PhoenixItem } from "../protocol.ts";
import { SearchField } from "../inputs.tsx";
import { HScroll, Label, Tap, css, useTheme, useViewportWidth, withAlpha } from "../kit.tsx";
import { SvgIcon } from "../icons.tsx";
import { SlidingIndicator } from "../motion.tsx";
import { dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { useSheetDragGestures, useSheetSurfaceTransparent } from "../chrome/ContentSheet.tsx";
import { usePanelListEdge } from "../chrome/PanelScrollEdge.tsx";
import type { RootRoutes } from "../routes.ts";
import { usePhoenix } from "../store.tsx";
import { storage } from "../storage.ts";
import { buildTagTreeRows, tagHierarchyIndex } from "../tagHierarchy.ts";
import { useTagFilterSession, type WallFilters } from "./wallFilters.tsx";

type Tab = "tags" | "formats";
type RowState = "include" | "exclude" | "off";

const ROW_H = 48;

type FilterRows = {
  heading: { readonly text:string; readonly color?:string };
  tag: {
    readonly label: string;
    readonly count: number;
    readonly state: RowState;
    readonly depth: number;
    readonly hasChildren: boolean;
    readonly collapsed: boolean;
    readonly externalParent: string | null;
  };
  format: { readonly ext: string; readonly count: number; readonly selected: boolean };
  empty: { readonly text: string };
};

export interface TagFilterSheetProps {
  readonly items: readonly PhoenixItem[];
  readonly filters: WallFilters;
  readonly onClose: () => void;
  /** Provided when rendered inside ContentSheet (already bounded to AppFrame's content rect). */
  readonly sheetWidth?: number;
}

/** Modal / in-frame sheet wrapper reading the live scope & filter callbacks from TagFilterProvider. */
export function TagFilterModalScreen({ sheetWidth, onClose }: { readonly sheetWidth?: number; readonly onClose?: () => void } = {}) {
  const navigation = useNavigation<StackNavigationProp<RootRoutes>>();
  const session = useTagFilterSession();
  if (session === null) {
    return <View layout={{ flex: 1 }} />;
  }
  return <TagFilterSheet items={session.items} filters={session.filters} sheetWidth={sheetWidth} onClose={onClose ?? (() => navigation.goBack())} />;
}

export function TagFilterSheet({ items, filters, onClose, sheetWidth }: TagFilterSheetProps) {
  const t = useT();
  const { palette } = useTheme();
  const insets = useSafeAreaInsets();
  const keyboard = useKeyboardInset();
  const viewportWidth = useViewportWidth();
  const [query, setQuery] = useState("");
  const [tab, setTab] = useState<Tab>("tags");
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const { tagFilter, formats } = filters;
  const headerDrag = useSheetDragGestures();

  const store = usePhoenix();
  const tagParents = store.libraryStats.tagParents;
  const toggleCollapse = (tag: string) => {
    void triggerHaptic("selection");
    const lower = tag.toLowerCase();
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(lower)) next.delete(lower);
      else next.add(lower);
      return next;
    });
  };
  const key = "tags/recent/" + (store.demoMode?"sample":store.serverUrl);
  const [recent] = useState<string[]>(()=>{
    try { const saved=JSON.parse(storage.getString(key)??"[]");return Array.isArray(saved)?saved.filter(t=>typeof t==="string"):[]; }
    catch {return [];}
  });
  // Keep rows still until the sheet reopens, including when tapping twice to exclude.
  const history = useRef(recent);
  const remember = (tag: string) => {
    history.current = [tag, ...history.current.filter(t => t !== tag)].slice(0,8);
    storage.set(key,JSON.stringify(history.current));
  };
  const groups = useMemo(()=>{
    const map = new Map<string,{name:string;color:string}>();
    for(const group of store.libraryStats.tagGroups??[]) for(const tag of group.tags) map.set(tag.toLowerCase(),group);
    return map;
  },[store.libraryStats]);
  const tags = useMemo(() => {
    const all = tagCounts(items, tagParents);
    const known = new Set(all.map(t=>t.tag.toLowerCase()));
    for (const group of store.libraryStats.tagGroups ?? []) for (const tag of group.tags) {
      if (!known.has(tag.toLowerCase())) { all.push({tag, count:0}); known.add(tag.toLowerCase()); }
    }
    for (const name of tagHierarchyIndex(tagParents).allNames) {
      const lower = name.toLowerCase();
      if (!known.has(lower)) { all.push({ tag: name, count: 0 }); known.add(lower); }
    }
    const rank = (tag:string)=>recent.indexOf(tag) === -1 ? 10 : recent.indexOf(tag);
    const group = (tag:string)=>groups.get(tag.toLowerCase())?.name??"~";
    return all.sort((a,b)=>rank(a.tag)-rank(b.tag)||group(a.tag).localeCompare(group(b.tag))||b.count-a.count);
  }, [items,groups,recent,tagParents,store.libraryStats.tagGroups]);
  const exts = useMemo(() => formatCounts(items), [items]);
  const matchedCount = useMemo(
    () => browseItems(items, tagParents ? { ...filters.options, tagParents } : filters.options).length,
    [items, filters.options, tagParents],
  );
  const words = query.toLowerCase().split(/\s+/).filter((word) => word !== "");
  const matches = (label: string) => words.every((word) => label.toLowerCase().includes(word));

  const stateOf = (tag: string): RowState => {
    const lower = tag.toLowerCase();
    if (tagFilter.include.some((entry) => entry.toLowerCase() === lower)) return "include";
    if (tagFilter.exclude.some((entry) => entry.toLowerCase() === lower)) return "exclude";
    return "off";
  };

  const selectedCount = tagFilter.include.length + tagFilter.exclude.length + formats.length;
  const toggleInclude = (tag: string) => {
    void triggerHaptic("selection");
    if(stateOf(tag)!=="include") remember(tag);
    filters.setTagFilter(cycleTag(tagFilter, tag, "include"));
  };
  const toggleExclude = (tag: string) => {
    void triggerHaptic("selection");
    if(stateOf(tag)==="off") remember(tag);
    filters.setTagFilter(cycleTag(tagFilter, tag, "exclude"));
  };
  const toggleFormat = (ext: string) => {
    void triggerHaptic("selection");
    filters.setFormats(formats.includes(ext) ? formats.filter((entry) => entry !== ext) : [...formats, ext]);
  };
  const clearAll = () => {
    void triggerHaptic("light");
    filters.setTagFilter({ ...tagFilter, include: [], exclude: [] });
    filters.setFormats([]);
  };

  const inSheet = sheetWidth !== undefined;
  const headerWidth = inSheet ? sheetWidth : Math.min(600, Math.max(240, viewportWidth - insets.left - insets.right));
  const contentWidth = inSheet ? sheetWidth : Math.min(600, Math.max(240, viewportWidth));
  const segInnerWidth = Math.max(180, contentWidth - 32 - 8);
  const segSlotWidth = segInnerWidth / 2;

  const rows = useMemo<ListItem<FilterRows>[]>(() => {
    if (tab === "tags") {
      const filtering = words.length > 0;
      const hierarchy = tagHierarchyIndex(tagParents);
      const matchedAncestors = new Set<string>();
      if (filtering && !hierarchy.empty) {
        for (const entry of tags) {
          if (matches(entry.tag)) {
            for (const anc of hierarchy.ancestors(entry.tag)) matchedAncestors.add(anc);
          }
        }
      }
      const filtered = tags.filter((entry) => matches(entry.tag) || matchedAncestors.has(entry.tag.toLowerCase()));
      if (filtered.length === 0) {
        return [{ type: "empty", key: "empty", height: 96, data: { text: t(query.trim() === "" ? "tagsui.no_tags_in_view" : "tagsui.no_matching_tags") } }];
      }
      const sections=new Map<string,typeof filtered>();
      for (const entry of filtered) {
        const group=groups.get(entry.tag.toLowerCase())?.name;
        const section=recent.includes(entry.tag)?"recent":group===undefined?"other":"group:"+group;
        const entries=sections.get(section)??[];
        entries.push(entry);
        sections.set(section,entries);
      }
      const lines:ListItem<FilterRows>[]=[];
      for(const [section,entries] of sections) {
        const group=section.startsWith("group:")?groups.get(entries[0]!.tag.toLowerCase()):undefined;
        const text=group?.name??t(section==="recent"?"tagsui.recent_tags":"tagsui.other_tags");
        lines.push({type:"heading", key:"h:"+section, height:44, data:{text, color:group?.color}});
        if (section === "recent") {
          for(const entry of entries) {
            lines.push({
              type:"tag",
              key:"t:"+entry.tag,
              height:ROW_H,
              data:{
                label:entry.tag,
                count:entry.count,
                state:stateOf(entry.tag),
                depth:0,
                hasChildren:false,
                collapsed:false,
                externalParent:hierarchy.parentOf(entry.tag),
              },
            });
          }
        } else {
          const treeRows = buildTagTreeRows(
            entries.map((entry) => ({ ...entry, name: entry.tag })),
            tagParents,
            collapsed,
            filtering,
          );
          for (const node of treeRows) {
            lines.push({
              type:"tag",
              key:"t:"+node.entry.tag,
              height:ROW_H,
              data:{
                label:node.entry.tag,
                count:node.entry.count,
                state:stateOf(node.entry.tag),
                depth:node.depth,
                hasChildren:node.hasChildren,
                collapsed:node.collapsed,
                externalParent:node.externalParent,
              },
            });
          }
        }
      }
      return lines;
    }
    const filtered = exts.filter((entry) => matches(entry.ext));
    if (filtered.length === 0) {
      return [{ type: "empty", key: "empty", height: 96, data: { text: t("tagsui.no_matching_formats") } }];
    }
    return filtered.map((entry) => ({
      type: "format" as const,
      key: `f:${entry.ext}`,
      height: ROW_H,
      data: { ext: entry.ext, count: entry.count, selected: formats.includes(entry.ext) },
    }));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [tab, tags, exts, query, tagFilter, formats, tagParents, collapsed, t]);

  const [source] = useState(() => {
    const created = new ListDataSource<FilterRows>({
      isContentEqualByType: {
        tag: (a, b) =>
          a.data.label === b.data.label &&
          a.data.count === b.data.count &&
          a.data.state === b.data.state &&
          a.data.depth === b.data.depth &&
          a.data.hasChildren === b.data.hasChildren &&
          a.data.collapsed === b.data.collapsed &&
          a.data.externalParent === b.data.externalParent,
        format: (a, b) => a.data.ext === b.data.ext && a.data.count === b.data.count && a.data.selected === b.data.selected,
        heading:(a,b)=>a.data.text===b.data.text && a.data.color===b.data.color,
        empty: (a, b) => a.data.text === b.data.text,
      },
    });
    created.replaceData(rows);
    return created;
  });
  useEffect(() => { source.replaceData(rows); }, [source, rows]);

  const renderers = useMemo<ListRenderers<FilterRows>>(() => ({
    heading:({item})=><View layout={{height:44,flexDirection:"row",alignItems:"center",paddingHorizontal:16,paddingTop:8}}>
      {item.data.color ? <View layout={{width:9,height:9,marginRight:8}} style={{cornerRadius:5,background:item.data.color}}/> : null}
      <Label role="body" weight={600} oneLine color={palette.text}>{item.data.text}</Label>
    </View>,
    tag: ({ item }) => {
      const { label, count, state, depth, hasChildren, collapsed: isCollapsed, externalParent } = item.data;
      const group = groups.get(label.toLowerCase());
      const included = state === "include";
      const excluded = state === "exclude";
      const tint = excluded ? palette.text2 : palette.accent;
      const indent = Math.min(depth, 5) * 18;
      return (
        <View layout={{ height: ROW_H, paddingHorizontal: 16 }}>
          <View layout={{ flex: 1, flexDirection: "row", alignItems: "center", paddingLeft: indent }}>
            {hasChildren ? (
              <Tap
                label={t(isCollapsed ? "tagsui.expand_tag" : "tagsui.collapse_tag", { tag: label })}
                onTap={() => toggleCollapse(label)}
                layout={{ width: 32, height: 44, marginRight: 2, justifyContent: "center", alignItems: "center" }}
              >
                <SvgIcon name={isCollapsed ? "chevron-right" : "chevron-down"} color={palette.text3} size={14} />
              </Tap>
            ) : null}
            <Tap
              label={[label, group?.name, count, included ? t("tagsui.included") : excluded ? t("tagsui.excluded") : undefined].filter((part) => part !== undefined).join(", ")}
              onTap={() => state==="off"?toggleInclude(label):toggleExclude(label)}
              onLongPress={()=>toggleExclude(label)}
              layout={{ flex: 1, height: ROW_H, flexDirection: "row", alignItems: "center" }}
            >
              <View
                layout={{ width: 24, height: 24, marginRight: 12, justifyContent: "center", alignItems: "center", borderWidth: state === "off" ? 1.5 : 0 }}
                style={{
                  cornerRadius: 6,
                  background: state === "off" ? undefined : css(tint),
                  borderColor: css(withAlpha(palette.text3, 0.55)),
                }}
              >
                {included ? <SvgIcon name="check" color={palette.onAccent} size={14} /> : null}
                {excluded ? <SvgIcon name="minus" color={palette.bg} size={14} /> : null}
              </View>
              <View layout={{ flex: 1, marginRight: 8 }}>
                <Label role="body" weight={state === "off" ? (hasChildren ? 600 : 400) : 600} oneLine color={state === "off" ? palette.text : tint}>
                  {label}
                </Label>
                {group && recent.includes(label) ? <View layout={{flexDirection:"row",alignItems:"center"}}>
                  <View layout={{width:7,height:7,marginRight:5}} style={{cornerRadius:4,background:group.color}}/>
                  <Label role="micro" oneLine color={palette.text2}>{group.name}</Label>
                </View> : externalParent ? <Label role="micro" oneLine color={palette.text3}>{`${externalParent} ›`}</Label> : null}
              </View>
              <Label role="meta" oneLine color={palette.text3}>
                {formatCount(count)}
              </Label>
            </Tap>
          </View>
          <View layout={{ height: 1, marginLeft: 36 + indent }} style={{ background: css(palette.hair) }} />
        </View>
      );
    },
    format: ({ item }) => {
      const { ext, count, selected } = item.data;
      return (
        <View layout={{ height: ROW_H, paddingHorizontal: 16 }}>
          <Tap
            onTap={() => toggleFormat(ext)}
            layout={{ flex: 1, flexDirection: "row", alignItems: "center" }}
          >
            <View
              layout={{ width: 24, height: 24, marginRight: 12, justifyContent: "center", alignItems: "center", borderWidth: selected ? 0 : 1.5 }}
              style={{
                cornerRadius: 6,
                background: selected ? css(palette.accent) : undefined,
                borderColor: css(withAlpha(palette.text3, 0.55)),
              }}
            >
              {selected ? <SvgIcon name="check" color={palette.onAccent} size={14} /> : null}
            </View>
            <View layout={{ flex: 1, marginRight: 8 }}>
              <Label role="body" weight={selected ? 600 : 500} oneLine color={selected ? palette.accent : palette.text}>
                {ext.toUpperCase()}
              </Label>
            </View>
            <Label role="meta" oneLine color={palette.text3}>
              {formatCount(count)}
            </Label>
          </Tap>
          <View layout={{ height: 1, marginLeft: 36 }} style={{ background: css(palette.hair) }} />
        </View>
      );
    },
    empty: ({ item }) => (
      <View layout={{ height: 96, justifyContent: "center", alignItems: "center", paddingHorizontal: 24 }}>
        <Label role="meta" align="center" color={palette.text3}>
          {item.data.text}
        </Label>
      </View>
    ),
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }), [palette, tagFilter, formats, groups, recent, filters, t]);

  const glassSheet = useSheetSurfaceTransparent(inSheet);
  const listPaddingBottom = keyboard > 0 ? 16 : Math.max(24, insets.bottom + 12);
  const listContentHeight = useMemo(
    () => 4 + listPaddingBottom + rows.reduce((sum, row) => sum + (row.height ?? ROW_H), 0),
    [rows, listPaddingBottom],
  );
  const listEdge = usePanelListEdge(listContentHeight);
  return (
    <View layout={{ flex: 1, paddingTop: inSheet ? 0 : Math.max(insets.top + 8, 18) }} style={{ background: glassSheet ? "transparent" : css(palette.bg) }}>
      {/* Header */}
      <View
        layout={{ alignItems: "center", paddingLeft: inSheet ? 0 : insets.left, paddingRight: inSheet ? 0 : insets.right }}
        gestureRecognizers={inSheet ? headerDrag : undefined}
      >
        <View layout={{ width: headerWidth, flexDirection: "row", alignItems: "center", paddingHorizontal: 16, minHeight: 52, paddingVertical: 4 }}>
          <View layout={{ flex: 1, marginRight: 8 }}>
            <Label role="title" oneLine color={palette.text}>
              {t("tagsui.tags_and_formats")}
            </Label>
            <Label role="meta" oneLine color={palette.text3}>
              {selectedCount > 0 ? t("tagsui.matched_of_files", { matched: formatCount(matchedCount), count: formatCount(items.length) }) : !store.demoMode ? t("tagsui.in_recent_files", { count: formatCount(items.length) }) : `${t("count.tags", { count: formatCount(tags.length) })} · ${t("tagsui.count_formats", { count: formatCount(exts.length) })}`}
            </Label>
          </View>
          {selectedCount > 0 ? (
            <Tap
              pulse
              onTap={clearAll}
              layout={{ height: 44, paddingHorizontal: 14, marginRight: 8, justifyContent: "center" }}
              style={{ cornerRadius: 18, background: css(palette.ctl) }}
            >
              <Label role="meta" weight={600} oneLine color={palette.text2}>
                {t("searchui.clear")}
              </Label>
            </Tap>
          ) : null}
          <Tap
            pulse
            haptic="light"
            label={t("common.done")}
            onTap={() => {
              void dismissKeyboard();
              onClose();
            }}
            layout={{ minWidth: 52, height: 44, justifyContent: "center", alignItems: "center" }}
          >
            <Label role="body" weight={600} color={palette.accent}>{t("common.done")}</Label>
          </Tap>
        </View>
      </View>

      <View layout={{ flex: 1, width: contentWidth, alignSelf: "center" }}>

        {/* Search bar + keyboard dismiss */}
        <View layout={{ flexDirection: "row", alignItems: "center", paddingHorizontal: 16, marginTop: 6 }}>
          <View layout={{ flex: 1 }}>
            <SearchField embedded={glassSheet} value={query} onChange={setQuery} placeholder={t(tab === "tags" ? "tagsui.filter_tags" : "tagsui.filter_formats")} />
          </View>
          {keyboard > 0 ? (
            <Tap
              pulse
              haptic="selection"
              onTap={() => void dismissKeyboard()}
              layout={{ width: 40, height: 44, marginLeft: 8, justifyContent: "center", alignItems: "center" }}
              style={{ cornerRadius: 14, background: css(palette.ctl) }}
            >
              <SvgIcon name="chevron-down" color={palette.text2} size={18} />
            </Tap>
          ) : null}
        </View>

        {/* Sliding Segmented Control: Tags | Formats (concentric outer 26 / inner 22) */}
        <View layout={{ paddingHorizontal: 16, marginTop: 12 }}>
          <View
            layout={{ height: 52, padding: 4, flexDirection: "row", alignItems: "center" }}
            style={{ cornerRadius: 26, background: css(palette.ctl) }}
          >
            <SlidingIndicator
              index={tab === "tags" ? 0 : 1}
              step={segSlotWidth}
              axis="x"
              width={segSlotWidth}
              height={44}
              cornerRadius={22}
              background={css(palette.panel)}
              insetX={4}
              insetY={4}
            />
            <Tap
              onTap={() => { void triggerHaptic("selection"); if (tab !== "tags") { setTab("tags"); setQuery(""); } }}
              layout={{ flex: 1, height: 44, justifyContent: "center", alignItems: "center" }}
            >
              <Label role="meta" weight={tab === "tags" ? 600 : 500} oneLine color={tab === "tags" ? palette.text : palette.text2}>
                {t("tagsui.tab_tags", { count: formatCount(tags.length) })}
              </Label>
            </Tap>
            <Tap
              onTap={() => { void triggerHaptic("selection"); if (tab !== "formats") { setTab("formats"); setQuery(""); } }}
              layout={{ flex: 1, height: 44, justifyContent: "center", alignItems: "center" }}
            >
              <Label role="meta" weight={tab === "formats" ? 600 : 500} oneLine color={tab === "formats" ? palette.text : palette.text2}>
                {t("tagsui.tab_formats", { count: formatCount(exts.length) })}
              </Label>
            </Tap>
          </View>
        </View>

        {/* Active filters tray + inline Match All/Any when >= 2 included tags */}
        {selectedCount > 0 && keyboard === 0 ? (
          <View layout={{ marginTop: 10 }}>
            <HScroll paddingHorizontal={16}>
              {tagFilter.include.length >= 2 ? (
                <Tap
                  pulse
                  haptic="selection"
                  onTap={() => filters.setTagFilter({ ...tagFilter, rule: tagFilter.rule === "and" ? "or" : "and" })}
                  layout={{ height: 44, paddingHorizontal: 14, marginRight: 6, justifyContent: "center", flexShrink: 0, borderWidth: 1 }}
                  style={{ cornerRadius: 22, background: css(palette.row), borderColor: css(palette.hair) }}
                >
                  <Label role="meta" weight={600} oneLine color={palette.text2}>
                    {t(tagFilter.rule === "and" ? "tagsui.match_all" : "tagsui.match_any")}
                  </Label>
                </Tap>
              ) : null}
              {tagFilter.include.map((tag) => (
                <Tap
                  key={`inc:${tag}`}
                  pulse
                  onTap={() => toggleInclude(tag)}
                  layout={{ height: 44, paddingHorizontal: 12, marginRight: 6, flexDirection: "row", alignItems: "center", flexShrink: 0 }}
                  style={{ cornerRadius: 22, background: css(palette.accentFill) }}
                >
                  <SvgIcon name="check" color={palette.onAccent} size={12} />
                  <View layout={{ marginLeft: 5 }}>
                    <Label role="meta" weight={600} oneLine color={palette.onAccent}>
                      {tag}
                    </Label>
                  </View>
                </Tap>
              ))}
              {tagFilter.exclude.map((tag) => (
                <Tap
                  key={`exc:${tag}`}
                  pulse
                  onTap={() => toggleExclude(tag)}
                  layout={{ height: 44, paddingHorizontal: 12, marginRight: 6, flexDirection: "row", alignItems: "center", flexShrink: 0, borderWidth: 1 }}
                  style={{ cornerRadius: 22, background: css(withAlpha(palette.text2, 0.14)), borderColor: css(withAlpha(palette.text2, 0.5)) }}
                >
                  <SvgIcon name="minus" color={palette.text2} size={12} />
                  <View layout={{ marginLeft: 5 }}>
                    <Label role="meta" weight={600} oneLine color={palette.text2}>
                      {tag}
                    </Label>
                  </View>
                </Tap>
              ))}
              {formats.map((ext) => (
                <Tap
                  key={`fmt:${ext}`}
                  pulse
                  onTap={() => toggleFormat(ext)}
                  layout={{ height: 44, paddingHorizontal: 12, marginRight: 6, flexDirection: "row", alignItems: "center", flexShrink: 0 }}
                  style={{ cornerRadius: 22, background: css(palette.accentSoft) }}
                >
                  <Label role="meta" weight={600} oneLine color={palette.accent}>
                    {ext.toUpperCase()}
                  </Label>
                </Tap>
              ))}
            </HScroll>
          </View>
        ) : null}

        {/* Virtualized rows — lift viewport bottom above the keyboard so matches remain visible while typing */}
        <View ref={listEdge.containerRef} layout={{ flex: 1, marginTop: 8, marginBottom: keyboard > 0 ? keyboard + insets.bottom : 0 }}>
          <List
            dataSource={source}
            renderers={renderers}
            onScroll={listEdge.onScroll}
            layout={{ flex: 1 }}
            estimatedItemSize={ROW_H}
            contentPadding={{ top: 4, bottom: listPaddingBottom }}
          />
        </View>
      </View>
    </View>
  );
}
