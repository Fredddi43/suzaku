import { tr, useLocale, useT } from "../../i18n/index.ts";
import { mediaPath } from "../api.ts";
import { choose, previewThumbnail } from "../nativeBridge.ts";
import {matchingChoices,matchingMenu,matchingLabel,editMatches, supportsBatch, type Scope} from "../batch.ts";
import {Menu,useTools} from "./ToolSheet.tsx";
// Recycling media wall on a native `List`. The list is single-column, so every display mode
// is expressed as rows with an EXPLICIT numeric pixel height (NitroUI's List collapses
// aspectRatio-only items to 0pt): justified rows, uniform cards, masonry bands or list rows.
// The row math lives in `gridLayout.ts` so tests cover the exact numbers.

import type { ArchivePage } from "./useArchive.ts";
import { Peek } from "./Peek.tsx";
import { Timeline } from "./Timeline.tsx";
import { mediaActions, previewLoop, supportsMenus, presentShareSheet, configureButton, setPinchHandler } from "../nativeBridge.ts";
import { useLayoutEffect, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { GestureRecognizerState, PanGestureRecognizer, List, View, ListDataSource, useKeyboardInset, useSafeAreaInsets, type ViewRef, type ListItem, type ListRenderers } from "nitro-ui-renderer";
import { formatCount, type PhoenixItem } from "../protocol.ts";
import type { RGBA } from "../../theme.ts";
import { columnsAfterPinch, isFavourite } from "../logic.ts";
import {
  GAP, LIST_ROW_HEIGHT, UNIFORM_GAP, UNIFORM_PAD, UNIFORM_ROW_GAP, monthSections, headerSlotHeight, itemMetaText, resolveColumns,
  type JustifiedRow, type ListRow, type MasonryRow, type UniformRow,
} from "../gridLayout.ts";
import { dateMapSignature, rowItems, sameRow, selectedRowIds, type CardFlags, type RowData } from "../gridDiff.ts";
import { computePrefetchItemIds, GridPrefetcher, indexWallRowOffsets, type ScrollDirection } from "../gridPrefetch.ts";
import { GlassButton, Label, LiquidGlassBar, Tap, Thumb, css, darkroomPalette, formatDuration, useGestures, useTheme, useToast, useUndoToast, useViewportHeight, useViewportWidth } from "../kit.tsx";
import { SvgIcon, type IconName } from "../icons.tsx";
import { AnimatedPresence, isReduceMotion, runSpring } from "../motion.tsx";
import { dismissKeyboard, triggerHaptic } from "../nativeBridge.ts";
import { usePhoenixCore } from "../store.tsx";
import { useDismissOnNavigate, useFrameUndo } from "../chrome/ChromeContext.tsx";

type Rows = {
  row: RowData;
  header: { readonly node: ReactNode; readonly sig?: string };
  empty: { readonly text: string; readonly hasClear: boolean; readonly retry: boolean };
  more: { readonly failed: boolean; readonly loading: boolean; readonly shown: number; readonly total: number; readonly hasMore: boolean };
};

interface CellActions {
  preview:(item:PhoenixItem,host:ViewRef,current:()=>boolean)=>void;
  custom:(item:PhoenixItem,name:string)=>void;
  sweep:(index:number,dx:number,start:boolean)=>void;
  readonly onTap: (item: PhoenixItem, index: number) => void;
  readonly onLongPress: (item: PhoenixItem) => void;
}

interface CellProps {
  readonly item: PhoenixItem;
  readonly index: number;
  readonly layout: { readonly flex?: number; readonly width?: number; readonly height: number; readonly marginLeft: number; readonly marginBottom?: number };
  /** Thumbnail frame height. */
  readonly thumbHeight: number;
  /** Approximate tile width in points (suppresses secondary overlays below 96pt). */
  readonly tileWidth?: number;
  readonly aspect?: number;
  readonly contain?: boolean;
  readonly cornerRadius?: number;
  readonly selecting: boolean;
  readonly selected: boolean;
  readonly badges: boolean;
  readonly showExtension?: boolean;
  readonly actions: CellActions;
  readonly children?: ReactNode;
}

const BADGE_BG = "rgba(0, 0, 0, 0.68)";
const BADGE_INK: RGBA = { r: 255, g: 255, b: 255, a: 1 };

function Cell({ item, index, layout, thumbHeight, tileWidth = 120, aspect, contain = false, cornerRadius = 6, selecting, selected, badges, showExtension = false, actions, children }: CellProps) {
  const t = useT();
  const { palette } = useTheme();
  const taps = useGestures(() => {
    actions.onTap(item,index);
  }, supportsMenus()?undefined:()=>actions.onLongPress(item));
  const ref=useRef<ViewRef>(null);
  const name=[item.name,item.ext.toUpperCase(),item.star?t("grid.stars",{count:item.star}):"",item.favourite?t("grid.is_favorite"):"",item.durationMs?t("grid.seconds",{count:Math.round(item.durationMs/1000)}):""].filter(Boolean).join(", ");
  useLayoutEffect(()=>configureButton(ref.current,name,selected),[name,selected]);
  useLayoutEffect(()=>{
    const host=ref.current;
    if(!host)return;
    let active = true;
    mediaActions(host,selecting?undefined:action=>{
      if (action==="Preview") actions.preview(item,host,()=>active);
      else if (action==="Open") actions.onTap(item,index);
      else actions.custom(item,action);
    },item.favourite);
    return ()=>{active=false;mediaActions(host);};
  // `t` changes with the language, which renames the native accessibility actions.
  },[item,index,actions,selecting,t]);
  const gestures=useMemo(()=>{
    if(!selecting)return taps;
    const drag=new PanGestureRecognizer();
    drag.maximumNumberOfTouches=1;
    drag.gestureRecognizerShouldBegin=(g,v)=>Math.abs(g.velocity(v).x)>Math.abs(g.velocity(v).y);
    drag.onPan=(g,v)=>actions.sweep(index,g.translation(v).x,g.state===GestureRecognizerState.Began);
    return [...taps,drag];
  },[index,taps,selecting,actions]);

  const narrow = tileWidth < 96;
  const favourite = isFavourite(item);
  const duration = item.kind === "video" ? formatDuration(item.durationMs) : "";
  // Priority lower-left media badge: play+duration > GIF > enabled extension.
  const isVideoBadge = item.kind === "video" && badges;
  let mediaBadge = "";
  if (isVideoBadge) {
    mediaBadge = narrow ? "" : duration || t("grid.video_badge");
  } else if (item.kind === "animated_image" && badges) {
    mediaBadge = "GIF";
  } else if (showExtension && item.ext) {
    mediaBadge = item.ext.toUpperCase().slice(0, 5);
  }
  const hasMediaBadge = isVideoBadge || mediaBadge !== "";
  // Priority upper-right status badge: selection supersedes favorite, which supersedes rating.
  const showFavBadge = !selecting && badges && favourite && (!narrow || !hasMediaBadge);
  const showRatingBadge = !selecting && badges && !favourite && item.star > 0 && !narrow;

  return (
    <View ref={ref} layout={layout} gestureRecognizers={gestures}>
      <View
        layout={{ width: "100%", height: thumbHeight, overflow: "hidden", borderWidth: selected ? 2 : 0 }}
        style={{ cornerRadius, cornerCurve: "continuous", borderColor: selected ? css(palette.accent) : "transparent" }}
      >
        <Thumb item={item} aspect={aspect} height={thumbHeight} contain={contain} cornerRadius={cornerRadius} marks={false} badges={false} selecting={false} selected={false} />
        {hasMediaBadge ? (
          <View
            isUserInteractionEnabled={false}
            layout={{ position: "absolute", left: 5, bottom: 5, height: 20, paddingHorizontal: 5, flexDirection: "row", alignItems: "center", gap: 3 }}
            style={{ cornerRadius: 5, background: BADGE_BG }}
          >
            {isVideoBadge ? <SvgIcon name="play" color={BADGE_INK} size={10} /> : null}
            {mediaBadge !== "" ? (
              <Label role="meta" weight={600} oneLine color={BADGE_INK}>
                {mediaBadge}
              </Label>
            ) : null}
          </View>
        ) : null}
        {showFavBadge ? (
          <View
            isUserInteractionEnabled={false}
            layout={{ position: "absolute", right: 5, top: 5, width: 20, height: 20, justifyContent: "center", alignItems: "center" }}
            style={{ cornerRadius: 5, background: BADGE_BG }}
          >
            <SvgIcon name="heart" color={darkroomPalette.heart} size={11} />
          </View>
        ) : null}
        {showRatingBadge ? (
          <View
            isUserInteractionEnabled={false}
            layout={{ position: "absolute", right: 5, top: 5, height: 20, paddingHorizontal: 5, flexDirection: "row", alignItems: "center", gap: 3 }}
            style={{ cornerRadius: 5, background: BADGE_BG }}
          >
            <SvgIcon name="star-filled" color={darkroomPalette.star} size={10} />
            <Label role="meta" weight={600} oneLine color={BADGE_INK}>
              {String(item.star)}
            </Label>
          </View>
        ) : null}
        {selected ? (
          <View isUserInteractionEnabled={false} layout={{ position: "absolute", top: 0, right: 0, bottom: 0, left: 0 }} style={{ background: "rgba(0, 0, 0, 0.18)" }} />
        ) : null}
        {selecting ? (
          <View
            isUserInteractionEnabled={false}
            layout={{ position: "absolute", right: 6, top: 6, width: 24, height: 24, justifyContent: "center", alignItems: "center", borderWidth: 2 }}
            style={{
              cornerRadius: 12,
              borderColor: "rgba(255, 255, 255, 0.95)",
              background: selected ? css(palette.accentFill) : "rgba(7, 9, 14, 0.48)",
            }}
          >
            {selected ? <SvgIcon name="check" color={palette.onAccent} size={14} /> : <View />}
          </View>
        ) : null}
      </View>
      {children}
    </View>
  );
}

function JustifiedRowView({ row, data, actions }: { readonly row: JustifiedRow; readonly data: RowData; readonly actions: CellActions }) {
  const average = row.aspects.length === 0 ? 1 : row.aspects.reduce((sum, value) => sum + value, 0) / row.aspects.length;
  return (
    <View layout={{ flexDirection: "row", height: row.height, paddingBottom: GAP, paddingHorizontal: 16, alignItems: "flex-start" }}>
      {row.items.map((item, i) => {
        const aspect = row.aspects[i] ?? average;
        const approxW = Math.round(row.cellHeight * aspect);
        return (
          <Cell
            key={item.id}
            item={item}
            index={row.start + i}
            layout={{ flex: aspect, height: row.cellHeight + row.captionHeight, marginLeft: i === 0 ? 0 : GAP }}
            thumbHeight={row.cellHeight}
            tileWidth={approxW}
            aspect={aspect}
            selecting={data.selecting}
            selected={data.selected.includes(item.id)}
            badges={data.flags.showBadges}
            showExtension={data.flags.showExtension}
            actions={actions}
          >
            {row.captionHeight > 0 ? <Caption item={item} flags={data.flags} /> : null}
          </Cell>
        );
      })}
      {row.missing > 0 ? <View layout={{ flex: row.missing * average, height: row.cellHeight + row.captionHeight, marginLeft: GAP }} /> : null}
    </View>
  );
}

function Caption({ item, flags }: { readonly item: PhoenixItem; readonly flags: CardFlags }) {
  const { palette } = useTheme();
  const name = item.ext === "" || item.name.toLowerCase().endsWith(`.${item.ext.toLowerCase()}`) ? item.name : `${item.name}.${item.ext}`;
  return (
    <View layout={{ paddingTop: 6, paddingHorizontal: 2 }}>
      {flags.showFilenames ? (
        <View layout={{ height: 18 }}>
          <Label role="meta" weight={500} oneLine color={palette.text}>
            {name}
          </Label>
        </View>
      ) : null}
      {flags.showMetadata ? (
        <View layout={{ height: 18 }}>
          <Label role="meta" oneLine color={palette.text3}>
            {itemMetaText(item)}
          </Label>
        </View>
      ) : null}
    </View>
  );
}

function UniformRowView({ row, data, actions }: { readonly row: UniformRow; readonly data: RowData; readonly actions: CellActions }) {
  return (
    <View layout={{ flexDirection: "row", height: row.height, paddingBottom: UNIFORM_ROW_GAP, paddingHorizontal: UNIFORM_PAD, alignItems: "flex-start" }}>
      {row.items.map((item, i) => {
        const w = row.cellWidths[i] ?? row.cellWidth;
        return (
          <Cell
            key={item.id}
            item={item}
            index={row.start + i}
            layout={{ width: w, height: row.cellHeight + row.captionHeight, marginLeft: i === 0 ? 0 : UNIFORM_GAP }}
            thumbHeight={row.cellHeight}
            tileWidth={w}
            cornerRadius={6}
            contain={data.flags.fit}
            selecting={data.selecting}
            selected={data.selected.includes(item.id)}
            badges={data.flags.showBadges}
            showExtension={data.flags.showExtension}
            actions={actions}
          >
            {row.captionHeight > 0 ? <Caption item={item} flags={data.flags} /> : null}
          </Cell>
        );
      })}
    </View>
  );
}

function MasonryRowView({ row, data, actions }: { readonly row: MasonryRow; readonly data: RowData; readonly actions: CellActions }) {
  return (
    <View layout={{ flexDirection: "row", height: row.height, paddingHorizontal: 16, alignItems: "flex-start" }}>
      {row.columns.map((column, c) => (
        <View key={c} layout={{ width: row.cellWidth, height: row.bandHeight, marginLeft: c === 0 ? 0 : GAP }}>
          {column.map((cell) => (
            <Cell
              key={cell.item.id}
              item={cell.item}
              index={cell.index}
              layout={{ width: row.cellWidth, height: cell.height, marginBottom: GAP, marginLeft: 0 }}
              thumbHeight={cell.thumbHeight}
              tileWidth={row.cellWidth}
              selecting={data.selecting}
              selected={data.selected.includes(cell.item.id)}
              badges={data.flags.showBadges}
              showExtension={data.flags.showExtension}
              actions={actions}
            >
              {cell.captionHeight > 0 ? <Caption item={cell.item} flags={data.flags} /> : null}
            </Cell>
          ))}
        </View>
      ))}
    </View>
  );
}

function ListRowView({ row, data, actions }: { readonly row: ListRow; readonly data: RowData; readonly actions: CellActions }) {
  const t = useT();
  const { locale } = useLocale();
  const { palette } = useTheme();
  const item = row.item;
  const ref=useRef<ViewRef>(null);
  useLayoutEffect(()=>{
    const host=ref.current;
    if(!host || data.selecting)return;
    mediaActions(host,action=>{
      if (action==="Open") actions.onTap(item,row.start);
      else if (action!=="Preview") actions.custom(item,action);
    },item.favourite);
    return ()=>mediaActions(host);
  },[item,row.start,actions,data.selecting,t]);
  const gestures = useGestures(() => actions.onTap(item, row.start), supportsMenus()?undefined:()=>actions.onLongPress(item));
  const selected = data.selected.includes(item.id);
  const ext = item.ext === "" ? t("grid.file_badge") : item.ext.toUpperCase().slice(0, 5);
  const time = item.createdAt ?? item.modifiedAt;
  const wideRow = data.flags.paneWidth >= 560;
  const dateText = time ? new Date(time).toLocaleDateString(locale, { year: "numeric", month: "short", day: "numeric" }) : "";
  const metaParts = [itemMetaText(item), wideRow ? dateText : "", wideRow ? data.folder : ""].filter(Boolean);
  const detail = metaParts.join(" · ");
  return (
    <View ref={ref} layout={{ height: LIST_ROW_HEIGHT, paddingLeft: 16, paddingRight: 16, flexDirection: "row", alignItems: "center" }} style={{ background: selected ? css(palette.accentSoft) : undefined }} gestureRecognizers={gestures}>
      <View layout={{ width: 52, height: 52, flexShrink: 0 }}>
        <Thumb item={item} height={52} cornerRadius={6} badges={false} selecting={data.selecting} selected={selected} />
      </View>
      <View layout={{ flex: 1, marginLeft: 12, marginRight: 8 }}>
        <Label role="body" weight={500} oneLine color={palette.text}>
          {item.name}
        </Label>
        <Label role="meta" oneLine color={palette.text3} marginTop={2}>
          {detail || dateText}
        </Label>
      </View>
      <View layout={{ alignItems: "flex-end", flexShrink: 0 }}>
        <View layout={{ paddingHorizontal: 7, height: 20, justifyContent: "center" }} style={{ cornerRadius: 4, background: css(palette.ctlStrong) }}>
          <Label role="meta" weight={600} oneLine color={palette.text2}>
            {ext}
          </Label>
        </View>
        <View layout={{ flexDirection: "row", alignItems: "center", marginTop: 4, height: 18 }}>
          {item.star > 0 ? (
            <Label role="meta" oneLine color={palette.star}>
              {`★ ${item.star}`}
            </Label>
          ) : null}
          {isFavourite(item) ? (
            <View layout={{ marginLeft: item.star > 0 ? 6 : 0 }}>
              <SvgIcon name="heart" color={palette.heart} size={12} />
            </View>
          ) : null}
          {data.offline ? (
            <View layout={{ marginLeft: item.star > 0 || isFavourite(item) ? 6 : 0 }}>
              <Label role="meta" oneLine color={palette.online}>
                ✓
              </Label>
            </View>
          ) : null}
        </View>
      </View>
      <View layout={{ position: "absolute", left: 80, right: 16, bottom: 0, height: 1 }} style={{ background: css(palette.hair) }} />
    </View>
  );
}

function WallRowView({ data, actions }: { readonly data: RowData; readonly actions: CellActions }) {
  const row = data.row;
  switch (row.kind) {
    case "justified": return <JustifiedRowView row={row} data={data} actions={actions} />;
    case "uniform": return <UniformRowView row={row} data={data} actions={actions} />;
    case "masonry": return <MasonryRowView row={row} data={data} actions={actions} />;
    case "list": return <ListRowView row={row} data={data} actions={actions} />;
  }
}

function MoreFooter({ data, scrolled, load }: {
  readonly data: Rows["more"];
  readonly scrolled: { readonly current: boolean };
  readonly load: { readonly current: () => void };
}) {
  const t = useT();
  const { palette } = useTheme();
  // Infinite scroll: reaching this row after the user scrolled fetches the next page.
  useEffect(() => {
    if (scrolled.current && data.hasMore && !data.loading && !data.failed) load.current();
  }, [data.shown]);
  return (
    <View layout={{ height: 96, paddingVertical: 12, paddingHorizontal: 16, alignItems: "center" }}>
      <Label role="meta" oneLine color={palette.text3}>
        {data.total > data.shown ? t("count.of_total", { current: formatCount(data.shown), total: formatCount(data.total) }) : t("count.items", { count: formatCount(data.shown) })}
      </Label>
      <View layout={{ height: 8 }} />
      {data.hasMore || data.failed ? <GlassButton compact label={t(data.loading ? "grid.loading" : data.failed ? "grid.try_again" : "grid.load_more")} onTap={() => load.current()} /> : null}
    </View>
  );
}

/* ---------------------------------------------------------------------------------------
 * Batch bar
 * ------------------------------------------------------------------------------------- */



function BarIcon({ icon, label, caption = label, color, disabled, onTap, haptic = "selection" }: {
  readonly icon: IconName;
  readonly label: string;
  /** Short text under the icon (defaults to `label`). */
  readonly caption?: string;
  readonly color: RGBA;
  readonly disabled: boolean;
  readonly onTap: () => void;
  readonly haptic?: "selection" | "success" | "light";
}) {
  return (
    <Tap
      label={label}
      disabled={disabled}
      haptic={haptic}
      onTap={onTap}
      layout={{ flex: 1, minHeight: 48, justifyContent: "center", alignItems: "center" }}
      style={{ opacity: disabled ? 0.46 : 1 }}
    >
      <SvgIcon name={icon} color={color} size={19} />
      <Label role="micro" marginTop={4} oneLine weight={500} color={color}>{caption}</Label>
    </Tap>
  );
}

/**
 * Floating two-row batch toolbar. Top row: Select All / Deselect All, Actions and Done.
 * Bottom row: Rate, Favourite, Tag, Add to Folder and Trash (Trash asks
 * first and offers Undo). In the Trash view the bottom row is a single Restore action.
 */
export function SelectionBar({ batchScope, onBatch, ids, show, folderRequest, trash = false, onTrashed }: {
  readonly batchScope?:Scope; readonly onBatch?:()=>void;
  readonly folderRequest?:number;
  readonly ids: readonly string[];
  readonly show: boolean;
  /** The grid shows the Trash: the only batch action is Restore. */
  readonly trash?: boolean;
  /** Called with the ids just moved to the Trash, so the owner can offer Undo. */
  readonly onTrashed?: (ids: readonly string[]) => void;
}) {
  const t = useT();
  const { palette } = useTheme();
  const store = usePhoenixCore();
  const undo = useFrameUndo();
  const keyboard = useKeyboardInset();
  const insets = useSafeAreaInsets();
  const {nav}=useTools();
  const toggle=(tool:"actions"|"tag"|"rate"|"folder")=> {
    if (tool === "rate") nav.push("RateFiles", {tool});
    else if (tool === "actions") nav.push("FileActions", {tool});
    else nav.push("Selection", {tool});
  };
  const selectPage = ids.length === 1 ? t("grid.select_this_file") : t("grid.select_these_files", { count: formatCount(ids.length) });
  useEffect(()=>{if(folderRequest)toggle("folder");},[folderRequest]);
  const count = store.selectedIds.length;
  const selected = useMemo(() => new Set(store.selectedIds), [store.selectedIds]);
  const remote = batchScope && supportsBatch(store);
  const allSelected = ids.length > 0 && ids.every((id) => selected.has(id));
  const selectLabel = allSelected ? t("grid.deselect_all") : store.demoMode ? t("grid.select_all") : selectPage;
  const matching = trash ? ["Restore"] : matchingChoices;
  const matchingLabels = matching.map((action) => matchingLabel(action));

  const moveToTrash = () => {
    if (count === 0) return;
    const moved = store.batchTrash();
    if (!moved.length) return;
    void triggerHaptic("success");
    onTrashed?.(moved);
  };
  const restore = () => {
    if (count === 0) return;
    if (!store.batchRestore()) return;
    void triggerHaptic("success");
  };

  const bottom = keyboard > 0 ? keyboard + insets.bottom + 8 : insets.bottom + 8;
  const restoreLabel = count === 0 ? t("grid.select_items_to_restore") : t("grid.restore_items", { count: formatCount(count) });

  return (
    <AnimatedPresence
      show={show}
      from="up"
      preset="move"
      exitMs={0}
      layout={{ position: "absolute", left: 16, right: 16, bottom }}
    >
      <LiquidGlassBar cornerRadius={26} layout={{ overflow: "hidden", paddingHorizontal: 12, paddingVertical: 8 }}>
        <View layout={{ flexDirection: "row", alignItems: "center", minHeight: 44, gap: 8 }}>
          {remote&&!allSelected?<Menu title={t("grid.edit_all_matching")} groups={trash?undefined:matchingMenu().groups} choices={[selectPage,...matchingLabels]}
            destructive={t("viewer.move_to_trash")} onPick={label=>{
              const action=matching[matchingLabels.indexOf(label)];
              if(label===selectPage)store.selectAllVisible(ids);
              else if(action!==undefined)void editMatches(store,batchScope!,onBatch,action);
            }} layout={{minHeight:44,paddingHorizontal:12,justifyContent:"center"}}>
            <Label role="meta" weight={600} oneLine color={palette.text}>{t("grid.select_all_menu")}</Label>
          </Menu>:<Tap label={selectLabel} disabled={!ids.length} haptic="selection" onTap={()=>store.selectAllVisible(allSelected?[]:ids)}
            layout={{height:44,paddingHorizontal:12,justifyContent:"center",flexShrink:1}} style={{cornerRadius:22,background:css(palette.ctlStrong)}}>
            <Label role="meta" weight={600} oneLine color={palette.text}>
              {selectLabel}
            </Label>
          </Tap>}
          <View layout={{ flex: 1, alignItems: "center" }}>
            {count > 0 ? (
              <Label role="meta" weight={600} oneLine color={palette.text2}>
                {t("count.selected", { count: formatCount(count) })}
              </Label>
            ) : null}
          </View>
          {!trash?<Tap label={t("grid.actions")} disabled={!count} onTap={()=>toggle("actions")} layout={{minWidth:64,height:44,justifyContent:"center",alignItems:"center",paddingHorizontal:8}}>
            <Label role="meta" weight={600} oneLine color={count ? palette.text : palette.text3}>{t("grid.actions")}</Label>
          </Tap>:null}
          <Tap
            label={t("common.done")}
            haptic="light"
            onTap={() => { void dismissKeyboard(); store.clearSelection(); }}
            layout={{ height: 44, paddingHorizontal: 16, justifyContent: "center", flexShrink: 0 }}
            style={{ cornerRadius: 22, background: css(palette.accentFill) }}
          >
            <Label role="meta" weight={600} oneLine color={palette.onAccent}>
              {t("common.done")}
            </Label>
          </Tap>
        </View>
        <View layout={{ height: 1, marginVertical: 4, marginHorizontal: 4 }} style={{ background: css(palette.hair) }} />
        {trash ? (
          <Tap
            label={restoreLabel}
            disabled={!count}
            onTap={restore}
            layout={{ height: 44, flexDirection: "row", justifyContent: "center", alignItems: "center" }}
            style={{ cornerRadius: 22, background: css(count === 0 ? palette.ctlStrong : palette.accentSoft) }}
          >
            <SvgIcon name="restore" color={count === 0 ? palette.text3 : palette.accent} size={17} />
            <View layout={{ marginLeft: 8 }}>
              <Label role="meta" weight={600} oneLine color={count === 0 ? palette.text3 : palette.accent}>
                {restoreLabel}
              </Label>
            </View>
          </Tap>
        ) : (
          <View layout={{ flexDirection: "row", alignItems: "center", minHeight: 52 }}>
            <BarIcon disabled={!count} label={t("viewer.rate")} icon="star" color={palette.text} onTap={() => toggle("rate")} />
            <BarIcon
              disabled={!count}
              label={t("viewer.favorite")}
              icon="heart"
              color={palette.text}
              haptic="success"
              onTap={() => {
                const selectedIds = [...store.selectedIds];
                const before = new Map<string, boolean>();
                let anyUnfavourited = false;
                for (const id of selectedIds) {
                  const item = store.getItem(id);
                  if (!item) continue;
                  before.set(id, item.favourite);
                  if (!item.favourite) anyUnfavourited = true;
                }
                const target = anyUnfavourited;
                const applied = store.batchToggleFavourite();
                if (applied && before.size > 0) {
                  undo.show(t(target ? "batch.favorite" : "batch.remove_favorite"), () => {
                    store.editMany([...before.keys()], (item) => {
                      const prev = before.get(item.id);
                      return prev === undefined || item.favourite === prev ? undefined : { favourite: prev };
                    });
                  });
                }
              }}
            />
            <BarIcon disabled={!count} label={t("grid.add_tag")} caption={t("grid.bar_tag")} icon="tag" color={palette.text} onTap={() => toggle("tag")} />
            <BarIcon disabled={!count} label={t("grid.add_to_folder")} caption={t("grid.bar_folder")} icon="folder" color={palette.text} onTap={() => toggle("folder")} />
            <BarIcon disabled={!count} label={t("viewer.move_to_trash")} caption={t("grid.bar_trash")} icon="trash" color={palette.danger} onTap={async () => { if (count && await choose(tr("grid.confirm_trash_title", { count: formatCount(count) }), [tr("viewer.move_to_trash")], tr("viewer.move_to_trash"), tr("grid.confirm_trash_message"))) moveToTrash(); }} />
          </View>
        )}
      </LiquidGlassBar>
    </AnimatedPresence>
  );
}

/* ---------------------------------------------------------------------------------------
 * Grid
 * ------------------------------------------------------------------------------------- */

export interface HeaderRow {
  readonly key: string;
  readonly node: ReactNode;
  /** Optional stability key so header cells don't reload when unrelated state updates. */
  readonly sig?: string;
  /** When true, do not clip shadows/halos at the slot edge. */
  readonly overflowVisible?: boolean;
  /** The node's natural height (default `LIST_ROW_HEIGHT`). */
  readonly height?: number;
  /** Where the content sits inside its assigned slot (default: centred). */
  readonly align?: "start" | "center";
}

export interface ItemGridProps {
  readonly batchScope?:Scope; readonly onBatch?:()=>void;
  readonly items: readonly PhoenixItem[];
  /** Show the pagination footer (live library with more pages). */
  readonly paged?: boolean;
  readonly archive?:ArchivePage;
  /** Headers scroll with the wall and retain the same natural heights in every layout. */
  readonly headerRows?: readonly HeaderRow[];
  /** Shown as a row when there are no items. */
  readonly emptyText?: string;
  readonly loading?: boolean;
  readonly retry?: () => void;
  /** Optional one-tap Clear Filters button rendered directly inside the empty state. */
  readonly onClearFilters?: () => void;
  readonly onOpen: (index: number) => void;
  /**
   * A grid with its own pager (the folder view) passes these. `onLoadMore` replaces the global
   * library pager; `hasMore` / `loadingMore` / `total` then describe that list, not the library.
   */
  readonly onLoadMore?: () => void;
  readonly hasMore?: boolean;
  readonly loadingMore?: boolean;
  readonly total?: number;
  /** Extra top padding when floating chrome hovers above a full-bleed scrolling grid. */
  readonly topPadding?: number;
  /** Extra bottom padding so the floating droplets never cover the last row. */
  readonly bottomPadding?: number;
  /** Content width from `useFrameInfo().width`. Column math uses it, never the window width. */
  readonly paneWidth?: number;
  /** Scroll padding from `useFrameInfo()`: first and last rows clear the floating top bar / tab dock. */
  readonly scrollInsets?: { readonly top: number; readonly bottom: number };
  /** The grid shows the Trash: a tap selects (trashed items do not open) and the bar offers Restore. */
  readonly trash?: boolean;
  /** Reports the vertical scroll offset (anchors popovers to header rows). */
  readonly onScrollY?: (y: number) => void;
}

export function ItemGrid({ batchScope, onBatch, archive, items, paged = false, headerRows, emptyText, loading = false, retry, onClearFilters, onOpen, onLoadMore, hasMore: hasMoreProp, loadingMore: loadingMoreProp,
  total: totalProp, topPadding, bottomPadding = 96, paneWidth, scrollInsets, trash = false, onScrollY }: ItemGridProps) {
  const t = useT();
  const { palette, mode: themeMode } = useTheme();
  const insets = useSafeAreaInsets();
  const store = usePhoenixCore();
  const { selectionMode, selectedIds, libraryStats, displayMode, compactColumns, wideColumns, thumbnailAspect, showFilenames, showMetadata, showExtension, showBadges, pinnedFolderIds } = store;
  const viewportWidth = useViewportWidth();
  const viewportHeight = useViewportHeight();
  const viewportHeightRef = useRef(viewportHeight);
  viewportHeightRef.current = viewportHeight;
  const width = paneWidth ?? Math.max(240, viewportWidth - insets.left - insets.right);
  const windowClass = viewportWidth >= 744 ? "wide" : "compact";
  const preferredColumns = windowClass === "wide" ? wideColumns : compactColumns;
  const surface = useRef<ViewRef>(null);
  useLayoutEffect(() => {
    const host = surface.current;
    if (!host || displayMode === "list" || selectionMode) return;
    setPinchHandler(host, (scale, ended) => {
      if (!ended) {
        if (!isReduceMotion()) {
          const value = 1+0.32*Math.tanh(2*(scale-1));
          host.setScale(value,value,1);
        }
        return;
      }
      runSpring(host,"snap",()=>host.setScale(1,1,1));
      const next = windowClass === "wide"
        ? Math.max(3, Math.min(8, preferredColumns + (scale < 0.84 ? 1 : scale > 1.19 ? -1 : 0)))
        : columnsAfterPinch(preferredColumns, scale);
      if (next !== preferredColumns) {
        storeRef.current.setStudioPrefs(windowClass === "wide" ? { wideColumns: next } : { compactColumns: next });
        void triggerHaptic("selection");
      }
    });
    return () => {
      setPinchHandler(host);
      host.setScale(1, 1, 1);
    };
  }, [displayMode, preferredColumns, windowClass, selectionMode]);
  const effectiveColumns = resolveColumns(compactColumns, wideColumns, windowClass, width);
  const own = onLoadMore !== undefined;
  const loadingMore = loadingMoreProp ?? store.loadingMore;
  const hasMore = hasMoreProp ?? (own ? false : store.hasMore);
  const loadRef = useRef<() => void>(() => {});
  loadRef.current = onLoadMore ?? (() => void store.loadMore());
  const openRef = useRef(onOpen);
  openRef.current = onOpen;
  const clearFiltersRef = useRef(onClearFilters);
  clearFiltersRef.current = retry ?? onClearFilters;
  // Do not flash an empty message or a spinner between a tap and a fast first page.
  const [slow, setSlow] = useState(false);
  const waiting = loading && items.length === 0;
  useEffect(() => {
    if (!waiting) { setSlow(false); return; }
    const timer = setTimeout(() => setSlow(true), 250);
    return () => clearTimeout(timer);
  }, [waiting]);
  const scrolled = useRef(false);
  const storeRef = useRef(store);
  storeRef.current = store;
  const selectionRef = useRef(selectionMode || trash);
  selectionRef.current = selectionMode || trash;
  const onScrollYRef = useRef(onScrollY);
  onScrollYRef.current = onScrollY;
  const undo = useUndoToast(selectionMode ? 150 : 84);
  const { toast: noticeToast, show: showNotice } = useToast();
  const showNoticeRef = useRef(showNotice);
  showNoticeRef.current = showNotice;
  const onTrashed = (moved: readonly string[]) => {
    undo.show(tr("grid.moved_to_trash", { count: formatCount(moved.length) }), () => storeRef.current.restoreItems(moved));
  };

  const selectedSet = useMemo(() => new Set(selectedIds), [selectedIds]);
  const pinnedSet = useMemo(() => new Set(pinnedFolderIds), [pinnedFolderIds]);
  const ids = useMemo(() => items.map((item) => item.id), [items]);
  const visibleIds = useRef(ids);
  visibleIds.current = ids;
  const flags = useMemo<CardFlags>(
    () => ({ showFilenames, showMetadata, showExtension, showBadges, fit: thumbnailAspect === "fit", paneWidth: width }),
    [showFilenames, showMetadata, showExtension, showBadges, thumbnailAspect, width],
  );

  const [peek,setPeek]=useState<PhoenixItem|null>(null);
  useDismissOnNavigate(()=>setPeek(null));
  const [folderRequest,requestFolder]=useState(0);
  const [jump,setJump]=useState<string>();
  // Clear one-shot month jump anchor after commit so choosing the same month again re-scrolls cleanly.
  useEffect(() => {
    if (!jump) return;
    const clear = setTimeout(() => setJump(undefined), 0);
    return () => clearTimeout(clear);
  }, [jump]);
  const names=useMemo(()=>new Map(displayMode==="list"?store.folders.map(f=>[f.id,f.name] as const):[]),[displayMode,store.folders]);
  const dates = !!headerRows && !trash && store.sortSpec.key === "created";
  const indexedMonths = !!archive?.dates;
  const {wall,starts} = useMemo(
    () => monthSections(items, { mode: displayMode, columns: effectiveColumns, width:width-(displayMode==="masonry" || displayMode==="justified"?2*(16-GAP):0), thumbnailAspect, showFilenames, showMetadata }, dates, indexedMonths),
    [items, displayMode, effectiveColumns, width, thumbnailAspect, showFilenames, showMetadata,dates,indexedMonths,t],
  );

  const headerItems = useMemo<ListItem<Rows>[]>(() => {
    const out: ListItem<Rows>[] = [];
    for (const entry of headerRows ?? []) {
      const height = headerSlotHeight(entry.height ?? LIST_ROW_HEIGHT, displayMode);
      const node = (
        <View layout={{ height, overflow: entry.overflowVisible ? "visible" : "hidden", justifyContent: entry.align === "start" ? "flex-start" : "center" }}>{entry.node}</View>
      );
      out.push({ type: "header", key: `h:${displayMode === "list" ? "l" : "n"}:${entry.key}`, height, data: { node, sig: entry.sig } });
    }
    return out;
  }, [headerRows, displayMode]);

  const rows = useMemo(() => {
    const list: ListItem<Rows>[] = [...headerItems];
    const dateMap = archive?.dates ?? starts;
    const dateSig = starts.size > 0 ? dateMapSignature(dateMap) : "";
    const monthHeaderHeight = headerSlotHeight(44, displayMode);
    for (const row of wall) {
      const month = starts.get(row.key);
      if (month) {
        const monthSig = `${themeMode}:${month}:${selectionMode ? 1 : 0}:${dateSig}`;
        list.push({type:"header",key:"month:"+row.key,height:monthHeaderHeight,data:{sig:monthSig,node:
          <View layout={{height:monthHeaderHeight,paddingHorizontal:16,flexDirection:"row",alignItems:"center"}} style={{background:css(palette.bg)}}>
            {!selectionMode && dateMap.size > 1
              ? <Timeline month={month} dates={dateMap} jump={archive?.dates ? archive.seek : setJump} />
              : <Label role="body" weight={600} oneLine color={palette.text}>{month}</Label>}
          </View>
        }});
      }
      list.push({
        type: "row",
        key: row.key,
        height: row.height,
        data: {
          folder: row.kind === "list" ? names.get(row.item.folders[0] ?? "") : undefined,
          row, flags, selecting: selectionMode,
          selected: selectedRowIds(row, selectedSet),
          offline: row.kind === "list" && row.item.folders.some((id) => pinnedSet.has(id)),
        },
      });
    }
    if (items.length === 0 && emptyText !== undefined && (!waiting || slow)) {
      const hasClear = !waiting && (retry !== undefined || onClearFilters !== undefined);
      list.push({ type: "empty", key: "empty", height: hasClear ? 168 : 120, data: { text: waiting ? t("grid.loading_files") : emptyText, hasClear, retry: !!retry } });
    }
    if (archive?.next && !selectionMode) {
      list.push({type:"header",key:"archive:next",height:68,data:{node:
        <View layout={{height:68,justifyContent:"center",paddingHorizontal:16}}>
          <GlassButton label={t("viewer.next_page")} onTap={archive.next}/>
        </View>,
      }});
    }
    if (paged && items.length > 0 && (retry || hasMore || (totalProp ?? (own ? 0 : libraryStats.totalItems)) > items.length)) {
      list.push({ type: "more", key: "more", height: 96, data: { failed: !!retry, loading: loadingMore, shown: items.length, total: hasMore ? Math.max(totalProp ?? (own ? 0 : libraryStats.totalItems), items.length) : items.length, hasMore } });
    }
    return list;
  }, [archive,names,starts,displayMode,themeMode,palette,headerItems, wall, flags, items.length, paged, loadingMore, emptyText, waiting, slow, retry, onClearFilters, selectionMode, selectedSet, pinnedSet, hasMore, libraryStats.totalItems, totalProp, own, t]);

  const scrollOffset = useRef(0);
  const lastScrollDirection = useRef<ScrollDirection>("down");
  const totalContentHeight = useMemo(
    () => rows.reduce((sum, entry) => sum + (entry.height ?? 140), 0),
    [rows],
  );
  const totalHeightRef = useRef(totalContentHeight);
  totalHeightRef.current = totalContentHeight;

  const contentTopOffset = scrollInsets?.top ?? topPadding ?? (displayMode === "uniform" ? 8 : GAP);
  const indexedRows = useMemo(
    () => indexWallRowOffsets(
      rows.map((entry) => ({
        height: entry.height ?? 140,
        row: entry.type === "row" ? entry.data.row : undefined,
      })),
      contentTopOffset,
    ),
    [rows, contentTopOffset],
  );
  const indexedRowsRef = useRef(indexedRows);
  indexedRowsRef.current = indexedRows;
  const aheadRowsRef = useRef(displayMode === "list" ? 6 : 3);
  aheadRowsRef.current = displayMode === "list" ? 6 : 3;

  const prefetcherRef = useRef<GridPrefetcher | null>(null);
  if (prefetcherRef.current === null) {
    prefetcherRef.current = new GridPrefetcher({
      onPrefetch: (id, signal) => storeRef.current.prefetchMedia(id, "thumbnail", signal),
    });
  }
  useEffect(() => {
    prefetcherRef.current?.reset();
    return () => { prefetcherRef.current?.cancelPending(); };
  }, [store.serverUrl, store.demoMode]);

  // Warm the rows immediately ahead of the viewport whenever a live/cached wall populates.
  // Visible tiles are already requested by `<Image>`, so avoid duplicating visible work.
  useEffect(() => {
    if (store.demoMode || store.connectionStatus === "offline" || indexedRows.length === 0) return;
    const warmIds = computePrefetchItemIds(indexedRows, {
      scrollY: scrollOffset.current,
      viewportHeight: viewportHeightRef.current,
      direction: lastScrollDirection.current,
      aheadRows: aheadRowsRef.current,
    });
    if (warmIds.length > 0) prefetcherRef.current?.warm(warmIds, lastScrollDirection.current);
  }, [indexedRows, store.demoMode, store.connectionStatus]);
  const previousRows = useRef(rows);
  // UIKit retains measured heights across density changes. Reset its layout only for a new
  // geometry, anchoring the first visible item so a pinch deep in a set keeps its place.
  const { source, anchor } = useMemo(() => {
    let y = scrollOffset.current - (scrollInsets?.top ?? topPadding ?? 0);
    let anchor: { type: "row"; key: string; alignment: number } | undefined;
    if (y > 0) {
      let first: (typeof previousRows.current)[number] | undefined;
      for (const entry of previousRows.current) {
        y -= entry.height ?? 0;
        if (y < 0) {
          first = entry;
          break;
        }
      }
      if (first?.type === "row") {
        const target = rowItems(first.data.row)[0]?.id;
        const match = wall.find(row => rowItems(row).some(item => item.id === target));
        if (match) anchor = { type: "row", key: match.key, alignment: 0 };
      }
    }
    const created = new ListDataSource<Rows>({
      isContentEqualByType: {
        row: (before, after) => sameRow(before.data, after.data),
        header: (before, after) =>
          before.data.sig !== undefined && after.data.sig !== undefined
            ? before.data.sig === after.data.sig
            : before.data.node === after.data.node,
        empty: (before, after) => before.data.text === after.data.text && before.data.hasClear === after.data.hasClear && before.data.retry === after.data.retry,
        more: (before, after) => before.data.failed === after.data.failed && before.data.loading === after.data.loading && before.data.shown === after.data.shown && before.data.total === after.data.total && before.data.hasMore === after.data.hasMore,
      },
    });
    created.replaceData(rows, false);
    return { source: created, anchor };
  }, [displayMode, effectiveColumns, width, thumbnailAspect, showFilenames, showMetadata, themeMode]);
  useLayoutEffect(() => {
    previousRows.current = rows;
    source.replaceData(rows, false);
  }, [source, rows]);

  const sweep=useRef({ids,width:width/effectiveColumns,seed:[] as string[],last:-1});
  sweep.current.ids=ids;sweep.current.width=width/effectiveColumns;
  const actions = useMemo<CellActions>(() => ({
    preview:(cell,host,current)=>{
      const store = storeRef.current;
      if (!store.demoMode) previewThumbnail(host, mediaPath(store.serverUrl,cell.id,"thumbnail"));
      if(cell.kind!=="video" || isReduceMotion()) return;
      void storeRef.current.mediaSource(cell.id).then(source=>{
        if(current() && source) previewLoop(host,source.url,source.bearerToken);
      }).catch(()=>{}); // Missing originals retain the still preview.
    },
    custom:(cell,name)=>{
      if(name==="Select" || selectionRef.current) storeRef.current.toggleSelectItem(cell.id);
      else if(name==="Favorite" || name==="Unfavorite") storeRef.current.toggleFavourite(cell.id);
      else if(name==="Move to Trash"){if(storeRef.current.trashItems([cell.id]))onTrashed([cell.id]);}
      else if(name==="Add to folder"){storeRef.current.selectAllVisible([cell.id]);requestFolder(n=>n+1);}
      else if(name==="Clear rating")storeRef.current.setRating(cell.id,0);
      else if(name==="1 star" || name.endsWith(" stars"))storeRef.current.setRating(cell.id,Number(name[0]));
      else if(name==="Share")void storeRef.current.shareMediaSource(cell).then(async res=>{
        if(res.ok){
          const ok = await presentShareSheet(res.source.url,res.source.bearerToken,cell.name);
          if(!ok) showNoticeRef.current(tr("viewerui.sharing_unavailable"));
        } else {
          showNoticeRef.current(res.detail || tr(res.errorKey));
        }
      }).catch(()=>showNoticeRef.current(tr("viewerui.sharing_unavailable")));
      else setPeek(cell);
    },
    sweep:(index,dx,start)=>{
      const s=sweep.current;
      if(start){s.seed=[...storeRef.current.selectedIds];s.last=-1;}
      const target=Math.min(s.ids.length-1,Math.max(0,index+Math.round(dx/s.width)));
      if(target===s.last)return;
      s.last=target;
      const next=new Set(s.seed),remove=next.has(s.ids[index]!);
      for(const id of s.ids.slice(Math.min(index,target),Math.max(index,target)+1)) {
        if(remove)next.delete(id);else next.add(id);
      }
      storeRef.current.selectAllVisible([...next]);
    },
    onTap: (cell, index) => {
      // Native cells can outlive the data snapshot that originally bound them.
      const current = visibleIds.current;
      const at = current[index] === cell.id ? index : current.indexOf(cell.id);
      if (at < 0) return;
      if (selectionRef.current) storeRef.current.toggleSelectItem(cell.id);
      else openRef.current(at);
    },
    onLongPress: (cell) => { if (!selectionRef.current) setPeek(cell); },
  }), []);

  const renderers = useMemo<ListRenderers<Rows>>(
    () => ({
      row: ({ item }) => <WallRowView data={item.data} actions={actions} />,
      header: ({ item }) => <View>{item.data.node}</View>,
      empty: ({ item }) => (
        <View layout={{ height: item.data.hasClear ? 168 : 120, padding: 28, alignItems: "center", justifyContent: "center" }}>
          <Label role="body" align="center" color={palette.text3}>
            {item.data.text}
          </Label>
          {item.data.hasClear ? (
            <View layout={{ marginTop: 14 }}>
              <GlassButton compact primary label={t(item.data.retry ? "grid.try_again" : "toolbar.clear_filters")} onTap={() => clearFiltersRef.current?.()} />
            </View>
          ) : null}
        </View>
      ),
      more: ({ item }) => <MoreFooter data={item.data} scrolled={scrolled} load={loadRef} />,
    }),
    [palette.text3, actions, t],
  );

  return (
    <View ref={surface} layout={{ flex: 1 }} style={{ background: css(palette.bg) }}>
      {/* Estimating at the exact list row height prevents UIKit from correcting the initial
          positions after shorter section headers are measured. Use a distinct estimate. */}
      <List
        dataSource={source}
        anchorItem={jump && starts.has(jump)?{type:"header",key:"month:"+jump,alignment:0}:anchor}
        renderers={renderers}
        layout={{ flex: 1 }}
        estimatedItemSize={140}
        contentPadding={scrollInsets !== undefined
          ? { top: scrollInsets.top, bottom: scrollInsets.bottom + (selectionMode ? 178 : 0) }
          : { top: topPadding ?? (displayMode === "uniform" ? 8 : GAP), bottom: insets.bottom + (selectionMode ? 178 : bottomPadding) }}
        onScroll={(event) => {
          const prevY = scrollOffset.current;
          const nextY = event.contentOffset.y;
          scrollOffset.current = nextY;
          onScrollYRef.current?.(nextY);
          if (nextY > 40) scrolled.current = true;
          if (Math.abs(nextY - prevY) >= 4) {
            const prevDir = lastScrollDirection.current;
            const dir: ScrollDirection = nextY >= prevY ? "down" : "up";
            lastScrollDirection.current = dir;
            if (!storeRef.current.demoMode && storeRef.current.connectionStatus !== "offline" && indexedRowsRef.current.length > 0) {
              const prefetchIds = computePrefetchItemIds(indexedRowsRef.current, {
                scrollY: nextY,
                viewportHeight: viewportHeightRef.current,
                direction: dir,
                aheadRows: aheadRowsRef.current,
              });
              if (prefetchIds.length > 0 || dir !== prevDir) {
                prefetcherRef.current?.schedule(prefetchIds, dir);
              }
            }
          }
          // Proactive scroll-ahead pagination ~2 screens before bottom so infinite scroll never stalls.
          if (
            paged &&
            scrolled.current &&
            !retry &&
            hasMore &&
            !loadingMore &&
            totalHeightRef.current > 0 &&
            nextY > totalHeightRef.current - 1800
          ) {
            void loadRef.current?.();
          }
        }}
      />
      {peek ? <Peek item={peek} width={width} onNotice={showNotice} close={()=>setPeek(null)} add={()=>{store.selectAllVisible([peek.id]);requestFolder(n=>n+1);}}/>:null}
      <SelectionBar batchScope={batchScope} onBatch={onBatch} folderRequest={folderRequest} ids={ids} show={selectionMode} trash={trash} onTrashed={onTrashed} />
      {noticeToast}
      {undo.toast}
    </View>
  );
}
