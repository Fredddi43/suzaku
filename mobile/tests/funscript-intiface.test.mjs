import assert from "node:assert/strict";
import test from "node:test";
import { IntifaceDriver, intifaceUrl, linearCmd, parseDevice, parseFrame, ping, requestDeviceList, requestServerInfo, scalarCmd, startScanning, stopAllDevices } from "../src/plugins/funscript/intiface.ts";
import { DeviceError } from "../src/plugins/funscript/devices.ts";
import { parseFunscript } from "../src/plugins/funscript/script.ts";

test("addresses: host, host:port, ws:// and IPv6 become websocket URLs", () => {
  assert.equal(intifaceUrl("127.0.0.1:12345"), "ws://127.0.0.1:12345");
  assert.equal(intifaceUrl("  192.168.1.20 "), "ws://192.168.1.20:12345");
  assert.equal(intifaceUrl("ws://pc.local:5000/"), "ws://pc.local:5000");
  assert.equal(intifaceUrl("[::1]:9"), "ws://[::1]:9");
  for (const bad of ["", "a b", "host:99999", "host:0", "http://x y"]) assert.equal(intifaceUrl(bad), null, bad);
});

test("messages are Buttplug v3 JSON arrays", () => {
  assert.deepEqual(JSON.parse(requestServerInfo(1)), [{ RequestServerInfo: { Id: 1, ClientName: "Suzaku", MessageVersion: 3 } }]);
  assert.deepEqual(JSON.parse(requestDeviceList(2)), [{ RequestDeviceList: { Id: 2 } }]);
  assert.deepEqual(JSON.parse(startScanning(3)), [{ StartScanning: { Id: 3 } }]);
  assert.deepEqual(JSON.parse(ping(4)), [{ Ping: { Id: 4 } }]);
  assert.deepEqual(JSON.parse(stopAllDevices(5)), [{ StopAllDevices: { Id: 5 } }]);
  assert.deepEqual(JSON.parse(linearCmd(6, 0, 0, 75, 400.4)), [{ LinearCmd: { Id: 6, DeviceIndex: 0, Vectors: [{ Index: 0, Duration: 400, Position: 0.75 }] } }]);
  assert.equal(JSON.parse(linearCmd(6, 0, 0, 250, -5))[0].LinearCmd.Vectors[0].Position, 1, "clamped to 0..1");
  assert.equal(JSON.parse(linearCmd(6, 0, 0, 5, -5))[0].LinearCmd.Vectors[0].Duration, 0);
  assert.deepEqual(JSON.parse(scalarCmd(7, 1, 0, 0.5, "Vibrate")), [{ ScalarCmd: { Id: 7, DeviceIndex: 1, Scalars: [{ Index: 0, Scalar: 0.5, ActuatorType: "Vibrate" }] } }]);
});

test("server frames parse into the messages we act on", () => {
  const device = { DeviceName: "Stroker", DeviceIndex: 3, DeviceMessages: { LinearCmd: [{ StepCount: 100, ActuatorType: "Position" }], ScalarCmd: [{ StepCount: 20, ActuatorType: "Vibrate" }] } };
  assert.deepEqual(parseDevice(device), { index: 3, name: "Stroker", linear: [0], scalar: [{ index: 0, type: "Vibrate" }] });
  assert.equal(parseDevice({ DeviceName: "x" }), null);
  const messages = parseFrame(JSON.stringify([{ ServerInfo: { Id: 1, MessageVersion: 3, MaxPingTime: 1000, ServerName: "x" } }, { DeviceList: { Id: 2, Devices: [device] } }, { DeviceAdded: device }, { DeviceRemoved: { DeviceIndex: 3 } }, { Ok: { Id: 9 } }, { Error: { Id: 4, ErrorMessage: "nope", ErrorCode: 2 } }, { ScanningFinished: { Id: 0 } }]));
  assert.deepEqual(messages.map(m => m.kind), ["serverInfo", "deviceList", "deviceAdded", "deviceRemoved", "ok", "error", "other"]);
  assert.equal(messages[0].maxPingMs, 1000);
  assert.deepEqual(parseFrame("garbage"), []);
});

// ---- Driver with a fake socket and clock ----

function rig({ devices = [], handshake = true, maxPing = 0 } = {}) {
  let now = 0;
  const timers = [];
  const sent = [];
  let onMessage, onClose, closed = false, openOk = true;
  const socket = {
    opened: Promise.resolve(),
    send: data => {
      const [msg] = JSON.parse(data);
      sent.push(msg);
      const [type] = Object.keys(msg);
      const id = msg[type].Id;
      if (type === "RequestServerInfo" && handshake) queueMicrotask(() => onMessage(JSON.stringify([{ ServerInfo: { Id: id, MessageVersion: 3, MaxPingTime: maxPing, ServerName: "Intiface" } }])));
      if (type === "RequestDeviceList") queueMicrotask(() => onMessage(JSON.stringify([{ DeviceList: { Id: id, Devices: devices } }])));
    },
    close: () => { closed = true; },
    onMessage: l => { onMessage = l; },
    onClose: l => { onClose = l; },
  };
  const deps = {
    open: url => { rig.url = url; if (!openOk) return { ...socket, opened: Promise.reject(new Error("refused")) }; return socket; },
    now: () => now,
    setTimer: (fn, ms) => { const t = { fn, at: now + ms, live: true }; timers.push(t); return t; },
    clearTimer: t => { if (t) t.live = false; },
    timeoutMs: 50,
  };
  const rig = {
    deps, sent, timers, url: "",
    advance(ms) { // run due timers in time order
      const target = now + ms;
      for (;;) {
        const due = timers.filter(t => t.live && t.at <= target).sort((a, b) => a.at - b.at)[0];
        if (!due) break;
        now = Math.max(now, due.at); due.live = false; due.fn();
      }
      now = target;
    },
    kinds: () => sent.map(m => Object.keys(m)[0]),
    drop: () => onClose(), isClosed: () => closed, refuse: () => { openOk = false; },
  };
  return rig;
}
const stroker = { DeviceName: "Stroker", DeviceIndex: 0, DeviceMessages: { LinearCmd: [{ StepCount: 100, ActuatorType: "Position" }] } };
const buzzer = { DeviceName: "Buzzer", DeviceIndex: 1, DeviceMessages: { ScalarCmd: [{ StepCount: 20, ActuatorType: "Vibrate" }] } };
const script = parseFunscript({ actions: [{ at: 0, pos: 0 }, { at: 500, pos: 100 }, { at: 1000, pos: 20 }, { at: 1600, pos: 80 }] });
const tuning = { offsetMs: 0, inverted: false };

test("handshake, device list and scanning happen in order", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  assert.deepEqual(r.kinds(), ["RequestServerInfo", "RequestDeviceList", "StartScanning"]);
  assert.deepEqual(driver.deviceNames(), ["Stroker"]);
});

test("play moves to each action in turn with the time left to it", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  r.sent.length = 0;
  await driver.play(100, 1); // video 100 ms: next action is (500, 100)
  const moves = () => r.sent.filter(m => m.LinearCmd).map(m => m.LinearCmd.Vectors[0]);
  assert.deepEqual(moves(), [{ Index: 0, Duration: 400, Position: 1 }]);
  r.advance(400);
  assert.deepEqual(moves().at(-1), { Index: 0, Duration: 500, Position: 0.2 });
  r.advance(500);
  assert.deepEqual(moves().at(-1), { Index: 0, Duration: 600, Position: 0.8 });
  r.advance(600);
  assert.ok(r.kinds().includes("StopAllDevices"), "end of script stops the devices");
});

test("offset, invert and rate change what is sent", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, { offsetMs: 100, inverted: true });
  r.sent.length = 0;
  await driver.play(0, 2); // script time 100, rate 2: 400 ms of script is 200 ms of video
  assert.deepEqual(r.sent.find(m => m.LinearCmd).LinearCmd.Vectors[0], { Index: 0, Duration: 200, Position: 0 });
});

test("stop cancels pending moves and sends StopAllDevices; a seek restarts cleanly", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  await driver.play(0, 1);
  r.sent.length = 0;
  await driver.stop();
  assert.deepEqual(r.kinds(), ["StopAllDevices"]);
  r.advance(5000);
  assert.deepEqual(r.kinds(), ["StopAllDevices"], "nothing moves after stop");
  await driver.play(1100, 1);
  assert.equal(r.sent.filter(m => m.LinearCmd).length, 1);
  assert.equal(r.sent.find(m => m.LinearCmd).LinearCmd.Vectors[0].Duration, 500);
});

test("a vibrate-only device follows stroke speed", async () => {
  const r = rig({ devices: [buzzer] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  r.sent.length = 0;
  await driver.play(600, 1); // next action (1000, 20) after (500, 100): 80 units over 500 ms = 160/s
  const cmd = r.sent.find(m => m.ScalarCmd).ScalarCmd;
  assert.equal(cmd.Scalars[0].ActuatorType, "Vibrate");
  assert.equal(cmd.Scalars[0].Scalar, 0.4);
});

test("pings keep the link alive when the server asks", async () => {
  const r = rig({ devices: [], maxPing: 1000 });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  r.advance(1200);
  assert.ok(r.kinds().filter(k => k === "Ping").length >= 2);
});

test("an unreachable server and a lost link are reported", async () => {
  const r = rig();
  r.refuse();
  await assert.rejects(new IntifaceDriver("ws://pc:12345", r.deps).prepare(script, tuning), e => e instanceof DeviceError && e.lost && /Is Intiface running/.test(e.message));
  const silent = rig({ handshake: false });
  const pending = new IntifaceDriver("ws://pc:12345", silent.deps).prepare(script, tuning);
  await new Promise(resolve => setImmediate(resolve));
  silent.advance(100);
  await assert.rejects(pending, /did not answer/);
  const live = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", live.deps);
  let lost = "";
  driver.onLost = reason => { lost = reason; };
  await driver.prepare(script, tuning);
  await driver.play(0, 1);
  live.drop();
  assert.match(lost, /closed/);
  live.sent.length = 0;
  live.advance(5000);
  assert.deepEqual(live.sent, [], "no more moves after the link dropped");
});

test("dispose stops the devices and closes the socket", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  await driver.prepare(script, tuning);
  await driver.play(0, 1);
  await driver.dispose();
  assert.equal(r.isClosed(), true);
  assert.ok(r.kinds().includes("StopAllDevices"));
});

test("halt stops, drops the link so the devices cannot run on, and the next play reconnects", async () => {
  const r = rig({ devices: [stroker] });
  const driver = new IntifaceDriver("ws://pc:12345", r.deps);
  let lost = 0;
  driver.onLost = () => { lost++; };
  await driver.prepare(script, tuning);
  await driver.play(0, 1);
  r.sent.length = 0;
  await driver.halt();
  assert.deepEqual(r.kinds(), ["StopAllDevices"]);
  assert.equal(r.isClosed(), true);
  r.advance(5000);
  assert.deepEqual(r.kinds(), ["StopAllDevices"], "no moves after halt");
  assert.equal(lost, 0, "a halt is not a lost link");
  r.sent.length = 0;
  await driver.play(100, 1);
  assert.deepEqual(r.kinds().slice(0, 3), ["RequestServerInfo", "RequestDeviceList", "StartScanning"], "reconnected");
  assert.ok(r.kinds().includes("LinearCmd"));
  await driver.dispose();
  await assert.rejects(driver.play(0, 1), /not connected/);
});
