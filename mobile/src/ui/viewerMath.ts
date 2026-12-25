import { rubberBand, shouldCommitDrag } from "./chrome/gestures.ts";

export type Point = {x:number;y:number};

export const MAX_ZOOM = 8;

export function focalZoom(start: number, scale: number, focus: Point, origin: Point, ended: boolean, startFocus = focus) {
  const raw = start * scale;
  const target = Math.max(1, Math.min(MAX_ZOOM, raw));
  const zoom = ended || raw >= 1 ? target : target + Math.tanh(raw - target) * 0.18;
  if (zoom === 1) return { zoom, offset: {x: 0, y: 0} };
  const ratio = zoom / start;
  return { zoom, offset: {
    x: focus.x - (startFocus.x - origin.x) * ratio,
    y: focus.y - (startFocus.y - origin.y) * ratio,
  }};
}

/** Points and offsets are in logical units relative to the stage center. */
export function doubleTapFocalZoom(currentZoom: number, currentOffset: Point, stagePoint: Point, stageSize: StageSize, targetZoom = 2.5) {
  const target = currentZoom > 1.05 ? 1 : targetZoom;
  const { zoom, offset } = focalZoom(currentZoom, target / currentZoom, stagePoint, currentOffset, true);
  return { zoom, offset: constrainPan(offset, zoom, stageSize) };
}

function fitted({width, height, aspect}: StageSize) {
  const ratio = aspect > 0 && Number.isFinite(aspect) ? aspect : width / height;
  return {width: Math.min(width, height * ratio), height: Math.min(height, width / ratio)};
}

export function hitsMedia(point: Point, size: StageSize, zoom: number, offset: Point) {
  const fit = fitted(size);
  return Math.abs(point.x - offset.x) <= fit.width * zoom / 2 &&
    Math.abs(point.y - offset.y) <= fit.height * zoom / 2;
}

export function reprojectPan(offset: Point, zoom: number, from: StageSize, to: StageSize) {
  const a = fitted(from), b = fitted(to);
  return constrainPan({x: offset.x * b.width / a.width, y: offset.y * b.height / a.height}, zoom, to);
}

export interface StageSize { width: number; height: number; aspect: number }
export type DragAxis = "page" | "dismiss" | "pan";
export const SLIDE_GAP = 12;

/** Leave the short side of a landscape phone clear. An explicit choice lasts
 * for this viewer session, including after a fold or rotation. */
export function showFilmstrip(count: number, width: number, height: number, choice?: boolean) {
  return count > 1 && (choice ?? (width >= 800 && height >= 600));
}

/** Commit to one direction once movement is intentional. A diagonal drag cannot
 * alternate between shrinking the image and paging as the user's thumb arcs. */
export function dragAxis(locked: DragAxis | null, delta: Point, zoom: number): DragAxis | null {
  if (locked) return locked;
  if (zoom > 1) return "pan";
  const dx = Math.abs(delta.x), dy = Math.abs(delta.y);
  if (Math.max(dx, dy) < 5) return null;
  if (Math.abs(dx - dy) < 3 && Math.max(dx, dy) < 15) return null;
  return dx >= dy ? "page" : "dismiss";
}

export function pageTranslation(dx: number, index: number, count: number, width: number, rtl = false) {
  const pullingPastFirst = (rtl ? dx < 0 : dx > 0) && index === 0;
  const pullingPastLast = (rtl ? dx > 0 : dx < 0) && index >= count - 1;
  if (pullingPastFirst || pullingPastLast) return rubberBand(dx, 84, 0.32);
  const stride = width + SLIDE_GAP;
  return Math.max(-stride, Math.min(stride, dx));
}

export function dragAction(axis: DragAxis | null, delta: Point, velocity: Point, size: StageSize, rtl = false) {
  if (axis === "dismiss" && shouldCommitDrag(delta.y, velocity.y, Math.min(640, size.height), 0.18, 650, 22)) return "close";
  if (axis !== "page") return "restore";
  const direction = Math.sign(delta.x);
  // Pulling back towards the source cancels a flick unless the next page is already dominant.
  if (direction * velocity.x < -350 && Math.abs(delta.x) < size.width / 2) return "restore";
  if (!shouldCommitDrag(Math.abs(delta.x), direction * velocity.x, Math.min(size.width, 560), 0.18, 520, 16)) return "restore";
  return (rtl ? direction > 0 : direction < 0) ? "next" : "previous";
}

/** In the new three-slide coordinate system the incoming neighbour is at zero.
 * Preserve its exact on-screen position at the instant the item changes. */
export function landingOffset(dx: number, direction: 1 | -1, width: number, rtl = false) {
  return dx + (rtl ? -1 : 1) * direction * (width + SLIDE_GAP);
}

/** Bound zoom to the fitted media, including post-crop orientation. A landscape
 * photo on a portrait screen cannot pan vertically until it fills that axis. */
export function constrainPan(point: Point, zoom: number, {width, height, aspect}: StageSize): Point {
  const ratio = aspect > 0 && Number.isFinite(aspect) ? aspect : width / height;
  const maxX = Math.max(0, (Math.min(width, height * ratio) * zoom - width) / 2);
  const maxY = Math.max(0, (Math.min(height, width / ratio) * zoom - height) / 2);
  return { x: Math.max(-maxX, Math.min(maxX, point.x)) || 0, y: Math.max(-maxY, Math.min(maxY, point.y)) || 0 };
}
