import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import {
  AUDIO_EXTENSIONS,
  audioWaveformBars,
  clampPdfPage,
  isAudioItem,
  isPdfItem,
} from "../src/ui/logic.ts";
import { pdfInfoUrl, pdfPageUrl } from "../src/ui/protocol.ts";

const file = (path) => readFileSync(new URL(path, import.meta.url), "utf8");

test("isAudioItem and isPdfItem classify all desktop-supported audio and PDF extensions", () => {
  for (const ext of ["mp3", "wav", "flac", "ogg", "m4a", "aac", "opus", "wma"]) {
    assert.equal(AUDIO_EXTENSIONS.has(ext), true);
    assert.equal(isAudioItem({ ext }), true);
    assert.equal(isAudioItem({ ext: `.${ext.toUpperCase()}` }), true);
    assert.equal(isPdfItem({ ext }), false);
  }
  assert.equal(isPdfItem({ ext: "pdf" }), true);
  assert.equal(isPdfItem({ ext: " .PDF " }), true);
  assert.equal(isAudioItem({ ext: "pdf" }), false);
  assert.equal(isAudioItem({ ext: "mp4" }), false);
});

test("clampPdfPage bounds 1-based page indices cleanly", () => {
  assert.equal(clampPdfPage(0, 5), 1);
  assert.equal(clampPdfPage(-3, 5), 1);
  assert.equal(clampPdfPage(3, 5), 3);
  assert.equal(clampPdfPage(9, 5), 5);
  assert.equal(clampPdfPage(Number.NaN, 4), 1);
  assert.equal(clampPdfPage(2, 0), 1);
});

test("audioWaveformBars produces deterministic bounded waveform bars", () => {
  const a = audioWaveformBars("ITEM_AUDIO_1", 4_200_000, 36);
  const b = audioWaveformBars("ITEM_AUDIO_1", 4_200_000, 36);
  const c = audioWaveformBars("ITEM_AUDIO_2", 4_200_000, 36);
  assert.equal(a.length, 36);
  assert.deepEqual(a, b);
  assert.notDeepEqual(a, c);
  for (const bar of a) {
    assert.ok(bar >= 0.18 && bar <= 1, `bar out of range: ${bar}`);
  }
});

test("pdfInfoUrl and pdfPageUrl encode query parameters for phoenixd endpoints", () => {
  const base = ["http:", "", "localhost:41595"].join("/");
  assert.equal(pdfInfoUrl(base, "DOC 1"), `${base}/api/item/pdf-info?id=DOC%201`);
  assert.equal(pdfPageUrl(base, "DOC 1", 3), `${base}/api/item/pdf-page?id=DOC%201&page=3`);
});

test("ViewerScreen wires inline audio, multi-page PDF, and animated image controls", () => {
  const viewer = file("../src/ui/screens/ViewerScreen.tsx");
  assert.match(viewer, /InlineAudioStage/);
  assert.match(viewer, /InlinePdfStage/);
  assert.match(viewer, /AnimatedControlsPill/);
  assert.match(viewer, /const playableInline = item\?\.kind === "video" \|\| isAudio;/);
  assert.match(viewer, /paused=\{animPaused\}/);
  assert.match(viewer, /replayKey=\{animReplayKey\}/);

  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /const wantsOriginal = useOriginal && !paused && !isVectorExtension\(item\.ext\)/);
});

test("SVG and SVGZ classify as image items and skip undecodable raw originalLoader on mobile", async () => {
  const { kindFromExt } = await import("../src/ui/protocol.ts");
  assert.equal(kindFromExt("svg"), "image");
  assert.equal(kindFromExt("svgz"), "image");
  assert.equal(kindFromExt(".SVGZ"), "image");

  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /function isVectorExtension\(ext: string\): boolean/);
  assert.match(kit, /normalized === "svg" \|\| normalized === "svgz"/);
});

test("PSD classifies as image and routes through rasterized thumbnailLoader instead of raw originalLoader on mobile", async () => {
  const { kindFromExt, isPsdExtension } = await import("../src/ui/protocol.ts");
  assert.equal(kindFromExt("psd"), "image");
  assert.equal(kindFromExt(".PSD"), "image");
  assert.equal(isPsdExtension("psd"), true);
  assert.equal(isPsdExtension(" .PSD "), true);
  assert.equal(isPsdExtension("png"), false);

  const kit = file("../src/ui/kit.tsx");
  assert.match(
    kit,
    /const wantsOriginal = useOriginal && !paused && !isVectorExtension\(item\.ext\) && !isPsdExtension\(item\.ext\)/,
  );
});

test("Camera RAW formats classify as image and route through rasterized thumbnailLoader on mobile", async () => {
  const { kindFromExt, isRawExtension } = await import("../src/ui/protocol.ts");
  for (const ext of ["dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "pef", "raf", "srw"]) {
    assert.equal(kindFromExt(ext), "image", ext);
    assert.equal(kindFromExt(`.${ext.toUpperCase()}`), "image", ext);
    assert.equal(isRawExtension(ext), true, ext);
    assert.equal(isRawExtension(` .${ext.toUpperCase()} `), true, ext);
  }
  assert.equal(isRawExtension("jpg"), false);
  assert.equal(isRawExtension("tiff"), false);

  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /!isPsdExtension\(item\.ext\) && !isRawExtension\(item\.ext\)/);
  assert.match(kit, /if \(isRawExtension\(ext\) \|\| ext === "raw"\)/);
  assert.doesNotMatch(kit, /const RAW_EXTS\s*=/);
  const layout = file("../src/ui/screens/viewerLayout.ts");
  assert.match(layout, /\.\.\.RAW_EXTENSIONS/);
});

test("InlinePdfStage subscribes to usePhoenixCore, handles errors with Retry, and keeps pagination visible", () => {
  const src = file("../src/ui/screens/InlineMediaStages.tsx");
  assert.match(src, /usePhoenixCore\(\)/);
  assert.doesNotMatch(src, /\[item\.id,\s*store\]/);
  assert.doesNotMatch(src, /\[store,\s*item\.id,\s*currentPage\]/);
  assert.match(src, /\.catch\(\(\) => \{\s*if \(active\) setInfoError\(true\);/);
  assert.match(src, /chromeVisible && pageCount > 1/);
  assert.doesNotMatch(src, /chromeVisible && pageReady && pageCount > 1/);
  assert.match(src, /label=\{t\("viewerui\.retry_loading_pdf"\)\}/);
});

test("InlinePdfStage renders a compact retry pill when infoError && pageReady and separates retry counters", () => {
  const src = file("../src/ui/screens/InlineMediaStages.tsx");
  assert.match(src, /const \[infoRetryCount, setInfoRetryCount\] = useState<number>\(0\);/);
  assert.match(src, /const \[pageRetryCount, setPageRetryCount\] = useState<number>\(0\);/);
  assert.match(src, /\[item\.id, demoMode, pdfInfo, infoRetryCount\]/);
  assert.match(src, /\[loader, pageRetryCount\]/);
  assert.match(src, /chromeVisible && infoError && pageReady && pageCount <= 1/);
  assert.match(src, /label=\{t\("viewerui\.retry_loading_page_count"\)\} onTap=\{retryInfo\}/);
  assert.match(src, /t\("viewerui\.could_not_load_page_count"\) \+ " · " \+ t\("common\.retry"\)/);

  const kit = file("../src/ui/kit.tsx");
  assert.match(kit, /\*\/\s*\nexport function MediaImage\(/);
});
