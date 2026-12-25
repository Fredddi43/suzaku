// Pure screenshot crop, Retina scaling, full-page scroll-stitch, and data-URL helpers.

export const MAX_FULL_PAGE_HEIGHT = 16384;
export const MAX_FULL_PAGE_STEPS = 40;
export const MIN_SELECTION_PX = 2;
/** Cap browser-fetched/dropped media at 45 MiB raw (~60 MiB base64, safely under phoenixd's 64 MiB JSON body limit). */
export const MAX_BROWSER_MEDIA_BYTES = 45 * 1024 * 1024;
/** Minimum spacing between consecutive `captureVisibleTab` calls to stay under Chromium's 2 calls/sec quota. */
export const MIN_CAPTURE_INTERVAL_MS = 550;

/**
 * Resolves screenshot format settings into MIME type, file extension, and encoder qualities.
 */
export function screenshotMimeAndQuality(format = "png") {
  const normalized = typeof format === "string" && format.toLowerCase() === "jpeg" ? "jpeg" : "png";
  if (normalized === "jpeg") {
    return {
      format: "jpeg",
      mime: "image/jpeg",
      ext: "jpg",
      quality: 92,
      canvasQuality: 0.92,
    };
  }
  return {
    format: "png",
    mime: "image/png",
    ext: "png",
    quality: undefined,
    canvasQuality: undefined,
  };
}

/**
 * Computes the effective pixel density multiplier for screenshot output:
 * - When `retina` is true, preserves native DPR up to 2x (clamped to `[1, 2]`).
 * - When `retina` is false, outputs 1x CSS pixels.
 */
export function effectiveCaptureScale(dpr = 1, retina = true) {
  const safeDpr = Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  if (!retina) {
    return 1;
  }
  return Math.min(2, Math.max(1, safeDpr));
}

/**
 * Computes source crop rectangle (in captured bitmap pixels) and output dimensions for Capture Area.
 */
export function computeCropRect({
  selection,
  viewport,
  imageSize,
  dpr = 1,
  retina = true,
} = {}) {
  if (!selection || !viewport || !imageSize) {
    throw new Error("selection, viewport, and imageSize are required.");
  }
  const vw = Number(viewport.width);
  const vh = Number(viewport.height);
  const iw = Number(imageSize.width);
  const ih = Number(imageSize.height);
  if (!(vw > 0 && vh > 0 && iw > 0 && ih > 0)) {
    throw new Error("Viewport and image dimensions must be positive.");
  }

  let x1;
  let y1;
  let x2;
  let y2;
  if (Number.isFinite(selection.x1) && Number.isFinite(selection.x2)) {
    x1 = Math.min(selection.x1, selection.x2);
    x2 = Math.max(selection.x1, selection.x2);
    y1 = Math.min(selection.y1, selection.y2);
    y2 = Math.max(selection.y1, selection.y2);
  } else {
    const rawX = Number(selection.x);
    const rawY = Number(selection.y);
    const rawW = Number(selection.width);
    const rawH = Number(selection.height);
    x1 = rawW >= 0 ? rawX : rawX + rawW;
    x2 = rawW >= 0 ? rawX + rawW : rawX;
    y1 = rawH >= 0 ? rawY : rawY + rawH;
    y2 = rawH >= 0 ? rawY + rawH : rawY;
  }

  const clampedX1 = Math.max(0, Math.min(vw, x1));
  const clampedY1 = Math.max(0, Math.min(vh, y1));
  const clampedX2 = Math.max(0, Math.min(vw, x2));
  const clampedY2 = Math.max(0, Math.min(vh, y2));

  const cssWidth = clampedX2 - clampedX1;
  const cssHeight = clampedY2 - clampedY1;
  if (cssWidth < MIN_SELECTION_PX || cssHeight < MIN_SELECTION_PX) {
    throw new Error("Selection area is too small.");
  }

  const scaleX = iw / vw;
  const scaleY = ih / vh;

  const sx = Math.max(0, Math.min(iw - 1, Math.round(clampedX1 * scaleX)));
  const sy = Math.max(0, Math.min(ih - 1, Math.round(clampedY1 * scaleY)));
  const sw = Math.max(1, Math.min(iw - sx, Math.round(cssWidth * scaleX)));
  const sh = Math.max(1, Math.min(ih - sy, Math.round(cssHeight * scaleY)));

  const outScale = effectiveCaptureScale(dpr, retina);
  const outWidth = Math.max(1, Math.round(cssWidth * Math.min(scaleX, outScale)));
  const outHeight = Math.max(1, Math.round(cssHeight * Math.min(scaleY, outScale)));

  return {
    sx,
    sy,
    sw,
    sh,
    outWidth,
    outHeight,
    cssWidth: Math.round(cssWidth),
    cssHeight: Math.round(cssHeight),
  };
}

/**
 * Computes output dimensions for Capture Visible honoring the Retina 2x preference.
 */
export function computeVisibleOutputSize({
  imageWidth,
  imageHeight,
  viewportWidth,
  viewportHeight,
  dpr = 1,
  retina = true,
} = {}) {
  const iw = Number(imageWidth);
  const ih = Number(imageHeight);
  if (!(iw > 0 && ih > 0)) {
    throw new Error("Image dimensions must be positive.");
  }
  const safeDpr = Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  const vw = Number.isFinite(viewportWidth) && viewportWidth > 0 ? viewportWidth : iw / safeDpr;
  const vh = Number.isFinite(viewportHeight) && viewportHeight > 0 ? viewportHeight : ih / safeDpr;
  const scaleX = iw / vw;
  const scaleY = ih / vh;
  const outScale = effectiveCaptureScale(safeDpr, retina);

  return {
    outWidth: Math.max(1, Math.round(vw * Math.min(scaleX, outScale))),
    outHeight: Math.max(1, Math.round(vh * Math.min(scaleY, outScale))),
  };
}

/**
 * Computes a deterministic, non-overlapping scroll-and-stitch plan for Capture Page, capped at
 * `maxOutputHeight` pixels and `maxSteps` viewports so infinite-scroll pages never OOM.
 */
export function computeScrollStitchPlan({
  scrollHeight,
  viewportHeight,
  viewportWidth,
  dpr = 1,
  retina = true,
  maxOutputHeight = MAX_FULL_PAGE_HEIGHT,
  maxSteps = MAX_FULL_PAGE_STEPS,
} = {}) {
  const vh = Math.max(1, Math.floor(Number(viewportHeight) || 0));
  const vw = Math.max(1, Math.floor(Number(viewportWidth) || 0));
  const rawTotalH = Math.max(vh, Math.ceil(Number(scrollHeight) || vh));
  const outScale = effectiveCaptureScale(dpr, retina);

  const maxCssHeightByPixels = Math.max(vh, Math.floor(maxOutputHeight / outScale));
  const maxCssHeightBySteps = vh * Math.max(1, Math.floor(maxSteps));
  const effectiveMaxCssHeight = Math.min(maxCssHeightByPixels, maxCssHeightBySteps);
  const cappedCssHeight = Math.min(rawTotalH, effectiveMaxCssHeight);
  const truncated = rawTotalH > cappedCssHeight;

  const steps = [];
  let coveredY = 0;
  let index = 0;

  while (coveredY < cappedCssHeight && index < maxSteps) {
    const remaining = cappedCssHeight - coveredY;
    const isLast = remaining <= vh;
    const scrollY = isLast ? Math.max(0, cappedCssHeight - vh) : coveredY;
    const captureOffsetY = coveredY - scrollY;
    const sliceCssHeight = Math.min(vh - captureOffsetY, remaining);

    steps.push({
      index,
      scrollY,
      captureOffsetY,
      sliceCssHeight,
      destCssY: coveredY,
      hideFixed: index > 0,
    });

    coveredY += sliceCssHeight;
    index += 1;
  }

  return {
    outWidth: Math.max(1, Math.round(vw * outScale)),
    outHeight: Math.max(1, Math.round(cappedCssHeight * outScale)),
    outScale,
    cappedCssHeight,
    truncated,
    steps,
  };
}

/**
 * Reconciles a planned scroll-stitch step against the browser's actual `window.scrollY` after
 * scrolling, so pages that clamp scroll positions differently never produce duplicated bands.
 */
export function resolveStitchSlice(step, actualScrollY, viewportHeight) {
  const vh = Math.max(1, Math.floor(Number(viewportHeight) || 0));
  const actualY = Number.isFinite(actualScrollY) ? Math.max(0, actualScrollY) : step.scrollY;
  const rawOffset = step.destCssY - actualY;
  if (rawOffset >= vh) {
    return { skip: true, captureOffsetY: 0, sliceCssHeight: 0, destCssY: step.destCssY };
  }
  const captureOffsetY = Math.max(0, rawOffset);
  const available = vh - captureOffsetY;
  const sliceCssHeight = Math.max(1, Math.min(available, step.sliceCssHeight));
  return {
    skip: false,
    captureOffsetY,
    sliceCssHeight,
    destCssY: step.destCssY,
  };
}

/**
 * Validates a browser-downloaded image blob before base64 encoding.
 * Rejects empty blobs, payloads above `MAX_BROWSER_MEDIA_BYTES`, and HTML/non-image responses
 * (such as login walls or anti-bot pages) so callers can fall back cleanly to canvas capture.
 */
export function validateBrowserImageBlob({ size, type = "" } = {}) {
  const byteSize = Number(size);
  if (!Number.isFinite(byteSize) || byteSize <= 0) {
    return { ok: false, reason: "Empty media response." };
  }
  if (byteSize > MAX_BROWSER_MEDIA_BYTES) {
    return { ok: false, reason: "Media exceeds the 45 MiB browser upload limit." };
  }
  const normalizedType = String(type || "")
    .split(";")[0]
    .trim()
    .toLowerCase();
  if (!normalizedType || !normalizedType.startsWith("image/")) {
    return {
      ok: false,
      reason: `Expected an image response, got "${normalizedType || "unknown"}".`,
    };
  }
  return { ok: true, mime: normalizedType };
}

const BASE64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/**
 * Pure chunk-safe base64 encoder for Uint8Array / ArrayBuffer that works identically in Node and
 * browsers without risking `String.fromCharCode(...largeArray)` call-stack overflow.
 */
export function bytesToBase64(input) {
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  let out = "";
  const len = bytes.length;
  for (let i = 0; i < len; i += 3) {
    const b0 = bytes[i];
    const has1 = i + 1 < len;
    const has2 = i + 2 < len;
    const b1 = has1 ? bytes[i + 1] : 0;
    const b2 = has2 ? bytes[i + 2] : 0;

    const triplet = (b0 << 16) | (b1 << 8) | b2;
    out += BASE64_ALPHABET[(triplet >> 18) & 0x3f];
    out += BASE64_ALPHABET[(triplet >> 12) & 0x3f];
    out += has1 ? BASE64_ALPHABET[(triplet >> 6) & 0x3f] : "=";
    out += has2 ? BASE64_ALPHABET[triplet & 0x3f] : "=";
  }
  return out;
}

/**
 * Builds a base64 `data:<mime>;base64,...` URL from raw bytes (used by "Download through the browser").
 */
export function bytesToDataUrl(input, mime = "image/png") {
  const cleanMime =
    typeof mime === "string" && mime.trim()
      ? mime.split(";")[0].trim().toLowerCase()
      : "image/png";
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  if (bytes.length === 0) {
    throw new Error("Cannot encode empty media bytes into a data URL.");
  }
  return `data:${cleanMime};base64,${bytesToBase64(bytes)}`;
}

/**
 * Formats a clean capture title for screenshots.
 */
export function buildScreenshotName(modeLabel, pageTitle = "") {
  const cleanTitle = String(pageTitle || "")
    .replace(/[\u0000-\u001f\u007f]+/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 120);
  return cleanTitle ? `${cleanTitle} (${modeLabel})` : `Screenshot (${modeLabel})`;
}
