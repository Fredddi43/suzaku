import assert from "node:assert/strict";
import test from "node:test";

import { normalizeScannedMedia, parseSrcsetBestUrl } from "../lib/page-scanner.js";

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
