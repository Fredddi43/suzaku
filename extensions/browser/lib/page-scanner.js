import { inferItemName, sanitizeCaptureUrl } from "./suzaku-core.js";

const MIN_IMAGE_DIMENSION = 32;

/**
 * Parses an HTML `srcset` attribute (following the HTML spec tokenization so commas inside
 * CDN URLs like `w_1600,q_90/photo.jpg` are preserved) and selects the highest-resolution URL.
 */
export function parseSrcsetBestUrl(srcset, baseUrl) {
  if (typeof srcset !== "string" || !srcset.trim()) {
    return null;
  }
  let bestUrl = null;
  let bestScore = -1;

  let i = 0;
  const len = srcset.length;
  const isSpace = (ch) => ch === " " || ch === "\t" || ch === "\n" || ch === "\r" || ch === "\f";

  while (i < len) {
    while (i < len && (isSpace(srcset[i]) || srcset[i] === ",")) {
      i += 1;
    }
    if (i >= len) break;

    const urlStart = i;
    while (i < len && !isSpace(srcset[i])) {
      i += 1;
    }
    let rawUrl = srcset.slice(urlStart, i);
    let descriptorText = "";

    if (rawUrl.endsWith(",")) {
      rawUrl = rawUrl.replace(/,+$/, "");
    } else {
      const descStart = i;
      let inParens = false;
      while (i < len) {
        const ch = srcset[i];
        if (ch === "(") {
          inParens = true;
        } else if (ch === ")") {
          inParens = false;
        } else if (ch === "," && !inParens) {
          i += 1;
          break;
        }
        i += 1;
      }
      descriptorText = srcset.slice(descStart, srcset[i - 1] === "," ? i - 1 : i).trim();
    }

    if (!rawUrl) continue;

    let score = 1;
    for (const token of descriptorText.split(/\s+/).filter(Boolean)) {
      if (token.endsWith("w")) {
        const width = Number.parseFloat(token.slice(0, -1));
        if (Number.isFinite(width) && width > 0) {
          score = width;
        }
      } else if (token.endsWith("x")) {
        const density = Number.parseFloat(token.slice(0, -1));
        if (Number.isFinite(density) && density > 0) {
          score = density * 1000;
        }
      }
    }

    let resolved = rawUrl;
    if (baseUrl) {
      try {
        resolved = new URL(rawUrl, baseUrl).toString();
      } catch {
        continue;
      }
    }
    if (score >= bestScore) {
      bestScore = score;
      bestUrl = resolved;
    }
  }
  return bestUrl;
}

/**
 * Normalizes and deduplicates raw media descriptors returned by `scanDocumentMedia()`.
 */
export function normalizeScannedMedia(rawItems, pageUrl = "") {
  if (!Array.isArray(rawItems)) {
    return { items: [], skippedBlobVideos: 0 };
  }
  const byUrl = new Map();
  let skippedBlobVideos = 0;

  for (const raw of rawItems) {
    if (!raw || typeof raw !== "object") {
      continue;
    }
    const kind = raw.kind === "video" ? "video" : "image";
    const candidates = [];
    if (typeof raw.srcset === "string" && raw.srcset.trim()) {
      const best = parseSrcsetBestUrl(raw.srcset, pageUrl);
      if (best) candidates.push(best);
    }
    if (typeof raw.url === "string" && raw.url.trim()) {
      candidates.push(raw.url.trim());
    }

    let resolvedUrl = null;
    for (const candidate of candidates) {
      if (candidate.startsWith("blob:")) {
        if (kind === "video") skippedBlobVideos += 1;
        continue;
      }
      let absolute = candidate;
      if (pageUrl && !candidate.slice(0, 5).toLowerCase().startsWith("data:")) {
        try {
          absolute = new URL(candidate, pageUrl).toString();
        } catch {
          continue;
        }
      }
      try {
        const sanitized = sanitizeCaptureUrl(absolute, { allowDataUrl: kind === "image" });
        if (
          sanitized.slice(0, 5).toLowerCase() === "data:" &&
          !sanitized.slice(0, 11).toLowerCase().startsWith("data:image/")
        ) {
          continue;
        }
        resolvedUrl = sanitized;
        break;
      } catch {
        continue;
      }
    }

    if (!resolvedUrl) {
      continue;
    }

    const width = Number.isFinite(raw.width) && raw.width > 0 ? Math.round(raw.width) : 0;
    const height = Number.isFinite(raw.height) && raw.height > 0 ? Math.round(raw.height) : 0;

    // Skip tiny 1x1 tracking pixels and micro-icons when dimensions are known.
    if (kind === "image" && width > 0 && height > 0 && Math.max(width, height) < MIN_IMAGE_DIMENSION) {
      continue;
    }

    let poster = null;
    if (kind === "video" && typeof raw.poster === "string" && raw.poster.trim()) {
      try {
        const absPoster = pageUrl ? new URL(raw.poster.trim(), pageUrl).toString() : raw.poster.trim();
        poster = sanitizeCaptureUrl(absPoster, { allowDataUrl: true });
      } catch {
        poster = null;
      }
    }

    const existing = byUrl.get(resolvedUrl);
    if (existing) {
      if (width * height > existing.width * existing.height) {
        existing.width = width;
        existing.height = height;
      }
      if (!existing.poster && poster) {
        existing.poster = poster;
      }
      continue;
    }

    byUrl.set(resolvedUrl, {
      url: resolvedUrl,
      kind,
      width,
      height,
      name: inferItemName(resolvedUrl, raw.name || raw.alt || ""),
      poster,
    });
  }

  return {
    items: Array.from(byUrl.values()),
    skippedBlobVideos,
  };
}

/**
 * Self-contained DOM scanner injected into the active tab via `chrome.scripting.executeScript`.
 * Must not reference any outer module bindings.
 */
export function scanDocumentMedia() {
  const results = [];

  for (const picture of document.querySelectorAll("picture")) {
    const img = picture.querySelector("img");
    const width = img ? img.naturalWidth || img.width || 0 : 0;
    const height = img ? img.naturalHeight || img.height || 0 : 0;
    const alt = img ? img.alt || img.title || "" : "";

    for (const source of picture.querySelectorAll("source[srcset]")) {
      const srcset = source.getAttribute("srcset");
      if (srcset) {
        results.push({
          kind: "image",
          srcset,
          url: img ? img.currentSrc || img.src || "" : "",
          width,
          height,
          alt,
        });
      }
    }
  }

  for (const img of document.querySelectorAll("img")) {
    const url =
      img.currentSrc ||
      img.getAttribute("data-original") ||
      img.getAttribute("data-src") ||
      img.getAttribute("src") ||
      "";
    const srcset = img.getAttribute("srcset") || img.getAttribute("data-srcset") || "";
    if (!url && !srcset) {
      continue;
    }
    results.push({
      kind: "image",
      url,
      srcset,
      width: img.naturalWidth || img.width || 0,
      height: img.naturalHeight || img.height || 0,
      alt: img.alt || img.title || "",
    });
  }

  for (const video of document.querySelectorAll("video")) {
    const poster = video.poster || "";
    const width = video.videoWidth || video.clientWidth || 0;
    const height = video.videoHeight || video.clientHeight || 0;
    const title = video.getAttribute("title") || video.getAttribute("aria-label") || "";
    const urls = [];
    if (video.currentSrc) urls.push(video.currentSrc);
    if (video.getAttribute("src")) urls.push(video.getAttribute("src"));
    for (const source of video.querySelectorAll("source[src]")) {
      const src = source.getAttribute("src");
      if (src) urls.push(src);
    }
    for (const url of urls) {
      results.push({
        kind: "video",
        url,
        poster,
        width,
        height,
        name: title,
      });
    }
  }

  return {
    pageUrl: window.location.href,
    pageTitle: document.title || "",
    items: results,
  };
}
