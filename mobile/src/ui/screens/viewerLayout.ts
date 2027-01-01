import type { MenuAnchor } from "../chrome/ChromeMenu.tsx";
import { RAIL_BUTTON, RAIL_CAPSULE_PAD } from "../chrome/geometry.ts";
import { RAW_EXTENSIONS, type PhoenixItem } from "../protocol.ts";
import { timecode } from "../videoSession.ts";

/**
 * Bottom offset (in points) for the Viewer's floating bottom menu bar, filmstrip, and video
 * transport dock. On iOS, tucks slightly (`insetsBottom - 4`) into the generous home-indicator
 * inset. On Android, adds 12pt clearance above the system navigation bar (`insetsBottom`) so
 * the action pill and video transport are never clipped by 3-button or gesture navigation.
 */
export function viewerBottomDockMargin(insetsBottom: number, isIos: boolean): number {
  const safeBottom = Number.isFinite(insetsBottom) && insetsBottom > 0 ? insetsBottom : 0;
  if (isIos) return safeBottom > 0 ? Math.max(16, safeBottom - 4) : 16;
  return Math.max(16, safeBottom + 12);
}

/**
 * Resolves the effective bottom safe-area inset for Viewer chrome while latching the last
 * non-zero inset across temporary Android `systemBars()` hide/show fades so the bottom dock
 * does not snap vertically mid-fade. In immersive `videoFullscreen`, honors `0` immediately.
 */
export function resolveStableBottomInset(params: {
  readonly liveBottom: number;
  readonly latchedBottom: number;
  readonly videoFullscreen: boolean;
}): number {
  const live = Number.isFinite(params.liveBottom) && params.liveBottom > 0 ? params.liveBottom : 0;
  if (live > 0) return live;
  if (params.videoFullscreen) return 0;
  return Number.isFinite(params.latchedBottom) && params.latchedBottom > 0 ? params.latchedBottom : 0;
}

/**
 * Computes full-bleed media width (yielding only to a docked inspector) alongside safe chrome
 * bounds (excluding the asymmetric Duo side rail and docked inspector). Central playback
 * controls always align to `mediaWidth / 2` so Play sits dead-center on the video canvas, while
 * bottom transport and title chrome stay cleanly within `[chromeLeft .. chromeLeft + chromeWidth]`.
 */
export function viewerStageGeometry(params: {
  readonly windowWidth: number;
  readonly contentX: number;
  readonly contentW: number;
  readonly safeLeft: number;
  readonly safeRight: number;
  readonly inspectorWidth: number;
  readonly hasMeasuredInspector: boolean;
}) {
  const { windowWidth, contentX, contentW, safeLeft, safeRight, inspectorWidth, hasMeasuredInspector } = params;
  const inset =
    inspectorWidth === 0
      ? 0
      : inspectorWidth + (hasMeasuredInspector ? 1 : 0) + Math.max(0, windowWidth - (contentX + contentW));
  const mediaWidth = Math.max(200, windowWidth - inset);
  const chromeLeft = Math.max(contentX, safeLeft);
  const chromeRight = Math.max(inset, windowWidth - contentX - contentW, safeRight);
  const chromeWidth = Math.max(200, windowWidth - chromeRight - chromeLeft);
  const chromeCenterX = chromeLeft + chromeWidth / 2;
  const mediaCenterX = mediaWidth / 2;
  return { inset, mediaWidth, mediaCenterX, chromeLeft, chromeRight, chromeWidth, chromeCenterX };
}

export function playbackCluster(seekable: boolean, durationMs: number, ended: boolean) {
  const play = 88;
  const skip = 56;
  const gap = 20;
  const showSkips = seekable && durationMs >= 10_000 && !ended;
  return { play, skip, showSkips, offset: (play + skip) / 2 + gap };
}

/** Keep the seek surface fixed as the clock crosses minute or hour boundaries.
 * Match NumericLabel's digit, colon and minus slots, reserving the full duration. */
export function timelineLayout(width: number, durationMs: number, fontSize: number, fraction: number) {
  const pad = 14;
  const digits = timecode(durationMs).split(":");
  const clock = digits.join("").length * Math.ceil(fontSize * 0.64) + (digits.length - 1) * Math.ceil(fontSize * 0.32);
  const available = width - 2 * pad;
  const elapsedWidth = Math.min(clock + 8, Math.floor((available - 48 - fontSize) / 2));
  const toggleWidth = Math.max(44, elapsedWidth + fontSize);
  const trackWidth = available - elapsedWidth - toggleWidth;
  const bubbleWidth = Math.min(width, clock + 28);
  const position = pad + elapsedWidth + fraction * trackWidth;
  const bubbleLeft = Math.max(0, Math.min(width - bubbleWidth, position - bubbleWidth / 2));
  return { pad, elapsedWidth, toggleWidth, trackWidth, bubbleWidth, bubbleLeft };
}

/**
 * Computes a centered darkroom top-bar action budget and gutter balance so the viewer title pill
 * stays horizontally centered across phones, Duo poses, and iPad split/docked-inspector widths
 * without colliding with Back or the trailing action capsule.
 */
export function darkTopBarLayout(params: {
  readonly width: number;
  readonly leading: number;
  readonly actionCount: number;
  readonly maxActions: number;
  readonly hasBack: boolean;
}) {
  const { width, leading, actionCount, maxActions, hasBack } = params;
  const minCenteredTitle = 144;
  const titleSidePad = hasBack ? 16 : 8;
  const symmetricBudget = Math.floor(
    (width - 32 - titleSidePad - minCenteredTitle - 4 * RAIL_CAPSULE_PAD) / (2 * RAIL_BUTTON),
  );
  const budget = Math.max(1, Math.min(maxActions, symmetricBudget));
  const inlineCount = actionCount > budget ? budget - 1 : actionCount;
  const hasOverflow = actionCount > inlineCount;
  const count = inlineCount + (hasOverflow ? 1 : 0);
  const trailing = count > 0 ? count * RAIL_BUTTON + 2 * RAIL_CAPSULE_PAD : 0;
  const innerAvail = Math.max(0, width - 32 - leading - trailing - titleSidePad);
  const rawBalance = hasBack ? trailing - leading : 0;
  const maxBalance = Math.max(0, innerAvail - 112);
  const balance =
    Math.abs(rawBalance) <= maxBalance
      ? rawBalance
      : Math.sign(rawBalance) * maxBalance;
  const titleWidth = Math.max(0, innerAvail - Math.abs(balance));
  return { budget, count, trailing, balance, titleWidth };
}

/**
 * Computes an exact whole-stride filmstrip width and dead-center `0.5` anchor alignment.
 * When items overflow the viewport, prefers an odd slot count (for capacity >= 3) so the
 * active thumbnail sits dead-center with an exact integer stride offset and zero edge clipping.
 * When all items fit inside the strip width, sizes tightly to `itemCount * stride` so the
 * entire strip centers cleanly at `chromeCenterX`.
 */
export function filmstripLayout(maxWidth: number, itemCount: number, stride = 52) {
  const capacity = Math.max(1, Math.floor(maxWidth / stride));
  const clampedCount = Math.max(1, itemCount);
  const overflowing = clampedCount > capacity;
  const visibleCount = overflowing
    ? capacity > 2 && capacity % 2 === 0
      ? capacity - 1
      : capacity
    : clampedCount;
  const width = visibleCount * stride;
  return { visibleCount, width, anchorAlignment: 0.5 as const };
}

/** Maximum original file size (12 MiB) eligible for background neighbour prefetching. */
export const ORIGINAL_PREFETCH_MAX_BYTES = 12 * 1024 * 1024;
/** Maximum pixel count (16 MP) eligible for background neighbour prefetching. */
export const ORIGINAL_PREFETCH_MAX_PIXELS = 16_000_000;

const SKIP_ORIGINAL_PREFETCH_EXTS: ReadonlySet<string> = new Set([
  "svg",
  "svgz",
  "psd",
  "pdf",
  "raw",
  ...RAW_EXTENSIONS,
  "tif",
  "tiff",
  "bmp",
]);

/**
 * Returns true only for ordinary static images that native decoders handle cheaply, avoiding
 * videos, audio, PDFs, animated GIFs, SVGs, PSDs, RAWs, and huge originals so the 3-slot
 * original image loader pool is never thrashed.
 */
export function shouldPrefetchOriginal(
  item: Pick<PhoenixItem, "kind" | "ext" | "size" | "width" | "height"> | undefined,
): boolean {
  if (!item || item.kind !== "image") return false;
  const ext = item.ext.trim().replace(/^\.+/, "").toLowerCase();
  if (ext && SKIP_ORIGINAL_PREFETCH_EXTS.has(ext)) return false;
  if (item.size > ORIGINAL_PREFETCH_MAX_BYTES) return false;
  if (item.width > 0 && item.height > 0 && item.width * item.height > ORIGINAL_PREFETCH_MAX_PIXELS) {
    return false;
  }
  return true;
}

/**
 * Returns relative offsets (`[-1, 1]` or `[1, -1]`) for warming adjacent originals without
 * thrashing the 3-slot `originals` LRU cache: promotes the previously visited neighbour first
 * so the 2-away entry becomes LRU and is evicted when fetching the new travel-direction item.
 */
export function neighbourOriginalOrder(index: number, prevIndex: number | null): readonly [number, number] {
  if (prevIndex !== null && prevIndex - index === 1) {
    return [1, -1];
  }
  return [-1, 1];
}

export interface FilmstripPrefetchPlan {
  /** Priority-ordered indices into the rendered filmstrip entries array. */
  readonly indices: readonly number[];
  /** Inclusive visible entry range `[visibleStart, visibleEnd]`. */
  readonly visibleStart: number;
  readonly visibleEnd: number;
}

/**
 * Computes the visible filmstrip window plus a directional lookahead buffer in priority order
 * (visible thumbnails first, then scroll-direction lookahead nearest-first, then trailing buffer).
 */
export function filmstripPrefetchWindow(params: {
  readonly itemCount: number;
  readonly scrollX: number;
  readonly viewportWidth: number;
  readonly stride: number;
  readonly direction?: -1 | 0 | 1;
  readonly leadBuffer?: number;
  readonly trailBuffer?: number;
}): FilmstripPrefetchPlan {
  const {
    itemCount,
    scrollX,
    viewportWidth,
    stride,
    direction = 0,
    leadBuffer = 14,
    trailBuffer = 6,
  } = params;
  if (itemCount <= 0 || stride <= 0) {
    return { indices: [], visibleStart: 0, visibleEnd: -1 };
  }
  const safeX = Math.max(0, Number.isFinite(scrollX) ? scrollX : 0);
  const safeViewport = Math.max(stride, Number.isFinite(viewportWidth) ? viewportWidth : stride);
  const last = itemCount - 1;
  const visibleStart = Math.max(0, Math.min(last, Math.floor(safeX / stride)));
  const visibleEnd = Math.max(visibleStart, Math.min(last, Math.ceil((safeX + safeViewport) / stride) - 1));

  const indices: number[] = [];
  if (direction > 0) {
    const leadEnd = Math.min(last, visibleEnd + Math.max(0, leadBuffer));
    const trailStart = Math.max(0, visibleStart - Math.min(Math.max(0, trailBuffer), 4));
    for (let i = visibleStart; i <= visibleEnd; i++) indices.push(i);
    for (let i = visibleEnd + 1; i <= leadEnd; i++) indices.push(i);
    for (let i = visibleStart - 1; i >= trailStart; i--) indices.push(i);
  } else if (direction < 0) {
    const leadStart = Math.max(0, visibleStart - Math.max(0, leadBuffer));
    const trailEnd = Math.min(last, visibleEnd + Math.min(Math.max(0, trailBuffer), 4));
    for (let i = visibleEnd; i >= visibleStart; i--) indices.push(i);
    for (let i = visibleStart - 1; i >= leadStart; i--) indices.push(i);
    for (let i = visibleEnd + 1; i <= trailEnd; i++) indices.push(i);
  } else {
    const center = Math.floor((visibleStart + visibleEnd) / 2);
    const rangeStart = Math.max(0, visibleStart - Math.max(0, trailBuffer));
    const rangeEnd = Math.min(last, visibleEnd + Math.max(0, trailBuffer));
    indices.push(center);
    const maxOffset = Math.max(center - rangeStart, rangeEnd - center);
    for (let d = 1; d <= maxOffset; d++) {
      if (center + d <= rangeEnd) indices.push(center + d);
      if (center - d >= rangeStart) indices.push(center - d);
    }
  }
  return { indices, visibleStart, visibleEnd };
}

export interface PrefetchDeduper {
  /** Returns true the first time `id` is claimed within the active LRU window, false if already warm. */
  claim(id: string): boolean;
  has(id: string): boolean;
  clear(): void;
  readonly size: number;
}

/**
 * Bounded LRU set matching the thumbnail loader pool so scrolling back and forth does not spam
 * redundant prefetch calls while still allowing evicted far-away items to re-warm on return.
 */
export function createPrefetchDeduper(maxEntries = 160): PrefetchDeduper {
  const limit = Math.max(1, Math.trunc(maxEntries));
  const seen = new Set<string>();
  return {
    claim(id: string): boolean {
      if (seen.has(id)) {
        // Refresh recency without re-triggering a prefetch.
        seen.delete(id);
        seen.add(id);
        return false;
      }
      seen.add(id);
      if (seen.size > limit) {
        const oldest = seen.values().next();
        if (!oldest.done) seen.delete(oldest.value);
      }
      return true;
    },
    has(id: string): boolean {
      return seen.has(id);
    },
    clear(): void {
      seen.clear();
    },
    get size(): number {
      return seen.size;
    },
  };
}

export const RATING_POPOVER_WIDTH = 272;
export const RATING_POPOVER_HEIGHT = 48;

export interface RailRatingPopoverGeometry {
  readonly left: number;
  readonly top: number;
  readonly width: number;
  readonly height: number;
  readonly from: "scaleFromRight" | "scaleFromLeft";
}

/**
 * Positions the floating rail rating popover directly beside the anchored star button,
 * protruding inward from the rail edge and clamped within safe window bounds.
 */
export function railRatingPopoverLayout(params: {
  readonly anchor: MenuAnchor;
  readonly windowWidth: number;
  readonly windowHeight: number;
  readonly safeLeft: number;
  readonly safeRight: number;
  readonly safeTop: number;
  readonly safeBottom: number;
  readonly popoverWidth?: number;
  readonly popoverHeight?: number;
  readonly margin?: number;
}): RailRatingPopoverGeometry {
  const {
    anchor,
    windowWidth,
    windowHeight,
    safeLeft,
    safeRight,
    safeTop,
    safeBottom,
    popoverWidth = RATING_POPOVER_WIDTH,
    popoverHeight = RATING_POPOVER_HEIGHT,
    margin = 12,
  } = params;
  const width = Math.min(popoverWidth, Math.max(0, windowWidth - margin * 2));
  const height = popoverHeight;

  const wantedTop =
    anchor.align === "bottom"
      ? anchor.y - height
      : anchor.y + (RAIL_BUTTON - height) / 2;
  const minTop = Math.max(margin, safeTop + margin);
  const maxTop = Math.max(minTop, windowHeight - safeBottom - height - margin);
  const top = Math.max(minTop, Math.min(wantedTop, maxTop));

  let left: number;
  if (anchor.side === "right") {
    const idealLeft = windowWidth - anchor.inset - width;
    const minLeft = Math.max(margin, safeLeft + margin);
    const maxLeft = Math.max(minLeft, windowWidth - width - margin);
    left = Math.max(minLeft, Math.min(idealLeft, maxLeft));
  } else {
    const idealLeft = anchor.inset;
    const minLeft = margin;
    const maxLeft = Math.max(minLeft, windowWidth - Math.max(margin, safeRight + margin) - width);
    left = Math.max(minLeft, Math.min(idealLeft, maxLeft));
  }

  return {
    left: Math.round(left),
    top: Math.round(top),
    width,
    height,
    from: anchor.side === "right" ? "scaleFromRight" : "scaleFromLeft",
  };
}
