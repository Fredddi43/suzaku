import assert from "node:assert/strict";
import test from "node:test";

import {
  buildBookmarkEnrichment,
  extractCssBackgroundImageUrls,
  extractPageBookmarkMetadata,
  isValidLazyImageCandidate,
  normalizeScannedMedia,
  parseSrcsetBestUrl,
  resolveImageCandidateUrl,
  scanDocumentMedia,
} from "../lib/page-scanner.js";

test("parseSrcsetBestUrl picks the highest-resolution width or density candidate", () => {
  const bestWidth = parseSrcsetBestUrl(
    "/img/thumb.jpg 320w, /img/medium.jpg 800w, /img/full.jpg 2400w",
    "https://example.com/gallery/index.html",
  );
  assert.equal(bestWidth, "https://example.com/img/full.jpg");

  const bestDensity = parseSrcsetBestUrl(
    "https://cdn.example.com/a-1x.webp 1x, https://cdn.example.com/a-2x.webp 2x",
    "https://example.com/",
  );
  assert.equal(bestDensity, "https://cdn.example.com/a-2x.webp");

  // Handles commas inside CDN transform paths when not followed by whitespace + URL.
  const cdnTransform = parseSrcsetBestUrl(
    "https://cdn.example.com/w_600,q_80/photo.jpg 600w, https://cdn.example.com/w_1600,q_90/photo.jpg 1600w",
    "https://example.com/",
  );
  assert.equal(cdnTransform, "https://cdn.example.com/w_1600,q_90/photo.jpg");
});

test("normalizeScannedMedia deduplicates URLs, filters tiny trackers, and counts skipped blob videos", () => {
  const normalized = normalizeScannedMedia(
    [
      {
        kind: "image",
        url: "/images/hero.jpg",
        srcset: "/images/hero-sm.jpg 400w, /images/hero-hd.jpg 1920w",
        width: 1920,
        height: 1080,
        alt: "Hero artwork",
      },
      {
        kind: "image",
        url: "https://example.com/images/hero-hd.jpg",
        width: 800,
        height: 450,
        alt: "Duplicate smaller copy",
      },
      {
        kind: "image",
        url: "https://example.com/pixel.gif",
        width: 1,
        height: 1,
      },
      {
        kind: "video",
        url: "blob:https://example.com/uuid-1",
        poster: "/posters/stream.jpg",
        width: 1280,
        height: 720,
      },
      {
        kind: "video",
        url: "/clips/turntable.mp4",
        poster: "/posters/turntable.jpg",
        width: 1280,
        height: 720,
        name: "Turntable Loop",
      },
    ],
    "https://example.com/post/1",
  );

  assert.equal(normalized.skippedBlobVideos, 1);
  assert.equal(normalized.items.length, 2);
  assert.deepEqual(normalized.items[0], {
    url: "https://example.com/images/hero-hd.jpg",
    kind: "image",
    width: 1920,
    height: 1080,
    name: "Hero artwork",
    poster: null,
  });
  assert.deepEqual(normalized.items[1], {
    url: "https://example.com/clips/turntable.mp4",
    kind: "video",
    width: 1280,
    height: 720,
    name: "Turntable Loop",
    poster: "https://example.com/posters/turntable.jpg",
  });
});

test("normalizeScannedMedia returns empty result shape for non-array inputs", () => {
  for (const bad of [null, undefined, {}, "not-an-array", 42]) {
    assert.deepEqual(normalizeScannedMedia(bad, "https://example.com"), {
      items: [],
      skippedBlobVideos: 0,
    });
  }
});

test("normalizeScannedMedia restricts data: URLs to data:image/ only", () => {
  const normalized = normalizeScannedMedia(
    [
      {
        kind: "image",
        url: "data:image/png;base64,iVBORw0KGgo=",
        width: 128,
        height: 128,
        alt: "Inline PNG",
      },
      {
        kind: "image",
        url: "data:text/html;base64,PGh0bWw+PC9odG1sPg==",
        width: 128,
        height: 128,
        alt: "HTML payload",
      },
      {
        kind: "image",
        url: "data:application/octet-stream;base64,AAAA",
        width: 128,
        height: 128,
        alt: "Binary blob",
      },
    ],
    "https://example.com/",
  );
  assert.equal(normalized.items.length, 1);
  assert.equal(normalized.items[0].url, "data:image/png;base64,iVBORw0KGgo=");
});

test("extractCssBackgroundImageUrls parses quoted, unquoted, and multi-layer URLs while skipping gradients", () => {
  assert.deepEqual(extractCssBackgroundImageUrls("none"), []);
  assert.deepEqual(extractCssBackgroundImageUrls("linear-gradient(red, blue)"), []);
  assert.deepEqual(
    extractCssBackgroundImageUrls(
      'linear-gradient(rgba(0,0,0,.3), rgba(0,0,0,.3)), url("https://cdn.example.com/hero.jpg"), url(\'/img/card.webp\'), url(assets/plain.png)',
    ),
    ["https://cdn.example.com/hero.jpg", "/img/card.webp", "assets/plain.png"],
  );
});

test("normalizeScannedMedia lets preferUrl from high-res lazy attributes beat low-res srcset", () => {
  const normalized = normalizeScannedMedia(
    [
      {
        kind: "image",
        url: "https://cdn.example.com/original-4k.jpg",
        srcset: "https://cdn.example.com/placeholder-100.jpg 100w",
        preferUrl: true,
        width: 4000,
        height: 3000,
        alt: "Full res",
      },
    ],
    "https://example.com/",
  );
  assert.equal(normalized.items.length, 1);
  assert.equal(normalized.items[0].url, "https://cdn.example.com/original-4k.jpg");
});

test("scanDocumentMedia prioritizes lazy attributes ahead of currentSrc, traverses open Shadow DOM, and extracts background-image", () => {
  const makeEl = ({
    tagName = "DIV",
    attrs = {},
    currentSrc = "",
    naturalWidth = 0,
    naturalHeight = 0,
    clientWidth = 0,
    clientHeight = 0,
    style = {},
    computedBg = "none",
    shadowRoot = null,
    children = [],
  } = {}) => ({
    tagName,
    currentSrc,
    src: attrs.src || "",
    alt: attrs.alt || "",
    title: attrs.title || "",
    naturalWidth,
    naturalHeight,
    width: naturalWidth,
    height: naturalHeight,
    clientWidth,
    clientHeight,
    style,
    shadowRoot,
    _computedBg: computedBg,
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
    querySelector(sel) {
      if (sel === "img") return children.find((c) => c.tagName === "IMG") || null;
      return null;
    },
    querySelectorAll(sel) {
      if (sel === "source[srcset], source[data-srcset], source[data-lazy-srcset]") {
        return children.filter((c) => c.tagName === "SOURCE");
      }
      return [];
    },
  });

  const lazyImg = makeEl({
    tagName: "IMG",
    currentSrc: "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
    attrs: {
      src: "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
      "data-original": "https://cdn.example.com/artwork-full.png",
      alt: "Artwork",
    },
    naturalWidth: 1200,
    naturalHeight: 900,
  });

  const zoomImg = makeEl({
    tagName: "IMG",
    currentSrc: "https://cdn.example.com/lqip-blur.jpg",
    attrs: {
      "data-zoom-image": "https://cdn.example.com/zoom-4k.jpg",
    },
    naturalWidth: 800,
    naturalHeight: 600,
  });

  const bgHero = makeEl({
    tagName: "SECTION",
    clientWidth: 640,
    clientHeight: 360,
    computedBg: 'url("https://cdn.example.com/bg-hero.webp")',
    attrs: { "aria-label": "Hero Banner" },
  });

  const shadowImg = makeEl({
    tagName: "IMG",
    attrs: { "data-lazy-src": "https://cdn.example.com/in-shadow.jpg", alt: "Shadow Art" },
    naturalWidth: 500,
    naturalHeight: 500,
  });

  const mockShadowRoot = {
    querySelectorAll(sel) {
      if (sel === "img") return [shadowImg];
      if (sel === "*") return [shadowImg];
      return [];
    },
  };

  const shadowHost = makeEl({
    tagName: "CUSTOM-GALLERY",
    shadowRoot: mockShadowRoot,
  });

  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  globalThis.document = {
    title: "Mock Gallery",
    querySelectorAll(sel) {
      if (sel === "picture") return [];
      if (sel === "img") return [lazyImg, zoomImg];
      if (sel === "video") return [];
      if (sel === "*") return [lazyImg, zoomImg, bgHero, shadowHost];
      return [];
    },
  };
  globalThis.window = {
    location: { href: "https://example.com/gallery" },
    getComputedStyle(el) {
      return { backgroundImage: el._computedBg || "none" };
    },
  };

  try {
    const raw = scanDocumentMedia();
    const normalized = normalizeScannedMedia(raw.items, raw.pageUrl);
    const urls = normalized.items.map((i) => i.url);
    assert.deepEqual(urls, [
      "https://cdn.example.com/artwork-full.png",
      "https://cdn.example.com/zoom-4k.jpg",
      "https://cdn.example.com/bg-hero.webp",
      "https://cdn.example.com/in-shadow.jpg",
    ]);
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});

test("buildBookmarkEnrichment merges Open Graph description, site name, selection, and article tags", () => {
  const enriched = buildBookmarkEnrichment(
    {
      title: "Page Title",
      ogTitle: "OG Artwork Breakdown",
      description: "Lighting and composition notes.",
      siteName: "Studio Blog",
      tags: ["lighting", "composition"],
      selection: "Key light stays 45 degrees off axis.",
    },
    { fallbackTitle: "Raw Browser Tab Title — Site", defaultTags: "reference, lighting" },
  );
  // L3: og:title wins over raw tab title fallback.
  assert.equal(enriched.name, "OG Artwork Breakdown");
  assert.ok(enriched.annotation.includes("Key light stays 45 degrees off axis."));
  assert.ok(enriched.annotation.includes("Lighting and composition notes."));
  assert.ok(enriched.annotation.includes("Studio Blog"));
  assert.deepEqual(enriched.tags, ["reference", "lighting", "composition"]);

  // L3: When og:title is absent, fallbackTitle is used cleanly.
  const noOg = buildBookmarkEnrichment(
    { title: "Doc Title", ogTitle: "" },
    { fallbackTitle: "Raw Browser Tab Title" },
  );
  assert.equal(noOg.name, "Raw Browser Tab Title");

  // Explicit name, annotation, and tags take precedence without injecting meta overrides.
  const explicit = buildBookmarkEnrichment(
    { ogTitle: "Ignored OG", description: "Ignored", tags: ["meta-tag"] },
    {
      explicitName: "Custom",
      fallbackTitle: "Ignored Tab",
      explicitAnnotation: "My note",
      explicitTags: "only-mine",
    },
  );
  assert.equal(explicit.name, "Custom");
  assert.equal(explicit.annotation, "My note");
  assert.deepEqual(explicit.tags, ["only-mine"]);
});

test("isValidLazyImageCandidate and resolveImageCandidateUrl handle relative, protocol-relative, and non-URL junk (H1, M2)", () => {
  assert.equal(isValidLazyImageCandidate("photo-123"), false);
  assert.equal(isValidLazyImageCandidate("true"), false);
  assert.equal(isValidLazyImageCandidate("javascript:alert(1)"), false);
  assert.equal(isValidLazyImageCandidate("/img/full.jpg"), true);
  assert.equal(isValidLazyImageCandidate("//cdn.example.com/hd.webp"), true);
  assert.equal(isValidLazyImageCandidate("gallery/shot.png"), true);
  assert.equal(isValidLazyImageCandidate("shot.jpg?v=2"), true);

  assert.equal(
    resolveImageCandidateUrl("/img/full.jpg", "https://example.com/post/1"),
    "https://example.com/img/full.jpg",
  );
  assert.equal(
    resolveImageCandidateUrl("//cdn.example.com/hd.webp", "https://example.com/post/1"),
    "https://cdn.example.com/hd.webp",
  );
  assert.equal(resolveImageCandidateUrl("photo-123", "https://example.com/post/1"), null);
});

test("scanDocumentMedia rescues 1x1 placeholder lazy images (M1), skips junk data-src (M2), handles lowercase svg tagName (N1), and discovers shadow roots on >12k node pages (N3)", () => {
  const makeEl = ({
    tagName = "DIV",
    attrs = {},
    currentSrc = "",
    naturalWidth = 0,
    naturalHeight = 0,
    clientWidth = 0,
    clientHeight = 0,
    computedBg = "none",
    shadowRoot = null,
  } = {}) => ({
    tagName,
    currentSrc,
    src: attrs.src || "",
    alt: attrs.alt || "",
    title: attrs.title || "",
    naturalWidth,
    naturalHeight,
    width: naturalWidth,
    height: naturalHeight,
    clientWidth,
    clientHeight,
    style: {},
    shadowRoot,
    _computedBg: computedBg,
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
  });

  // M1: 1x1 placeholder with data-original and 0x0 unmeasured layout -> must NOT be dropped
  const oneByOneUnmeasured = makeEl({
    tagName: "IMG",
    currentSrc: "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7",
    attrs: { "data-original": "/img/rescued-unmeasured.png", alt: "Rescued 1" },
    naturalWidth: 1,
    naturalHeight: 1,
    clientWidth: 0,
    clientHeight: 0,
  });

  // M1: 20x13 LQIP placeholder with rendered 400x300 box -> reports rendered dimensions
  const lqipMeasured = makeEl({
    tagName: "IMG",
    currentSrc: "https://cdn.example.com/lqip-20x13.jpg",
    attrs: { "data-src": "//cdn.example.com/full-400x300.jpg", alt: "Rescued 2" },
    naturalWidth: 20,
    naturalHeight: 13,
    clientWidth: 400,
    clientHeight: 300,
  });

  // M2: non-URL junk in data-src="photo-123" must fall back to currentSrc
  const junkLazy = makeEl({
    tagName: "IMG",
    currentSrc: "https://cdn.example.com/real-current.webp",
    attrs: { "data-src": "photo-123", alt: "Fallback Real" },
    naturalWidth: 800,
    naturalHeight: 600,
  });

  // N1: lowercase svg element with background-image should still be skipped
  const lowercaseSvg = makeEl({
    tagName: "svg",
    clientWidth: 100,
    clientHeight: 100,
    computedBg: 'url("https://cdn.example.com/should-skip-svg.png")',
  });

  // N3: shadow host positioned past 12,000 filler elements must still be discovered
  const lateShadowImg = makeEl({
    tagName: "IMG",
    attrs: { "data-original": "https://cdn.example.com/late-shadow.jpg", alt: "Late Shadow" },
    naturalWidth: 1,
    naturalHeight: 1,
  });
  const lateShadowHost = makeEl({
    tagName: "LATE-GALLERY",
    shadowRoot: {
      querySelectorAll(sel) {
        if (sel === "img") return [lateShadowImg];
        if (sel === "*") return [lateShadowImg];
        return [];
      },
    },
  });
  const filler = Array.from({ length: 6500 }, () => makeEl({ tagName: "SPAN", clientWidth: 40, clientHeight: 40 }));

  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  globalThis.document = {
    baseURI: "https://example.com/gallery/page.html",
    title: "Test",
    querySelectorAll(sel) {
      if (sel === "picture") return [];
      if (sel === "img") return [oneByOneUnmeasured, lqipMeasured, junkLazy];
      if (sel === "video") return [];
      if (sel === "*") return [...filler, lowercaseSvg, lateShadowHost];
      return [];
    },
  };
  globalThis.window = {
    location: { href: "https://example.com/gallery/page.html" },
    getComputedStyle(el) {
      return { backgroundImage: el._computedBg || "none" };
    },
  };

  try {
    const raw = scanDocumentMedia();
    const normalized = normalizeScannedMedia(raw.items, raw.baseUrl);
    assert.equal(raw.pageUrl, "https://example.com/gallery/page.html");
    assert.equal(raw.baseUrl, "https://example.com/gallery/page.html");
    assert.deepEqual(
      normalized.items.map((i) => [i.url, i.width, i.height]),
      [
        ["https://example.com/img/rescued-unmeasured.png", 0, 0],
        ["https://cdn.example.com/full-400x300.jpg", 400, 300],
        ["https://cdn.example.com/real-current.webp", 800, 600],
        ["https://cdn.example.com/late-shadow.jpg", 0, 0],
      ],
    );
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});

test("scanDocumentMedia separates window.location.href pageUrl from document.baseURI baseUrl", () => {
  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  const img = {
    tagName: "IMG",
    currentSrc: "",
    naturalWidth: 800,
    naturalHeight: 600,
    width: 800,
    height: 600,
    clientWidth: 800,
    clientHeight: 600,
    style: {},
    getAttribute(name) {
      if (name === "data-src") return "assets/my photo.jpg";
      return null;
    },
  };
  globalThis.document = {
    baseURI: "https://site.example/",
    title: "Gallery Page",
    querySelectorAll(sel) {
      if (sel === "img") return [img];
      return [];
    },
  };
  globalThis.window = {
    location: { href: "https://site.example/gallery/page.html" },
    getComputedStyle() {
      return { backgroundImage: "none" };
    },
  };

  try {
    const raw = scanDocumentMedia();
    assert.equal(raw.pageUrl, "https://site.example/gallery/page.html");
    assert.equal(raw.baseUrl, "https://site.example/");
    const normalized = normalizeScannedMedia(raw.items, raw.baseUrl);
    assert.deepEqual(
      normalized.items.map((i) => i.url),
      ["https://site.example/assets/my%20photo.jpg"],
    );
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});

test("isValidLazyImageCandidate accepts paths with spaces while still rejecting non-URL prose", () => {
  assert.equal(isValidLazyImageCandidate("/img/my photo.jpg"), true);
  assert.equal(isValidLazyImageCandidate("gallery/my photo.webp"), true);
  assert.equal(isValidLazyImageCandidate("https://cdn.example.com/my photo.png"), true);
  assert.equal(isValidLazyImageCandidate("hello world"), false);
  assert.equal(isValidLazyImageCandidate("foo / bar"), false);
  assert.equal(isValidLazyImageCandidate("photo-123"), false);
  assert.equal(
    resolveImageCandidateUrl("/img/my photo.jpg", "https://example.com/gallery/"),
    "https://example.com/img/my%20photo.jpg",
  );
});

test("extractPageBookmarkMetadata ignores stale og:title when og:url or canonical mismatches current SPA URL", () => {
  const prevDoc = globalThis.document;
  const prevWin = globalThis.window;
  const makeDoc = (metaMap) => ({
    baseURI: "https://spa.example/",
    title: "Current SPA Route",
    querySelector(sel) {
      if (Object.prototype.hasOwnProperty.call(metaMap, sel)) {
        const val = metaMap[sel];
        return {
          getAttribute(attr) {
            return attr === "content" || attr === "href" ? val : null;
          },
        };
      }
      return null;
    },
    querySelectorAll() {
      return [];
    },
  });

  try {
    globalThis.window = {
      location: { href: "https://spa.example/post/2" },
      getSelection: () => ({ toString: () => "" }),
    };

    // Stale og:url from previous route -> ogTitle dropped
    globalThis.document = makeDoc({
      'meta[property="og:title"]': "Previous Route Title",
      'meta[property="og:url"]': "https://spa.example/post/1",
    });
    assert.equal(extractPageBookmarkMetadata().ogTitle, "");

    // Matching og:url -> ogTitle preserved
    globalThis.document = makeDoc({
      'meta[property="og:title"]': "Current OG Title",
      'meta[property="og:url"]': "https://spa.example/post/2/",
    });
    assert.equal(extractPageBookmarkMetadata().ogTitle, "Current OG Title");
  } finally {
    globalThis.document = prevDoc;
    globalThis.window = prevWin;
  }
});
