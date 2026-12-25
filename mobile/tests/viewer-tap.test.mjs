import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import { createTapDisambiguator, DOUBLE_TAP_WINDOW_MS } from "../src/ui/chrome/tapDisambiguation.ts";

const __dir = dirname(fileURLToPath(import.meta.url));

/** A manual clock: timers fire only when advance() passes them. */
function fakeTimers() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  return {
    set: (fn, ms) => { const id = nextId++; timers.set(id, { fn, at: now + ms }); return id; },
    clear: (id) => { timers.delete(id); },
    advance(ms) {
      now += ms;
      for (const [id, t] of [...timers]) if (t.at <= now) { timers.delete(id); t.fn(); }
    },
  };
}

function setup() {
  const clock = fakeTimers();
  const log = [];
  const taps = createTapDisambiguator(() => log.push("single"), () => log.push("double"), clock);
  return { clock, log, taps };
}

test("a lone tap runs the single action only after the window", () => {
  const { clock, log, taps } = setup();
  taps.tap();
  clock.advance(DOUBLE_TAP_WINDOW_MS - 1);
  assert.deepEqual(log, []);
  clock.advance(1);
  assert.deepEqual(log, ["single"]);
});

test("a double tap zooms and never toggles the chrome", () => {
  const { clock, log, taps } = setup();
  taps.tap();
  clock.advance(120);
  taps.tap();
  clock.advance(1000);
  assert.deepEqual(log, ["double"]);
});

test("a second tap at the very edge of the window still cancels the single action", () => {
  const { clock, log, taps } = setup();
  taps.tap();
  clock.advance(DOUBLE_TAP_WINDOW_MS - 1);
  taps.tap();
  clock.advance(1000);
  assert.deepEqual(log, ["double"]);
});

test("three taps are a double then a fresh single", () => {
  const { clock, log, taps } = setup();
  taps.tap(); clock.advance(50); taps.tap();
  taps.tap();
  clock.advance(DOUBLE_TAP_WINDOW_MS);
  assert.deepEqual(log, ["double", "single"]);
});

test("cancel drops a waiting single tap", () => {
  const { clock, log, taps } = setup();
  taps.tap();
  taps.cancel();
  clock.advance(1000);
  assert.deepEqual(log, []);
  assert.equal(taps.waiting, false);
});

test("ViewerScreen routes its tap recognizer through the disambiguator", () => {
  const src = readFileSync(join(__dir, "..", "src/ui/screens/ViewerScreen.tsx"), "utf8");
  assert.match(src, /createTapDisambiguator\(/);
  assert.match(src, /pointTap\(host,[\s\S]*tapsRef\.current\?\.tap\(x,y\)/);
  assert.match(src, /tap\.onTap = \(\) => tapsRef\.current\?\.tap\(viewport.current.width\/2,viewport.current.height\/2\)/);
  assert.match(src, /pointTapsAvailable\(\) \? \[pan\] : \[tap,pan\]/);
  assert.doesNotMatch(src, /lastTapAtRef/);
});

test("24 point radius uses Euclidean distance and forwards the second tap's focus", () => {
  const clock=fakeTimers(), calls=[];
  const taps=createTapDisambiguator((x,y)=>calls.push(["single",x,y]),(x,y)=>calls.push(["double",x,y]),clock);
  taps.tap(50,20);
  taps.tap(50,44);
  taps.tap(20,20);
  taps.tap(38,38);
  clock.advance(225);
  assert.deepEqual(calls,[["double",50,44],["single",20,20],["single",38,38]]);
});

test("late timer cannot fuse taps made more than 225 ms apart", () => {
  let now=0;
  const clock=fakeTimers(), calls=[];
  const taps=createTapDisambiguator(x=>calls.push(x),()=>calls.push("double"),{...clock,now:()=>now});
  taps.tap(1,1);
  now=226;
  taps.tap(2,2);
  clock.advance(1000);
  assert.deepEqual(calls,[1,2]);
});
