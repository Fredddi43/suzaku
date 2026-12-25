import assert from "node:assert/strict";
import test from "node:test";
import { HandyDriver, buildConnected, buildPlay, buildServerTime, buildSetup, buildStop, buildUpload, cleanConnectionKey, estimateServerOffset, parseConnected, parseError, parseServerTime, parseUploadUrl, playTarget, redact, HANDY_BASE } from "../src/plugins/funscript/handy.ts";
import { DeviceError } from "../src/plugins/funscript/devices.ts";
import { parseFunscript } from "../src/plugins/funscript/script.ts";

const V2 = { connectionKey: "ABCDE12345", version: "v2" };
const V3 = { connectionKey: "ABCDE12345", version: "v3", apiKey: "app-key-xyz" };

// Request shapes below were taken from the live OpenAPI specs (handy-rest v2/v3, hosting v2).
test("v2 requests: key header, camelCase play body, no api key", () => {
  assert.deepEqual(buildServerTime(V2), { method: "GET", url: `${HANDY_BASE.v2}/servertime`, headers: {} });
  assert.deepEqual(buildConnected(V2), { method: "GET", url: `${HANDY_BASE.v2}/connected`, headers: { "X-Connection-Key": "ABCDE12345" } });
  assert.deepEqual(buildSetup(V2, "https://h/x"), { method: "PUT", url: `${HANDY_BASE.v2}/hssp/setup`, headers: { "X-Connection-Key": "ABCDE12345", "Content-Type": "application/json" }, body: '{"url":"https://h/x"}' });
  const play = buildPlay(V2, 1700000000123.4, 5000.6, 1);
  assert.equal(play.url, `${HANDY_BASE.v2}/hssp/play`);
  assert.deepEqual(JSON.parse(play.body), { estimatedServerTime: 1700000000123, startTime: 5001 });
  assert.deepEqual(buildStop(V2), { method: "PUT", url: `${HANDY_BASE.v2}/hssp/stop`, headers: { "X-Connection-Key": "ABCDE12345" } });
  assert.equal(buildConnected({ ...V2, apiKey: "ignored" }).headers["X-Api-Key"], undefined);
});

test("v3 requests: application key header, snake_case play body with rate", () => {
  assert.equal(buildServerTime(V3).url, `${HANDY_BASE.v3}/servertime`);
  assert.deepEqual(buildConnected(V3).headers, { "X-Connection-Key": "ABCDE12345", "X-Api-Key": "app-key-xyz" });
  const play = buildPlay(V3, 1000, -50, 1.25);
  assert.deepEqual(JSON.parse(play.body), { start_time: 0, server_time: 1000, playback_rate: 1.25, loop: false });
});

test("a base URL override moves every call", () => {
  assert.equal(buildStop({ ...V2, baseUrl: "http://10.0.2.2:8787/" }).url, "http://10.0.2.2:8787/hssp/stop");
});

test("connection keys are validated and never appear in a redacted request", () => {
  assert.equal(cleanConnectionKey("  ABCDE12345 "), "ABCDE12345");
  for (const bad of ["", "abc", "has space1", "x".repeat(65), "ab-cd-ef"]) assert.throws(() => cleanConnectionKey(bad), DeviceError);
  assert.throws(() => buildConnected({ ...V2, connectionKey: "no" }), /5 to 64/);
  const text = JSON.stringify(redact(buildConnected(V3)));
  assert.ok(!text.includes("ABCDE12345") && !text.includes("app-key-xyz"), text);
});

test("upload is a multipart file field with the script verbatim", () => {
  const request = buildUpload({}, "my script?.funscript", '{"actions":[]}');
  assert.equal(request.method, "POST");
  assert.equal(request.url, "https://www.handyfeeling.com/api/hosting/v2/upload");
  const boundary = /boundary=(.+)$/.exec(request.headers["Content-Type"])[1];
  assert.ok(request.body.startsWith(`--${boundary}\r\n`) && request.body.endsWith(`--${boundary}--\r\n`));
  assert.match(request.body, /name="file"; filename="my_script_.funscript"/);
  assert.ok(request.body.includes('\r\n\r\n{"actions":[]}\r\n'));
});

test("replies parse per version, and errors surface their message", () => {
  assert.equal(parseServerTime("v2", { serverTime: 1700000000000 }), 1700000000000);
  assert.equal(parseServerTime("v3", { server_time: 5 }), 5);
  assert.throws(() => parseServerTime("v2", { server_time: 5 }), DeviceError);
  assert.equal(parseConnected("v2", { connected: true }), true);
  assert.equal(parseConnected("v3", { result: { connected: false } }), false);
  assert.equal(parseUploadUrl({ url: "https://www.handyfeeling.com/api/hosting/v0/download/01FHZAE97FBDGXHC1Q8D6RQ7MJ" }), "https://www.handyfeeling.com/api/hosting/v0/download/01FHZAE97FBDGXHC1Q8D6RQ7MJ");
  assert.throws(() => parseUploadUrl({}), /did not return a link/);
  assert.deepEqual(parseError({ error: { connected: false, name: "DeviceNotConnected", message: "Device not connected", code: 1002 } }), { message: "Device not connected", connected: false });
  assert.equal(parseError({ result: 1 }), null);
});

test("the clock offset comes from the sample with the shortest round trip", () => {
  const { offsetMs, rttMs } = estimateServerOffset([
    { sentAt: 1000, receivedAt: 1400, serverTime: 5_000_200 },
    { sentAt: 2000, receivedAt: 2040, serverTime: 5_001_020 },
    { sentAt: 3000, receivedAt: 3300, serverTime: 5_002_100 },
  ]);
  assert.equal(rttMs, 40);
  assert.equal(offsetMs, 5_001_020 + 20 - 2040);
  assert.throws(() => estimateServerOffset([]), DeviceError);
});

test("play target: a negative script time waits, in server time, then starts at 0", () => {
  assert.deepEqual(playTarget(1000, 1, 250, 9000), { startTimeMs: 1250, serverTimeMs: 9000 });
  assert.deepEqual(playTarget(100, 1, -300, 9000), { startTimeMs: 0, serverTimeMs: 9200 });
  assert.deepEqual(playTarget(100, 2, -300, 9000), { startTimeMs: 0, serverTimeMs: 9100 });
});

// ---- Driver against a recorded fake service ----

function service({ connected = true, rate = 5, v3 = false } = {}) {
  const calls = [];
  let uploads = 0;
  let clock = 1_000_000;
  const now = () => (clock += rate);
  const http = async request => {
    calls.push(request);
    const path = request.url.replace(/^.*?(\/servertime|\/connected|\/hssp\/\w+|\/upload)/, "$1");
    const reply = body => ({ status: 200, json: async () => body });
    if (path === "/servertime") return reply(v3 ? { server_time: clock + 777_000 } : { serverTime: clock + 777_000 });
    if (path === "/connected") return reply(v3 ? { result: { connected } } : { connected });
    if (path === "/upload") return reply({ url: `https://host/dl/${++uploads}` });
    if (path === "/hssp/setup") return reply({ result: 1 });
    return reply({ result: 0 });
  };
  return { calls, http, now, paths: () => calls.map(c => c.method + " " + c.url.replace(/^.*?(\/servertime|\/connected|\/hssp\/\w+|\/upload)/, "$1")) };
}
const script = parseFunscript({ actions: [{ at: 0, pos: 0 }, { at: 500, pos: 100 }, { at: 1000, pos: 0 }] });

test("prepare checks the device, syncs the clock, hosts the script and sets it up", async () => {
  const s = service();
  const driver = new HandyDriver(V2, { http: s.http, now: s.now, samples: 3 });
  await driver.prepare(script, { offsetMs: 0, inverted: false });
  assert.deepEqual(s.paths(), ["GET /connected", "GET /servertime", "GET /servertime", "GET /servertime", "POST /upload", "PUT /hssp/setup"]);
  assert.deepEqual(JSON.parse(s.calls.at(-1).body), { url: "https://host/dl/1" });
  const upload = s.calls.find(c => c.url.endsWith("/upload"));
  assert.deepEqual(JSON.parse(upload.body.split("\r\n\r\n")[1].split("\r\n--")[0]).actions.map(a => a.pos), [0, 100, 0]);
});

test("play sends server time and the offset-shifted start; stop and dispose stop", async () => {
  const s = service();
  const driver = new HandyDriver(V2, { http: s.http, now: s.now, samples: 1 });
  await driver.prepare(script, { offsetMs: 200, inverted: false });
  s.calls.length = 0;
  await driver.play(2000, 1);
  const body = JSON.parse(s.calls[0].body);
  assert.equal(s.calls[0].url.endsWith("/hssp/play"), true);
  assert.equal(body.startTime, 2200);
  assert.ok(Math.abs(body.estimatedServerTime - (1_000_000 + 777_000 + 20)) < 200, `server time ${body.estimatedServerTime}`);
  await driver.stop();
  await driver.dispose();
  assert.equal(s.paths().filter(p => p === "PUT /hssp/stop").length, 2);
});

test("invert re-hosts an inverted script once; a changed offset does not", async () => {
  const s = service();
  const driver = new HandyDriver(V2, { http: s.http, now: s.now, samples: 1 });
  await driver.prepare(script, { offsetMs: 0, inverted: false });
  s.calls.length = 0;
  await driver.retune({ offsetMs: 100, inverted: false }, 5000, 1, true);
  assert.deepEqual(s.paths().map(p => p.split(" ")[1]), ["/hssp/play"], "offset only: no upload");
  s.calls.length = 0;
  await driver.retune({ offsetMs: 100, inverted: true }, 5000, 1, true);
  assert.deepEqual(s.paths().map(p => p.split(" ")[1]), ["/hssp/stop", "/upload", "/hssp/setup", "/hssp/play"]);
  const upload = s.calls.find(c => c.url.endsWith("/upload"));
  assert.deepEqual(JSON.parse(upload.body.split("\r\n\r\n")[1].split("\r\n--")[0]).actions.map(a => a.pos), [100, 0, 100]);
  s.calls.length = 0;
  await driver.retune({ offsetMs: 100, inverted: false }, 5000, 1, false);
  assert.ok(!s.paths().some(p => p.endsWith("/upload")), "the first script is still hosted: no second upload");
});

test("an offline device, an HTTP failure and a network failure give readable errors", async () => {
  const off = service({ connected: false });
  await assert.rejects(new HandyDriver(V2, { http: off.http, now: off.now }).prepare(script, { offsetMs: 0, inverted: false }), e => e instanceof DeviceError && e.lost && /offline/.test(e.message));
  const refuses = new HandyDriver(V3, { http: async () => ({ status: 401, json: async () => ({}) }), now: () => 0 });
  await assert.rejects(refuses.prepare(script, { offsetMs: 0, inverted: false }), /application key/);
  const down = new HandyDriver(V2, { http: async () => { throw new Error("offline"); }, now: () => 0 });
  await assert.rejects(down.prepare(script, { offsetMs: 0, inverted: false }), e => e instanceof DeviceError && e.lost && /Could not reach/.test(e.message));
  const apiError = new HandyDriver(V2, { http: async () => ({ status: 200, json: async () => ({ error: { connected: true, name: "x", message: "Script is too large", code: 1000 } }) }), now: () => 0 });
  await assert.rejects(apiError.prepare(script, { offsetMs: 0, inverted: false }), /Script is too large/);
});

test("v2 cannot follow a changed speed: it stops and says so; v3 sends the rate", async () => {
  const s = service();
  const v2 = new HandyDriver(V2, { http: s.http, now: s.now, samples: 1 });
  await v2.prepare(script, { offsetMs: 0, inverted: false });
  s.calls.length = 0;
  await assert.rejects(v2.play(0, 1.5), /speed/);
  assert.deepEqual(s.paths().map(p => p.split(" ")[1]), ["/hssp/stop"]);
  const s3 = service({ v3: true });
  const v3 = new HandyDriver(V3, { http: s3.http, now: s3.now, samples: 1 });
  await v3.prepare(script, { offsetMs: 0, inverted: false });
  s3.calls.length = 0;
  await v3.play(1000, 1.5);
  assert.equal(JSON.parse(s3.calls[0].body).playback_rate, 1.5);
});

test("probe checks the connection without uploading anything", async () => {
  const s = service();
  await new HandyDriver(V2, { http: s.http, now: s.now, samples: 2 }).probe();
  assert.deepEqual(s.paths(), ["GET /connected", "GET /servertime", "GET /servertime"]);
});
