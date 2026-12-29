import assert from "node:assert/strict";
import test from "node:test";

import {
  buildBookmarkEnrichment,
  extractCssBackgroundImageUrls,
  normalizeScannedMedia,
  parseSrcsetBestUrl,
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
    { defaultTags: "reference, lighting" },
  );
  assert.equal(enriched.name, "OG Artwork Breakdown");
  assert.ok(enriched.annotation.includes("Key light stays 45 degrees off axis."));
  assert.ok(enriched.annotation.includes("Lighting and composition notes."));
  assert.ok(enriched.annotation.includes("Studio Blog"));
  assert.deepEqual(enriched.tags, ["reference", "lighting", "composition"]);

  // Explicit annotation and tags take precedence without injecting meta overrides.
  const explicit = buildBookmarkEnrichment(
    { description: "Ignored", tags: ["meta-tag"] },
    { explicitName: "Custom", explicitAnnotation: "My note", explicitTags: "only-mine" },
  );
  assert.equal(explicit.name, "Custom");
  assert.equal(explicit.annotation, "My note");
  assert.deepEqual(explicit.tags, ["only-mine"]);
});
