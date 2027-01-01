// Pure hysteretic scroll-bottom detection and bottom-chrome geometry for sliding panels
// (ContentSheet, docked Inspector, docked Sidebar, drawer Sidebar). Kept free of NitroUI
// and React imports so unit tests can prove zero oscillation directly under Node.

export const PANEL_SCROLL_ENTER_THRESHOLD = 4;
export const PANEL_SCROLL_EXIT_BUFFER = 24;

export interface ScrollBottomSample {
  /** Current vertical scroll offset in points (`event.contentOffset.y`). */
  readonly scrollY: number;
  /** Visible viewport height of the scrollable view in points. */
  readonly viewportHeight: number;
  /** Total scrollable content height in points. */
  readonly contentHeight: number;
}

export interface ScrollBottomOptions {
  /** Distance from bottom (pt) at or below which we enter `atBottom`. Default: 4. */
  readonly enterThreshold?: number;
  /** Extra scroll-up distance (pt) past `bottomMargin` required to leave `atBottom`. Default: 24. */
  readonly exitBuffer?: number;
  /** Maximum points by which the panel's scrollable viewport shrinks while `atBottom` is true. Default: 0. */
  readonly bottomMargin?: number;
}

/**
 * Pure hysteretic transition for panel bottom-edge detection.
 *
 * When a panel switches from flush (`bottomMargin = 0`) to bottom-rounded (`bottomMargin = M`),
 * its inner `ScrollView` / `List` viewport shrinks by up to `M` while `scrollY` has not moved,
 * increasing `contentHeight - (scrollY + viewportHeight)` by at most `+M`.
 * Because `exitThreshold = enterThreshold + bottomMargin + exitBuffer`:
 * - Entering `atBottom` (`dist <= enterThreshold`) yields post-shrink `dist <= enterThreshold + M < exitThreshold`,
 *   so it stays `true` without bouncing back.
 * - Leaving `atBottom` (`dist > exitThreshold`) yields post-grow `dist > enterThreshold + exitBuffer > enterThreshold`,
 *   so it stays `false` without bouncing back.
 */
export function nextScrollBottomState(
  prevAtBottom: boolean,
  sample: ScrollBottomSample,
  options: ScrollBottomOptions = {},
): boolean {
  const { scrollY, viewportHeight, contentHeight } = sample;
  if (
    !Number.isFinite(scrollY) ||
    !Number.isFinite(viewportHeight) ||
    !Number.isFinite(contentHeight) ||
    viewportHeight <= 0 ||
    contentHeight <= 0
  ) {
    return prevAtBottom;
  }

  const enterThreshold = Math.max(0, options.enterThreshold ?? PANEL_SCROLL_ENTER_THRESHOLD);
  const bottomMargin = Math.max(0, options.bottomMargin ?? 0);
  const exitBuffer = Math.max(0, options.exitBuffer ?? PANEL_SCROLL_EXIT_BUFFER);
  const exitThreshold = enterThreshold + bottomMargin + exitBuffer;

  const distanceFromBottom = contentHeight - (scrollY + viewportHeight);
  if (!prevAtBottom) {
    return distanceFromBottom <= enterThreshold;
  }
  return distanceFromBottom <= exitThreshold;
}

/**
 * Bottom padding (in points) for bottom-anchored footers, toolbars, and stage insets.
 * On iOS, `insets.bottom` already includes visual air around the thin home indicator, so
 * `Math.max(baseInset, insets.bottom)` is sufficient. On Android, `insets.bottom` is the exact
 * height of the system navigation bar (3-button or gesture), so `baseInset` is added on top
 * so interactive controls never touch or sit behind the navigation bar.
 */
export function safeBottomPadding(insetsBottom: number, baseInset: number, isIos: boolean): number {
  const safeBottom = Number.isFinite(insetsBottom) && insetsBottom > 0 ? insetsBottom : 0;
  const pad = Math.max(0, Number.isFinite(baseInset) ? baseInset : 0);
  return isIos ? Math.max(pad, safeBottom) : safeBottom + pad;
}

/**
 * Bottom padding (in points) for the Sidebar footer (library switcher, sync queue, settings).
 * On iOS with a home indicator (`insets.bottom > 0`), tucks slightly closer (`insets.bottom - 14`)
 * within the 34pt home-indicator region. On Android, clears the full system navigation bar with
 * an 8pt margin so the footer is never obscured by 3-button or gesture navigation.
 */
export function resolveSidebarBottomInset(insetsBottom: number, isIos: boolean): number {
  const safeBottom = Number.isFinite(insetsBottom) && insetsBottom > 0 ? insetsBottom : 0;
  if (isIos) return safeBottom > 0 ? Math.max(8, safeBottom - 14) : 8;
  return safeBottom + 8;
}

/**
 * Computes the inner height passed to `<Sidebar>` so it never overflows its outer host container.
 * In non-glass mode (Android, iOS < 26, Reduce Transparency), the outer sidebar container has
 * `height: windowHeight - keyboardLift`, `paddingTop: topInset`, and `overflow: "hidden"`, so
 * `<Sidebar>` must subtract `topInset` instead of using the full window height.
 */
export function resolveSidebarContentHeight(params: {
  readonly windowHeight: number;
  readonly topInset: number;
  readonly keyboardLift: number;
  readonly useGlassPanels: boolean;
  readonly glassPanelHeight: number;
}): number {
  if (params.useGlassPanels) {
    return Number.isFinite(params.glassPanelHeight) ? Math.max(0, params.glassPanelHeight) : 0;
  }
  const height = Number.isFinite(params.windowHeight) ? Math.max(0, params.windowHeight) : 0;
  const top = Number.isFinite(params.topInset) ? Math.max(0, params.topInset) : 0;
  const lift = Number.isFinite(params.keyboardLift) ? Math.max(0, params.keyboardLift) : 0;
  return Math.max(0, height - top - lift);
}

/**
 * Bottom margin (in points) applied to a panel when scrolled to the bottom.
 * Clears the bottom safe area on notched iPhones / iPads, adds `baseInset` above the system
 * navigation bar on Android (`isIos: false`), falls back to `baseInset` on 0-inset screens,
 * and returns `0` while the keyboard is visible.
 */
export function panelBottomMargin(
  insetsBottom: number,
  options: { readonly baseInset?: number; readonly keyboard?: number; readonly isIos?: boolean } = {},
): number {
  if ((options.keyboard ?? 0) > 0) return 0;
  const rawBase = options.baseInset ?? 10;
  const baseInset = Number.isFinite(rawBase) ? Math.max(0, rawBase) : 10;
  const safeBottom = Number.isFinite(insetsBottom) && insetsBottom > 0 ? insetsBottom : 0;
  if (options.isIos === false) return Math.round(safeBottom) + baseInset;
  return Math.max(baseInset, Math.round(safeBottom));
}

export type PanelCorner = "topLeft" | "topRight" | "bottomLeft" | "bottomRight";

export interface PanelBottomChrome {
  readonly roundedBottom: boolean;
  readonly bottomMargin: number;
  /** Corners masked by `cornerRadius`: top-only when flush, all four when scrolled to bottom. */
  readonly maskedCorners: readonly PanelCorner[];
  /** Bottom extension (and matching bottom padding) pushing LiquidGlassView off-edge when flush; 0 when rounded. */
  readonly glassBottomExtension: number;
  /** Resulting visible panel height after subtracting `bottomMargin`. */
  readonly panelHeight: number;
}

const TOP_CORNERS: readonly PanelCorner[] = ["topLeft", "topRight"];
const ALL_CORNERS: readonly PanelCorner[] = ["topLeft", "topRight", "bottomLeft", "bottomRight"];

/**
 * Resolves the corner mask, bottom margin, visible panel height, and inner LiquidGlassView
 * extension for a panel shell (`ContentSheet`, docked `Inspector`, docked `Sidebar`, drawer `Sidebar`).
 */
export function resolvePanelBottomChrome(params: {
  readonly baseHeight: number;
  readonly cornerRadius: number;
  readonly atBottom: boolean;
  readonly bottomMargin: number;
  readonly minHeight?: number;
}): PanelBottomChrome {
  const minHeight = params.minHeight ?? 120;
  const baseHeight = Math.max(0, params.baseHeight);
  const roundedBottom = params.atBottom && baseHeight > minHeight;
  const effectiveMargin = roundedBottom
    ? Math.max(0, Math.min(params.bottomMargin, Math.max(0, baseHeight - minHeight)))
    : 0;
  return {
    roundedBottom,
    bottomMargin: effectiveMargin,
    maskedCorners: roundedBottom ? ALL_CORNERS : TOP_CORNERS,
    glassBottomExtension: roundedBottom ? 0 : Math.max(0, params.cornerRadius),
    panelHeight: Math.max(0, baseHeight - effectiveMargin),
  };
}
