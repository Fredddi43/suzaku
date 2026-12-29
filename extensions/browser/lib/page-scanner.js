import { inferItemName, parseTagsInput, sanitizeCaptureUrl } from "./suzaku-core.js";

const MIN_IMAGE_DIMENSION = 32;

/**
 * Lazy-load attributes that explicitly point to a high-resolution original image.
 * Checked ahead of `img.currentSrc` / `src` so blurred LQIP or 1x1 placeholders do not win.
 */
export const HIGH_RES_IMAGE_ATTRS = Object.freeze([
  "data-original",
  "data-hi-res-src",
  "data-full-src",
  "data-zoom-image",
]);

/**
 * Full priority list of lazy-load image URL attributes checked ahead of `img.currentSrc`.
 */
export const LAZY_IMAGE_URL_ATTRS = Object.freeze([
  ...HIGH_RES_IMAGE_ATTRS,
  "data-lazy-src",
  "data-src",
]);

/**
 * Priority list of responsive `srcset` attributes checked on `<img>` and `<source>`.
 */
export const LAZY_SRCSET_ATTRS = Object.freeze([
  "data-srcset",
  "data-lazy-srcset",
  "srcset",
]);

/**
 * Extracts all `url(...)` image references from a CSS `background-image` property value,
 * ignoring gradients and `none`.
 */
export function extractCssBackgroundImageUrls(bgValue) {
  if (typeof bgValue !== "string" || !bgValue || bgValue === "none" || !bgValue.includes("url(")) {
    return [];
  }
  const urls = [];
  const regex = /url\(\s*(?:"([^"]+)"|'([^']+)'|([^)"'\s]+))\s*\)/gi;
  let match;
  while ((match = regex.exec(bgValue)) !== null) {
    const raw = (match[1] ?? match[2] ?? match[3] ?? "").trim();
    if (raw) {
      urls.push(raw);
    }
  }
  return urls;
}

/**
 * Combines extracted page metadata (Open Graph, `<meta name="description">`, `article:tag`,
 * and highlighted selection text) with caller overrides into bookmark fields.
 */
export function buildBookmarkEnrichment(
  meta,
  { explicitName = "", explicitAnnotation, explicitTags, defaultTags = "" } = {},
) {
  const safeMeta = meta && typeof meta === "object" ? meta : {};
  const title =
    (typeof explicitName === "string" && explicitName.trim()) ||
    (typeof safeMeta.ogTitle === "string" && safeMeta.ogTitle.trim()) ||
    (typeof safeMeta.title === "string" && safeMeta.title.trim()) ||
    "";

  let annotation;
  if (typeof explicitAnnotation === "string") {
    annotation = explicitAnnotation.trim() || undefined;
  } else {
    const parts = [];
    const selection = typeof safeMeta.selection === "string" ? safeMeta.selection.trim() : "";
    const description = typeof safeMeta.description === "string" ? safeMeta.description.trim() : "";
    const siteName = typeof safeMeta.siteName === "string" ? safeMeta.siteName.trim() : "";
    if (selection) {
      parts.push(`“${selection.slice(0, 1000)}”`);
    }
    if (description && description !== selection) {
      parts.push(description.slice(0, 800));
    }
    if (siteName && !title.toLowerCase().includes(siteName.toLowerCase())) {
      parts.push(`— ${siteName.slice(0, 120)}`);
    }
    const joined = parts.join("\n\n").trim();
    annotation = joined ? joined.slice(0, 2000) : undefined;
  }

  const baseTags =
    explicitTags !== undefined ? parseTagsInput(explicitTags) : parseTagsInput(defaultTags);
  const metaTags = Array.isArray(safeMeta.tags)
    ? safeMeta.tags
        .filter((t) => typeof t === "string" && t.trim())
        .map((t) => t.trim())
        .slice(0, 8)
    : [];
  const tags = explicitTags !== undefined ? baseTags : parseTagsInput([...baseTags, ...metaTags]);

  return { name: title, annotation, tags };
}

/**
 * Self-contained DOM metadata reader injected into the active tab via
 * `chrome.scripting.executeScript` when saving a bookmark.
 * Must not reference any outer module bindings.
 */
export function extractPageBookmarkMetadata() {
  const readMeta = (selectors) => {
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      const val = el?.getAttribute("content")?.trim();
      if (val) return val;
    }
    return "";
  };

  const ogTitle = readMeta([
    'meta[property="og:title"]',
    'meta[name="twitter:title"]',
  ]);
  const description = readMeta([
    'meta[property="og:description"]',
    'meta[name="description"]',
    'meta[name="twitter:description"]',
  ]);
  const siteName = readMeta([
    'meta[property="og:site_name"]',
    'meta[name="application-name"]',
  ]);

  const tags = [];
  const seen = new Set();
  for (const el of document.querySelectorAll('meta[property="article:tag"], meta[property="og:tag"]')) {
    const val = el.getAttribute("content")?.trim();
    if (val && !seen.has(val.toLowerCase())) {
      seen.add(val.toLowerCase());
      tags.push(val);
      if (tags.length >= 8) break;
    }
  }

  let selection = "";
  try {
    selection = String(window.getSelection?.()?.toString() || "")
      .replace(/\s+/g, " ")
      .trim()
      .slice(0, 1000);
  } catch {
    selection = "";
  }

  return {
    title: document.title || "",
    ogTitle,
    description,
    siteName,
    tags,
    selection,
  };
}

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
    const hasUrl = typeof raw.url === "string" && raw.url.trim();
    const hasSrcset = typeof raw.srcset === "string" && raw.srcset.trim();

    if (raw.preferUrl && hasUrl) {
      candidates.push(raw.url.trim());
    }
    if (hasSrcset) {
      const best = parseSrcsetBestUrl(raw.srcset, pageUrl);
      if (best) candidates.push(best);
    }
    if (!raw.preferUrl && hasUrl) {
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
 * Traverses open Shadow DOM trees, prioritizes high-res lazy-load attributes ahead of
 * `img.currentSrc` placeholders, and extracts CSS `background-image` URLs.
 * Must not reference any outer module bindings.
 */
export function scanDocumentMedia() {
  const results = [];
  const highResAttrs = ["data-original", "data-hi-res-src", "data-full-src", "data-zoom-image"];
  const lazyUrlAttrs = [...highResAttrs, "data-lazy-src", "data-src"];
  const srcsetAttrs = ["data-srcset", "data-lazy-srcset", "srcset"];
  const skipBgTags = new Set([
    "SCRIPT",
    "STYLE",
    "NOSCRIPT",
    "META",
    "LINK",
    "HEAD",
    "TITLE",
    "SVG",
    "PATH",
    "IMG",
    "VIDEO",
    "SOURCE",
    "PICTURE",
  ]);
  const bgUrlRegex = /url\(\s*(?:"([^"]+)"|'([^']+)'|([^)"'\s]+))\s*\)/gi;

  const firstAttr = (el, attrs) => {
    for (const attr of attrs) {
      const val = el.getAttribute(attr);
      if (val && val.trim()) return { attr, value: val.trim() };
    }
    return null;
  };

  const resolveImg = (img) => {
    const lazyHit = firstAttr(img, lazyUrlAttrs);
    const srcsetHit = firstAttr(img, srcsetAttrs);
    const url =
      (lazyHit && lazyHit.value) ||
      img.currentSrc ||
      img.getAttribute("src") ||
      "";
    const preferUrl = Boolean(lazyHit && highResAttrs.includes(lazyHit.attr));
    return {
      url,
      srcset: srcsetHit ? srcsetHit.value : "",
      preferUrl,
    };
  };

  const extractBgUrls = (bgValue) => {
    if (!bgValue || bgValue === "none" || !bgValue.includes("url(")) return [];
    const found = [];
    bgUrlRegex.lastIndex = 0;
    let match;
    while ((match = bgUrlRegex.exec(bgValue)) !== null) {
      const raw = (match[1] ?? match[2] ?? match[3] ?? "").trim();
      if (raw) found.push(raw);
    }
    return found;
  };

  const visitedRoots = new Set();
  const rootQueue = [document];
  let inspectedElements = 0;
  const MAX_INSPECTED_ELEMENTS = 12000;

  while (rootQueue.length > 0 && inspectedElements < MAX_INSPECTED_ELEMENTS) {
    const root = rootQueue.shift();
    if (!root || visitedRoots.has(root)) continue;
    visitedRoots.add(root);

    for (const picture of root.querySelectorAll("picture")) {
      const img = picture.querySelector("img");
      const width = img ? img.naturalWidth || img.width || 0 : 0;
      const height = img ? img.naturalHeight || img.height || 0 : 0;
      const alt = img ? img.alt || img.title || "" : "";
      const imgResolved = img ? resolveImg(img) : { url: "", srcset: "", preferUrl: false };

      for (const source of picture.querySelectorAll("source[srcset], source[data-srcset], source[data-lazy-srcset]")) {
        const hit = firstAttr(source, srcsetAttrs);
        if (hit) {
          results.push({
            kind: "image",
            srcset: hit.value,
            url: imgResolved.url,
            preferUrl: imgResolved.preferUrl,
            width,
            height,
            alt,
          });
        }
      }
    }

    for (const img of root.querySelectorAll("img")) {
      const { url, srcset, preferUrl } = resolveImg(img);
      if (!url && !srcset) {
        continue;
      }
      results.push({
        kind: "image",
        url,
        srcset,
        preferUrl,
        width: img.naturalWidth || img.width || 0,
        height: img.naturalHeight || img.height || 0,
        alt: img.alt || img.title || "",
      });
    }

    for (const video of root.querySelectorAll("video")) {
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

    // Traverse open Shadow DOM hosts and extract CSS background-image URLs on sized elements.
    const allEls = root.querySelectorAll("*");
    for (const el of allEls) {
      inspectedElements += 1;
      if (inspectedElements > MAX_INSPECTED_ELEMENTS) break;

      if (el.shadowRoot && !visitedRoots.has(el.shadowRoot)) {
        rootQueue.push(el.shadowRoot);
      }

      if (skipBgTags.has(el.tagName)) continue;
      const w = el.clientWidth || 0;
      const h = el.clientHeight || 0;
      const inlineBg = el.style?.backgroundImage || "";
      if (w < 32 || h < 32) {
        if (!inlineBg || !inlineBg.includes("url(")) continue;
      }

      let bgValue = inlineBg;
      if (!bgValue || !bgValue.includes("url(")) {
        try {
          bgValue = window.getComputedStyle(el).backgroundImage || "";
        } catch {
          bgValue = "";
        }
      }
      if (!bgValue || bgValue === "none" || !bgValue.includes("url(")) continue;

      const bgUrls = extractBgUrls(bgValue);
      const alt = el.getAttribute("aria-label") || el.getAttribute("title") || "";
      for (const bgUrl of bgUrls) {
        results.push({
          kind: "image",
          url: bgUrl,
          width: w,
          height: h,
          alt,
        });
      }
    }
  }

  return {
    pageUrl: window.location.href,
    pageTitle: document.title || "",
    items: results,
  };
}
