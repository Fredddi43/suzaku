// Chrome geometry: decides where the navigation chrome lives for any window size and inset set,
// and how much room it leaves the content. Pure TypeScript with no Nitro imports so
// `node --test` can load it (tests/suzaku-duo-chrome.test.mjs).
//
// Rule: key on insets and window size only. Never on the device model, never on the literal
// 466x678 / 678x466 / 951x669 sizes, so Split View halves, iPad and the next device work.
//
// ---------------------------------------------------------------------------------------
// M0 measurements, iPhone Duo simulator (iOS 27.1, built against the 27.2 SDK), 2026-12-09.
// App root frame and raw safe-area insets read by the DebugInsets overlay, every route headerless.
//
//   pose                        window     insets T / R / B / L   what sits in the strip
//   closed portrait             466x678    0 / 84 / 34 / 0        camera ring y 27..67 (faint), clock y 87..105,
//                                                                 Wi-Fi ring + dots to y 151. Right strip.
//   closed landscape-left       678x466    0 / 0 / 34 / 84        strip on the LEFT, nothing drawn: the status
//                                                                 bar is hidden in landscape, camera not drawn.
//   closed landscape-right      678x466    0 / 84 / 34 / 0        strip on the RIGHT, nothing drawn (same).
//   open portrait               669x951    ~83 / 0 / 34 / 0       top-right status (inferred from layout); no side strip.
//   open landscape              951x669    0 / 84 / 34 / 0        right strip; clock y 33..47, Wi-Fi to y 99.
//
// Findings that shape the code:
//   * insets.top is 0 in every pose, so the status zone is NOT in the insets. It is a constant.
//   * Open portrait (669x951) reports top inset ~83 and no side strip (compact drawer).
//     Open landscape (951x669) reports right inset 84 and top inset 0 (rail + docked sidebar).
//     An open pose with the strip on the left is covered by synthetic cases in the tests using the same insets-only rules.
//   * The strip is 84 wide in every pose; the status cluster is a SYSTEM drawing inside it.
//   * Which end the hardware camera occupies in the two closed landscape rotations could not be
//     measured (the simulator draws no camera there). axiom iphone-duo.md reports camera top-left
//     with the bar on the leading edge and camera bottom-right with the bar trailing. Because that
//     is reported and not measured, closed landscape reserves a camera zone at BOTH ends.
// ---------------------------------------------------------------------------------------

export interface Insets {
  readonly top: number;
  readonly right: number;
  readonly bottom: number;
  readonly left: number;
}

export interface FrameInput {
  readonly width: number;
  readonly height: number;
  readonly insets: Insets;
}

export interface Rect {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

/* ---------------------------------------------------------------------------------------
 * Constants (provenance in brackets: M = measured on the simulator, D = derived, A = assumed)
 * ------------------------------------------------------------------------------------- */

/** A side inset above this can hold a rail. [brief] */
export const RAIL_DETECT_MIN_INSET = 40;
/** Left and right insets must differ by this much, so a symmetric landscape notch is not a rail. [A] */
export const RAIL_ASYMMETRY_MIN = 24;
/** Smallest strip that holds a 48pt capsule with 4pt air on each side. [D] */
export const RAIL_MIN_STRIP = 56;

/** Status cluster in a portrait window (camera/Live Activity + clock + Wi-Fi), measured to ~226pt with Live Activity active, rounded up to 8. [M] */
export const STATUS_ZONE_PORTRAIT = 232;
/** Status cluster on the open inner display (clock + Wi-Fi), measured to y 99, rounded up to 8. [M] */
export const STATUS_ZONE_OPEN = 104;
/** Horizontal centre of the Duo system status cluster (island/clock/Wi-Fi) measured from the outer strip edge. [M] */
export const RAIL_AXIS_INSET = 48;
/** Camera ring (y 27..67 measured in portrait) plus air, reserved at both ends in closed landscape. [M+A] */
export const CAMERA_ZONE = 80;
/** A window shorter than this is the closed outer display in landscape (compact vertical class). [D] */
export const COMPACT_LANDSCAPE_MAX_H = 520;

/** Hit target and glyph box of every rail button (`MIN_TOUCH_TARGET_PT`). */
export const RAIL_BUTTON = 44;
/** Capsule width: 44 button + 2 padding each side. [D from the 49pt system bar] */
export const RAIL_CAPSULE_W = 48;
export const RAIL_CAPSULE_PAD = 2;
/** Standalone circular buttons (Back, Search). */
export const RAIL_DROPLET = 48;
/** Between Back and the action capsule. */
export const RAIL_GAP_CLUSTER = 12;
/** Between the nav capsule and Search. */
export const RAIL_GAP_SEARCH = 10;
/** Minimum free space between the top group and the bottom group. */
export const RAIL_GAP_GROUPS_MIN = 16;
/** Rail content keeps this far from the bottom inset line. */
export const RAIL_EDGE_MARGIN = 8;

/** Distance from the outer strip edge to the rail's vertical centre line, aligned with the Duo system UI. */
export function railAxisInset(stripWidth: number): number {
  const minInset = RAIL_CAPSULE_W / 2 + 4;
  const maxInset = Math.max(minInset, stripWidth - RAIL_CAPSULE_W / 2 - 4);
  return Math.max(minInset, Math.min(RAIL_AXIS_INSET, maxInset));
}

export const SIDEBAR_W = 280;
/** Dock the sidebar only if the content beside it keeps a phone-width, 3-column layout. [A] */
export const SIDEBAR_MIN_CONTENT_W = 360;
export const DIVIDER = 1;
/** A horizontal-mode window at least this wide (after side insets) counts as wide. */
export const WIDE_MIN_SAFE_W = 744;
/** ...and at least this tall, so a standard iPhone in landscape (844x390) stays compact. */
export const WIDE_MIN_H = 600;

export const TOP_BAR_H = 48;
export const TOP_BAR_GAP = 8;
export function panelMetrics(frame: FrameInput, open: boolean, info: boolean) {
  const usable = Math.max(0, frame.width - frame.insets.left - frame.insets.right);
  const wide = usable >= WIDE_MIN_SAFE_W && frame.height >= WIDE_MIN_H;
  const dock = usable < 800 ? 264 : usable < 1200 ? SIDEBAR_W : 300;
  const inspector = info && wide ? inspectorWidth(usable) : 0;
  const canDock = wide && usable - dock - DIVIDER - (inspector ? inspector + DIVIDER : 0) >= SIDEBAR_MIN_CONTENT_W;
  const sidebar = canDock && open ? dock : 0;
  const canvas = usable - (sidebar ? sidebar + DIVIDER : 0) - (inspector ? inspector + DIVIDER : 0);
  return {
    wide, usable, canvas, canDock, canOpenDrawer: !canDock,
    sidebar,
    // On compact folded widths (e.g. 382pt Duo canvas), fill the canvas minus 8pt inset each side
    // so underlying workspace pills never peek out awkwardly beside the drawer.
    drawer: usable <= 430 ? Math.max(0, usable - 16) : Math.max(0, Math.min(360, usable - 32)),
    inspector,
  };
}

export function inspectorWidth(usable: number) {
  return usable < WIDE_MIN_SAFE_W ? 0 : usable < 1200 ? 320 : 360;
}

export type SidebarState = "docked" | "none";

export type ChromeMode =
  | {
      readonly kind: "rail";
      readonly edge: "left" | "right";
      readonly stripWidth: number;
      readonly sidebar: SidebarState;
      /** Y of the first rail pixel below the status zone at the top end. */
      readonly statusTop: number;
      /** Space kept clear at the bottom end of the strip (camera at the bottom in some rotations). */
      readonly statusBottom: number;
    }
  | { readonly kind: "horizontal"; readonly width: "compact" | "wide"; readonly sidebar: SidebarState };

export interface ChromePrefs {
  readonly sidebarOpen: boolean;
  readonly info?: boolean;
  readonly allowRail?: boolean;
}

/** Status/camera space the rail must keep clear at the top and bottom end of the strip. */
export function statusZones(f: FrameInput, edge: "left" | "right"): { readonly top: number; readonly bottom: number } {
  void edge;
  if (f.height > f.width) return { top: STATUS_ZONE_PORTRAIT, bottom: 0 };
  if (f.height < COMPACT_LANDSCAPE_MAX_H) return { top: CAMERA_ZONE, bottom: CAMERA_ZONE };
  return { top: STATUS_ZONE_OPEN, bottom: 0 };
}

export function resolveChrome(f: FrameInput, prefs: ChromePrefs): ChromeMode {
  const { left, right } = f.insets;
  const big = Math.max(left, right);
  const asymmetric = Math.abs(left - right) >= RAIL_ASYMMETRY_MIN;
  const panels = panelMetrics(f, prefs.sidebarOpen, prefs.info === true);
  const sidebar = panels.sidebar ? "docked" : "none";
  if (prefs.allowRail !== false && big > RAIL_DETECT_MIN_INSET && asymmetric && big >= RAIL_MIN_STRIP) {
    const edge = right > left ? "right" : "left";
    const zones = statusZones(f, edge);
    return { kind: "rail", edge, stripWidth: big, sidebar, statusTop: zones.top, statusBottom: zones.bottom };
  }
  return { kind: "horizontal", width: panels.wide ? "wide" : "compact", sidebar };
}

/* ---------------------------------------------------------------------------------------
 * Rail plan
 * ------------------------------------------------------------------------------------- */

export interface RailAction {
  readonly id: string;
  readonly label: string;
  readonly icon: string;
  /** The primary action of the screen; it is the last to fold into More. */
  readonly prominent?: boolean;
  /** Optional convenience action duplicated elsewhere (e.g. PiP in More); dropped before folding primary actions. */
  readonly optional?: boolean;
}

export interface Section {
  readonly id: string;
  readonly label: string;
  readonly icon: string;
}

export interface RailInput<A extends RailAction = RailAction> {
  /** Y where the top group may start (already below the status zone). */
  readonly topStart: number;
  /** Y of the lowest rail pixel (already above the bottom inset and edge margin). */
  readonly bottomEnd: number;
  readonly hasBack: boolean;
  readonly actions: readonly A[];
  /** Optional separate action capsule placed below Back and above the primary action capsule (e.g. video controls). */
  readonly secondaryActions?: readonly A[];
  /** Sections shown in the nav capsule; empty when the docked sidebar holds navigation. */
  readonly sections: readonly Section[];
  readonly showSidebarToggle: boolean;
  readonly showSearch: boolean;
}

export type RailTopItem<A extends RailAction = RailAction> = { readonly kind: "back" } | { readonly kind: "action"; readonly action: A } | { readonly kind: "more"; readonly folded: readonly A[] };
export type RailBottomItem =
  | { readonly kind: "sidebarToggle" }
  | { readonly kind: "section"; readonly section: Section }
  | { readonly kind: "sectionMenu" }
  | { readonly kind: "search" };

export interface RailPlan<A extends RailAction = RailAction> {
  readonly level: 0 | 1 | 2 | 3;
  readonly top: readonly RailTopItem<A>[];
  /** Optional separate capsule placed between Back and the primary action capsule. */
  readonly secondaryTop: readonly RailTopItem<A>[];
  readonly bottom: readonly RailBottomItem[];
  /** Pixels the top group and the bottom group occupy. */
  readonly topHeight: number;
  readonly bottomHeight: number;
}

export const capsuleHeight = (buttons: number): number => (buttons <= 0 ? 0 : RAIL_CAPSULE_PAD * 2 + RAIL_BUTTON * buttons);

interface Layout<A extends RailAction> {
  readonly top: readonly RailTopItem<A>[];
  readonly secondaryTop: readonly RailTopItem<A>[];
  readonly bottom: readonly RailBottomItem[];
  readonly topHeight: number;
  readonly bottomHeight: number;
}

function foldCapsule<A extends RailAction>(actions: readonly A[], mode: "all" | "prominent" | "more"): RailTopItem<A>[] {
  if (actions.length === 0) return [];
  if (mode === "all" || actions.length <= 1) {
    return actions.map((action): RailTopItem<A> => ({ kind: "action", action }));
  }
  if (mode === "prominent") {
    const prominent = actions.find((action) => action.prominent === true) ?? actions[0]!;
    const folded = actions.filter((action) => action !== prominent);
    return [{ kind: "action", action: prominent }, { kind: "more", folded }];
  }
  return [{ kind: "more", folded: actions }];
}

function topGroup<A extends RailAction>(
  input: RailInput<A>,
  level: 0 | 1 | 2 | 3,
  includeOptional: boolean,
): { items: RailTopItem<A>[]; secondary: RailTopItem<A>[]; height: number } {
  const items: RailTopItem<A>[] = [];
  let height = 0;
  if (input.hasBack) { items.push({ kind: "back" }); height += RAIL_DROPLET; }
  const rawSecondary = input.secondaryActions ?? [];
  const secondarySource = includeOptional ? rawSecondary : rawSecondary.filter((action) => action.optional !== true);
  const actions = input.actions;
  let secondary: RailTopItem<A>[] = [];
  let capsule: RailTopItem<A>[] = [];
  if (level === 3) {
    capsule = foldCapsule([...secondarySource, ...actions], "more");
  } else {
    secondary = foldCapsule(secondarySource, level <= 1 ? "all" : "prominent");
    capsule = foldCapsule(actions, level === 0 ? "all" : "prominent");
  }
  if (secondary.length > 0) {
    if (height > 0) height += RAIL_GAP_CLUSTER;
    height += capsuleHeight(secondary.length);
  }
  if (capsule.length > 0) {
    if (height > 0) height += RAIL_GAP_CLUSTER;
    items.push(...capsule);
    height += capsuleHeight(capsule.length);
  }
  return { items, secondary, height };
}

function bottomGroup<A extends RailAction>(input: RailInput<A>, level: 0 | 1 | 2 | 3): { items: RailBottomItem[]; height: number } {
  const items: RailBottomItem[] = [];
  let height = 0;
  const nav: RailBottomItem[] = [];
  if (input.showSidebarToggle) nav.push({ kind: "sidebarToggle" });
  if (input.sections.length > 0) {
    if (level <= 1) for (const section of input.sections) nav.push({ kind: "section", section });
    else nav.push({ kind: "sectionMenu" });
  }
  if (nav.length > 0) { items.push(...nav); height += capsuleHeight(nav.length); }
  if (input.showSearch) {
    if (height > 0) height += RAIL_GAP_SEARCH;
    items.push({ kind: "search" });
    height += RAIL_DROPLET;
  }
  return { items, height };
}

function layoutFor<A extends RailAction>(input: RailInput<A>, level: 0 | 1 | 2 | 3, includeOptional: boolean): Layout<A> {
  const top = topGroup(input, level, includeOptional);
  const bottom = bottomGroup(input, level);
  return { top: top.items, secondaryTop: top.secondary, bottom: bottom.items, topHeight: top.height, bottomHeight: bottom.height };
}

/**
 * Chooses the richest level that fits between `topStart` and `bottomEnd`. Folds into a menu, never
 * hides: Back and Search never fold. Returns null when even level 3 does not fit.
 */
export function planRail<A extends RailAction>(input: RailInput<A>): RailPlan<A> | null {
  const available = input.bottomEnd - input.topStart;
  const hasOptionalSecondary = (input.secondaryActions ?? []).some((action) => action.optional === true);
  for (const level of [0, 1, 2, 3] as const) {
    const variants = level === 0 && hasOptionalSecondary ? [true, false] : [false];
    for (const includeOptional of variants) {
      const layout = layoutFor(input, level, includeOptional);
      const hasTop = layout.top.length > 0 || layout.secondaryTop.length > 0;
      const gap = hasTop && layout.bottom.length > 0 ? RAIL_GAP_GROUPS_MIN : 0;
      if (layout.topHeight + gap + layout.bottomHeight <= available) return { level, ...layout };
    }
  }
  return null;
}

/** Editing leaves only Back above the keyboard. Keep the original content
 * rect and side inset even when no complete button fits the remaining strip. */
export function railWhileTyping<A extends RailAction>(
  plan: RailPlan<A>, frame: FrameInput, topStart: number, keyboard: number,
): RailPlan<A> | null {
  if (keyboard <= 0) return plan;
  const bottom = frame.height - frame.insets.bottom - keyboard - RAIL_EDGE_MARGIN;
  const back = plan.top.find(item => item.kind === "back");
  if (!back || topStart + RAIL_DROPLET > bottom) return null;
  return { level: plan.level, top: [back], secondaryTop: [], topHeight: RAIL_DROPLET, bottom: [], bottomHeight: 0 };
}

/**
 * Fixed point size for compact text glyphs (e.g. `1×`, `1.25×`) inside a fixed-width `44pt`
 * rail button, independent of Dynamic Type so long rates never clip the `48pt` glass capsule.
 */
export function compactGlyphFontSize(text: string): number {
  if (text.length >= 5) return 11;
  if (text.length === 4) return 12;
  return 13;
}

export interface FoldableMenuAction<E, Anchor = never> {
  readonly id?: string;
  readonly label: string;
  readonly icon: string;
  readonly onPress?: () => void;
  readonly onPressWithAnchor?: (anchor: Anchor) => void;
  readonly menu?: readonly E[];
  readonly disabled?: boolean;
  readonly active?: boolean;
}

/**
 * Converts folded rail/top-bar actions into overflow menu entries. Pure container menus
 * (like `More`, which have `menu` and no `onPress`) flatten inline; named picker actions that
 * provide an `onPress` fallback (like Playback speed or Jump to folder) fold as a single labeled
 * row. Deduplicates entries sharing the same explicit `id` so folding both a direct action and
 * its mirror inside `More` never renders duplicate rows.
 * When `anchor` is supplied, folded actions defining `onPressWithAnchor` receive it.
 */
export function foldedMenuEntries<
  E extends { readonly id?: string; readonly label: string; readonly icon?: string; readonly onPress: () => void; readonly disabled?: boolean; readonly active?: boolean },
  A extends FoldableMenuAction<E, Anchor>,
  Anchor = never,
>(
  folded: readonly A[],
  anchor?: Anchor,
): E[] {
  const entries: E[] = [];
  const seenIds = new Set<string>();
  for (const action of folded) {
    if (action.menu !== undefined && action.onPress === undefined && action.onPressWithAnchor === undefined) {
      for (const entry of action.menu) {
        if (entry.id !== undefined) {
          if (seenIds.has(entry.id)) continue;
          seenIds.add(entry.id);
        }
        entries.push(entry);
      }
    } else {
      if (action.id !== undefined) {
        if (seenIds.has(action.id)) continue;
        seenIds.add(action.id);
      }
      const onPress =
        anchor !== undefined && action.onPressWithAnchor !== undefined
          ? () => action.onPressWithAnchor?.(anchor)
          : (action.onPress ?? (() => undefined));
      entries.push({
        ...(action.id !== undefined ? { id: action.id } : {}),
        label: action.label,
        icon: action.icon,
        onPress,
        disabled: action.disabled,
        active: action.active,
      } as E);
    }
  }
  return entries;
}

/** The rail's vertical bounds for a frame: below the status zone, above the bottom inset. */
export function railBounds(f: FrameInput, mode: Extract<ChromeMode, { kind: "rail" }>): { readonly topStart: number; readonly bottomEnd: number } {
  const topStart = Math.max(f.insets.top, mode.statusTop) + RAIL_GAP_CLUSTER;
  const bottomEnd = f.height - Math.max(f.insets.bottom, mode.statusBottom, RAIL_EDGE_MARGIN) - RAIL_EDGE_MARGIN;
  return { topStart, bottomEnd };
}

/* ---------------------------------------------------------------------------------------
 * Content rect
 * ------------------------------------------------------------------------------------- */

export interface ContentRect {
  /** Where content lays out: excludes side insets, the rail strip and a docked sidebar. */
  readonly rect: Rect;
  /** What a scroll view pads so its first and last rows clear a floating top bar. */
  readonly scrollInsets: { readonly top: number; readonly bottom: number };
  /** Rect of the docked sidebar, when docked. */
  readonly sidebar: Rect | null;
  /** Rect of the rail strip, when in rail mode. */
  readonly strip: Rect | null;
}

export interface ContentOptions {
  readonly topBar?: boolean;
  readonly twoLine?: boolean;
  readonly stepper?: boolean;
  readonly info?: boolean;
}

export function contentRect(f: FrameInput, mode: ChromeMode, options: ContentOptions = {}): ContentRect & { inspector: Rect | null } {
  const { left, top, bottom } = f.insets;
  const { sidebar, usable, inspector, canvas } = panelMetrics(f, mode.sidebar === "docked", options.info === true);
  const start = sidebar ? sidebar + DIVIDER : 0;
  const topBar = options.topBar ?? mode.kind === "horizontal";
  const strip = mode.kind === "rail" ? {
    x: mode.edge === "left" ? 0 : f.width - mode.stripWidth, y: 0, w: mode.stripWidth, h: f.height,
  } : null;
  return {
    rect: { x: left + start, y: 0, w: canvas, h: f.height },
    scrollInsets: {
      top: top + TOP_BAR_GAP + (topBar ? TOP_BAR_H + (options.twoLine ? 8 : 0) + TOP_BAR_GAP : 0) + (options.stepper ? 44 : 0),
      bottom: bottom + TOP_BAR_GAP,
    },
    sidebar: sidebar ? { x: left, y: 0, w: sidebar, h: f.height } : null,
    inspector: inspector ? { x: left + usable - inspector, y: 0, w: inspector, h: f.height } : null,
    strip,
  };
}

/**
 * Computes whether the Search action strip must drop text labels to prevent horizontal overflow
 * on narrow phones or at scaled Dynamic Type sizes (including intermediate 125% scaling).
 */
export function searchControlLayout(
  headerWidth: number,
  hasClear: boolean,
  largeText: boolean,
  showTitle: boolean,
  textScale = 1,
): {
  readonly compactControls: boolean;
  readonly pillPad: number;
  readonly gap: number;
  readonly requiredLabeledWidth: number;
} {
  const scale = Math.max(1, Number.isFinite(textScale) ? textScale : 1);
  // Outer padding (32) + pill padding/icons/inter-item gaps (non-scaling chrome) + scaled label widths.
  const chromeWidth = 32 + (hasClear ? 184 : 154);
  const labelWidth = Math.ceil(((hasClear ? 180 : 140) + (showTitle ? 104 : 0)) * scale);
  const requiredLabeledWidth = chromeWidth + labelWidth;
  const compactControls = largeText || headerWidth < requiredLabeledWidth;
  return {
    compactControls,
    pillPad: compactControls ? 10 : 12,
    gap: compactControls ? 6 : 8,
    requiredLabeledWidth,
  };
}

export type FilterFacetId = "color" | "tags" | "shape" | "rating" | "type" | "unseen" | "favorites";

export const FILTER_FACET_ORDER: readonly FilterFacetId[] = [
  "color",
  "tags",
  "shape",
  "rating",
  "type",
  "unseen",
  "favorites",
];

export interface FilterFacetMeasure {
  readonly id: FilterFacetId;
  readonly label: string;
  readonly hasLeading: boolean;
  readonly hasChevron: boolean;
}

/**
 * Conservative pixel width estimate for a 13pt meta label, accounting for wide CJK/fullwidth glyphs
 * (`~13.5pt` at 1x) vs proportional Latin glyphs (`~7.4pt` at 1x) and Dynamic Type scaling.
 */
export function measureLabelWidth(label: string, textScale = 1): number {
  const scale = Math.max(1, Number.isFinite(textScale) ? textScale : 1);
  let units = 0;
  for (const ch of label) {
    const code = ch.codePointAt(0) ?? 0;
    const isWide =
      (code >= 0x2e80 && code <= 0x9fff) ||
      (code >= 0xac00 && code <= 0xd7af) ||
      (code >= 0xf900 && code <= 0xfaff) ||
      (code >= 0xff00 && code <= 0xffef) ||
      code >= 0x1f000;
    units += isWide ? 13.5 : 7.2;
  }
  return Math.ceil(units * scale);
}

/**
 * Estimates the rendered pixel width of a single FilterStrip capsule pill at `textScale`.
 * Slightly conservative (+6pt margin) so pills NEVER clip against the trailing screen edge
 * or the iPhone Duo side rail across 320pt, 375pt, 382pt, 586pt, and scaled Dynamic Type.
 */
export function estimateFilterPillWidth(
  label: string,
  hasLeading: boolean,
  hasChevron: boolean,
  textScale = 1,
  padX = 11,
): number {
  const textW = measureLabelWidth(label, textScale);
  const leadingW = hasLeading ? 18 : 0;
  const chevronW = hasChevron ? 14 : 0;
  return padX * 2 + leadingW + textW + chevronW + 4;
}

/**
 * Partition the 7 desktop-parity FilterStrip facets into whole visible pills + an overflow set
 * that collapses cleanly into a trailing `More` pill. Guarantees ZERO half-clipped pills at rest
 * within `[gutter .. paneWidth - gutter]`.
 */
export function filterStripLayout(
  paneWidth: number,
  facets: readonly FilterFacetMeasure[],
  textScale = 1,
  overflowActiveCount = 0,
  gutter = 16,
  /** Text the trailing pill will show, measured to reserve its width. */
  moreText?: string,
): {
  readonly visible: readonly FilterFacetId[];
  readonly overflow: readonly FilterFacetId[];
  readonly gap: number;
  readonly padX: number;
  readonly compactMore: boolean;
  readonly usedWidth: number;
} {
  const scale = Math.max(1, Number.isFinite(textScale) ? textScale : 1);
  const usable = Math.max(120, Math.floor(paneWidth) - gutter * 2);
  const gap = usable < 340 ? 6 : 8;
  const padX = usable < 340 ? 10 : 11;
  const widths = facets.map((f) => estimateFilterPillWidth(f.label, f.hasLeading, f.hasChevron, scale, padX));

  // Fast path: all facets fit cleanly as whole pills with zero overflow button needed.
  const allWidth = widths.reduce((sum, w) => sum + w, 0) + Math.max(0, facets.length - 1) * gap;
  if (allWidth <= usable) {
    return {
      visible: facets.map((f) => f.id),
      overflow: [],
      gap,
      padX,
      compactMore: false,
      usedWidth: allWidth,
    };
  }

  // Reserve space for the trailing overflow pill (`More` or icon-only on ultra-narrow panes).
  const compactMore = usable < 340 || scale >= 1.35;
  const moreLabel = compactMore ? "" : (moreText ?? (overflowActiveCount > 0 ? `More (${overflowActiveCount})` : "More"));
  const moreWidth = compactMore
    ? (overflowActiveCount > 0 ? 52 : 44)
    : estimateFilterPillWidth(moreLabel, true, false, scale, padX);

  const visible: FilterFacetId[] = [];
  let used = 0;
  for (let i = 0; i < facets.length; i += 1) {
    const pillW = widths[i]!;
    const nextUsed = used + (visible.length > 0 ? gap : 0) + pillW;
    // Always reserve room for `gap + moreWidth` since at least one facet will overflow.
    if (nextUsed + gap + moreWidth <= usable) {
      visible.push(facets[i]!.id);
      used = nextUsed;
    } else {
      break;
    }
  }

  // Always show at least 1 primary facet if possible, even on extreme widths.
  if (visible.length === 0 && facets.length > 0 && widths[0]! + gap + moreWidth <= usable) {
    visible.push(facets[0]!.id);
    used = widths[0]!;
  }

  const overflow = facets.slice(visible.length).map((f) => f.id);
  const totalUsed = used + (visible.length > 0 ? gap : 0) + moreWidth;
  return {
    visible,
    overflow,
    gap,
    padX,
    compactMore,
    usedWidth: totalUsed,
  };
}

/**
 * Conservative natural body height estimate for `FilterPickerPopover` (with 1.15x safety margin)
 * using actual card width, Dynamic Type scale, and wrapped extension chip widths so narrow viewports
 * or custom extension lists switch to bounded scrolling before clipping.
 */
export function filterPickerBodyHeight(params: {
  readonly kind: "color" | "shape" | "rating" | "type" | "more" | "active";
  readonly cardWidth: number;
  readonly textScale: number;
  readonly overflowCount: number;
  readonly activeCount: number;
  readonly ratingChoiceCount: number;
  readonly kindCount: number;
  readonly extOptions: readonly string[];
  readonly colorCount: number;
}): number {
  const scale = Math.max(1, Number.isFinite(params.textScale) ? params.textScale : 1);
  const innerW = Math.max(180, params.cardWidth - 24);
  let raw = 220;
  switch (params.kind) {
    case "more":
      raw = 30 + params.overflowCount * Math.ceil(45 * scale);
      break;
    case "active":
      raw = 42 + Math.max(1, params.activeCount) * Math.ceil(45 * scale);
      break;
    case "shape":
      raw = 30 + 5 * Math.ceil(45 * scale);
      break;
    case "rating":
      raw = 40 + 52 + Math.ceil(45 * scale) + params.ratingChoiceCount * Math.ceil(45 * scale);
      break;
    case "type": {
      let extRows = 1;
      let rowW = 0;
      for (const ext of params.extOptions) {
        const pillW = Math.ceil(22 + measureLabelWidth(ext.toUpperCase(), scale)) + 6;
        if (rowW > 0 && rowW + pillW > innerW) {
          extRows += 1;
          rowW = pillW;
        } else {
          rowW += pillW;
        }
      }
      raw = 42 + Math.ceil(params.kindCount / 2) * Math.ceil(46 * scale) + 12 + 30 + extRows * Math.ceil(44 * scale) + 60;
      break;
    }
    case "color":
      raw = 46 + Math.ceil(params.colorCount / 3) * Math.ceil(46 * scale) + 12;
      break;
  }
  return Math.ceil(raw * 1.15);
}
