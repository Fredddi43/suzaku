import assert from "node:assert/strict";
import test from "node:test";

import {
  MAX_BROWSER_MEDIA_BYTES,
  buildScreenshotName,
  bytesToBase64,
  bytesToDataUrl,
  computeCropRect,
  computeScrollStitchPlan,
  computeVisibleOutputSize,
  effectiveCaptureScale,
  resolveStitchSlice,
  screenshotMimeAndQuality,
  validateBrowserImageBlob,
} from "../lib/capture-math.js";
import { getMessagesForLanguage, resolveLanguage, t } from "../lib/i18n.js";

test("effectiveCaptureScale and screenshotMimeAndQuality handle Retina 2x and PNG/JPEG formats", () => {
  assert.equal(effectiveCaptureScale(2, true), 2);
  assert.equal(effectiveCaptureScale(3, true), 2);
  assert.equal(effectiveCaptureScale(1.5, true), 1.5);
  assert.equal(effectiveCaptureScale(2, false), 1);

  assert.deepEqual(screenshotMimeAndQuality("png"), {
    format: "png",
    mime: "image/png",
    ext: "png",
    quality: undefined,
    canvasQuality: undefined,
  });
  assert.deepEqual(screenshotMimeAndQuality("JPEG"), {
    format: "jpeg",
    mime: "image/jpeg",
    ext: "jpg",
    quality: 92,
    canvasQuality: 0.92,
  });
});

test("computeCropRect handles Retina 2x, 1x downscale, reverse drag, clamping, and tiny-rect rejection", () => {
  const retinaCrop = computeCropRect({
    selection: { x: 100, y: 50, width: 300, height: 200 },
    viewport: { width: 1200, height: 800 },
    imageSize: { width: 2400, height: 1600 },
    dpr: 2,
    retina: true,
  });
  assert.deepEqual(retinaCrop, {
    sx: 200,
    sy: 100,
    sw: 600,
    sh: 400,
    outWidth: 600,
    outHeight: 400,
    cssWidth: 300,
    cssHeight: 200,
  });

  // Retina OFF downscales output to 1x CSS pixels while still cropping the full 2x source rect.
  const standardCrop = computeCropRect({
    selection: { x1: 400, y1: 250, x2: 100, y2: 50 },
    viewport: { width: 1200, height: 800 },
    imageSize: { width: 2400, height: 1600 },
    dpr: 2,
    retina: false,
  });
  assert.deepEqual(standardCrop, {
    sx: 200,
    sy: 100,
    sw: 600,
    sh: 400,
    outWidth: 300,
    outHeight: 200,
    cssWidth: 300,
    cssHeight: 200,
  });

  // Out-of-bounds drag clamps safely to viewport edges.
  const clamped = computeCropRect({
    selection: { x1: -20, y1: -10, x2: 1300, y2: 900 },
    viewport: { width: 1000, height: 600 },
    imageSize: { width: 1000, height: 600 },
    dpr: 1,
    retina: true,
  });
  assert.equal(clamped.sx, 0);
  assert.equal(clamped.sy, 0);
  assert.equal(clamped.sw, 1000);
  assert.equal(clamped.sh, 600);

  // Degenerate 1px selection is rejected.
  assert.throws(() =>
    computeCropRect({
      selection: { x: 10, y: 10, width: 1, height: 50 },
      viewport: { width: 1000, height: 600 },
      imageSize: { width: 1000, height: 600 },
    }),
  );
});

test("computeVisibleOutputSize respects Retina 2x vs 1x", () => {
  assert.deepEqual(
    computeVisibleOutputSize({
      imageWidth: 2880,
      imageHeight: 1800,
      viewportWidth: 1440,
      viewportHeight: 900,
      dpr: 2,
      retina: true,
    }),
    { outWidth: 2880, outHeight: 1800 },
  );
  assert.deepEqual(
    computeVisibleOutputSize({
      imageWidth: 2880,
      imageHeight: 1800,
      viewportWidth: 1440,
      viewportHeight: 900,
      dpr: 2,
      retina: false,
    }),
    { outWidth: 1440, outHeight: 900 },
  );
});

test("computeScrollStitchPlan slices overlapping bottom viewport cleanly and caps infinite-scroll pages", () => {
  const plan = computeScrollStitchPlan({
    scrollHeight: 2150,
    viewportHeight: 800,
    viewportWidth: 1200,
    dpr: 2,
    retina: true,
  });

  assert.equal(plan.truncated, false);
  assert.equal(plan.outScale, 2);
  assert.equal(plan.outWidth, 2400);
  assert.equal(plan.outHeight, 4300);
  assert.equal(plan.steps.length, 3);

  // Step 0: top viewport (fixed elements visible)
  assert.deepEqual(plan.steps[0], {
    index: 0,
    scrollY: 0,
    captureOffsetY: 0,
    sliceCssHeight: 800,
    destCssY: 0,
    hideFixed: false,
  });
  // Step 1: second viewport (fixed elements hidden)
  assert.deepEqual(plan.steps[1], {
    index: 1,
    scrollY: 800,
    captureOffsetY: 0,
    sliceCssHeight: 800,
    destCssY: 800,
    hideFixed: true,
  });
  // Step 2: browser clamps scrollY to 2150 - 800 = 1350; slice starts at captureOffsetY = 250 for 550px!
  assert.deepEqual(plan.steps[2], {
    index: 2,
    scrollY: 1350,
    captureOffsetY: 250,
    sliceCssHeight: 550,
    destCssY: 1600,
    hideFixed: true,
  });
  const totalCovered = plan.steps.reduce((acc, s) => acc + s.sliceCssHeight, 0);
  assert.equal(totalCovered, 2150);

  // Huge infinite-scroll page is safely capped at maxOutputHeight so canvas never OOMs.
  const huge = computeScrollStitchPlan({
    scrollHeight: 100000,
    viewportHeight: 900,
    viewportWidth: 1280,
    dpr: 2,
    retina: true,
    maxOutputHeight: 16384,
  });
  assert.equal(huge.truncated, true);
  assert.ok(huge.outHeight <= 16384);
  assert.equal(
    huge.steps.reduce((acc, s) => acc + s.sliceCssHeight, 0),
    huge.cappedCssHeight,
  );

  // resolveStitchSlice reconciles against actual window.scrollY when the browser clamps differently.
  const reconciled = resolveStitchSlice(
    { scrollY: 1600, captureOffsetY: 0, sliceCssHeight: 550, destCssY: 1600 },
    1350,
    800,
  );
  assert.deepEqual(reconciled, {
    skip: false,
    captureOffsetY: 250,
    sliceCssHeight: 550,
    destCssY: 1600,
  });

  // If scroll stalled completely so destCssY is below the current viewport, skip cleanly.
  const stalled = resolveStitchSlice(
    { scrollY: 1600, captureOffsetY: 0, sliceCssHeight: 800, destCssY: 1600 },
    0,
    800,
  );
  assert.equal(stalled.skip, true);
});

test("validateBrowserImageBlob enforces 45 MiB cap and rejects HTML/non-image responses", () => {
  assert.deepEqual(validateBrowserImageBlob({ size: 1024, type: "image/png; charset=binary" }), {
    ok: true,
    mime: "image/png",
  });
  assert.equal(validateBrowserImageBlob({ size: 0, type: "image/png" }).ok, false);
  assert.equal(
    validateBrowserImageBlob({ size: MAX_BROWSER_MEDIA_BYTES + 1, type: "image/jpeg" }).ok,
    false,
  );
  assert.equal(validateBrowserImageBlob({ size: 2048, type: "text/html; charset=utf-8" }).ok, false);
  assert.equal(validateBrowserImageBlob({ size: 2048, type: "application/json" }).ok, false);
  assert.equal(validateBrowserImageBlob({ size: 2048, type: "video/mp4" }).ok, false);
  assert.equal(validateBrowserImageBlob({ size: 2048, type: "" }).ok, false);
});

test("bytesToBase64 and bytesToDataUrl encode binary payloads cleanly for browser-download mode", () => {
  const pngHeader = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  const expectedB64 = Buffer.from(pngHeader).toString("base64");
  assert.equal(bytesToBase64(pngHeader), expectedB64);
  assert.equal(
    bytesToDataUrl(pngHeader, "image/png; charset=binary"),
    `data:image/png;base64,${expectedB64}`,
  );
  assert.throws(() => bytesToDataUrl(new Uint8Array([]), "image/png"));
  assert.equal(buildScreenshotName("Area", "  Suzaku\nGallery  "), "Suzaku Gallery (Area)");
});

test("i18n resolves explicit and browser languages with clean English fallback", () => {
  assert.equal(resolveLanguage("auto", "ja-JP"), "ja");
  assert.equal(resolveLanguage("auto", "zh-CN"), "zh");
  assert.equal(resolveLanguage("auto", "de-DE"), "de");
  assert.equal(resolveLanguage("auto", "fr-FR"), "en");
  assert.equal(resolveLanguage("ja", "en-US"), "ja");
  assert.equal(t("ja", "prefs.title"), "環境設定");
  const bundle = getMessagesForLanguage("en");
  assert.equal(bundle.lang, "en");
  assert.equal(bundle.messages["action.captureArea"], "Capture Area");
});
