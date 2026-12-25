import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  DEFAULT_VIDEO_FPS,
  ScrubPreviewController,
  appendTimestampToDraft,
  buildCaptureFramePayload,
  classifyFullscreenVerticalZone,
  computeEdgeGestureValue,
  extractTimestamps,
  formatEdgeHudPercent,
  formatJumpTimestamp,
  frameStepMs,
  getActiveVideoController,
  quantizeScrubPreviewMs,
  registerActiveVideoController,
  resolveViewerDragAxis,
  scrubBubbleLayout,
  scrubPreviewUrl,
  shouldBeginFullscreenEdgePan,
  shouldStartFullscreenEdgeGesture,
  stepFramePosition,
  subscribeActiveVideoController,
  tokenizeTimestamps,
} from "../src/ui/videoPowerTools.ts";
import { PhoenixClient, SuzakuApiError } from "../src/ui/api.ts";
import { VideoSession } from "../src/ui/videoSession.ts";
import {
  getMediaVolume,
  getScreenBrightness,
  lastTouchPoint,
  restoreScreenBrightness,
  setKeyCommandHandler,
  setMediaVolume,
  setNativeModuleForTests,
  setScreenBrightness,
  validateInlineVideoCommand,
} from "../src/ui/nativeBridge.ts";
import { createFakeInlineNative } from "./fixtures/inline-native.mjs";

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

/* ---------------------------------------------------------------------------------------
 * 1. Frame stepping math & VideoSession integration
 * ------------------------------------------------------------------------------------- */

test("frameStepMs defaults to 30 fps (33 ms) and computes accurate frame durations for known fps", () => {
  assert.equal(DEFAULT_VIDEO_FPS, 30);
  assert.equal(frameStepMs(undefined), 33);
  assert.equal(frameStepMs(null), 33);
  assert.equal(frameStepMs(0), 33);
  assert.equal(frameStepMs(-24), 33);
  assert.equal(frameStepMs(Number.NaN), 33);
  assert.equal(frameStepMs(30), 33);
  assert.equal(frameStepMs(60), 17);
  assert.equal(frameStepMs(24), 42);
  assert.equal(frameStepMs(25), 40);
  assert.equal(frameStepMs(120), 8);
  assert.equal(frameStepMs(29.97), 33);
});

test("stepFramePosition clamps cleanly to [0, durationMs] across forward and backward steps", () => {
  assert.equal(stepFramePosition(1_000, 1, 10_000), 1_033);
  assert.equal(stepFramePosition(1_000, -1, 10_000), 967);
  assert.equal(stepFramePosition(10, -1, 10_000), 0);
  assert.equal(stepFramePosition(9_990, 1, 10_000), 10_000);
  assert.equal(stepFramePosition(1_000, 1, 10_000, 60), 1_017);
  assert.equal(stepFramePosition(1_000, -1, 10_000, 24), 958);
  assert.equal(stepFramePosition(500, 1, 0), 0);
  assert.equal(stepFramePosition(Number.NaN, 1, 5_000), 33);
});

test("VideoSession.stepFrame auto-pauses playing video, issues exact seek, and accumulates rapid taps", async () => {
  const sent = [];
  let deliver;
  const bridge = {
    async mount(session, _source, _options, receive) {
      let seq = 0;
      deliver = (patch) => {
        seq += 1;
        receive({
          v: 1,
          session,
          seq,
          type: "state",
          state: "playing",
          positionMs: 5_000,
          durationMs: 30_000,
          bufferedToMs: 12_000,
          seekable: true,
          rate: 1,
          muted: false,
          loop: false,
          wall: 1,
          canPip: false,
          presentation: "inline",
          ...patch,
        });
      };
      deliver({ type: "ready", state: "playing", positionMs: 5_000 });
      return true;
    },
    async control(_session, command) {
      sent.push(command);
      return true;
    },
    async unmount() {
      return true;
    },
  };

  const session = new VideoSession(
    { startMs: 0, autoplay: true, muted: false, loop: false, rate: 1 },
    () => {},
  );
  await session.start(bridge, async () => ({ url: "https://desk.local/clip.mp4", bearerToken: "t" }));
  assert.equal(session.read().intent, true);

  // First +1f while playing: auto-pauses and seeks exactly to 5033 ms (default 30 fps).
  assert.equal(session.stepFrame(1), true);
  assert.equal(session.read().intent, false);
  assert.equal(session.read().target, 5_033);
  await flush();
  assert.deepEqual(
    sent.map((c) => c.op),
    ["pause", "seek"],
  );
  assert.equal(sent[1].ms, 5_033);
  assert.equal(sent[1].exact, true);

  // Rapid second +1f accumulates from target (5033 -> 5066) without issuing redundant pause.
  assert.equal(session.stepFrame(1), true);
  assert.equal(session.read().target, 5_066);
  await flush();
  assert.equal(sent.length, 3);
  assert.equal(sent[2].op, "seek");
  assert.equal(sent[2].ms, 5_066);
  assert.equal(sent[2].exact, true);

  // Backward -1f at 60 fps steps by 17 ms (5066 -> 5049).
  assert.equal(session.stepFrame(-1, 60), true);
  assert.equal(session.read().target, 5_049);
  await flush();
  assert.equal(sent[3].ms, 5_049);

  // Completing the seek keeps the video paused (does NOT resume playback).
  const lastReqId = sent[3].requestId;
  deliver({ type: "seeked", state: "paused", positionMs: 5_049, requestId: lastReqId });
  await flush();
  assert.equal(sent.filter((c) => c.op === "play").length, 0);

  // seekToMs jumps cleanly and clamps to [0, durationMs].
  assert.equal(session.seekToMs(12_345), true);
  await flush();
  const jumpCmd = sent.at(-1);
  assert.equal(jumpCmd.op, "seek");
  assert.equal(jumpCmd.ms, 12_345);
  assert.equal(jumpCmd.exact, true);

  assert.equal(session.seekToMs(999_999), true);
  await flush();
  assert.equal(sent.at(-1).ms, 30_000);

  await session.close();
});

/* ---------------------------------------------------------------------------------------
 * 2. Timestamp parsing (MM:SS, H:MM:SS, edge cases) & insertion
 * ------------------------------------------------------------------------------------- */

test("extractTimestamps parses MM:SS and H:MM:SS timestamps and rejects non-timestamp edge cases", () => {
  const sample =
    "Check 0:00, opening (0:15), transition at [1:02:30], range 2:05–2:10, and finale 12:59!";
  const matches = extractTimestamps(sample);
  assert.deepEqual(
    matches.map((m) => [m.text, m.ms]),
    [
      ["0:00", 0],
      ["0:15", 15_000],
      ["1:02:30", 3_750_000],
      ["2:05", 125_000],
      ["2:10", 130_000],
      ["12:59", 779_000],
    ],
  );

  // Rejects full URL spans (including ?t=1:23, &time=01:30, #1:23), ratios (16:9), invalid seconds/minutes,
  // 4-part strings, negatives, and word-attached tokens — while still matching valid timestamps beside URLs.
  const tricky =
    "URL https://example.com:8080/watch and http://127.0.0.1:41595 https://youtu.be/abc?t=1:23 https://example.com/watch?v=123&time=01:30 https://example.com/#1:23 www.example.com/clip?t=02:15 ratio 16:9 bad 1:60 0:99 1:60:00 1:02:03:04 neg -0:15 word v1:20 1:20px decimal 1.2:30 date 2026:12:24";
  assert.deepEqual(extractTimestamps(tricky), []);

  const urlPlusReal = "See https://youtu.be/abc?t=1:23 and https://example.com/#2:34 then jump to 0:45!";
  assert.deepEqual(
    extractTimestamps(urlPlusReal).map((m) => [m.text, m.ms]),
    [["0:45", 45_000]],
  );

  // Honors maxDurationMs cap when provided.
  const capped = extractTimestamps("Start 0:10 mid 0:45 past 2:00", 60_000);
  assert.deepEqual(
    capped.map((m) => m.text),
    ["0:10", "0:45"],
  );
});

test("tokenizeTimestamps preserves surrounding text and appendTimestampToDraft formats cleanly", () => {
  assert.deepEqual(tokenizeTimestamps("Cut at 0:15 and 1:00:05."), [
    { kind: "text", text: "Cut at " },
    { kind: "timestamp", text: "0:15", ms: 15_000 },
    { kind: "text", text: " and " },
    { kind: "timestamp", text: "1:00:05", ms: 3_605_000 },
    { kind: "text", text: "." },
  ]);
  assert.deepEqual(tokenizeTimestamps("Plain note"), [{ kind: "text", text: "Plain note" }]);
  assert.deepEqual(tokenizeTimestamps(""), []);

  assert.equal(formatJumpTimestamp(0), "0:00");
  assert.equal(formatJumpTimestamp(65_400), "1:05");
  assert.equal(formatJumpTimestamp(3_661_000), "1:01:01");
  assert.equal(appendTimestampToDraft("", 42_000), "0:42 ");
  assert.equal(appendTimestampToDraft("Nice lighting", 42_000), "Nice lighting 0:42 ");
  assert.equal(appendTimestampToDraft("Line 1\n", 90_000), "Line 1\n1:30 ");
});

test("active video controller registry connects InfoScreen to the matching focused ViewerScreen item", () => {
  const notifications = [];
  const unsub = subscribeActiveVideoController(() => notifications.push("changed"));
  const jumped = [];
  const unregister = registerActiveVideoController({
    itemId: "vid-1",
    getPositionMs: () => 14_000,
    getDurationMs: () => 60_000,
    seekToMs: (ms) => {
      jumped.push(ms);
      return true;
    },
  });

  assert.equal(getActiveVideoController("vid-other"), null);
  const ctrl = getActiveVideoController("vid-1");
  assert.ok(ctrl);
  assert.equal(ctrl.getPositionMs(), 14_000);
  assert.equal(ctrl.seekToMs(25_000), true);
  assert.deepEqual(jumped, [25_000]);
  assert.equal(notifications.length, 1);

  unregister();
  assert.equal(getActiveVideoController("vid-1"), null);
  assert.equal(notifications.length, 2);
  unsub();
});

/* ---------------------------------------------------------------------------------------
 * 3. Scrub preview quantization, throttling, deduplication, cancellation & protected safety
 * ------------------------------------------------------------------------------------- */

test("quantizeScrubPreviewMs, scrubPreviewUrl, and scrubBubbleLayout clamp accurately", () => {
  assert.equal(quantizeScrubPreviewMs(0, 60_000), 0);
  assert.equal(quantizeScrubPreviewMs(499, 60_000), 0);
  assert.equal(quantizeScrubPreviewMs(500, 60_000), 1_000);
  assert.equal(quantizeScrubPreviewMs(12_400, 60_000), 12_000);
  assert.equal(quantizeScrubPreviewMs(12_600, 60_000), 13_000);
  assert.equal(quantizeScrubPreviewMs(59_800, 59_500), 59_500);
  assert.equal(quantizeScrubPreviewMs(-200, 60_000), 0);
  assert.equal(quantizeScrubPreviewMs(760, 60_000, 500), 1_000);

  assert.equal(
    scrubPreviewUrl("http://127.0.0.1:41595/", "VID001", 12_000),
    "http://127.0.0.1:41595/api/item/scrubPreview?id=VID001&atMs=12000",
  );

  // Bubble clamps cleanly to left and right boundaries.
  const leftEdge = scrubBubbleLayout({
    containerWidth: 320,
    anchorX: 10,
    hasImage: true,
    textOnlyWidth: 64,
    mediaAspect: 16 / 9,
  });
  assert.equal(leftEdge.bubbleLeft, 0);
  assert.ok(leftEdge.imageWidth > 0 && leftEdge.imageHeight > 0);

  const rightEdge = scrubBubbleLayout({
    containerWidth: 320,
    anchorX: 315,
    hasImage: true,
    textOnlyWidth: 64,
    mediaAspect: 16 / 9,
  });
  assert.equal(rightEdge.bubbleLeft, 320 - rightEdge.bubbleWidth);

  const textOnly = scrubBubbleLayout({
    containerWidth: 320,
    anchorX: 160,
    hasImage: false,
    textOnlyWidth: 72,
  });
  assert.equal(textOnly.imageWidth, 0);
  assert.equal(textOnly.bubbleWidth, 72);
});

test("ScrubPreviewController throttles, deduplicates in-flight buckets, cancels stale drags, and never caches protected items", async () => {
  let clock = 1_000;
  const timers = new Map();
  let nextTimerId = 1;
  const requests = [];
  const states = [];

  const controller = new ScrubPreviewController({
    throttleMs: 120,
    maxMemoryEntries: 2,
    now: () => clock,
    setTimer: (fn, ms) => {
      const id = nextTimerId++;
      timers.set(id, { fn, at: clock + ms });
      return id;
    },
    clearTimer: (id) => {
      timers.delete(id);
    },
    fetchFrame: (req) =>
      new Promise((resolve) => {
        requests.push({ ...req, resolve });
      }),
    onChange: (s) => states.push(s),
  });

  // 1. First drag dispatches immediately for bucket 5000ms.
  controller.request({ itemId: "v1", positionMs: 5_200, durationMs: 60_000, isProtected: false, online: true });
  assert.equal(requests.length, 1);
  assert.equal(requests[0].bucketMs, 5_000);
  assert.equal(requests[0].signal.aborted, false);

  // 2. Same quantized bucket while in flight is deduplicated.
  controller.request({ itemId: "v1", positionMs: 5_400, durationMs: 60_000, isProtected: false, online: true });
  assert.equal(requests.length, 1);

  // 3. Moving to a new bucket within throttle window aborts the stale request and schedules trailing dispatch.
  clock += 40;
  controller.request({ itemId: "v1", positionMs: 12_100, durationMs: 60_000, isProtected: false, online: true });
  assert.equal(requests[0].signal.aborted, true, "stale in-flight scrub preview must be aborted");
  assert.equal(requests.length, 1, "new bucket waits for throttle interval");

  // Sweeping again before throttle fires updates the pending target without extra requests.
  clock += 30;
  controller.request({ itemId: "v1", positionMs: 18_300, durationMs: 60_000, isProtected: false, online: true });
  assert.equal(requests.length, 1);

  // Advancing clock past throttle dispatches only the latest bucket (18000ms).
  clock += 60;
  for (const [id, entry] of [...timers]) {
    if (entry.at <= clock) {
      timers.delete(id);
      entry.fn();
    }
  }
  assert.equal(requests.length, 2);
  assert.equal(requests[1].bucketMs, 18_000);

  // Resolve 18000ms frame -> cached in memory for non-protected item.
  const frame18 = { tag: "frame-18" };
  requests[1].resolve(frame18);
  await flush();
  assert.equal(controller.read().frame, frame18);
  assert.equal(controller.cacheSize, 1);

  // Re-scrubbing back to 18000ms hits memory cache with zero network requests.
  clock += 200;
  controller.request({ itemId: "v1", positionMs: 18_100, durationMs: 60_000, isProtected: false, online: true });
  assert.equal(requests.length, 2);
  assert.equal(controller.read().frame, frame18);

  // Protected item NEVER writes into the memory cache and clears cleanly on end().
  clock += 200;
  controller.request({ itemId: "secret-v2", positionMs: 4_000, durationMs: 60_000, isProtected: true, online: true });
  assert.equal(requests.length, 3);
  const secretFrame = { tag: "secret-4" };
  requests[2].resolve(secretFrame);
  await flush();
  assert.equal(controller.read().frame, secretFrame);
  assert.equal(controller.cacheSize, 1, "protected preview frame must never be cached");

  // Ending drag aborts any active request and drops the held frame immediately.
  clock += 200;
  controller.request({ itemId: "secret-v2", positionMs: 9_000, durationMs: 60_000, isProtected: true, online: true });
  assert.equal(requests.length, 4);
  controller.end();
  assert.equal(requests[3].signal.aborted, true);
  assert.equal(controller.read().frame, null);

  // Offline drag gracefully clears frame and makes zero network requests.
  clock += 200;
  controller.request({ itemId: "v1", positionMs: 18_000, durationMs: 60_000, isProtected: false, online: false });
  assert.equal(requests.length, 4);
  assert.equal(controller.read().frame, null);
  assert.equal(controller.read().bucketMs, 18_000);
});

/* ---------------------------------------------------------------------------------------
 * 4. Fullscreen edge-swipe brightness & volume gesture disambiguation
 * ------------------------------------------------------------------------------------- */

test("fullscreen edge-swipe disambiguation isolates left brightness and right volume with zero swipe/pinch/scrub conflict", () => {
  assert.equal(classifyFullscreenVerticalZone(40, 390), "brightness");
  assert.equal(classifyFullscreenVerticalZone(195, 390), null);
  assert.equal(classifyFullscreenVerticalZone(340, 390), "volume");
  assert.equal(classifyFullscreenVerticalZone(-5, 390), null);
  assert.equal(classifyFullscreenVerticalZone(400, 390), null);

  const baseGuards = {
    videoFullscreen: true,
    isVideo: true,
    pinching: false,
    scrubbing: false,
    zoomed: false,
    lockedAxis: null,
    stageWidth: 390,
  };

  // Valid vertical drags on left & right thirds commit cleanly.
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 50, dx: 2, dy: -24 }), "brightness");
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 340, dx: -3, dy: 24 }), "volume");

  // Middle third never triggers brightness or volume.
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 195, dx: 0, dy: -30 }), null);

  // Horizontal swipe-to-next-slide never triggers brightness or volume.
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 40, dx: 28, dy: 12 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 350, dx: -40, dy: -15 }), null);

  // Small tap jitter never triggers.
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, startX: 40, dx: 0, dy: 5 }), null);

  // Guarded off outside fullscreen, during pinch-zoom, during scrubber drag, when zoomed, or on non-videos.
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, videoFullscreen: false, startX: 40, dx: 0, dy: -30 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, isVideo: false, startX: 40, dx: 0, dy: -30 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, pinching: true, startX: 40, dx: 0, dy: -30 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, scrubbing: true, startX: 350, dx: 0, dy: -30 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, zoomed: true, startX: 40, dx: 0, dy: -30 }), null);
  assert.equal(shouldStartFullscreenEdgeGesture({ ...baseGuards, lockedAxis: "page", startX: 40, dx: 0, dy: -30 }), null);

  // Direct pan helper also recognizes velocity-dominant vertical starts with small initial translation.
  assert.equal(shouldBeginFullscreenEdgePan({ x: 1, y: -5 }, { x: 10, y: -120 }, baseGuards), true);
  assert.equal(shouldBeginFullscreenEdgePan({ x: 12, y: -5 }, { x: 200, y: -40 }, baseGuards), false);

  // Single-plane resolveViewerDragAxis chooses deterministically among edge-brightness, edge-volume,
  // page, dismiss, and pan with zero race in the 5..9 pt vertical deadzone.
  const singlePlaneBase = {
    locked: null,
    velocity: { x: 0, y: 0 },
    zoom: 1,
    videoFullscreen: true,
    isVideo: true,
    pinching: false,
    scrubbing: false,
    stageWidth: 390,
    stageHeight: 844,
    topExclude: 48,
    bottomExclude: 132,
  };
  // In left/right third during 6 pt vertical move, wait (null) instead of locking dismiss prematurely.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 40, y: 300 }, translation: { x: 0, y: 6 } }),
    null,
  );
  // At 12 pt vertical move in left/right third -> edge-brightness / edge-volume.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 40, y: 300 }, translation: { x: 1, y: -12 } }),
    "edge-brightness",
  );
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 350, y: 300 }, translation: { x: -1, y: 12 } }),
    "edge-volume",
  );
  // Horizontal swipe in left/right third still commits immediately to page.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 40, y: 300 }, translation: { x: 14, y: 2 } }),
    "page",
  );
  // Middle third vertical drag still locks dismiss cleanly.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 195, y: 300 }, translation: { x: 0, y: 12 } }),
    "dismiss",
  );
  // Bottom scrubber band never triggers brightness/volume.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, startPoint: { x: 40, y: 780 }, translation: { x: 0, y: -20 } }),
    "dismiss",
  );
  // Zoomed video always locks pan.
  assert.equal(
    resolveViewerDragAxis({ ...singlePlaneBase, zoom: 2, startPoint: { x: 40, y: 300 }, translation: { x: 0, y: -20 } }),
    "pan",
  );

  // Dragging up increases value, dragging down decreases value, clamped to [0, 1].
  const up = computeEdgeGestureValue(0.5, -100, 600);
  const down = computeEdgeGestureValue(0.5, 100, 600);
  assert.ok(up > 0.5 && up <= 1);
  assert.ok(down < 0.5 && down >= 0);
  assert.equal(computeEdgeGestureValue(0.9, -500, 600), 1);
  assert.equal(computeEdgeGestureValue(0.1, 500, 600), 0);
  assert.equal(formatEdgeHudPercent(0.644), "64%");
  assert.equal(formatEdgeHudPercent(1.5), "100%");
});

test("native bridge brightness, volume, key commands, and volume command degrade gracefully and restore brightness", async () => {
  // Missing native module degrades cleanly without throwing.
  setNativeModuleForTests(null);
  assert.equal(await getScreenBrightness(), null);
  assert.equal(await setScreenBrightness(0.8), false);
  assert.equal(await restoreScreenBrightness(), false);
  assert.equal(await getMediaVolume(), null);
  assert.equal(await setMediaVolume(0.4), false);
  const noopOff = setKeyCommandHandler({}, () => {});
  noopOff();

  // Volume command validation.
  assert.deepEqual(validateInlineVideoCommand({ op: "volume", value: 0.65 }), { op: "volume", value: 0.65 });
  assert.equal(validateInlineVideoCommand({ op: "volume", value: -0.1 }), null);
  assert.equal(validateInlineVideoCommand({ op: "volume", value: 1.5 }), null);

  // Fake native module exercises brightness override + exact restore, volume, and hardware `,`/`.` keys.
  const fake = createFakeInlineNative({ initialBrightness: 0.42, initialVolume: 0.65 });
  setNativeModuleForTests(fake.module);
  try {
    assert.equal(await getScreenBrightness(), 0.42);
    assert.equal(await setScreenBrightness(0.85), true);
    assert.equal(await getScreenBrightness(), 0.85);
    assert.equal(await restoreScreenBrightness(), true);
    assert.equal(await getScreenBrightness(), 0.42, "exiting fullscreen restores exact prior brightness");

    assert.equal(await getMediaVolume(), 0.65);
    assert.equal(await setMediaVolume(0.25), true);
    assert.equal(await getMediaVolume(), 0.25);

    const view = {};
    assert.equal(lastTouchPoint(view), null);
    fake.simulateTouchStart(view, 42.5, 310);
    assert.deepEqual(lastTouchPoint(view), { x: 42.5, y: 310 });

    const keys = [];
    const off = setKeyCommandHandler(view, (key) => keys.push(key));
    fake.simulateKeyCommand(view, ",");
    fake.simulateKeyCommand(view, ".");
    assert.deepEqual(keys, [",", "."]);
    off();
    fake.simulateKeyCommand(view, ",");
    assert.deepEqual(keys, [",", "."]);
  } finally {
    setNativeModuleForTests(undefined);
  }
});

/* ---------------------------------------------------------------------------------------
 * 5. Capture Frame & Scrub Preview API client wiring
 * ------------------------------------------------------------------------------------- */

test("PhoenixClient.captureVideoFrame sends POST /api/item/captureFrame and handles thumbnail, newItem, and 423 Read-Only Mode", async () => {
  assert.throws(() => buildCaptureFramePayload("", 1000, "thumbnail"), /Missing video item id/);
  assert.deepEqual(buildCaptureFramePayload("VID123", 12_345.6, "thumbnail"), {
    id: "VID123",
    positionMs: 12_346,
    mode: "thumbnail",
  });

  const calls = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), method: init?.method, headers: init?.headers, body: init?.body, signal: init?.signal });
    const parsed = init?.body ? JSON.parse(String(init.body)) : {};
    if (String(url).includes("/api/item/scrubPreview")) {
      return {
        ok: true,
        status: 200,
        headers: { get: () => "image/jpeg" },
        arrayBuffer: async () => new Uint8Array([0xff, 0xd8, 0xff, 0xd9]).buffer,
      };
    }
    if (parsed.id === "READONLY") {
      return {
        ok: false,
        status: 423,
        headers: { get: () => "application/json" },
        json: async () => ({ error: "Read-Only Mode is on in Suzaku Desktop" }),
      };
    }
    if (parsed.mode === "thumbnail") {
      return {
        ok: true,
        status: 200,
        headers: { get: () => "application/json" },
        json: async () => ({
          status: "success",
          data: {
            id: parsed.id,
            mode: "thumbnail",
            positionMs: parsed.positionMs,
            thumbnailRewritten: true,
            modifiedAtMs: 1_770_000_000_000,
          },
        }),
      };
    }
    return {
      ok: true,
      status: 200,
      headers: { get: () => "application/json" },
      json: async () => ({
        status: "success",
        data: {
          id: "NEWFRAME01",
          name: "hero_clip_00-12",
          ext: "png",
          kind: "image",
          size: 48_000,
          width: 1920,
          height: 1080,
          star: 0,
          tags: ["cinematic"],
          folders: ["PUB001"],
          url: "",
          annotation: "",
          palettes: [],
          mode: "newItem",
          positionMs: parsed.positionMs,
          sourceId: parsed.id,
        },
      }),
    };
  };

  try {
    const client = new PhoenixClient("http://127.0.0.1:41595", "secret-token");

    const poster = await client.captureVideoFrame("VID001", 12_400, "thumbnail");
    assert.equal(poster.mode, "thumbnail");
    assert.equal(poster.positionMs, 12_400);
    assert.equal(poster.thumbnailRewritten, true);
    assert.equal(calls[0].url, "http://127.0.0.1:41595/api/item/captureFrame");
    assert.equal(calls[0].method, "POST");
    assert.equal(calls[0].headers["Authorization"], "Bearer secret-token");
    assert.deepEqual(JSON.parse(calls[0].body), { id: "VID001", positionMs: 12_400, mode: "thumbnail" });

    const created = await client.captureVideoFrame("VID001", 12_400, "newItem");
    assert.equal(created.mode, "newItem");
    assert.equal(created.sourceId, "VID001");
    assert.equal(created.item?.id, "NEWFRAME01");
    assert.equal(created.item?.name, "hero_clip_00-12");

    await assert.rejects(
      () => client.captureVideoFrame("READONLY", 5_000, "thumbnail"),
      (err) => err instanceof SuzakuApiError && err.status === 423,
    );

    const ac = new AbortController();
    const preview = await client.scrubPreviewBytes("VID001", 8_000, ac.signal);
    assert.equal(preview.byteLength, 4);
    assert.equal(calls[3].url, "http://127.0.0.1:41595/api/item/scrubPreview?id=VID001&atMs=8000");
    assert.equal(calls[3].headers["Authorization"], "Bearer secret-token");
  } finally {
    globalThis.fetch = origFetch;
  }
});

/* ---------------------------------------------------------------------------------------
 * 6. UI & Native wiring verification (zero glass-inside-glass, keyboard, brightness restore)
 * ------------------------------------------------------------------------------------- */

test("VideoTransport, ViewerScreen, InfoScreen, and native modules wire Track 10 power tools cleanly", () => {
  const transportSrc = readFileSync(new URL("../src/ui/screens/VideoTransport.tsx", import.meta.url), "utf8");
  const viewerSrc = readFileSync(new URL("../src/ui/screens/ViewerScreen.tsx", import.meta.url), "utf8");
  const infoSrc = readFileSync(new URL("../src/ui/screens/InfoScreen.tsx", import.meta.url), "utf8");
  const swiftSystemUi = readFileSync(new URL("../Modules/SuzakuNative/ios/SystemUIController.swift", import.meta.url), "utf8");
  const kotlinHybrid = readFileSync(new URL("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/HybridSuzakuNative.kt", import.meta.url), "utf8");
  const kotlinInteraction = readFileSync(new URL("../Modules/SuzakuNative/android/src/main/java/com/margelo/nitro/app/suzakunative/Interaction.kt", import.meta.url), "utf8");

  // 1. Frame stepping buttons + iPad/Android hardware keyboard shortcuts `,` / `.`
  assert.match(transportSrc, /label=\{t\("video\.step_back_frame"\)\}/);
  assert.match(transportSrc, /label=\{t\("video\.step_forward_frame"\)\}/);
  assert.match(transportSrc, /t\("video\.step_back_frame_short"\)/);
  assert.match(transportSrc, /t\("video\.step_forward_frame_short"\)/);
  assert.match(viewerSrc, /setKeyCommandHandler\(host,/);
  assert.match(viewerSrc, /key === ","[\s\S]*?stepVideoFrame\(owner\.session, -1/);
  assert.match(viewerSrc, /key === "\."[\s\S]*?stepVideoFrame\(owner\.session, 1/);
  assert.match(swiftSystemUi, /for key in \[",", "\."\]/);
  assert.match(swiftSystemUi, /isEditingTextInput\(\)/);
  assert.match(kotlinInteraction, /KeyEvent\.KEYCODE_COMMA/);
  assert.match(kotlinInteraction, /KeyEvent\.KEYCODE_PERIOD/);

  // 2. Capture Frame popover (single GlassSurface + SolidControls, zero glass-inside-glass)
  assert.match(transportSrc, /canCaptureFrame \? "video\.capture_frame"/);
  assert.match(viewerSrc, /function CaptureFramePopover/);
  assert.match(viewerSrc, /t\("viewerui\.set_as_poster"\)/);
  assert.match(viewerSrc, /t\("viewerui\.save_as_new_image"\)/);
  const captureBody = viewerSrc.slice(viewerSrc.indexOf("function CaptureFramePopover"));
  assert.equal((captureBody.match(/<GlassSurface/g) ?? []).length, 1, "CaptureFramePopover must use exactly one GlassSurface (zero glass-inside-glass)");
  assert.match(captureBody, /<SolidControls value=\{true\}>/);

  // 3. Scrub preview bubble (single GlassSurface per branch, strictly in-memory, protected-safe)
  assert.match(transportSrc, /new ScrubPreviewController/);
  assert.match(transportSrc, /isProtected/);
  assert.match(transportSrc, /scrubBubbleLayout\(/);
  assert.match(transportSrc, /\[itemId, fullStore\.serverUrl, fullStore\.folderLockRevision, isProtected\]/);

  // 4. Timestamp comment & note jumps + insert current timestamp + auto-collapse compact sheet + live durationMs
  assert.match(infoSrc, /extractTimestamps\(/);
  assert.match(infoSrc, /activeVideo\.getDurationMs\(\) \|\| item\.durationMs/);
  assert.match(infoSrc, /activeVideo\?\.getDurationMs\(\) \|\| item\.durationMs/);
  assert.match(infoSrc, />\{t\("info\.insert_current_time"\)\}</);
  assert.match(infoSrc, /label=\{t\("info\.use_current_timestamp"\)\}/);
  assert.match(infoSrc, /if \(!docked\)[\s\S]*?close\(\)/);

  // 5. Fullscreen edge-swipe brightness & volume on single deterministic gesture plane, no UIScreen.main, PiP restore
  assert.match(viewerSrc, /resolveViewerDragAxis\(/);
  assert.match(viewerSrc, /lastTouchPoint\(inputRef\.current\)/);
  assert.doesNotMatch(viewerSrc, /fullscreenBrightnessGestures|fullscreenVolumeGestures/, "no competing child pan overlays inside inputRef");
  assert.match(viewerSrc, /prev\.presentation === "pip" && videoPresentation === "inline"[\s\S]*?restoreBrightnessIfNeeded\(\)/);
  assert.match(viewerSrc, /restoreScreenBrightness\(\)/);
  assert.match(swiftSystemUi, /savedBrightness/);
  assert.doesNotMatch(swiftSystemUi, /UIScreen\.main/, "never reference deprecated UIScreen.main");
  assert.match(kotlinHybrid, /BRIGHTNESS_OVERRIDE_NONE/);
});
