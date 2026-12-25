// Pure gesture physics helpers shared by interactive Liquid Glass chrome (Rail scrubbing,
// interactive sheets and Viewer paging/dismiss).
// Zero native imports so every formula is unit-tested directly under `node --test`.

/**
 * Classic iOS asymptotic rubber-band curve: gives soft physical resistance past a boundary
 * without ever feeling like a hard wall.
 */
export function rubberBand(offset: number, limit: number, coeff = 0.22): number {
  if (offset === 0 || limit <= 0 || coeff <= 0) return 0;
  const sign = offset < 0 ? -1 : 1;
  const abs = Math.abs(offset);
  return sign * ((abs * limit * coeff) / (limit + coeff * abs));
}

/**
 * Clamps a continuous finger-scrub offset in points to `[0, maxPx]`, applying smooth rubber-band
 * stretch when pulling past either end of a glass capsule.
 */
export function clampScrubOffset(rawPx: number, maxPx: number, overscrollLimit = 18): number {
  if (maxPx <= 0) return rubberBand(rawPx, overscrollLimit, 0.24);
  if (rawPx < 0) return rubberBand(rawPx, overscrollLimit, 0.28);
  if (rawPx > maxPx) return maxPx + rubberBand(rawPx - maxPx, overscrollLimit, 0.28);
  return rawPx;
}

/**
 * Resolves a discrete slot index from a continuous scrub offset + optional release velocity.
 * Pass `velocityPxPerSec = 0` while dragging for exact finger-under-slot selection, and pass
 * the release velocity on touch-up so quick flicks land intuitively on the next slot.
 */
export function scrubSlotIndex(rawPx: number, step: number, count: number, velocityPxPerSec = 0): number {
  if (count <= 1 || step <= 0) return 0;
  const maxBias = step * 0.45;
  const velocityBias = Math.max(-maxBias, Math.min(maxBias, velocityPxPerSec * 0.045));
  const projected = (rawPx + velocityBias) / step;
  return Math.max(0, Math.min(count - 1, Math.round(projected)));
}

/**
 * Velocity-aware dismissal/commit threshold for sheets, sidebars, and viewer drag-to-dismiss.
 * Both `distance` and `velocity` are positive along the commit direction.
 */
export function shouldCommitDrag(distance: number, velocity: number, size: number, ratio = 0.30, minVelocity = 520, minFlickDistance = 12): boolean {
  if (size <= 0) return false;
  return distance > size * ratio || (velocity > minVelocity && distance > minFlickDistance);
}

/**
 * Checks whether a gesture vector is clearly aligned with `axis` (`"x"` or `"y"`), preventing
 * horizontal sidebar/tab-bar gestures from stealing vertical scrolling (and vice versa).
 */
export function isDominantAxis(dx: number, dy: number, axis: "x" | "y", bias = 1.2): boolean {
  const ax = Math.abs(dx);
  const ay = Math.abs(dy);
  if (ax === 0 && ay === 0) return false;
  return axis === "x" ? ax > ay * bias : ay > ax * bias;
}

// A folder owns only the directions that lead to an actual sibling. In the
// first folder a right swipe is available to Back (or the tucked sidebar).
export function siblingStep(position: number, count: number, dx: number, dy: number): -1 | 0 | 1 {
  if (position < 0 || position >= count || !isDominantAxis(dx, dy, "x", 1.5)) return 0;
  if (dx > 0) return position > 0 ? -1 : 0;
  return position + 1 < count ? 1 : 0;
}
