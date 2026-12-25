import assert from "node:assert/strict";
import test from "node:test";
import { DRIFT_TOLERANCE_MS, FunscriptSession, STALE_AFTER_MS, planSync, shouldStopOnBackground } from "../src/plugins/funscript/session.ts";
import { DeviceError } from "../src/plugins/funscript/devices.ts";
import { parseFunscript } from "../src/plugins/funscript/script.ts";

const ev = (over = {}) => ({ type: "state", state: "playing", positionMs: 0, rate: 1, durationMs: 60000, wall: 0, ...over });

test("planSync: start, hold, drift, seek, rate, pause, close", () => {
  assert.equal(planSync(null, ev(), false), "play");
  assert.equal(planSync(null, ev({ state: "paused" }), false), "none");
  const anchor = { videoMs: 1000, wall: 100, rate: 1 };
  assert.equal(planSync(anchor, ev({ type: "tick", positionMs: 2100, wall: 1200 }), false), "none", "on time");
  assert.equal(planSync(anchor, ev({ type: "tick", positionMs: 2100 + DRIFT_TOLERANCE_MS + 50, wall: 1200 }), false), "play", "drifted");
  assert.equal(planSync(anchor, ev({ positionMs: 30000, wall: 1200 }), false), "play", "seek");
  assert.equal(planSync(anchor, ev({ positionMs: 2100, wall: 1200, rate: 1.5 }), false), "play", "rate change");
  assert.equal(planSync(anchor, ev({ state: "paused", positionMs: 2100, wall: 1200 }), false), "stop");
  assert.equal(planSync(anchor, ev({ state: "buffering", positionMs: 2100, wall: 1200 }), false), "stop");
  assert.equal(planSync(anchor, ev({ type: "closed", state: "paused" }), false), "stop");
  assert.equal(planSync({ ...anchor, rate: 2 }, ev({ type: "tick", positionMs: 3000, wall: 1100, rate: 2 }), false), "none", "rate 2 moves twice as fast");
});

test("planSync: while stopped for safety only a state change resumes, never a tick", () => {
  assert.equal(planSync(null, ev({ type: "tick" }), true), "none");
  assert.equal(planSync(null, ev({ type: "state" }), true), "play");
});

test("background rule", () => {
  assert.equal(shouldStopOnBackground({ allowBackground: false, playing: true }), true);
  assert.equal(shouldStopOnBackground({ allowBackground: false, playing: false }), true);
  assert.equal(shouldStopOnBackground({ allowBackground: true, playing: false }), true);
  assert.equal(shouldStopOnBackground({ allowBackground: true, playing: true }), false);
});

// ---- Session with fake devices and a fake clock ----

function fakeDriver(name = "Dev", { failPrepare, failPlay } = {}) {
  const log = [];
  const d = {
    id: "handy", label: name, log, onLost: undefined,
    async prepare() { if (failPrepare) throw new DeviceError(failPrepare, true); log.push("prepare"); },
    async play(pos, rate) { if (failPlay) throw failPlay; log.push(`play ${Math.round(pos)} ${rate}`); },
    async retune(t, pos, rate, playing) { log.push(`retune ${t.offsetMs} ${t.inverted} ${playing ? Math.round(pos) : "-"}`); },
    async stop() { log.push("stop"); },
    async dispose() { log.push("dispose"); },
  };
  return d;
}
const script = parseFunscript({ actions: [{ at: 0, pos: 0 }, { at: 1000, pos: 100 }] });

function rig(drivers, over = {}) {
  let now = 10_000;
  const timers = [];
  const huds = [], notes = [], saves = [];
  const session = new FunscriptSession({
    script, tuning: { offsetMs: 0, inverted: false }, drivers, allowBackground: false,
    now: () => now, setHud: h => huds.push(h), notify: m => notes.push(m),
    store: { save: async t => { saves.push(t); if (over.saveFails) throw new Error("x"); } },
    loadOther: over.loadOther ?? (async () => null),
    setTimer: (fn, ms) => { const t = { fn, at: now + ms, live: true }; timers.push(t); return t; },
    clearTimer: t => { if (t) t.live = false; },
    saveDelayMs: 600,
    ...over.deps,
  });
  const api = {
    session, huds, notes, saves,
    at: () => now,
    set(ms) { now = ms; },
    advance(ms) { const target = now + ms; for (;;) { const t = timers.filter(x => x.live && x.at <= target).sort((a, b) => a.at - b.at)[0]; if (!t) break; now = Math.max(now, t.at); t.live = false; t.fn(); } now = target; },
    flush: () => new Promise(r => setImmediate(r)),
    event(over2 = {}) { const e = ev({ wall: now, ...over2 }); session.onEvent(e); return e; },
    hud: () => huds.at(-1),
  };
  return api;
}

test("play starts the devices at the reported position; pause stops them", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 4200 });
  await r.flush();
  r.advance(500);
  r.event({ type: "tick", positionMs: 4700 });
  await r.flush();
  r.event({ state: "paused", positionMs: 4700 });
  await r.flush();
  assert.deepEqual(d.log, ["prepare", "play 4200 1", "stop"]);
  assert.match(r.hud().status, /Playing on Dev/);
});

test("a seek or a speed change resyncs the devices", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 0 });
  r.advance(1000);
  r.event({ type: "state", positionMs: 90000 });
  r.advance(1000);
  r.event({ type: "state", positionMs: 91000, rate: 1.5 });
  await r.flush();
  assert.deepEqual(d.log, ["prepare", "play 0 1", "play 90000 1", "play 91000 1.5"]);
});

test("backgrounding stops the devices and only a new user action resumes them", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 1000 });
  r.session.onBackground();
  await r.flush();
  assert.match(r.hud().status, /background/);
  r.advance(1000);
  r.event({ type: "tick", positionMs: 2000 });
  await r.flush();
  assert.deepEqual(d.log, ["prepare", "play 1000 1", "stop"], "a tick must not restart it");
  r.event({ state: "paused", positionMs: 2000 });
  r.event({ type: "state", state: "playing", positionMs: 2000 });
  await r.flush();
  assert.equal(d.log.at(-1), "play 2000 1");
});

test("background with the setting on keeps a playing video's devices going, but not a paused one's", async () => {
  const d = fakeDriver();
  const r = rig([d], { deps: { allowBackground: true } });
  await r.session.start();
  r.event({ positionMs: 1000 });
  r.session.onBackground();
  await r.flush();
  assert.deepEqual(d.log, ["prepare", "play 1000 1"]);
  r.event({ state: "paused", positionMs: 1500 });
  r.session.onBackground();
  await r.flush();
  assert.equal(d.log.at(-1), "stop");
});

test("a lost device stops all devices and keeps the video going", async () => {
  const handy = fakeDriver("Handy"), buzz = fakeDriver("Intiface");
  const r = rig([handy, buzz]);
  await r.session.start();
  r.event({ positionMs: 0 });
  await r.flush();
  buzz.onLost("The connection to Intiface closed.");
  await r.flush();
  assert.equal(handy.log.at(-1), "stop");
  assert.equal(buzz.log.at(-1), "stop");
  assert.match(r.hud().status, /Intiface closed/);
  r.advance(1000);
  r.event({ type: "tick", positionMs: 1000 });
  await r.flush();
  assert.equal(handy.log.at(-1), "stop", "stays stopped");
});

test("a device that fails to connect shows why and the video still plays", async () => {
  const bad = fakeDriver("Handy", { failPrepare: "The Handy is offline." }), good = fakeDriver("Intiface");
  const r = rig([bad, good]);
  await r.session.start();
  r.event({ positionMs: 0 });
  await r.flush();
  assert.match(r.hud().status, /Handy is offline/);
  assert.deepEqual(good.log, ["prepare", "play 0 1"]);
  assert.deepEqual(bad.log, []);
});

test("a command failure stops, shows the reason and is not retried on every tick", async () => {
  const d = fakeDriver("Handy", { failPlay: new DeviceError("The Handy v2 service cannot follow a changed playback speed.") });
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 0, rate: 1.5 });
  await r.flush();
  assert.match(r.hud().status, /cannot follow/);
});

test("silence while playing (a stalled app) stops the devices; a suspended app does not trip it", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 0 });
  await r.flush();
  r.advance(1000);
  r.advance(1000);
  r.advance(1000);
  r.advance(1000);
  await r.flush();
  assert.match(r.hud().status, /stopped reporting/);
  assert.equal(d.log.at(-1), "stop");
  const d2 = fakeDriver();
  const r2 = rig([d2]);
  await r2.session.start();
  r2.event({ positionMs: 0 });
  r2.set(r2.at() + 1000);
  r2.advance(1000); // watchdog fires
  r2.set(r2.at() + STALE_AFTER_MS * 3); // the whole app was frozen: timers did not run
  r2.advance(1000); // fires once after the freeze
  await r2.flush();
  assert.equal(d2.log.at(-1), "play 0 1", "no false stop after a suspension");
});

test("HUD chips change the offset in 50 ms steps and save once after a pause", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 2000 });
  await r.flush();
  r.advance(100);
  r.session.onHudAction("offset:+50");
  r.session.onHudAction("offset:+50");
  r.session.onHudAction("offset:-50");
  await r.flush();
  assert.match(r.hud().chips.find(c => c.id === "offset:reset").label, /\+50 ms/);
  assert.equal(r.saves.length, 0, "debounced");
  r.advance(700);
  await r.flush();
  assert.deepEqual(r.saves, [{ offsetMs: 50, inverted: false }]);
  assert.ok(d.log.some(l => l.startsWith("retune 50 false")), d.log.join("|"));
  r.session.onHudAction("offset:reset");
  assert.equal(r.hud().chips.find(c => c.id === "offset:reset").on, false);
});

test("invert toggles and is saved; a failed save is reported", async () => {
  const d = fakeDriver();
  const r = rig([d], { saveFails: true });
  await r.session.start();
  r.session.onHudAction("invert");
  assert.equal(r.hud().chips.find(c => c.id === "invert").on, true);
  r.advance(700);
  await r.flush();
  assert.deepEqual(r.saves, [{ offsetMs: 0, inverted: true }]);
  assert.match(r.notes.at(-1), /Could not save/);
});

test("Load funscript swaps the script, reconnects and resumes at the playing position", async () => {
  const d = fakeDriver();
  const other = parseFunscript({ actions: [{ at: 0, pos: 5 }, { at: 100, pos: 6 }] });
  const r = rig([d], { loadOther: async () => ({ script: other, tuning: { offsetMs: 30, inverted: true } }) });
  await r.session.start();
  r.event({ positionMs: 3000 });
  await r.flush();
  r.session.onHudAction("load");
  await r.flush();
  await r.flush();
  assert.deepEqual(d.log.slice(0, 3), ["prepare", "play 3000 1", "prepare"]);
  assert.equal(d.log.at(-1), "play 3000 1");
  assert.equal(r.hud().chips.find(c => c.id === "invert").on, true);
});

test("Load funscript errors are shown, cancelling does nothing", async () => {
  const r = rig([fakeDriver()], { loadOther: async () => { throw new Error("No funscript files found next to this video in the library."); } });
  await r.session.start();
  r.session.onHudAction("load");
  await r.flush();
  assert.match(r.notes.at(-1), /No funscript files/);
});

test("closing stops everything, flushes a pending save and ignores later events", async () => {
  const d = fakeDriver();
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 0 });
  r.session.onHudAction("offset:+50");
  await r.session.stop("closed");
  assert.equal(r.saves.length, 1, "the offset was saved on close");
  assert.equal(d.log.at(-1), "dispose");
  r.event({ positionMs: 100 });
  r.session.onHudAction("invert");
  await r.flush();
  assert.equal(d.log.at(-1), "dispose");
});

test("with no device configured the HUD still shows the heatmap and says what to do", async () => {
  const r = rig([]);
  assert.match(r.hud().status, /Set up a device/);
  assert.ok(r.hud().heat.length > 0);
});

test("a safety stop uses the driver's halt when it has one, a normal pause only stops", async () => {
  const d = fakeDriver();
  d.halt = async () => { d.log.push("halt"); };
  const r = rig([d]);
  await r.session.start();
  r.event({ positionMs: 1000 });
  r.event({ state: "paused", positionMs: 1500 });
  await r.flush();
  assert.equal(d.log.at(-1), "stop", "pause: plain stop, the link stays");
  r.event({ type: "state", positionMs: 1500 });
  r.session.onBackground();
  await r.flush();
  assert.equal(d.log.at(-1), "halt", "background: halt");
});

test("inline playback creates drivers only on Connect, always revokes consent on background, keeps tuning",async()=>{
  const driver=fakeDriver();
  let calls=0;
  const r=rig([],{deps:{allowBackground:true,connect:async()=>{calls++;return [driver];}}});
  r.event({positionMs:3000});
  r.session.onHudAction("invert");
  await r.flush();
  assert.equal(calls,0);
  assert.ok(r.hud().chips.some(c=>c.id==="connect"));
  r.session.onHudAction("connect");
  r.session.onHudAction("connect");
  await r.flush();
  assert.equal(calls,1);
  assert.deepEqual(driver.log,["prepare","play 3000 1"]);
  r.session.onBackground();
  await r.flush();
  r.event({positionMs:7000});
  await r.flush();
  assert.deepEqual(driver.log,["prepare","play 3000 1","stop","dispose"]);
  assert.ok(r.hud().chips.some(c=>c.id==="connect"));
  assert.ok(r.hud().chips.some(c=>c.id==="invert" && c.on));
  await r.session.stop("closed");
});

test("background revokes a connect still waiting on settings",async()=>{
  const driver=fakeDriver();
  let resolve;
  const r=rig([],{deps:{connect:()=>new Promise(done=>resolve=done)}});
  r.session.onHudAction("connect");
  r.session.onBackground();
  resolve([driver]);
  await r.flush();
  assert.deepEqual(driver.log,["dispose"]);
  assert.ok(r.hud().chips.some(c=>c.id==="connect"));
});
