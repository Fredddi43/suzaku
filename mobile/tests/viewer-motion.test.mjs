import test from "node:test";
import assert from "node:assert/strict";
import { constrainPan, dragAction, dragAxis, landingOffset, pageTranslation, showFilmstrip, SLIDE_GAP } from "../src/ui/viewerMath.ts";
import { createTapDisambiguator } from "../src/ui/chrome/tapDisambiguation.ts";

const portrait = {width: 390, height: 820, aspect: 2};
const still = {x:0, y:0};

test("the filmstrip respects explicit choices, short landscape phones and single-file viewers", () => {
  assert.equal(showFilmstrip(6, 874, 402), false);
  assert.equal(showFilmstrip(6, 951, 669), true);
  assert.equal(showFilmstrip(6, 951, 669, false), false);
  assert.equal(showFilmstrip(6, 402, 874, true), true);
  assert.equal(showFilmstrip(1, 951, 669, true), false);
});

test("diagonal movement cannot switch a page drag into a dismissal halfway through", () => {
  assert.equal(dragAxis(null, {x: 3, y: 1}, 1), null);
  assert.equal(dragAxis(null, {x: 9, y: 10}, 1), null);
  const page = dragAxis(null, {x: -40, y: 8}, 1);
  assert.equal(dragAxis(page, {x: -60, y: 240}, 1), "page");
  assert.equal(dragAction(page, {x: -60, y: 240}, still, portrait), "restore");
  assert.equal(dragAction("dismiss", {x: -100, y: 180}, still, portrait), "close");
  assert.equal(dragAction("dismiss", {x: 0, y: -190}, still, portrait), "restore");
  assert.equal(dragAxis(null, {x: 0, y: 120}, 1.01), "pan");
  assert.equal(dragAction("pan", {x: 360, y: 480}, still, portrait), "restore");
});

test("fast flicks, deliberate swipes, reversal and the two ends of the carousel", () => {
  assert.equal(dragAction("page", {x: -23, y: 1}, {x: -800, y: 0}, portrait), "next");
  assert.equal(dragAction("page", {x: 100, y: 9}, still, portrait), "previous");
  assert.equal(dragAction("page", {x: 100, y: 9}, {x: -600, y: 0}, portrait), "restore");
  assert.equal(dragAction("page", {x: -8, y: 1}, {x: -920, y: 0}, portrait), "restore");
  assert.ok(pageTranslation(300, 0, 3, 390) < 84);
  assert.ok(pageTranslation(-300, 2, 3, 390) > -84);
  assert.equal(pageTranslation(120, 1, 3, 390), 120);
});

test("the neighbour stays at the same pixel at handoff on a phone, tablet and unfolded Duo", () => {
  for (const width of [320, 390, 466, 951, 1366]) {
    const stride = width + SLIDE_GAP;
    for (const direction of [-1, 1]) {
      for (const distance of [20, 133, width * 0.55, width, width * 1.2]) {
        const dragged = pageTranslation(-direction * distance, 1, 3, width);
        const next = landingOffset(dragged, direction, width);
        assert.equal(next, direction * stride + dragged);
        assert.ok(Math.abs(next) < stride);
        assert.equal(next - direction * stride, dragged);
      }
    }
  }
});

test("zoom clamps to the fitted photo and re-clamps when the stage changes", () => {
  const far = {x: 2000, y: -1500};
  assert.deepEqual(constrainPan(far, 1, portrait), still);
  assert.deepEqual(constrainPan(far, 2, portrait), {x:195, y:0});
  assert.deepEqual(constrainPan(far, 5, portrait), {x:780, y:-77.5});
  assert.deepEqual(constrainPan(far, 2, {width: 820, height: 390, aspect: 0.5}), {x:0,y:-195});
  assert.deepEqual(constrainPan(far, 2, {width: 400, height: 400, aspect: 0}), {x:200,y:-200});
});

test("queued callbacks cannot toggle the new viewer after a pan, pinch or navigation", () => {
  const calls = [], timers = [];
  const taps = createTapDisambiguator(() => calls.push("single"), () => calls.push("double"), {
    set(cb) { timers.push(cb); return timers.length; },
    clear() { /* already queued by the native event loop */ }
  });
  taps.tap();
  taps.cancel();
  taps.tap();
  timers[0]();
  assert.equal(taps.waiting, true);
  taps.tap();
  timers[1]();
  assert.deepEqual(calls, ["double"]);
});

import { doubleTapFocalZoom, hitsMedia, reprojectPan, focalZoom, MAX_ZOOM } from "../src/ui/viewerMath.ts";

test("2.5× zoom anchors the exact screen focus and resets above fit", () => {
  const square={width:400,height:400,aspect:1};
  const focus={x:60,y:-40};
  const result=doubleTapFocalZoom(1,still,focus,square);
  assert.deepEqual(result,{zoom:2.5,offset:{x:-90,y:60}});
  assert.deepEqual(doubleTapFocalZoom(1.051,result.offset,focus,square),{zoom:1,offset:still});
  assert.equal(MAX_ZOOM,8);
  assert.equal(focalZoom(4,4,focus,still,true).zoom,8);
  assert.deepEqual(focalZoom(2,1.5,{x:75,y:-20},still,true,focus),{zoom:3,offset:{x:-15,y:40}});
});

test("letterbox and rotated aspect clamp empty axes and resize preserves the visible center", ()=>{
  assert.equal(hitsMedia({x:0,y:100},portrait,1,still),false);
  assert.equal(hitsMedia({x:190,y:80},portrait,1,still),true);
  assert.equal(doubleTapFocalZoom(1,still,{x:10,y:80},portrait).offset.y,0);
  const rotated={width:820,height:390,aspect:0.5};
  assert.equal(hitsMedia({x:100,y:0},rotated,1,still),false);
  assert.deepEqual(doubleTapFocalZoom(1,still,{x:80,y:-100},rotated).offset,{x:0,y:150});
  assert.deepEqual(reprojectPan({x:60,y:0},2,portrait,{...portrait,width:780}),{x:120,y:0});
});
