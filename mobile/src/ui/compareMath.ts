// Pure 2-up side-by-side compare geometry, linked/unlinked zoom+pan math, and candidate navigation.
// Zero native/UI imports so `node --test` executes every invariant directly.

import { GridPrefetcher } from "./gridPrefetch.ts";
import {
  constrainPan,
  doubleTapFocalZoom,
  focalZoom,
  reprojectPan,
  type Point,
  type StageSize,
} from "./viewerMath.ts";

export type CompareSide = "left" | "right";
export type CompareLayoutMode = "auto" | "side-by-side" | "stacked";
export type ResolvedCompareLayout = "side-by-side" | "stacked";

export interface CompareRect {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

export interface CompareLayout {
  readonly resolved: ResolvedCompareLayout;
  readonly gap: number;
  readonly paneWidth: number;
  readonly paneHeight: number;
  readonly left: CompareRect;
  readonly right: CompareRect;
}

export interface PaneTransform {
  readonly zoom: number;
  readonly offset: Point;
}

export interface CompareZoomState {
  readonly linked: boolean;
  readonly left: PaneTransform;
  readonly right: PaneTransform;
}

export interface CompareStageSizes {
  readonly left: StageSize;
  readonly right: StageSize;
}

export interface CompareSelectionState {
  readonly ids: readonly string[];
  readonly leftIndex: number;
  readonly rightIndex: number;
}

export const COMPARE_WIDE_BREAKPOINT = 700;
export const COMPARE_DEFAULT_GAP = 6;
export const IDENTITY_TRANSFORM: PaneTransform = { zoom: 1, offset: { x: 0, y: 0 } };

export function peerSide(side: CompareSide): CompareSide {
  return side === "left" ? "right" : "left";
}

/**
 * Resolves `"auto"` to side-by-side in landscape or wide (>= 700pt) viewports and stacked
 * top/bottom in narrow portrait viewports. Explicit overrides always win.
 */
export function resolveCompareLayoutMode(
  viewportWidth: number,
  viewportHeight: number,
  mode: CompareLayoutMode,
): ResolvedCompareLayout {
  if (mode === "side-by-side" || mode === "stacked") return mode;
  return viewportWidth >= viewportHeight || viewportWidth >= COMPARE_WIDE_BREAKPOINT
    ? "side-by-side"
    : "stacked";
}

export function cycleCompareLayoutMode(mode: CompareLayoutMode): CompareLayoutMode {
  if (mode === "auto") return "side-by-side";
  if (mode === "side-by-side") return "stacked";
  return "auto";
}

/** Computes exact pixel rects for the two compare panes inside the stage area. */
export function computeCompareLayout(params: {
  readonly viewportWidth: number;
  readonly viewportHeight: number;
  readonly mode: CompareLayoutMode;
  readonly gap?: number;
}): CompareLayout {
  const width = Math.max(1, params.viewportWidth);
  const height = Math.max(1, params.viewportHeight);
  const gap = Math.max(0, params.gap ?? COMPARE_DEFAULT_GAP);
  const resolved = resolveCompareLayoutMode(width, height, params.mode);

  if (resolved === "side-by-side") {
    const paneWidth = Math.max(1, (width - gap) / 2);
    const paneHeight = height;
    return {
      resolved,
      gap,
      paneWidth,
      paneHeight,
      left: { x: 0, y: 0, width: paneWidth, height: paneHeight },
      right: { x: paneWidth + gap, y: 0, width: paneWidth, height: paneHeight },
    };
  }

  const paneWidth = width;
  const paneHeight = Math.max(1, (height - gap) / 2);
  return {
    resolved,
    gap,
    paneWidth,
    paneHeight,
    left: { x: 0, y: 0, width: paneWidth, height: paneHeight },
    right: { x: 0, y: paneHeight + gap, width: paneWidth, height: paneHeight },
  };
}

export function createCompareZoomState(linked = true): CompareZoomState {
  return {
    linked,
    left: IDENTITY_TRANSFORM,
    right: IDENTITY_TRANSFORM,
  };
}

/** Projects a transform from one pane onto its peer, preserving relative framing within bounds. */
export function projectTransformToPeer(
  transform: PaneTransform,
  from: StageSize,
  to: StageSize,
): PaneTransform {
  const zoom = transform.zoom;
  if (zoom <= 1) return { zoom, offset: { x: 0, y: 0 } };
  return {
    zoom,
    offset: reprojectPan(transform.offset, zoom, from, to),
  };
}

function updateZoomForSide(
  state: CompareZoomState,
  side: CompareSide,
  nextActive: PaneTransform,
  sizes: CompareStageSizes,
): CompareZoomState {
  const other = peerSide(side);
  if (state.linked) {
    const nextPeer = projectTransformToPeer(nextActive, sizes[side], sizes[other]);
    return side === "left"
      ? { linked: true, left: nextActive, right: nextPeer }
      : { linked: true, left: nextPeer, right: nextActive };
  }
  return side === "left"
    ? { linked: false, left: nextActive, right: state.right }
    : { linked: false, left: state.left, right: nextActive };
}

/** Applies a pinch gesture on `side`, mirroring zoom+pan to the peer pane when `state.linked`. */
export function applyComparePinch(params: {
  readonly state: CompareZoomState;
  readonly side: CompareSide;
  readonly start: PaneTransform;
  readonly scale: number;
  readonly focus: Point;
  readonly startFocus?: Point;
  readonly ended: boolean;
  readonly sizes: CompareStageSizes;
}): CompareZoomState {
  const { state, side, start, scale, focus, startFocus = focus, ended, sizes } = params;
  const raw = focalZoom(start.zoom, scale, focus, start.offset, ended, startFocus);
  const constrained: PaneTransform = {
    zoom: raw.zoom,
    offset: constrainPan(raw.offset, raw.zoom, sizes[side]),
  };
  return updateZoomForSide(state, side, constrained, sizes);
}

/** Applies a pan drag on `side`, mirroring constrained pan to the peer pane when `state.linked`. */
export function applyComparePan(params: {
  readonly state: CompareZoomState;
  readonly side: CompareSide;
  readonly startOffset: Point;
  readonly delta: Point;
  readonly sizes: CompareStageSizes;
}): CompareZoomState {
  const { state, side, startOffset, delta, sizes } = params;
  const current = state[side];
  const constrained: PaneTransform = {
    zoom: current.zoom,
    offset: constrainPan(
      { x: startOffset.x + delta.x, y: startOffset.y + delta.y },
      current.zoom,
      sizes[side],
    ),
  };
  return updateZoomForSide(state, side, constrained, sizes);
}

/** Applies double-tap focal zoom on `side`, syncing the peer pane when `state.linked`. */
export function applyCompareDoubleTap(params: {
  readonly state: CompareZoomState;
  readonly side: CompareSide;
  readonly stagePoint: Point;
  readonly sizes: CompareStageSizes;
  readonly targetZoom?: number;
}): CompareZoomState {
  const { state, side, stagePoint, sizes, targetZoom = 2.5 } = params;
  const current = state[side];
  const next = doubleTapFocalZoom(
    current.zoom,
    current.offset,
    stagePoint,
    sizes[side],
    targetZoom,
  );
  return updateZoomForSide(state, side, next, sizes);
}

/** Toggles linked zoom; when enabling link, aligns the peer pane to `masterSide`. */
export function setCompareLinked(
  state: CompareZoomState,
  linked: boolean,
  masterSide: CompareSide,
  sizes: CompareStageSizes,
): CompareZoomState {
  if (!linked) {
    return { linked: false, left: state.left, right: state.right };
  }
  const master = state[masterSide];
  const other = peerSide(masterSide);
  const syncedPeer = projectTransformToPeer(master, sizes[masterSide], sizes[other]);
  return masterSide === "left"
    ? { linked: true, left: master, right: syncedPeer }
    : { linked: true, left: syncedPeer, right: master };
}

export function swapCompareZoom(state: CompareZoomState): CompareZoomState {
  return {
    linked: state.linked,
    left: state.right,
    right: state.left,
  };
}

export function resetCompareZoom(state: CompareZoomState): CompareZoomState {
  return {
    linked: state.linked,
    left: IDENTITY_TRANSFORM,
    right: IDENTITY_TRANSFORM,
  };
}

/** Re-projects both transforms after layout mode or viewport dimensions change. */
export function reprojectCompareZoom(
  state: CompareZoomState,
  from: CompareStageSizes,
  to: CompareStageSizes,
): CompareZoomState {
  return {
    linked: state.linked,
    left: projectTransformToPeer(state.left, from.left, to.left),
    right: projectTransformToPeer(state.right, from.right, to.right),
  };
}

/** Builds initial compare candidate state, deduplicating ids and keeping left != right when possible. */
export function createCompareState(
  ids: readonly string[],
  leftIndex = 0,
  rightIndex = 1,
): CompareSelectionState {
  const unique: string[] = [];
  const seen = new Set<string>();
  for (const id of ids) {
    if (!seen.has(id)) {
      seen.add(id);
      unique.push(id);
    }
  }
  const n = unique.length;
  if (n === 0) return { ids: [], leftIndex: 0, rightIndex: 0 };
  if (n === 1) return { ids: unique, leftIndex: 0, rightIndex: 0 };
  const clampedLeft = Math.max(0, Math.min(n - 1, Math.trunc(leftIndex)));
  let clampedRight = Math.max(0, Math.min(n - 1, Math.trunc(rightIndex)));
  if (clampedRight === clampedLeft) {
    clampedRight = (clampedLeft + 1) % n;
  }
  return { ids: unique, leftIndex: clampedLeft, rightIndex: clampedRight };
}

export function swapComparePanes(state: CompareSelectionState): CompareSelectionState {
  if (state.ids.length < 2) return state;
  return {
    ids: state.ids,
    leftIndex: state.rightIndex,
    rightIndex: state.leftIndex,
  };
}

/**
 * Advances `side` to the next (or previous) candidate in `state.ids`, skipping the index
 * currently displayed in the opposite pane so the two panes never duplicate.
 */
export function advanceComparePane(
  state: CompareSelectionState,
  side: CompareSide,
  step: 1 | -1 = 1,
): CompareSelectionState {
  const n = state.ids.length;
  if (n <= 2) return state;
  const current = side === "left" ? state.leftIndex : state.rightIndex;
  const other = side === "left" ? state.rightIndex : state.leftIndex;
  let next = (current + step + n) % n;
  if (next === other) {
    next = (next + step + n) % n;
  }
  return side === "left"
    ? { ids: state.ids, leftIndex: next, rightIndex: state.rightIndex }
    : { ids: state.ids, leftIndex: state.leftIndex, rightIndex: next };
}

/** Keeps `keepSide` pinned and advances the opposite pane to the next candidate. */
export function keepComparePane(
  state: CompareSelectionState,
  keepSide: CompareSide,
): CompareSelectionState {
  return advanceComparePane(state, peerSide(keepSide), 1);
}

/**
 * Computes the un-clamped display aspect ratio of an item after non-destructive crop and quarter-turn
 * rotation (matching `ViewerScreen`'s `slideAspect`). Returns `0` when dimensions are unknown so
 * `constrainPan` falls back cleanly to the pane's own aspect ratio.
 */
export function compareItemAspect(
  item:
    | {
        readonly width?: number;
        readonly height?: number;
        readonly imageEdit?: {
          readonly turns?: number;
          readonly crop?: { readonly w: number; readonly h: number } | null;
        } | null;
      }
    | undefined,
): number {
  if (!item || !item.width || !item.height) return 0;
  const edit = item.imageEdit;
  const crop = edit?.crop;
  const cropFactor = crop && crop.w > 0 && crop.h > 0 ? crop.w / crop.h : 1;
  const ratio = (item.width / item.height) * cropFactor;
  if (!Number.isFinite(ratio) || ratio <= 0) return 0;
  return edit?.turns && Math.abs(edit.turns) % 2 === 1 ? 1 / ratio : ratio;
}

/**
 * Drops every candidate id for which `isAvailable(id)` returns `false` (for example after
 * re-locking a password-protected folder), preserving surviving pane pins cleanly.
 * Returns the original object reference when nothing changed so React state updates stay no-ops.
 */
export function pruneCompareIds(
  state: CompareSelectionState,
  isAvailable: (id: string) => boolean,
): CompareSelectionState {
  if (state.ids.every(isAvailable)) return state;
  let next = state;
  for (const id of state.ids) {
    if (!isAvailable(id)) {
      next = removeCompareId(next, id);
    }
  }
  return next;
}

/**
 * Removes `idToRemove` (e.g. after moving to Trash) while keeping the surviving pane pinned
 * to its item and pulling the next candidate into the vacated slot.
 */
export function removeCompareId(
  state: CompareSelectionState,
  idToRemove: string,
): CompareSelectionState {
  const removeAt = state.ids.indexOf(idToRemove);
  if (removeAt < 0) return state;
  const leftId = state.ids[state.leftIndex];
  const rightId = state.ids[state.rightIndex];
  const remaining = state.ids.filter((id) => id !== idToRemove);
  const n = remaining.length;
  if (n === 0) return { ids: [], leftIndex: 0, rightIndex: 0 };
  if (n === 1) return { ids: remaining, leftIndex: 0, rightIndex: 0 };

  const nextIndexFor = (keptId: string | undefined, removedSlotIndex: number): number => {
    if (keptId !== undefined && keptId !== idToRemove) {
      const idx = remaining.indexOf(keptId);
      if (idx >= 0) return idx;
    }
    return removedSlotIndex % n;
  };

  let leftIndex = nextIndexFor(leftId, removeAt);
  let rightIndex = nextIndexFor(rightId, removeAt);
  if (leftIndex === rightIndex) {
    if (leftId === idToRemove) {
      leftIndex = (rightIndex + 1) % n;
    } else {
      rightIndex = (leftIndex + 1) % n;
    }
  }
  return { ids: remaining, leftIndex, rightIndex };
}

/** Zoom factor above which a compare pane upgrades from view-sized bitmap decode to full resolution. */
export const COMPARE_FULL_RES_ZOOM_THRESHOLD = 1.05;

/** Default number of upcoming compare candidates prefetched ahead of Keep / Next transitions. */
export const COMPARE_PREFETCH_LOOKAHEAD = 2;

/** Returns true when a pane's zoom factor requires full-resolution original decoding. */
export function comparePaneFullResolution(zoom: number): boolean {
  return Number.isFinite(zoom) && zoom > COMPARE_FULL_RES_ZOOM_THRESHOLD;
}

/** Resolves per-pane full-resolution decode flags (`false` at 1x zoom, `true` when zoomed in). */
export function comparePanesFullResolution(
  state: CompareZoomState,
): { readonly left: boolean; readonly right: boolean } {
  return {
    left: comparePaneFullResolution(state.left.zoom),
    right: comparePaneFullResolution(state.right.zoom),
  };
}

/**
 * Returns priority-ordered upcoming candidate IDs for compare triage (interleaving the next
 * candidate for advancing the right pane and the left pane without duplicating visible panes),
 * capped at `maxCandidates` (default 2) so prefetching stays inside the original loader LRU pool.
 */
export function upcomingCompareCandidateIds(
  state: CompareSelectionState,
  maxCandidates = COMPARE_PREFETCH_LOOKAHEAD,
): string[] {
  const limit = Math.max(0, Math.trunc(maxCandidates));
  if (limit === 0 || state.ids.length <= 2) return [];
  const visible = new Set<string>();
  const leftId = state.ids[state.leftIndex];
  const rightId = state.ids[state.rightIndex];
  if (leftId !== undefined) visible.add(leftId);
  if (rightId !== undefined) visible.add(rightId);

  const out: string[] = [];
  const seen = new Set<string>(visible);
  let rightCursor = state;
  let leftCursor = state;
  const maxSteps = state.ids.length;

  for (let step = 0; step < maxSteps && out.length < limit; step++) {
    let added = false;

    const nextRight = advanceComparePane(rightCursor, "right", 1);
    rightCursor = nextRight;
    const rightCandidate = nextRight.ids[nextRight.rightIndex];
    if (rightCandidate !== undefined && !seen.has(rightCandidate)) {
      seen.add(rightCandidate);
      out.push(rightCandidate);
      added = true;
      if (out.length >= limit) break;
    }

    const nextLeft = advanceComparePane(leftCursor, "left", 1);
    leftCursor = nextLeft;
    const leftCandidate = nextLeft.ids[nextLeft.leftIndex];
    if (leftCandidate !== undefined && !seen.has(leftCandidate)) {
      seen.add(leftCandidate);
      out.push(leftCandidate);
      added = true;
    }

    if (!added) break;
  }

  return out;
}

export interface ComparePrefetchItem {
  readonly id: string;
  readonly kind: "image" | "animated_image" | "video" | "other";
  readonly ext: string;
  readonly size: number;
  readonly width: number;
  readonly height: number;
}

/**
 * Bounded, cancellable candidate prefetcher for Compare triage.
 * Warms thumbnails first with an `AbortSignal` and only warms eligible originals when still active,
 * aborting stale in-flight fetches whenever the compare queue changes or the screen blurs/unmounts.
 */
export class CompareCandidatePrefetcher {
  private readonly prefetcher: GridPrefetcher;
  private readonly lookahead: number;
  private readonly getItem: (id: string) => ComparePrefetchItem | undefined;
  private readonly isProtected: (id: string) => boolean;

  constructor(options: {
    readonly getItem: (id: string) => ComparePrefetchItem | undefined;
    readonly prefetchMedia: (
      id: string,
      kind: "thumbnail" | "original",
      signal: AbortSignal,
    ) => Promise<unknown> | void;
    readonly isProtected?: (id: string) => boolean;
    readonly shouldPrefetchOriginal?: (item: ComparePrefetchItem | undefined) => boolean;
    readonly maxConcurrent?: number;
    readonly lookahead?: number;
    readonly dedupLimit?: number;
  }) {
    this.getItem = options.getItem;
    this.isProtected = options.isProtected ?? (() => false);
    this.lookahead = Math.max(0, Math.trunc(options.lookahead ?? COMPARE_PREFETCH_LOOKAHEAD));
    const allowOriginal = options.shouldPrefetchOriginal ?? (() => true);
    this.prefetcher = new GridPrefetcher({
      maxConcurrent: options.maxConcurrent ?? 2,
      throttleMs: 0,
      dedupLimit: options.dedupLimit ?? 64,
      onPrefetch: async (id, signal) => {
        if (this.isProtected(id)) {
          throw new Error("protected");
        }
        const item = this.getItem(id);
        if (!item || item.kind === "other" || signal.aborted) return;
        const thumbPending = options.prefetchMedia(id, "thumbnail", signal);
        if (thumbPending) await thumbPending;
        if (signal.aborted) return;
        if (this.isProtected(id)) {
          throw new Error("protected");
        }
        const latestItem = this.getItem(id);
        if (!latestItem || !allowOriginal(latestItem)) return;
        const origPending = options.prefetchMedia(id, "original", signal);
        if (origPending) await origPending;
      },
    });
  }

  get inFlightCount(): number {
    return this.prefetcher.inFlightCount;
  }

  /** Updates the prefetched lookahead window for `state`, cancelling stale fetches immediately. */
  update(state: CompareSelectionState, active: boolean): readonly string[] {
    if (!active) {
      this.prefetcher.cancelPending();
      return [];
    }
    const upcoming = upcomingCompareCandidateIds(state, this.lookahead).filter((id) => {
      if (this.isProtected(id)) return false;
      const item = this.getItem(id);
      return item !== undefined && item.kind !== "other";
    });
    this.prefetcher.warm(upcoming);
    return upcoming;
  }

  /** Cancels all queued and in-flight candidate prefetches (on unmount, blur, or offline). */
  cancel(): void {
    this.prefetcher.cancelPending();
  }

  /** Cancels pending work and clears LRU dedup state (on server switch or folder lock change). */
  reset(): void {
    this.prefetcher.reset();
  }
}
