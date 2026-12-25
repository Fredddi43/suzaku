// Item comments over the Suzaku desktop API (`/api/item/comments`, `/api/item/comment/*`).
// The shapes follow Eagle's comment object: a region in source-image pixels, a time in seconds,
// or a note on the whole item. Kept free of native dependencies.

import { tr } from "../i18n/core.ts";
import { READ_ONLY_STATUS } from "./readOnly.ts";

export type CommentKind = "item" | "region" | "time";

export interface ItemComment {
  readonly id: string;
  readonly itemId: string;
  readonly kind: CommentKind;
  readonly annotation: string;
  /** Region in source-image pixels from the top-left corner (`kind === "region"`). */
  readonly x?: number;
  readonly y?: number;
  readonly width?: number;
  readonly height?: number;
  /** Seconds from the start of the media (`kind === "time"`). */
  readonly duration?: number;
  readonly createdAt: number;
  readonly lastModified: number;
}

/** Where a new comment goes, or what to change on one. */
export type CommentAnchor =
  | { readonly kind: "item" }
  | { readonly kind: "region"; readonly x: number; readonly y: number; readonly width: number; readonly height: number }
  | { readonly kind: "time"; readonly duration: number };

export interface CommentPatch {
  readonly annotation?: string;
  readonly anchor?: CommentAnchor;
}

/** The answer to a comment write: the comment as stored and the change set that undoes it. */
export interface CommentWrite {
  readonly comment: ItemComment | null;
  readonly changeSetId: string;
}

const num = (value: unknown): number | undefined =>
  typeof value === "number" && Number.isFinite(value) ? value : undefined;

export function normalizeComment(raw: unknown): ItemComment | null {
  if (!raw || typeof raw !== "object") return null;
  const r = raw as Record<string, unknown>;
  if (typeof r.id !== "string" || !r.id) return null;
  const kind: CommentKind = r.kind === "region" || r.kind === "time" ? r.kind : "item";
  const base = {
    id: r.id,
    itemId: String(r.itemId ?? ""),
    kind,
    annotation: typeof r.annotation === "string" ? r.annotation : "",
    createdAt: num(r.createdAt) ?? 0,
    lastModified: num(r.lastModified) ?? 0,
  };
  if (kind === "region") {
    const [x, y, width, height] = [num(r.x), num(r.y), num(r.width), num(r.height)];
    if (x === undefined || y === undefined || width === undefined || height === undefined) return null;
    return { ...base, x, y, width, height };
  }
  if (kind === "time") {
    const duration = num(r.duration);
    if (duration === undefined) return null;
    return { ...base, duration };
  }
  return base;
}

/** The comments of an item, in order; malformed entries are dropped. */
export function normalizeComments(raw: unknown): ItemComment[] {
  const list = raw && typeof raw === "object" && "comments" in raw ? (raw as { comments: unknown }).comments : raw;
  if (!Array.isArray(list)) return [];
  return list.map(normalizeComment).filter((c): c is ItemComment => c !== null);
}

export function normalizeCommentWrite(raw: unknown): CommentWrite {
  const r = (raw && typeof raw === "object" ? raw : {}) as Record<string, unknown>;
  const id = r.changeSetId;
  if (typeof id !== "number" && typeof id !== "string") throw new Error(tr("info.comment_response_incomplete"));
  return { comment: normalizeComment(r.comment), changeSetId: String(id) };
}

/** Extracts the `CommentAnchor` of an existing `ItemComment` (e.g. to undo a deletion). */
export function anchorFromComment(comment: ItemComment): CommentAnchor {
  if (
    comment.kind === "region" &&
    comment.x !== undefined &&
    comment.y !== undefined &&
    comment.width !== undefined &&
    comment.height !== undefined
  ) {
    return { kind: "region", x: comment.x, y: comment.y, width: comment.width, height: comment.height };
  }
  if (comment.kind === "time" && comment.duration !== undefined) {
    return { kind: "time", duration: comment.duration };
  }
  return { kind: "item" };
}

/** Applies an anchor to a base comment record, stripping stale fields from previous anchor kinds. */
export function applyCommentAnchor(
  base: Pick<ItemComment, "id" | "itemId" | "annotation" | "createdAt" | "lastModified">,
  anchor: CommentAnchor,
): ItemComment {
  if (anchor.kind === "region") {
    return { ...base, kind: "region", x: anchor.x, y: anchor.y, width: anchor.width, height: anchor.height };
  }
  if (anchor.kind === "time") {
    return { ...base, kind: "time", duration: anchor.duration };
  }
  return { ...base, kind: "item" };
}

/** The request fields for an anchor (`kind` plus its geometry). */
export function anchorFields(anchor: CommentAnchor): Record<string, string | number> {
  switch (anchor.kind) {
    case "region":
      return { kind: "region", x: anchor.x, y: anchor.y, width: anchor.width, height: anchor.height };
    case "time":
      return { kind: "time", duration: anchor.duration };
    default:
      return { kind: "item" };
  }
}

/**
 * Parses a user-entered timestamp (`SS`, `M:SS`, or `H:MM:SS`, with optional fractional seconds on
 * the final segment) into non-negative seconds. Returns `null` when the string is empty or invalid.
 */
export function parseCommentTimestamp(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const parts = trimmed.split(":");
  if (parts.length < 1 || parts.length > 3) return null;
  let total = 0;
  for (let i = 0; i < parts.length; i++) {
    const part = parts[i]!;
    const isLast = i === parts.length - 1;
    if (isLast ? !/^\d+(?:\.\d+)?$/.test(part) : !/^\d+$/.test(part)) return null;
    const value = Number(part);
    if (!Number.isFinite(value) || value < 0) return null;
    if (parts.length > 1 && i > 0 && value >= 60) return null;
    total = total * 60 + value;
  }
  return Number.isFinite(total) && total >= 0 ? total : null;
}

/** Formats a media timestamp in seconds as `M:SS` (or `H:MM:SS` when >= 1 hour). */
export function formatCommentTime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "0:00";
  const whole = Math.floor(seconds);
  const h = Math.floor(whole / 3600);
  const m = Math.floor((whole % 3600) / 60);
  const s = whole % 60;
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
}

/** Short label for a comment's anchor kind shown in inspector/viewer chips. */
export function commentBadgeText(comment: ItemComment): string {
  if (comment.kind === "region") return tr("info.comment_region");
  if (comment.kind === "time") return formatCommentTime(comment.duration ?? 0);
  return tr("info.comment_item");
}

export interface ProjectedRegion {
  readonly left: number;
  readonly top: number;
  readonly width: number;
  readonly height: number;
}

/**
 * Projects a region comment (in source-image pixel coordinates) onto an aspect-fit stage box.
 * Returns `null` for non-region comments or when image/stage dimensions are invalid.
 */
export function projectRegionBox(
  comment: ItemComment,
  sourceWidth: number,
  sourceHeight: number,
  stageWidth: number,
  stageHeight: number,
): ProjectedRegion | null {
  if (
    comment.kind !== "region" ||
    comment.x === undefined ||
    comment.y === undefined ||
    comment.width === undefined ||
    comment.height === undefined ||
    sourceWidth <= 0 ||
    sourceHeight <= 0 ||
    stageWidth <= 0 ||
    stageHeight <= 0
  ) {
    return null;
  }
  const scale = Math.min(stageWidth / sourceWidth, stageHeight / sourceHeight);
  const renderedW = sourceWidth * scale;
  const renderedH = sourceHeight * scale;
  const offsetX = (stageWidth - renderedW) / 2;
  const offsetY = (stageHeight - renderedH) / 2;
  const left = Math.max(offsetX, offsetX + comment.x * scale);
  const top = Math.max(offsetY, offsetY + comment.y * scale);
  const right = Math.min(offsetX + renderedW, offsetX + (comment.x + comment.width) * scale);
  const bottom = Math.min(offsetY + renderedH, offsetY + (comment.y + comment.height) * scale);
  const width = Math.max(18, right - left);
  const height = Math.max(18, bottom - top);
  return { left, top, width, height };
}

export interface RegionCalloutLayout {
  /** Offset relative to `box.left`, clamped so the callout stays inside horizontal stage margins. */
  readonly left: number;
  /** Maximum callout width that fits within the stage margins. */
  readonly maxWidth: number;
  /** Offset relative to `box.top` when placed below (or clamped inside) the region box. */
  readonly top?: number;
  /** Offset relative to the region box's bottom edge (`box.height + gap`) when flipped above. */
  readonly bottom?: number;
}

/**
 * Positions an active region callout relative to its projected `box` so callouts near the right
 * or bottom edges clamp horizontally and flip above the region when bottom space is insufficient.
 */
export function layoutRegionCallout(
  box: ProjectedRegion,
  stageWidth: number,
  stageHeight: number,
  options?: {
    readonly maxCalloutWidth?: number;
    readonly estimatedHeight?: number;
    readonly margin?: number;
    readonly topMargin?: number;
    readonly bottomMargin?: number;
    readonly gap?: number;
  },
): RegionCalloutLayout {
  const margin = options?.margin ?? 12;
  const topMargin = options?.topMargin ?? margin;
  const bottomMargin = options?.bottomMargin ?? margin;
  const gap = options?.gap ?? 4;
  const estimatedHeight = options?.estimatedHeight ?? 56;
  const desiredMax = options?.maxCalloutWidth ?? 240;
  const availableWidth = Math.max(96, stageWidth - margin * 2);
  const maxWidth = Math.min(desiredMax, availableWidth);

  let absLeft = box.left;
  if (absLeft + maxWidth > stageWidth - margin) {
    absLeft = stageWidth - margin - maxWidth;
  }
  if (absLeft < margin) {
    absLeft = margin;
  }
  const left = Math.round(absLeft - box.left);

  const spaceBelow = stageHeight - bottomMargin - (box.top + box.height + gap);
  const spaceAbove = box.top - gap - topMargin;
  if (spaceBelow >= estimatedHeight) {
    return { left, maxWidth, top: box.height + gap };
  }
  if (spaceAbove >= estimatedHeight || spaceAbove > spaceBelow) {
    if (box.top - gap - estimatedHeight >= topMargin) {
      return { left, maxWidth, bottom: box.height + gap };
    }
    const clampedAbsTop = Math.max(topMargin, Math.min(stageHeight - bottomMargin - estimatedHeight, box.top - gap - estimatedHeight));
    return { left, maxWidth, top: Math.round(clampedAbsTop - box.top) };
  }
  const clampedAbsTop = Math.max(topMargin, Math.min(stageHeight - bottomMargin - estimatedHeight, box.top + box.height + gap));
  return { left, maxWidth, top: Math.round(clampedAbsTop - box.top) };
}

export function sameComment(a: ItemComment, b: ItemComment): boolean {
  return (
    a === b ||
    (a.id === b.id &&
      a.itemId === b.itemId &&
      a.kind === b.kind &&
      a.annotation === b.annotation &&
      a.x === b.x &&
      a.y === b.y &&
      a.width === b.width &&
      a.height === b.height &&
      a.duration === b.duration &&
      a.createdAt === b.createdAt &&
      a.lastModified === b.lastModified)
  );
}

export function sameCommentList(a: readonly ItemComment[], b: readonly ItemComment[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    if (!sameComment(a[i]!, b[i]!)) return false;
  }
  return true;
}

export interface CommentsStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

const COMMENTS_CACHE_KEY = "suzaku:comments-cache:v1";
const COMMENTS_QUEUE_KEY = "suzaku:comments-queue:v1";
const MAX_CACHED_ITEMS = 200;
export const EMPTY_COMMENTS: readonly ItemComment[] = Object.freeze([]);

/**
 * Persisted offline cache of item comments keyed by item ID so comments remain readable
 * when the phone is disconnected from the desktop. Avoids synchronous storage rewrites
 * whenever an item's comment list is unchanged or remains empty.
 */
export class CommentsCache {
  private readonly store: CommentsStorage | null;
  private readonly map = new Map<string, readonly ItemComment[]>();
  private loaded = false;

  constructor(store?: CommentsStorage | null) {
    this.store = store ?? null;
  }

  private ensureLoaded() {
    if (this.loaded) return;
    this.loaded = true;
    if (!this.store) return;
    try {
      const raw = this.store.getItem(COMMENTS_CACHE_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw) as Record<string, unknown>;
      if (!parsed || typeof parsed !== "object") return;
      for (const [itemId, list] of Object.entries(parsed)) {
        const normalized = normalizeComments(list);
        if (normalized.length > 0) this.map.set(itemId, normalized);
      }
    } catch {
      // Ignore corrupt cache entries.
    }
  }

  private flush() {
    if (!this.store) return;
    try {
      while (this.map.size > MAX_CACHED_ITEMS) {
        const oldest = this.map.keys().next().value;
        if (oldest === undefined) break;
        this.map.delete(oldest);
      }
      const out: Record<string, readonly ItemComment[]> = {};
      for (const [itemId, list] of this.map) out[itemId] = list;
      this.store.setItem(COMMENTS_CACHE_KEY, JSON.stringify(out));
    } catch {
      // Ignore storage quota errors.
    }
  }

  get(itemId: string): readonly ItemComment[] {
    this.ensureLoaded();
    return this.map.get(itemId) ?? EMPTY_COMMENTS;
  }

  set(itemId: string, comments: readonly ItemComment[]): readonly ItemComment[] {
    this.ensureLoaded();
    const existing = this.map.get(itemId);
    if (comments.length === 0) {
      if (existing === undefined) return EMPTY_COMMENTS;
      this.map.delete(itemId);
      this.flush();
      return EMPTY_COMMENTS;
    }
    if (existing !== undefined && sameCommentList(existing, comments)) {
      // Touch LRU order in memory without rewriting MMKV.
      this.map.delete(itemId);
      this.map.set(itemId, existing);
      return existing;
    }
    this.map.delete(itemId);
    this.map.set(itemId, comments);
    this.flush();
    return comments;
  }

  upsert(itemId: string, comment: ItemComment): readonly ItemComment[] {
    const existing = this.get(itemId);
    const idx = existing.findIndex((c) => c.id === comment.id);
    const next = idx >= 0
      ? [...existing.slice(0, idx), comment, ...existing.slice(idx + 1)]
      : [...existing, comment];
    return this.set(itemId, next);
  }

  replaceId(itemId: string, previousId: string, replacement: ItemComment): readonly ItemComment[] {
    const existing = this.get(itemId);
    const idx = existing.findIndex((c) => c.id === previousId || c.id === replacement.id);
    const filtered = existing.filter((c) => c.id !== previousId && c.id !== replacement.id);
    const next = idx >= 0
      ? [...filtered.slice(0, idx), replacement, ...filtered.slice(idx)]
      : [...filtered, replacement];
    return this.set(itemId, next);
  }

  remove(itemId: string, commentId: string): readonly ItemComment[] {
    const existing = this.get(itemId);
    if (!existing.some((c) => c.id === commentId)) return existing;
    return this.set(itemId, existing.filter((c) => c.id !== commentId));
  }
}

export type QueuedCommentOp =
  | {
      readonly key: number;
      readonly serverUrl: string;
      readonly itemId: string;
      readonly type: "add";
      readonly localId: string;
      readonly annotation: string;
      readonly anchor: CommentAnchor;
      readonly createdAt: number;
      readonly lastModified: number;
      readonly error?: string;
    }
  | {
      readonly key: number;
      readonly serverUrl: string;
      readonly itemId: string;
      readonly type: "update";
      readonly commentId: string;
      readonly change: CommentPatch;
      readonly lastModified: number;
      readonly error?: string;
    }
  | {
      readonly key: number;
      readonly serverUrl: string;
      readonly itemId: string;
      readonly type: "remove";
      readonly commentId: string;
      readonly error?: string;
    };

export interface CommentWriteClient {
  addComment(itemId: string, annotation: string, anchor?: CommentAnchor): Promise<CommentWrite>;
  updateComment(itemId: string, commentId: string, change: CommentPatch): Promise<CommentWrite>;
  removeComment(itemId: string, commentId: string): Promise<string>;
}

function isTransientCommentError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  const e = error as { name?: unknown; status?: unknown };
  if (e.name === "NetworkError") return true;
  if (typeof e.status === "number") {
    const s = e.status;
    // 423: Suzaku Desktop is in Read-Only Mode; the change waits until it is off.
    return s === 0 || s === READ_ONLY_STATUS || s === 401 || s === 403 || s === 408 || s === 429 || (s >= 500 && s !== 507);
  }
  return false;
}

function isNotFoundCommentError(error: unknown): boolean {
  return Boolean(error && typeof error === "object" && (error as { status?: unknown }).status === 404);
}

/**
 * Durable offline queue for item comment mutations (`add`, `update`, `remove`),
 * replayed in order on reconnect and overlaid onto server reads until acknowledged.
 */
export class CommentsSyncQueue {
  private readonly store: CommentsStorage | null;
  private ops: QueuedCommentOp[] = [];
  private nextKey = 1;
  private loaded = false;
  private replayTask: Promise<{ readonly replayed: number; readonly touchedItems: ReadonlySet<string> }> | null = null;

  constructor(store?: CommentsStorage | null) {
    this.store = store ?? null;
  }

  private ensureLoaded() {
    if (this.loaded) return;
    this.loaded = true;
    if (!this.store) return;
    try {
      const raw = this.store.getItem(COMMENTS_QUEUE_KEY);
      if (!raw) return;
      const parsed = JSON.parse(raw) as { nextKey?: unknown; ops?: unknown } | unknown[];
      const list = Array.isArray(parsed)
        ? parsed
        : parsed && typeof parsed === "object" && Array.isArray((parsed as { ops?: unknown }).ops)
          ? ((parsed as { ops: unknown[] }).ops)
          : [];
      const valid: QueuedCommentOp[] = [];
      let maxKey = 0;
      for (const entry of list) {
        if (!entry || typeof entry !== "object") continue;
        const r = entry as Record<string, unknown>;
        const key = typeof r.key === "number" && Number.isSafeInteger(r.key) && r.key > 0 ? r.key : ++maxKey;
        maxKey = Math.max(maxKey, key);
        const serverUrl = typeof r.serverUrl === "string" ? r.serverUrl : "";
        const itemId = typeof r.itemId === "string" ? r.itemId : "";
        if (!serverUrl || !itemId) continue;
        const error = typeof r.error === "string" && r.error ? r.error : undefined;
        if (r.type === "add" && typeof r.localId === "string" && typeof r.annotation === "string") {
          const anchor = (r.anchor && typeof r.anchor === "object" ? r.anchor : { kind: "item" }) as CommentAnchor;
          const createdAt = num(r.createdAt) ?? Date.now();
          const lastModified = num(r.lastModified) ?? createdAt;
          valid.push({ key, serverUrl, itemId, type: "add", localId: r.localId, annotation: r.annotation, anchor, createdAt, lastModified, ...(error ? { error } : {}) });
        } else if (r.type === "update" && typeof r.commentId === "string" && r.change && typeof r.change === "object") {
          const change = r.change as CommentPatch;
          const lastModified = num(r.lastModified) ?? Date.now();
          valid.push({ key, serverUrl, itemId, type: "update", commentId: r.commentId, change, lastModified, ...(error ? { error } : {}) });
        } else if (r.type === "remove" && typeof r.commentId === "string") {
          valid.push({ key, serverUrl, itemId, type: "remove", commentId: r.commentId, ...(error ? { error } : {}) });
        }
      }
      this.ops = valid;
      const savedNext = !Array.isArray(parsed) && parsed && typeof parsed === "object" ? num((parsed as { nextKey?: unknown }).nextKey) : undefined;
      this.nextKey = Math.max(maxKey + 1, savedNext ? Math.floor(savedNext) : 1);
    } catch {
      this.ops = [];
    }
  }

  private flush() {
    if (!this.store) return;
    try {
      this.store.setItem(COMMENTS_QUEUE_KEY, JSON.stringify({ nextKey: this.nextKey, ops: this.ops }));
    } catch {
      // Ignore storage quota errors.
    }
  }

  entries(serverUrl?: string): readonly QueuedCommentOp[] {
    this.ensureLoaded();
    return serverUrl ? this.ops.filter((op) => op.serverUrl === serverUrl) : [...this.ops];
  }

  hasPending(serverUrl: string): boolean {
    this.ensureLoaded();
    return this.ops.some((op) => op.serverUrl === serverUrl && !op.error);
  }

  hasPendingForItem(serverUrl: string, itemId: string): boolean {
    this.ensureLoaded();
    return this.ops.some((op) => op.serverUrl === serverUrl && op.itemId === itemId);
  }

  enqueueAdd(
    serverUrl: string,
    itemId: string,
    localId: string,
    annotation: string,
    anchor: CommentAnchor,
    now = Date.now(),
  ): ItemComment {
    this.ensureLoaded();
    const key = this.nextKey++;
    this.ops.push({
      key,
      serverUrl,
      itemId,
      type: "add",
      localId,
      annotation,
      anchor,
      createdAt: now,
      lastModified: now,
    });
    this.flush();
    return applyCommentAnchor(
      { id: localId, itemId, annotation, createdAt: now, lastModified: now },
      anchor,
    );
  }

  enqueueUpdate(
    serverUrl: string,
    itemId: string,
    commentId: string,
    change: CommentPatch,
    now = Date.now(),
  ): void {
    this.ensureLoaded();
    const addIdx = this.ops.findIndex(
      (op) => op.serverUrl === serverUrl && op.itemId === itemId && op.type === "add" && op.localId === commentId,
    );
    if (addIdx >= 0) {
      const prev = this.ops[addIdx] as Extract<QueuedCommentOp, { type: "add" }>;
      this.ops[addIdx] = {
        ...prev,
        annotation: change.annotation !== undefined ? change.annotation : prev.annotation,
        anchor: change.anchor !== undefined ? change.anchor : prev.anchor,
        lastModified: now,
        error: undefined,
      };
      this.flush();
      return;
    }
    const updIdx = this.ops.findIndex(
      (op) => op.serverUrl === serverUrl && op.itemId === itemId && op.type === "update" && op.commentId === commentId,
    );
    if (updIdx >= 0) {
      const prev = this.ops[updIdx] as Extract<QueuedCommentOp, { type: "update" }>;
      this.ops[updIdx] = {
        ...prev,
        change: {
          ...(prev.change.annotation !== undefined || change.annotation !== undefined
            ? { annotation: change.annotation ?? prev.change.annotation }
            : {}),
          ...(prev.change.anchor !== undefined || change.anchor !== undefined
            ? { anchor: change.anchor ?? prev.change.anchor }
            : {}),
        },
        lastModified: now,
        error: undefined,
      };
      this.flush();
      return;
    }
    this.ops.push({
      key: this.nextKey++,
      serverUrl,
      itemId,
      type: "update",
      commentId,
      change,
      lastModified: now,
    });
    this.flush();
  }

  enqueueRemove(serverUrl: string, itemId: string, commentId: string): void {
    this.ensureLoaded();
    const hadLocalAdd = this.ops.some(
      (op) => op.serverUrl === serverUrl && op.itemId === itemId && op.type === "add" && op.localId === commentId,
    );
    this.ops = this.ops.filter(
      (op) =>
        !(
          op.serverUrl === serverUrl &&
          op.itemId === itemId &&
          ((op.type === "add" && op.localId === commentId) ||
            (op.type === "update" && op.commentId === commentId))
        ),
    );
    if (!hadLocalAdd) {
      const alreadyRemoved = this.ops.some(
        (op) => op.serverUrl === serverUrl && op.itemId === itemId && op.type === "remove" && op.commentId === commentId,
      );
      if (!alreadyRemoved) {
        this.ops.push({
          key: this.nextKey++,
          serverUrl,
          itemId,
          type: "remove",
          commentId,
        });
      }
    }
    this.flush();
  }

  /** Overlays pending offline mutations for `(serverUrl, itemId)` onto a server comment list. */
  applyPendingToList(serverUrl: string, itemId: string, base: readonly ItemComment[]): readonly ItemComment[] {
    this.ensureLoaded();
    const relevant = this.ops.filter((op) => op.serverUrl === serverUrl && op.itemId === itemId);
    if (relevant.length === 0) return base;
    let out = [...base];
    for (const op of relevant) {
      if (op.type === "add") {
        const local = applyCommentAnchor(
          {
            id: op.localId,
            itemId: op.itemId,
            annotation: op.annotation,
            createdAt: op.createdAt,
            lastModified: op.lastModified,
          },
          op.anchor,
        );
        const idx = out.findIndex((c) => c.id === op.localId);
        if (idx >= 0) out[idx] = local;
        else out.push(local);
      } else if (op.type === "update") {
        out = out.map((existing) => {
          if (existing.id !== op.commentId) return existing;
          const nextAnnotation = op.change.annotation !== undefined ? op.change.annotation : existing.annotation;
          const nextAnchor = op.change.anchor ?? anchorFromComment(existing);
          return applyCommentAnchor(
            {
              id: existing.id,
              itemId: existing.itemId,
              annotation: nextAnnotation,
              createdAt: existing.createdAt,
              lastModified: Math.max(existing.lastModified, op.lastModified),
            },
            nextAnchor,
          );
        });
      } else if (op.type === "remove") {
        out = out.filter((c) => c.id !== op.commentId);
      }
    }
    return out;
  }

  /** Replays pending comment mutations for `serverUrl` in FIFO order, updating `cache` as each succeeds. */
  replay(
    serverUrl: string,
    client: CommentWriteClient,
    cache: CommentsCache,
    isCurrent: () => boolean = () => true,
  ): Promise<{ readonly replayed: number; readonly touchedItems: ReadonlySet<string> }> {
    if (this.replayTask) return this.replayTask;
    const run = async () => {
      this.ensureLoaded();
      const touched = new Set<string>();
      let replayed = 0;
      const snapshot = this.ops.filter((op) => op.serverUrl === serverUrl && !op.error);
      for (const op of snapshot) {
        if (!isCurrent()) break;
        const current = this.ops.find((entry) => entry.key === op.key);
        if (!current || current.error) continue;
        try {
          if (current.type === "add") {
            const written = await client.addComment(current.itemId, current.annotation, current.anchor);
            const serverComment = written.comment;
            this.ops = this.ops
              .filter((entry) => entry.key !== current.key)
              .map((entry) => {
                if (
                  serverComment &&
                  entry.serverUrl === serverUrl &&
                  entry.itemId === current.itemId &&
                  (entry.type === "update" || entry.type === "remove") &&
                  entry.commentId === current.localId
                ) {
                  return { ...entry, commentId: serverComment.id };
                }
                return entry;
              });
            this.flush();
            if (serverComment) cache.replaceId(current.itemId, current.localId, serverComment);
            else cache.remove(current.itemId, current.localId);
          } else if (current.type === "update") {
            const written = await client.updateComment(current.itemId, current.commentId, current.change);
            this.ops = this.ops.filter((entry) => entry.key !== current.key);
            this.flush();
            if (written.comment) cache.upsert(current.itemId, written.comment);
          } else {
            await client.removeComment(current.itemId, current.commentId);
            this.ops = this.ops.filter((entry) => entry.key !== current.key);
            this.flush();
            cache.remove(current.itemId, current.commentId);
          }
          replayed++;
          touched.add(current.itemId);
        } catch (error) {
          if (isNotFoundCommentError(error) && (current.type === "update" || current.type === "remove")) {
            this.ops = this.ops.filter((entry) => entry.key !== current.key);
            this.flush();
            cache.remove(current.itemId, current.commentId);
            touched.add(current.itemId);
            continue;
          }
          if (isTransientCommentError(error)) {
            throw error;
          }
          const msg = error instanceof Error ? error.message : String(error);
          this.ops = this.ops.map((entry) => (entry.key === current.key ? { ...entry, error: msg } : entry));
          this.flush();
        }
      }
      return { replayed, touchedItems: touched };
    };
    const task = run().finally(() => {
      this.replayTask = null;
    });
    this.replayTask = task;
    return task;
  }
}
