// Pure, native-free domain logic for Suzaku Mobile Video Power Tools (Track 10):
// 1. Frame stepping math (−1f / +1f, 1000 / fps ms defaulting to 30 fps = 33 ms)
// 2. Scrub preview thumbnail quantization, throttling, in-flight dedup & cancellation
// 3. Timestamp comment/note parsing (MM:SS / H:MM:SS) & insertion helpers
// 4. Fullscreen vertical edge-swipe brightness/volume gesture disambiguation & math
// 5. Active inline video controller registry (InfoScreen <-> ViewerScreen bridge)

import { buildApiUrl, type QueryValue } from "./protocol.ts";
import { dragAxis, type DragAxis } from "./viewerMath.ts";

/* ---------------------------------------------------------------------------------------
 * 1. Frame stepping math
 * ------------------------------------------------------------------------------------- */

export const DEFAULT_VIDEO_FPS = 30;
export const MIN_VIDEO_FPS = 1;
export const MAX_VIDEO_FPS = 240;

/**
 * Duration of one video frame in milliseconds (`Math.round(1000 / fps)`).
 * Defaults to 30 fps (`33 ms`) whenever `fps` is missing, non-finite, or out of bounds.
 */
export function frameStepMs(fps?: number | null): number {
  const effectiveFps =
    typeof fps === "number" && Number.isFinite(fps) && fps >= MIN_VIDEO_FPS && fps <= MAX_VIDEO_FPS
      ? fps
      : DEFAULT_VIDEO_FPS;
  return Math.max(1, Math.round(1000 / effectiveFps));
}

/**
 * Computes the clamped target timestamp in ms after stepping `direction` (`-1` or `+1`) by
 * `frames` (default 1) from `currentMs`, bounded to `[0, durationMs]`.
 */
export function stepFramePosition(
  currentMs: number,
  direction: -1 | 1,
  durationMs: number,
  fps?: number | null,
  frames = 1,
): number {
  const dur = Number.isFinite(durationMs) && durationMs > 0 ? Math.round(durationMs) : 0;
  if (dur <= 0) return 0;
  const cur = Number.isFinite(currentMs) ? Math.max(0, Math.min(dur, currentMs)) : 0;
  const count = Number.isFinite(frames) && frames > 0 ? Math.max(1, Math.round(frames)) : 1;
  const delta = direction * frameStepMs(fps) * count;
  return Math.max(0, Math.min(dur, Math.round(cur + delta)));
}

/* ---------------------------------------------------------------------------------------
 * 2. Scrub preview URL, quantization, throttling, deduplication & cancellation
 * ------------------------------------------------------------------------------------- */

/** Default scrub preview quantization bucket (1 second, matching phoenixd SCRUB_BUCKET_MS). */
export const SCRUB_PREVIEW_BUCKET_MS = 1000;
/** Minimum interval between network scrub preview requests while dragging. */
export const SCRUB_PREVIEW_THROTTLE_MS = 120;
/** Bounded in-memory LRU cache capacity per ScrubPreviewController (never persisted to disk). */
export const SCRUB_PREVIEW_MEMORY_LIMIT = 24;

/**
 * Quantizes a scrub position to the nearest `bucketMs` boundary, clamped to `[0, durationMs]`.
 * Matches `phoenix_media::video::quantize_scrub_ms`.
 */
export function quantizeScrubPreviewMs(
  positionMs: number,
  durationMs: number,
  bucketMs = SCRUB_PREVIEW_BUCKET_MS,
): number {
  const safeBucket = Number.isFinite(bucketMs) && bucketMs > 0 ? Math.round(bucketMs) : SCRUB_PREVIEW_BUCKET_MS;
  const safeDuration = Number.isFinite(durationMs) && durationMs > 0 ? Math.floor(durationMs) : 0;
  const clamped = Number.isFinite(positionMs)
    ? Math.max(0, safeDuration > 0 ? Math.min(safeDuration, positionMs) : positionMs)
    : 0;
  const rounded = Math.round(clamped / safeBucket) * safeBucket;
  return safeDuration > 0 ? Math.min(safeDuration, rounded) : Math.max(0, rounded);
}

/** Builds the authenticated `GET /api/item/scrubPreview?id=<id>&atMs=<ms>` URL. */
export function scrubPreviewUrl(baseUrl: string, itemId: string, atMs: number): string {
  const query: Record<string, QueryValue> = {
    id: itemId,
    atMs: Math.max(0, Math.round(Number.isFinite(atMs) ? atMs : 0)),
  };
  return buildApiUrl(baseUrl, "/api/item/scrubPreview", query);
}

export interface ScrubPreviewLayout {
  readonly bubbleWidth: number;
  readonly bubbleLeft: number;
  readonly imageWidth: number;
  readonly imageHeight: number;
}

/**
 * Computes floating scrub-preview bubble dimensions and horizontal clamping over a timeline
 * pill of `containerWidth`, matching aspect ratio (clamped `0.75..1.85`) and staying within
 * `[0, containerWidth - bubbleWidth]`.
 */
export function scrubBubbleLayout(params: {
  readonly containerWidth: number;
  readonly anchorX: number;
  readonly hasImage: boolean;
  readonly textOnlyWidth: number;
  readonly mediaAspect?: number;
}): ScrubPreviewLayout {
  const { containerWidth, anchorX, hasImage, textOnlyWidth, mediaAspect } = params;
  const safeContainer = Math.max(120, Math.round(containerWidth));
  if (!hasImage) {
    const bubbleWidth = Math.min(safeContainer, Math.max(56, Math.ceil(textOnlyWidth)));
    const bubbleLeft = Math.max(0, Math.min(safeContainer - bubbleWidth, Math.round(anchorX - bubbleWidth / 2)));
    return { bubbleWidth, bubbleLeft, imageWidth: 0, imageHeight: 0 };
  }
  const ratio =
    typeof mediaAspect === "number" && Number.isFinite(mediaAspect) && mediaAspect > 0
      ? Math.max(0.75, Math.min(1.85, mediaAspect))
      : 16 / 9;
  const maxImgW = Math.min(156, Math.max(96, safeContainer - 24));
  const maxImgH = 104;
  let imageWidth = maxImgW;
  let imageHeight = Math.round(imageWidth / ratio);
  if (imageHeight > maxImgH) {
    imageHeight = maxImgH;
    imageWidth = Math.round(imageHeight * ratio);
  }
  const pad = 6;
  const bubbleWidth = Math.min(safeContainer, imageWidth + pad * 2);
  const bubbleLeft = Math.max(0, Math.min(safeContainer - bubbleWidth, Math.round(anchorX - bubbleWidth / 2)));
  return { bubbleWidth, bubbleLeft, imageWidth: bubbleWidth - pad * 2, imageHeight };
}

export interface ScrubPreviewRequest {
  readonly itemId: string;
  readonly bucketMs: number;
  readonly signal: AbortSignal;
}

export interface ScrubPreviewState<T> {
  readonly itemId: string | null;
  readonly bucketMs: number | null;
  readonly frame: T | null;
  readonly loading: boolean;
}

export interface ScrubPreviewControllerOptions<T> {
  readonly fetchFrame: (req: ScrubPreviewRequest) => Promise<T | null>;
  readonly onChange: (state: ScrubPreviewState<T>) => void;
  readonly bucketMs?: number;
  readonly throttleMs?: number;
  readonly maxMemoryEntries?: number;
  readonly now?: () => number;
  readonly setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  readonly clearTimer?: (id: ReturnType<typeof setTimeout>) => void;
}

/**
 * Coordinates live scrub-preview requests during timeline drags:
 * - Quantizes timestamps to `bucketMs` (default 1000 ms)
 * - Throttles rapid sweeps (`throttleMs`, default 120 ms) so fast drags don't flood phoenixd
 * - Deduplicates repeated requests for the same `(itemId, bucketMs)` while in flight or cached
 * - Aborts stale in-flight requests immediately when the drag moves to a new bucket or ends
 * - Strictly in-memory LRU (NEVER touches disk); protected items skip memory caching completely
 *   and purge any held frame the instant scrubbing ends.
 */
export class ScrubPreviewController<T> {
  private readonly fetchFrame: (req: ScrubPreviewRequest) => Promise<T | null>;
  private readonly onChange: (state: ScrubPreviewState<T>) => void;
  private readonly bucketMs: number;
  private readonly throttleMs: number;
  private readonly maxMemoryEntries: number;
  private readonly now: () => number;
  private readonly setTimer: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  private readonly clearTimer: (id: ReturnType<typeof setTimeout>) => void;

  private readonly memoryCache = new Map<string, T>();
  private inFlight: { readonly key: string; readonly controller: AbortController } | null = null;
  private pendingTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingTarget: {
    readonly itemId: string;
    readonly bucketMs: number;
    readonly isProtected: boolean;
  } | null = null;
  private lastDispatchAt = -Infinity;
  private active = false;
  private state: ScrubPreviewState<T> = { itemId: null, bucketMs: null, frame: null, loading: false };

  constructor(options: ScrubPreviewControllerOptions<T>) {
    this.fetchFrame = options.fetchFrame;
    this.onChange = options.onChange;
    this.bucketMs = options.bucketMs ?? SCRUB_PREVIEW_BUCKET_MS;
    this.throttleMs = options.throttleMs ?? SCRUB_PREVIEW_THROTTLE_MS;
    this.maxMemoryEntries = Math.max(1, options.maxMemoryEntries ?? SCRUB_PREVIEW_MEMORY_LIMIT);
    this.now = options.now ?? (() => Date.now());
    this.setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.clearTimer = options.clearTimer ?? ((id) => clearTimeout(id));
  }

  read(): ScrubPreviewState<T> {
    return this.state;
  }

  private emit(next: ScrubPreviewState<T>) {
    if (
      next.itemId === this.state.itemId &&
      next.bucketMs === this.state.bucketMs &&
      next.frame === this.state.frame &&
      next.loading === this.state.loading
    ) {
      return;
    }
    this.state = next;
    this.onChange(next);
  }

  private cacheKey(itemId: string, bucketMs: number): string {
    return `${itemId}|${bucketMs}`;
  }

  private remember(key: string, value: T) {
    this.memoryCache.delete(key);
    this.memoryCache.set(key, value);
    while (this.memoryCache.size > this.maxMemoryEntries) {
      const oldest = this.memoryCache.keys().next();
      if (oldest.done) break;
      this.memoryCache.delete(oldest.value);
    }
  }

  private abortInFlight() {
    if (this.inFlight) {
      this.inFlight.controller.abort();
      this.inFlight = null;
    }
  }

  private clearPendingTimer() {
    if (this.pendingTimer !== null) {
      this.clearTimer(this.pendingTimer);
      this.pendingTimer = null;
    }
    this.pendingTarget = null;
  }

  /**
   * Requests a preview frame for `(itemId, positionMs)`. Call while dragging online for a video.
   * Passing `online: false` cancels any in-flight work and clears the image gracefully so the
   * bubble falls back to the timestamp-only pill.
   */
  request(params: {
    readonly itemId: string;
    readonly positionMs: number;
    readonly durationMs: number;
    readonly isProtected: boolean;
    readonly online: boolean;
  }): number {
    const bucketMs = quantizeScrubPreviewMs(params.positionMs, params.durationMs, this.bucketMs);
    this.active = true;

    if (!params.online || !params.itemId) {
      this.clearPendingTimer();
      this.abortInFlight();
      this.emit({ itemId: params.itemId || null, bucketMs, frame: null, loading: false });
      return bucketMs;
    }

    const key = this.cacheKey(params.itemId, bucketMs);

    // Non-protected items may serve from the bounded in-memory LRU immediately.
    if (!params.isProtected) {
      const cached = this.memoryCache.get(key);
      if (cached !== undefined) {
        this.remember(key, cached);
        this.clearPendingTimer();
        if (this.inFlight && this.inFlight.key !== key) this.abortInFlight();
        this.emit({ itemId: params.itemId, bucketMs, frame: cached, loading: false });
        return bucketMs;
      }
    }

    // Already displaying this exact bucket without an in-flight replacement.
    if (this.state.itemId === params.itemId && this.state.bucketMs === bucketMs && this.state.frame !== null && !this.inFlight) {
      return bucketMs;
    }

    // Deduplicate when the exact same bucket is already in flight.
    if (this.inFlight?.key === key) {
      return bucketMs;
    }

    // Drag moved to a new bucket: abort any stale in-flight request so phoenixd cancels ffmpeg.
    this.abortInFlight();

    const sameItem = this.state.itemId === params.itemId;
    this.emit({
      itemId: params.itemId,
      bucketMs,
      frame: sameItem ? this.state.frame : null,
      loading: true,
    });

    const elapsed = this.now() - this.lastDispatchAt;
    if (this.throttleMs <= 0 || elapsed >= this.throttleMs) {
      this.clearPendingTimer();
      this.dispatch(params.itemId, bucketMs, params.isProtected);
    } else {
      this.pendingTarget = {
        itemId: params.itemId,
        bucketMs,
        isProtected: params.isProtected,
      };
      if (this.pendingTimer === null) {
        const wait = Math.max(0, this.throttleMs - elapsed);
        this.pendingTimer = this.setTimer(() => {
          this.pendingTimer = null;
          const target = this.pendingTarget;
          this.pendingTarget = null;
          if (!this.active || !target) return;
          this.dispatch(target.itemId, target.bucketMs, target.isProtected);
        }, wait);
      }
    }
    return bucketMs;
  }

  private dispatch(itemId: string, bucketMs: number, isProtected: boolean) {
    const key = this.cacheKey(itemId, bucketMs);
    if (this.inFlight?.key === key) return;
    this.abortInFlight();
    this.lastDispatchAt = this.now();
    const controller = new AbortController();
    this.inFlight = { key, controller };

    void Promise.resolve(this.fetchFrame({ itemId, bucketMs, signal: controller.signal }))
      .then((frame) => {
        if (controller.signal.aborted || this.inFlight?.controller !== controller) return;
        this.inFlight = null;
        if (!this.active) return;
        if (frame !== null) {
          if (!isProtected) this.remember(key, frame);
          this.emit({ itemId, bucketMs, frame, loading: false });
        } else {
          this.emit({
            itemId,
            bucketMs,
            frame: this.state.itemId === itemId ? this.state.frame : null,
            loading: false,
          });
        }
      })
      .catch(() => {
        if (controller.signal.aborted || this.inFlight?.controller !== controller) return;
        this.inFlight = null;
        if (!this.active) return;
        this.emit({
          itemId,
          bucketMs,
          frame: this.state.itemId === itemId ? this.state.frame : null,
          loading: false,
        });
      });
  }

  /** Ends the current scrub drag, aborting in-flight fetches and clearing the displayed frame. */
  end() {
    this.active = false;
    this.clearPendingTimer();
    this.abortInFlight();
    this.emit({ itemId: null, bucketMs: null, frame: null, loading: false });
  }

  /** Purges all cached frames (e.g. when switching items, locking folders, or unmounting). */
  clear() {
    this.memoryCache.clear();
    this.end();
  }

  get cacheSize(): number {
    return this.memoryCache.size;
  }
}

/* ---------------------------------------------------------------------------------------
 * 3. Timestamp parsing in comments & notes (MM:SS / H:MM:SS) + insertion
 * ------------------------------------------------------------------------------------- */

export interface TextTimestampMatch {
  readonly text: string;
  readonly ms: number;
  readonly start: number;
  readonly end: number;
}

export type TextTimestampToken =
  | { readonly kind: "text"; readonly text: string }
  | { readonly kind: "timestamp"; readonly text: string; readonly ms: number };

// Matches full URL spans (`http://...`, `https://...`, `www....`) so query params and fragments
// like `https://youtu.be/abc?t=1:23`, `https://example.com/watch?v=123&time=01:30`, and
// `https://example.com/#1:23` are excluded before scanning for timestamps.
const URL_SPAN_RE = /(?:https?:\/\/|www\.)[^\s<>]+/gi;

// Matches standalone H:MM:SS / HH:MM:SS or M:SS / MM:SS timestamps.
// Rejects alphanumeric neighbors, preceding ':', '/', '-', or trailing ':' (4-part strings,
// URLs like https://host:8080, ratios like 16:9, dates like 2026:12:24, and out-of-range
// minutes/seconds like 1:60 or 1:99).
const TIMESTAMP_RE = /(?<![A-Za-z0-9:/-])(?:(\d{1,2}):([0-5]\d):([0-5]\d)|(\d{1,3}):([0-5]\d))(?![A-Za-z0-9:])/g;

/**
 * Extracts all valid `MM:SS` / `M:SS` and `H:MM:SS` timestamps from `text`.
 * Excludes full URL spans (`https?://...`, `www....`), ratios (`16:9`), invalid seconds (`1:60`),
 * four-part strings (`1:02:03:04`), negative tokens (`-0:15`), and letter-attached tokens.
 * When `maxDurationMs` is provided and positive, timestamps exceeding `maxDurationMs` are ignored.
 */
export function extractTimestamps(text: string, maxDurationMs?: number): TextTimestampMatch[] {
  if (!text) return [];
  const urlSpans: Array<readonly [number, number]> = [];
  URL_SPAN_RE.lastIndex = 0;
  for (let u = URL_SPAN_RE.exec(text); u !== null; u = URL_SPAN_RE.exec(text)) {
    urlSpans.push([u.index, u.index + u[0].length]);
  }
  const insideUrl = (start: number, end: number) =>
    urlSpans.some(([uStart, uEnd]) => start < uEnd && end > uStart);

  const matches: TextTimestampMatch[] = [];
  const cap = typeof maxDurationMs === "number" && Number.isFinite(maxDurationMs) && maxDurationMs > 0
    ? Math.round(maxDurationMs)
    : null;
  TIMESTAMP_RE.lastIndex = 0;
  for (let match = TIMESTAMP_RE.exec(text); match !== null; match = TIMESTAMP_RE.exec(text)) {
    const raw = match[0];
    const start = match.index;
    const end = start + raw.length;
    if (insideUrl(start, end)) continue;
    // Skip host:port without scheme (e.g. `example.com:80` or `127.0.0.1:41595`).
    const before = text.slice(Math.max(0, start - 16), start);
    if (/(?:\.[a-z0-9-]+)$/i.test(before)) continue;
    // Skip decimal numbers followed by `:xx` or timestamps preceded by `.` like `v1.2:30`.
    if (start > 0 && text[start - 1] === ".") continue;

    let seconds: number;
    if (match[1] !== undefined && match[2] !== undefined && match[3] !== undefined) {
      const h = Number(match[1]);
      const m = Number(match[2]);
      const s = Number(match[3]);
      // Reject 4-digit year-like prefixes (already prevented by \d{1,2}, double-check finite).
      if (!Number.isFinite(h) || !Number.isFinite(m) || !Number.isFinite(s)) continue;
      seconds = h * 3600 + m * 60 + s;
    } else if (match[4] !== undefined && match[5] !== undefined) {
      const m = Number(match[4]);
      const s = Number(match[5]);
      if (!Number.isFinite(m) || !Number.isFinite(s)) continue;
      seconds = m * 60 + s;
    } else {
      continue;
    }
    const ms = seconds * 1000;
    if (cap !== null && ms > cap) continue;
    matches.push({ text: raw, ms, start, end });
  }
  return matches;
}

/** Splits `text` into alternating plain-text and clickable-timestamp tokens. */
export function tokenizeTimestamps(text: string, maxDurationMs?: number): TextTimestampToken[] {
  if (!text) return [];
  const matches = extractTimestamps(text, maxDurationMs);
  if (matches.length === 0) return [{ kind: "text", text }];
  const tokens: TextTimestampToken[] = [];
  let cursor = 0;
  for (const m of matches) {
    if (m.start > cursor) {
      tokens.push({ kind: "text", text: text.slice(cursor, m.start) });
    }
    tokens.push({ kind: "timestamp", text: m.text, ms: m.ms });
    cursor = m.end;
  }
  if (cursor < text.length) {
    tokens.push({ kind: "text", text: text.slice(cursor) });
  }
  return tokens;
}

/** Formats milliseconds cleanly as `M:SS` or `H:MM:SS` for insertion into notes/comments. */
export function formatJumpTimestamp(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "0:00";
  const whole = Math.floor(ms / 1000);
  const h = Math.floor(whole / 3600);
  const m = Math.floor((whole % 3600) / 60);
  const s = whole % 60;
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
}

/**
 * Appends/inserts a formatted video timestamp into an existing note or comment draft with clean
 * whitespace separation (e.g. `""` -> `"0:42 "`, `"Great shot"` -> `"Great shot 0:42 "`).
 */
export function appendTimestampToDraft(draft: string, positionMs: number): string {
  const stamp = formatJumpTimestamp(positionMs);
  if (draft.length === 0) return `${stamp} `;
  if (/\s$/.test(draft)) return `${draft}${stamp} `;
  return `${draft} ${stamp} `;
}

/* ---------------------------------------------------------------------------------------
 * 4. Fullscreen vertical edge-swipe brightness & volume gestures
 * ------------------------------------------------------------------------------------- */

export type FullscreenEdgeGestureKind = "brightness" | "volume";
export type ViewerDragAxis = DragAxis | "edge-brightness" | "edge-volume";

/** Minimum vertical travel (pt) before committing an edge-swipe gesture. */
export const EDGE_GESTURE_MIN_DY = 10;
/** Vertical movement must exceed horizontal movement by this factor to commit. */
export const EDGE_GESTURE_AXIS_RATIO = 1.35;

/**
 * Classifies an x-coordinate on a fullscreen video stage into the left third (`"brightness"`),
 * right third (`"volume"`), or middle third (`null`).
 */
export function classifyFullscreenVerticalZone(
  startX: number,
  stageWidth: number,
): FullscreenEdgeGestureKind | null {
  if (!Number.isFinite(startX) || !Number.isFinite(stageWidth) || stageWidth <= 0) return null;
  if (startX < 0 || startX > stageWidth) return null;
  if (startX < stageWidth / 3) return "brightness";
  if (startX > (stageWidth * 2) / 3) return "volume";
  return null;
}

export interface FullscreenEdgeGestureGuards {
  readonly videoFullscreen: boolean;
  readonly isVideo: boolean;
  readonly pinching: boolean;
  readonly scrubbing: boolean;
  readonly zoomed: boolean;
  readonly lockedAxis?: string | null;
}

/**
 * Returns true when a vertical edge pan in unified fullscreen mode should begin,
 * guaranteeing zero conflict with horizontal slide swipes, pinch-zoom, scrubber drags, or taps.
 */
export function shouldBeginFullscreenEdgePan(
  translation: { readonly x: number; readonly y: number },
  velocity: { readonly x: number; readonly y: number },
  guards: FullscreenEdgeGestureGuards,
): boolean {
  if (!guards.videoFullscreen || !guards.isVideo) return false;
  if (guards.pinching || guards.scrubbing || guards.zoomed) return false;
  if (guards.lockedAxis !== undefined && guards.lockedAxis !== null) return false;

  const tx = Math.abs(translation.x);
  const ty = Math.abs(translation.y);
  const vx = Math.abs(velocity.x);
  const vy = Math.abs(velocity.y);

  const byTranslation = ty >= EDGE_GESTURE_MIN_DY && ty > tx * EDGE_GESTURE_AXIS_RATIO;
  const byVelocity = vy >= 40 && vy > vx * EDGE_GESTURE_AXIS_RATIO && ty >= 4;
  return byTranslation || byVelocity;
}

/**
 * Full disambiguation helper combining zone classification and motion/state guards.
 */
export function shouldStartFullscreenEdgeGesture(
  params: FullscreenEdgeGestureGuards & {
    readonly startX: number;
    readonly stageWidth: number;
    readonly dx: number;
    readonly dy: number;
    readonly vx?: number;
    readonly vy?: number;
  },
): FullscreenEdgeGestureKind | null {
  const zone = classifyFullscreenVerticalZone(params.startX, params.stageWidth);
  if (zone === null) return null;
  const ok = shouldBeginFullscreenEdgePan(
    { x: params.dx, y: params.dy },
    { x: params.vx ?? 0, y: params.vy ?? 0 },
    params,
  );
  return ok ? zone : null;
}

/**
 * Single deterministic gesture-plane classifier for `ViewerScreen`'s `PanGestureRecognizer`.
 * Chooses cleanly among `"edge-brightness"`, `"edge-volume"`, `"page"`, `"dismiss"`, and `"pan"`
 * on one recognizer so Android `ScaleGestureDetector` (pinch-zoom) and iOS/Android tap/swipe
 * recognizers never compete or starve each other.
 */
export function resolveViewerDragAxis(params: {
  readonly locked: ViewerDragAxis | null;
  readonly translation: { readonly x: number; readonly y: number };
  readonly velocity: { readonly x: number; readonly y: number };
  readonly zoom: number;
  readonly videoFullscreen: boolean;
  readonly isVideo: boolean;
  readonly pinching: boolean;
  readonly scrubbing: boolean;
  readonly startPoint: { readonly x: number; readonly y: number } | null;
  readonly stageWidth: number;
  readonly stageHeight: number;
  readonly topExclude?: number;
  readonly bottomExclude?: number;
}): ViewerDragAxis | null {
  if (params.locked !== null) return params.locked;
  if (params.zoom > 1) return "pan";

  const { translation: t, velocity: v, startPoint, stageWidth, stageHeight } = params;
  const topSafe = params.topExclude ?? 48;
  const bottomSafe = params.bottomExclude ?? 120;
  const inVerticalBand =
    startPoint !== null &&
    startPoint.y >= topSafe &&
    startPoint.y <= Math.max(topSafe, stageHeight - bottomSafe);

  if (
    params.videoFullscreen &&
    params.isVideo &&
    !params.pinching &&
    !params.scrubbing &&
    inVerticalBand &&
    startPoint !== null
  ) {
    const zone = classifyFullscreenVerticalZone(startPoint.x, stageWidth);
    if (zone !== null) {
      if (
        shouldBeginFullscreenEdgePan(t, v, {
          videoFullscreen: true,
          isVideo: true,
          pinching: false,
          scrubbing: false,
          zoomed: false,
          lockedAxis: null,
        })
      ) {
        return zone === "brightness" ? "edge-brightness" : "edge-volume";
      }
      // If movement is currently vertical-leaning in an edge third but hasn't yet reached the
      // 10 pt edge-gesture commit threshold, wait instead of prematurely locking `"dismiss"`.
      const dx = Math.abs(t.x);
      const dy = Math.abs(t.y);
      if (dy > dx && dy < EDGE_GESTURE_MIN_DY) {
        return null;
      }
      // Horizontal swipes commit to `"page"` cleanly; vertical drags in edge thirds never turn
      // into accidental viewer dismiss.
      if (dy > dx) {
        return null;
      }
    }
  }

  return dragAxis(null, t, params.zoom);
}

/**
 * Maps vertical drag delta `dy` (negative = drag up = increase) onto a clamped `0..1` value.
 */
export function computeEdgeGestureValue(
  startValue: number,
  dy: number,
  stageHeight: number,
): number {
  const base = Number.isFinite(startValue) ? Math.max(0, Math.min(1, startValue)) : 0.5;
  if (!Number.isFinite(dy)) return base;
  const safeHeight = Number.isFinite(stageHeight) && stageHeight > 0 ? stageHeight : 600;
  const span = Math.max(180, Math.min(360, safeHeight * 0.55));
  return Math.max(0, Math.min(1, base + -dy / span));
}

export function formatEdgeHudPercent(value: number): string {
  const clamped = Number.isFinite(value) ? Math.max(0, Math.min(1, value)) : 0;
  return `${Math.round(clamped * 100)}%`;
}

/* ---------------------------------------------------------------------------------------
 * 5. Active video controller registry (ViewerScreen <-> InfoScreen bridge)
 * ------------------------------------------------------------------------------------- */

export interface ActiveVideoController {
  readonly itemId: string;
  getPositionMs(): number;
  getDurationMs(): number;
  seekToMs(ms: number): boolean;
}

let activeVideoController: ActiveVideoController | null = null;
const videoControllerListeners = new Set<() => void>();

function notifyVideoControllers() {
  for (const fn of [...videoControllerListeners]) fn();
}

/** Registers the currently focused inline video player so InfoScreen can jump & insert timestamps. */
export function registerActiveVideoController(controller: ActiveVideoController): () => void {
  activeVideoController = controller;
  notifyVideoControllers();
  return () => {
    if (activeVideoController === controller) {
      activeVideoController = null;
      notifyVideoControllers();
    }
  };
}

/** Returns the active video controller if it matches `itemId`. */
export function getActiveVideoController(itemId: string): ActiveVideoController | null {
  return activeVideoController && activeVideoController.itemId === itemId ? activeVideoController : null;
}

/** Subscribes to active video controller registration changes (compatible with useSyncExternalStore). */
export function subscribeActiveVideoController(listener: () => void): () => void {
  videoControllerListeners.add(listener);
  return () => {
    videoControllerListeners.delete(listener);
  };
}

/* ---------------------------------------------------------------------------------------
 * 6. Capture Frame request helpers
 * ------------------------------------------------------------------------------------- */

export type CaptureFrameMode = "thumbnail" | "newItem";

export interface CaptureFramePayload {
  readonly id: string;
  readonly positionMs: number;
  readonly mode: CaptureFrameMode;
}

/** Builds and validates the `POST /api/item/captureFrame` JSON payload. */
export function buildCaptureFramePayload(
  id: string,
  positionMs: number,
  mode: CaptureFrameMode,
): CaptureFramePayload {
  const trimmed = id.trim();
  if (!trimmed) throw new Error("Missing video item id.");
  if (mode !== "thumbnail" && mode !== "newItem") {
    throw new Error('Capture mode must be "thumbnail" or "newItem".');
  }
  const safeMs = Number.isFinite(positionMs) && positionMs > 0 ? Math.round(positionMs) : 0;
  return { id: trimmed, positionMs: safeMs, mode };
}
