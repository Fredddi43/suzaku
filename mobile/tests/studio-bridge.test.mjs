import assert from "node:assert/strict";
import test from "node:test";

import {
  controlInlineVideo,
  inlineVideoAvailable,
  mountInlineVideo,
  normalizeInlineVideoOptions,
  observeAccess,
  parseAccessibilitySnapshot,
  parseInlineVideoEvent,
  setBackHandler,
  setEdgeDrag,
  setNativeModuleForTests,
  setPointTap,
  setTimelineInput,
  unmountInlineVideo,
  validateInlineVideoCommand,
} from "../src/ui/nativeBridge.ts";
import { createFakeInlineNative } from "./fixtures/inline-native.mjs";

const fakeView = (id = "v1") => ({ id });

test.afterEach(() => {
  setNativeModuleForTests(undefined);
});

test("inlineVideoAvailable reports false when native is missing or legacy-only, and true when supported", async () => {
  setNativeModuleForTests(null);
  assert.equal(inlineVideoAvailable(), false);
  assert.equal(
    await mountInlineVideo(fakeView(), "s1", "https://example.test/v.mp4", "tok", "clip.mp4", {}, () => {}),
    false,
  );
  assert.equal(await controlInlineVideo("s1", { op: "play" }), false);
  assert.equal(await unmountInlineVideo("s1"), false);

  const legacy = createFakeInlineNative({ legacyOnly: true });
  setNativeModuleForTests(legacy.module);
  assert.equal(inlineVideoAvailable(), false);
  assert.equal(
    await mountInlineVideo(fakeView(), "s1", "https://example.test/v.mp4", "tok", "clip.mp4", {}, () => {}),
    false,
  );

  const modern = createFakeInlineNative();
  setNativeModuleForTests(modern.module);
  assert.equal(inlineVideoAvailable(), true);
});

test("normalizeInlineVideoOptions and validateInlineVideoCommand enforce finite values and legal ranges", () => {
  assert.deepEqual(normalizeInlineVideoOptions({}), {
    startMs: 0,
    autoplay: true,
    muted: false,
    loop: false,
    rate: 1,
  });
  assert.deepEqual(normalizeInlineVideoOptions({ startMs: 1234.6, autoplay: false, muted: true, loop: true, rate: 1.5 }), {
    startMs: 1235,
    autoplay: false,
    muted: true,
    loop: true,
    rate: 1.5,
  });
  assert.equal(normalizeInlineVideoOptions({ startMs: -1 }), null);
  assert.equal(normalizeInlineVideoOptions({ startMs: Number.NaN }), null);
  assert.equal(normalizeInlineVideoOptions({ rate: 0.1 }), null);
  assert.equal(normalizeInlineVideoOptions({ rate: 2.5 }), null);
  assert.equal(normalizeInlineVideoOptions({ rate: Number.POSITIVE_INFINITY }), null);

  assert.deepEqual(validateInlineVideoCommand({ op: "play" }), { op: "play" });
  assert.deepEqual(validateInlineVideoCommand({ op: "pause" }), { op: "pause" });
  assert.deepEqual(validateInlineVideoCommand({ op: "seek", ms: 4200.4, exact: true, requestId: 7 }), {
    op: "seek",
    ms: 4200,
    exact: true,
    requestId: 7,
  });
  assert.equal(validateInlineVideoCommand({ op: "seek", ms: -5, exact: true, requestId: 1 }), null);
  assert.equal(validateInlineVideoCommand({ op: "seek", ms: 100, exact: true, requestId: 1.5 }), null);
  assert.deepEqual(validateInlineVideoCommand({ op: "rate", value: 0.75 }), { op: "rate", value: 0.75 });
  assert.equal(validateInlineVideoCommand({ op: "rate", value: 0 }), null);
  assert.equal(validateInlineVideoCommand({ op: "rate", value: 3 }), null);
  assert.deepEqual(validateInlineVideoCommand({ op: "mute", value: true }), { op: "mute", value: true });
  assert.deepEqual(validateInlineVideoCommand({ op: "loop", value: false }), { op: "loop", value: false });
  assert.deepEqual(validateInlineVideoCommand({ op: "pip", value: true }), { op: "pip", value: true });
  assert.deepEqual(validateInlineVideoCommand({ op: "fullscreen", value: true }), { op: "fullscreen", value: true });
  assert.deepEqual(validateInlineVideoCommand({ op: "progress", value: false }), { op: "progress", value: false });
  assert.deepEqual(validateInlineVideoCommand({ op: "progress", value: true }), { op: "progress", value: true });
  assert.equal(validateInlineVideoCommand({ op: "progress", value: "yes" }), null);
  assert.deepEqual(validateInlineVideoCommand({ op: "abLoop", startMs: null, endMs: null }), {
    op: "abLoop",
    startMs: null,
    endMs: null,
  });
  assert.deepEqual(validateInlineVideoCommand({ op: "abLoop", startMs: 1200.4, endMs: 5600.6 }), {
    op: "abLoop",
    startMs: 1200,
    endMs: 5601,
  });
  assert.equal(validateInlineVideoCommand({ op: "abLoop", startMs: 5000, endMs: 5000 }), null);
  assert.equal(validateInlineVideoCommand({ op: "abLoop", startMs: 6000, endMs: 5000 }), null);
  assert.equal(validateInlineVideoCommand({ op: "abLoop", startMs: -10, endMs: 5000 }), null);
  assert.equal(validateInlineVideoCommand({ op: "abLoop", startMs: 1000, endMs: null }), null);
  assert.equal(validateInlineVideoCommand({ op: "abLoop", startMs: Number.NaN, endMs: 5000 }), null);
});

test("parseInlineVideoEvent and parseAccessibilitySnapshot reject malformed payloads", () => {
  const valid = JSON.stringify({
    v: 1,
    session: "s1",
    seq: 1,
    type: "ready",
    state: "playing",
    positionMs: 0,
    durationMs: 12000,
    bufferedToMs: 4000,
    seekable: true,
    rate: 1,
    muted: false,
    loop: false,
    wall: 1700000000000,
    canPip: false,
    presentation: "inline",
  });
  assert.equal(parseInlineVideoEvent(valid)?.type, "ready");
  assert.equal(parseInlineVideoEvent("{bad json"), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), v: 2 })), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), seq: 0 })), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), type: "unknown" })), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), state: "bogus" })), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), presentation: "modal" })), null);
  assert.equal(parseInlineVideoEvent(JSON.stringify({ ...JSON.parse(valid), positionMs: -10 })), null);

  assert.deepEqual(
    parseAccessibilitySnapshot(JSON.stringify({ screenReader: true, reduceTransparency: false, reduceMotion: true })),
    { screenReader: true, reduceTransparency: false, reduceMotion: true },
  );
  assert.equal(parseAccessibilitySnapshot(JSON.stringify({ screenReader: "yes" })), null);
  assert.equal(parseAccessibilitySnapshot("not-json"), null);
});

test("mountInlineVideo rejects on missing host view when inline video is available", async () => {
  const fake = createFakeInlineNative();
  setNativeModuleForTests(fake.module);
  await assert.rejects(
    () => mountInlineVideo(null, "s1", "https://host.local/video.mp4", "secret", "clip.mp4", {}, () => {}),
    /Missing host view/,
  );
});

test("inline video lifecycle, commands, presentation transitions, and stale-session rejection", async () => {
  const fake = createFakeInlineNative({ durationMs: 60_000, canPip: true });
  setNativeModuleForTests(fake.module);

  const events = [];
  const view = fakeView("stage");
  const ok = await mountInlineVideo(
    view,
    "sess-1",
    "https://desktop.local:47120/api/item/original?id=abc",
    "bearer-xyz",
    "clip.mp4",
    { startMs: 1000, autoplay: true, muted: true, loop: false, rate: 1.25 },
    (ev) => events.push(ev),
  );
  assert.equal(ok, true);
  assert.equal(fake.state.mounts.length, 1);
  assert.equal(fake.state.mounts[0].bearerToken, "bearer-xyz");
  assert.deepEqual(fake.state.mounts[0].options, {
    startMs: 1000,
    autoplay: true,
    muted: true,
    loop: false,
    rate: 1.25,
  });

  fake.emitReady();
  fake.emitFirstFrame();
  fake.emitProgress(2500, 12000);

  assert.equal(await controlInlineVideo("sess-1", { op: "pause" }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "seek", ms: 15000, exact: true, requestId: 42 }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "rate", value: 1.5 }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "mute", value: false }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "loop", value: true }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "fullscreen", value: true }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "fullscreen", value: false }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "progress", value: false }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "progress", value: true }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "abLoop", startMs: 5000, endMs: 12000 }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "abLoop", startMs: null, endMs: null }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "pip", value: true }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "pip", value: false }), true);
  assert.equal(await controlInlineVideo("sess-1", { op: "play" }), true);

  // Stale session control and unmount must return false.
  assert.equal(await controlInlineVideo("sess-stale", { op: "pause" }), false);
  assert.equal(await unmountInlineVideo("sess-stale"), false);

  // Out-of-range command rejected before hitting native.
  const beforeCount = fake.state.commands.length;
  assert.equal(await controlInlineVideo("sess-1", { op: "rate", value: 4.0 }), false);
  assert.equal(fake.state.commands.length, beforeCount);

  assert.equal(await unmountInlineVideo("sess-1"), true);
  // Repeated unmount is harmless and returns false.
  assert.equal(await unmountInlineVideo("sess-1"), false);

  assert.ok(events.some((e) => e.type === "ready"));
  assert.ok(events.some((e) => e.type === "firstFrame"));
  assert.ok(events.some((e) => e.type === "progress" && e.positionMs === 2500));
  assert.ok(events.some((e) => e.type === "seeked" && e.requestId === 42 && e.positionMs === 15000));
  assert.ok(events.some((e) => e.type === "presentation" && e.presentation === "fullscreen"));
  assert.ok(events.some((e) => e.type === "presentation" && e.presentation === "pip"));
  assert.equal(events.filter((e) => e.type === "closed").length, 1);
  assert.equal(events.at(-1).type, "closed");
});

test("nativeBridge drops malformed, wrong-session, non-increasing seq, and post-closed events", async () => {
  const fake = createFakeInlineNative();
  setNativeModuleForTests(fake.module);

  const received = [];
  await mountInlineVideo(fakeView(), "s1", "https://example.test/a.mp4", "", "a.mp4", {}, (e) => received.push(e));
  assert.equal(received.length, 1);
  assert.equal(received[0].seq, 1);

  const template = { ...received[0] };
  // Malformed JSON
  fake.emitRaw("{not json");
  // Wrong session ID
  fake.emitRaw(JSON.stringify({ ...template, session: "other", seq: 2, type: "progress" }));
  // Duplicate / non-increasing seq
  fake.emitRaw(JSON.stringify({ ...template, seq: 1, type: "progress" }));
  // Valid next event
  fake.emitRaw(JSON.stringify({ ...template, seq: 2, type: "progress", positionMs: 500 }));
  // Older seq after 2
  fake.emitRaw(JSON.stringify({ ...template, seq: 2, type: "progress", positionMs: 600 }));
  // Closed event
  fake.emitRaw(JSON.stringify({ ...template, seq: 3, type: "closed", state: "paused" }));
  // Post-closed event must be dropped
  fake.emitRaw(JSON.stringify({ ...template, seq: 4, type: "progress", positionMs: 900 }));

  assert.deepEqual(
    received.map((e) => `${e.seq}:${e.type}`),
    ["1:state", "2:progress", "3:closed"],
  );
});

test("replacing or overtaking an inline video session closes the old one and discards stale mount", async () => {
  const fake = createFakeInlineNative({ mountDelayMs: 15, autoReady: true });
  setNativeModuleForTests(fake.module);

  const firstEvents = [];
  const secondEvents = [];
  const view = fakeView("pager");

  const p1 = mountInlineVideo(view, "s1", "https://example.test/1.mp4", "", "1.mp4", {}, (e) => firstEvents.push(e));
  const p2 = mountInlineVideo(view, "s2", "https://example.test/2.mp4", "", "2.mp4", {}, (e) => secondEvents.push(e));

  const [r1, r2] = await Promise.all([p1, p2]);
  assert.equal(r1, false);
  assert.equal(r2, true);
  assert.equal(firstEvents.length, 0);
  assert.ok(secondEvents.some((e) => e.session === "s2" && e.type === "ready"));

  // Now replace settled s2 with s3 and confirm s2 gets exactly one closed event.
  const thirdEvents = [];
  const r3 = await mountInlineVideo(view, "s3", "https://example.test/3.mp4", "", "3.mp4", {}, (e) => thirdEvents.push(e));
  assert.equal(r3, true);
  assert.equal(secondEvents.filter((e) => e.type === "closed").length, 1);
  assert.ok(thirdEvents.some((e) => e.session === "s3" && e.type === "firstFrame"));
});

test("setPointTap, setEdgeDrag, setTimelineInput, and setBackHandler validate payloads and clean up on unsubscribe", () => {
  const fake = createFakeInlineNative();
  setNativeModuleForTests(fake.module);
  const view = fakeView("host");

  // Point tap
  const taps = [];
  const offTap = setPointTap(view, (x, y) => taps.push([x, y]));
  fake.simulatePointTap(view, 120.5, 240);
  fake.simulatePointTap(view, Number.NaN, 10);
  offTap();
  fake.simulatePointTap(view, 50, 50);
  assert.deepEqual(taps, [[120.5, 240]]);
  assert.equal(fake.state.pointTaps.size, 0);

  // Edge drag
  const drags = [];
  const offEdge = setEdgeDrag(view, "left", 20, (phase, dx, vx) => drags.push([phase, dx, vx]));
  fake.simulateEdgeDrag(view, "begin", 12, 300);
  fake.simulateEdgeDrag(view, "bogus", 20, 400);
  fake.simulateEdgeDrag(view, "end", 180, 620);
  offEdge();
  fake.simulateEdgeDrag(view, "change", 100, 100);
  assert.deepEqual(drags, [
    ["begin", 12, 300],
    ["end", 180, 620],
  ]);
  assert.equal(fake.state.edgeDrags.size, 0);

  // Timeline input clamps fraction to 0..1
  const timeline = [];
  const offTimeline = setTimelineInput(view, (phase, frac) => timeline.push([phase, frac]));
  fake.simulateTimeline(view, "begin", -0.2);
  fake.simulateTimeline(view, "change", 0.5);
  fake.simulateTimeline(view, "end", 1.4);
  fake.simulateTimeline(view, "invalid", 0.5);
  offTimeline();
  fake.simulateTimeline(view, "cancel", 0.2);
  assert.deepEqual(timeline, [
    ["begin", 0],
    ["change", 0.5],
    ["end", 1],
  ]);
  assert.equal(fake.state.timelines.size, 0);

  // Back handler
  let backs = 0;
  const offBack = setBackHandler(view, () => {
    backs += 1;
  });
  fake.simulateBack(view);
  offBack();
  fake.simulateBack(view);
  assert.equal(backs, 1);
  assert.equal(fake.state.backHandlers.size, 0);
});

test("observeAccess fans out to multiple subscribers, cleans up on final unsubscribe, and falls back on legacy binaries", () => {
  const fake = createFakeInlineNative({
    initialAccess: { screenReader: false, reduceTransparency: true, reduceMotion: false },
  });
  setNativeModuleForTests(fake.module);

  const a = [];
  const b = [];
  const offA = observeAccess((snap) => a.push(snap));
  const offB = observeAccess((snap) => b.push(snap));

  assert.deepEqual(a, [{ screenReader: false, reduceTransparency: true, reduceMotion: false }]);
  assert.deepEqual(b, [{ screenReader: false, reduceTransparency: true, reduceMotion: false }]);

  fake.setAccess({ screenReader: true });
  assert.equal(a.at(-1).screenReader, true);
  assert.equal(b.at(-1).screenReader, true);

  // Unsubscribing A keeps native observer alive for B.
  offA();
  assert.ok(fake.state.accessCallback !== null);
  fake.setAccess({ reduceMotion: true });
  assert.equal(a.length, 2);
  assert.equal(b.at(-1).reduceMotion, true);

  // Unsubscribing B tears down native observer.
  offB();
  assert.equal(fake.state.accessCallback, null);

  // Legacy fallback emits default false flags safely.
  const legacy = createFakeInlineNative({ legacyOnly: true });
  setNativeModuleForTests(legacy.module);
  const fallback = [];
  const offLegacy = observeAccess((snap) => fallback.push(snap));
  assert.deepEqual(fallback, [{ screenReader: false, reduceTransparency: false, reduceMotion: false }]);
  offLegacy();
});
