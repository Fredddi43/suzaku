import { inferItemName, parseTagsInput, sanitizeCaptureUrl } from "./suzaku-core.js";

const MIN_IMAGE_DIMENSION = 32;

const MEDIA_EXT_RE =
  /\.(png|jpe?g|webp|gif|avif|svg|bmp|ico|tiff?|heic|heif|mp4|webm|mov)(\?[^#]*)?(#.*)?$/i;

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
 * Returns true if `raw` looks like a real image/media URL or relative path rather than
 * non-URL junk such as an opaque ID (`"photo-123"`), boolean (`"true"`), or label.
 */
export function isValidLazyImageCandidate(raw) {
  if (typeof raw !== "string") return false;
  const trimmed = raw.trim();
  if (!trimmed || /[\r\n\t]/.test(trimmed)) return false;
  const hasSpace = /\s/.test(trimmed);
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("data:image/")) {
    return !hasSpace;
  }
  if (
    lower.startsWith("http://") ||
    lower.startsWith("https://") ||
    trimmed.startsWith("//")
  ) {
    return true;
  }
  if (
    trimmed.startsWith("/") ||
    trimmed.startsWith("./") ||
    trimmed.startsWith("../")
  ) {
    return !hasSpace || MEDIA_EXT_RE.test(trimmed) || !/\s\/\s/.test(trimmed);
  }
  if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) {
    return false;
  }
  if (hasSpace) {
    return MEDIA_EXT_RE.test(trimmed);
  }
  return trimmed.includes("/") || MEDIA_EXT_RE.test(trimmed);
}

/**
 * Resolves a lazy-load or `src` image candidate against `baseUrl`, returning an allowed
 * absolute `http(s):` or `data:image/` URL or `null` if invalid/disallowed.
 */
export function resolveImageCandidateUrl(raw, baseUrl = "") {
  if (!isValidLazyImageCandidate(raw)) return null;
  const trimmed = raw.trim();
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("data:image/")) {
    return trimmed;
  }
  try {
    const resolved = baseUrl ? new URL(trimmed, baseUrl).toString() : new URL(trimmed).toString();
    const resLower = resolved.toLowerCase();
    if (resLower.startsWith("http://") || resLower.startsWith("https://")) {
      return resolved;
    }
  } catch {
    return null;
  }
  return null;
}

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
 *
 * `explicitName` overrides `og:title` (for user-edited titles); `fallbackTitle` (e.g. raw
 * `tab.title`) is only used when `og:title` is absent.
 */
export function buildBookmarkEnrichment(
  meta,
  { explicitName = "", fallbackTitle = "", explicitAnnotation, explicitTags, defaultTags = "" } = {},
) {
  const safeMeta = meta && typeof meta === "object" ? meta : {};
  const title =
    (typeof explicitName === "string" && explicitName.trim()) ||
    (typeof safeMeta.ogTitle === "string" && safeMeta.ogTitle.trim()) ||
    (typeof fallbackTitle === "string" && fallbackTitle.trim()) ||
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

  const rawOgTitle = readMeta([
    'meta[property="og:title"]',
    'meta[name="twitter:title"]',
  ]);
  const ogUrl = readMeta(['meta[property="og:url"]']);
  const canonicalUrl =
    document.querySelector('link[rel="canonical"]')?.getAttribute("href")?.trim() || "";
  const normalizeComparableUrl = (raw) => {
    if (!raw) return "";
    try {
      const u = new URL(raw, document.baseURI || window.location.href);
      const path = u.pathname.replace(/\/+$/, "") || "/";
      return `${u.origin}${path}`;
    } catch {
      return "";
    }
  };
  const currentComparable = normalizeComparableUrl(window.location?.href || "");
  const declaredUrls = [ogUrl, canonicalUrl].map(normalizeComparableUrl).filter(Boolean);
  const ogMatchesPage =
    !currentComparable ||
    declaredUrls.length === 0 ||
    declaredUrls.includes(currentComparable);
  const ogTitle = ogMatchesPage ? rawOgTitle : "";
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
    const hasFallbackUrl = typeof raw.fallbackUrl === "string" && raw.fallbackUrl.trim();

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
    if (hasFallbackUrl) {
      candidates.push(raw.fallbackUrl.trim());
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
 * Traverses open Shadow DOM trees, prioritizes validated high-res lazy-load attributes ahead of
 * `img.currentSrc` placeholders (avoiding tiny placeholder dimensions and non-URL junk), and
 * extracts CSS `background-image` URLs.
 * Must not reference any outer module bindings.
 */
export function scanDocumentMedia() {
  const results = [];
  const highResAttrs = ["data-original", "data-hi-res-src", "data-full-src", "data-zoom-image"];
  const lazyUrlAttrs = [...highResAttrs, "data-lazy-src", "data-src"];
  const srcsetAttrs = ["data-srcset", "data-lazy-srcset", "srcset"];
  const mediaExtRe =
    /\.(png|jpe?g|webp|gif|avif|svg|bmp|ico|tiff?|heic|heif|mp4|webm|mov)(\?[^#]*)?(#.*)?$/i;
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

  const isValidLazyUrl = (raw) => {
    if (typeof raw !== "string") return false;
    const trimmed = raw.trim();
    if (!trimmed || /[\r\n\t]/.test(trimmed)) return false;
    const hasSpace = /\s/.test(trimmed);
    const lower = trimmed.toLowerCase();
    if (lower.startsWith("data:image/")) {
      return !hasSpace;
    }
    if (
      lower.startsWith("http://") ||
      lower.startsWith("https://") ||
      trimmed.startsWith("//")
    ) {
      return true;
    }
    if (
      trimmed.startsWith("/") ||
      trimmed.startsWith("./") ||
      trimmed.startsWith("../")
    ) {
      return !hasSpace || mediaExtRe.test(trimmed) || !/\s\/\s/.test(trimmed);
    }
    if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) {
      return false;
    }
    if (hasSpace) {
      return mediaExtRe.test(trimmed);
    }
    return trimmed.includes("/") || mediaExtRe.test(trimmed);
  };

  const firstAttr = (el, attrs, validator = null) => {
    for (const attr of attrs) {
      const val = el.getAttribute(attr);
      if (val && val.trim() && (!validator || validator(val))) {
        return { attr, value: val.trim() };
      }
    }
    return null;
  };

  const resolveImg = (img) => {
    const lazyHit = firstAttr(img, lazyUrlAttrs, isValidLazyUrl);
    const srcsetHit = firstAttr(img, srcsetAttrs);
    const currentFallback = img.currentSrc || img.getAttribute("src") || "";
    const url = (lazyHit && lazyHit.value) || currentFallback;
    const preferUrl = Boolean(lazyHit && highResAttrs.includes(lazyHit.attr));
    const overridesPlaceholder = Boolean(lazyHit && lazyHit.value !== currentFallback);

    let width = img.naturalWidth || img.width || 0;
    let height = img.naturalHeight || img.height || 0;
    if (overridesPlaceholder && Math.max(width, height) < 32) {
      const rect = typeof img.getBoundingClientRect === "function" ? img.getBoundingClientRect() : null;
      const rw = Math.round(img.clientWidth || rect?.width || 0);
      const rh = Math.round(img.clientHeight || rect?.height || 0);
      if (Math.max(rw, rh) >= 32) {
        width = rw;
        height = rh;
      } else {
        width = 0;
        height = 0;
      }
    }

    return {
      url,
      fallbackUrl: lazyHit ? currentFallback : "",
      srcset: srcsetHit ? srcsetHit.value : "",
      preferUrl,
      width,
      height,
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
  let bgInspected = 0;
  const MAX_BG_INSPECTED = 6000;
  const MAX_SHADOW_ROOTS = 200;

  while (rootQueue.length > 0 && visitedRoots.size < MAX_SHADOW_ROOTS) {
    const root = rootQueue.shift();
    if (!root || visitedRoots.has(root)) continue;
    visitedRoots.add(root);

    for (const picture of root.querySelectorAll("picture")) {
      const img = picture.querySelector("img");
      const alt = img ? img.alt || img.title || "" : "";
      const imgResolved = img
        ? resolveImg(img)
        : { url: "", fallbackUrl: "", srcset: "", preferUrl: false, width: 0, height: 0 };

      for (const source of picture.querySelectorAll("source[srcset], source[data-srcset], source[data-lazy-srcset]")) {
        const hit = firstAttr(source, srcsetAttrs);
        if (hit) {
          results.push({
            kind: "image",
            srcset: hit.value,
            url: imgResolved.url,
            fallbackUrl: imgResolved.fallbackUrl,
            preferUrl: imgResolved.preferUrl,
            width: imgResolved.width,
            height: imgResolved.height,
            alt,
          });
        }
      }
    }

    for (const img of root.querySelectorAll("img")) {
      const { url, fallbackUrl, srcset, preferUrl, width, height } = resolveImg(img);
      if (!url && !srcset) {
        continue;
      }
      results.push({
        kind: "image",
        url,
        fallbackUrl,
        srcset,
        preferUrl,
        width,
        height,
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

    // Discover open Shadow DOM hosts (decoupled from bg-image inspection cap) and extract CSS background-image URLs.
    const allEls = root.querySelectorAll("*");
    for (const el of allEls) {
      if (el.shadowRoot && !visitedRoots.has(el.shadowRoot) && visitedRoots.size + rootQueue.length < MAX_SHADOW_ROOTS) {
        rootQueue.push(el.shadowRoot);
      }

      if (bgInspected >= MAX_BG_INSPECTED) continue;
      const tag = String(el.tagName || "").toUpperCase();
      if (skipBgTags.has(tag)) continue;

      const w = el.clientWidth || 0;
      const h = el.clientHeight || 0;
      const inlineBg = el.style?.backgroundImage || "";
      if (w < 32 || h < 32) {
        if (!inlineBg || !inlineBg.includes("url(")) continue;
      }

      bgInspected += 1;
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
    baseUrl: document.baseURI || window.location.href,
    pageTitle: document.title || "",
    items: results,
  };
}
