import assert from "node:assert/strict";
import test from "node:test";
import { PlayerHost } from "../src/plugins/host.ts";
import { createFunscriptApiClient } from "../src/plugins/funscript/source.ts";
import { PluginRegistry } from "../src/plugins/registry.ts";
import { PhoenixClient } from "../src/ui/api.ts";
import { normalizeLibraryInfo } from "../src/ui/protocol.ts";

const item = { id: "v1", name: "clip.mp4", kind: "video", folderIds: ["f"] };
function rig({ startPlayer } = {}) {
  const kv = new Map();
  const registry = new PluginRegistry({ getString: k => kv.get(k), set: (k, v) => kv.set(k, v), remove: k => kv.delete(k) }, { getSecret: async () => "", setSecret: async () => true, deleteSecret: async () => true });
  const log = [];
  const sessions = [];
  registry.register({
    manifest: { id: "demo-plugin", name: "P", description: "d", version: "1.0.0", capabilities: ["player-overlay"], settings: [] },
    startPlayer: startPlayer ?? (async ctx => {
      const s = { onEvent: e => log.push(["event", e.type]), onHudAction: id => log.push(["hud", id]), onBackground: () => log.push(["bg"]), stop: r => log.push(["stop", r]) };
      sessions.push({ s, ctx });
      ctx.setHud({ heat: [0.5], status: "hi", chips: [{ id: "a", label: "A" }] });
      return s;
    }),
  });
  registry.setEnabled("demo-plugin", true);
  let listener, bgListener, huds = [], hudAction, notes = [];
  const host = new PlayerHost({
    registry,
    setHud: (m, a) => { huds.push(m); if (a) hudAction = a; },
    observe: l => { listener = l; },
    subscribeBackground: l => { bgListener = l; return () => { bgListener = undefined; }; },
    notify: m => notes.push(m),
  });
  return { registry, host, log, sessions, huds, notes, emit: e => listener?.(e), background: () => bgListener?.(), tapHud: id => hudAction?.(id), listening: () => listener !== undefined };
}

test("a session starts before the player opens, follows its events and stops when it closes", async () => {
  const r = rig();
  const order = [];
  const ok = await r.host.play(item, false, async () => { order.push("present"); return true; });
  assert.equal(ok, true);
  assert.equal(r.sessions.length, 1);
  assert.deepEqual(JSON.parse(r.huds.find(Boolean)), { heat: [0.5], status: "hi", chips: [{ id: "a", label: "A" }] });
  assert.equal(r.listening(), true);
  r.emit({ type: "tick" });
  r.tapHud("a");
  r.background();
  assert.deepEqual(r.log, [["event", "tick"], ["hud", "a"], ["bg"]]);
  r.emit({ type: "closed" });
  await new Promise(r2 => setImmediate(r2));
  assert.deepEqual(r.log.at(-1), ["stop", "closed"]);
  assert.equal(r.huds.at(-1), "", "the strip is cleared");
  assert.equal(r.listening(), false);
  assert.equal(r.host.active, false);
});

test("the context carries the item and whether it is stored on the phone", async () => {
  const r = rig();
  await r.host.play(item, true, async () => true);
  assert.deepEqual(r.sessions[0].ctx.item, item);
  assert.equal(r.sessions[0].ctx.offline, true);
});

test("a player that does not open ends the session; a throwing present too", async () => {
  const r = rig();
  assert.equal(await r.host.play(item, false, async () => false), false);
  assert.deepEqual(r.log.at(-1), ["stop", "closed"]);
  const r2 = rig();
  await assert.rejects(r2.host.play(item, false, async () => { throw new Error("no window"); }), /no window/);
  assert.deepEqual(r2.log.at(-1), ["stop", "closed"]);
});

test("a plugin that fails or returns nothing never blocks playback", async () => {
  const failing = rig({ startPlayer: async () => { throw new Error("script server down"); } });
  assert.equal(await failing.host.play(item, false, async () => true), true);
  assert.deepEqual(failing.notes, ["script server down"]);
  assert.equal(failing.host.active, false);
  const none = rig({ startPlayer: async () => null });
  assert.equal(await none.host.play(item, false, async () => true), true);
  assert.equal(none.listening(), false, "no session: no event subscription");
});

test("a disabled plugin does not start; playing again replaces the old session", async () => {
  const r = rig();
  r.registry.setEnabled("demo-plugin", false);
  await r.host.play(item, false, async () => true);
  assert.equal(r.sessions.length, 0);
  r.registry.setEnabled("demo-plugin", true);
  await r.host.play(item, false, async () => true);
  await r.host.play({ ...item, id: "v2" }, false, async () => true);
  assert.deepEqual(r.log.filter(l => l[0] === "stop"), [["stop", "replaced"]]);
  await r.host.endAll("disabled");
  assert.deepEqual(r.log.at(-1), ["stop", "disabled"]);
});

test("a stale HUD from an older session cannot draw over the new one", async () => {
  const r = rig();
  await r.host.play(item, false, async () => true);
  const old = r.sessions[0].ctx;
  await r.host.play({ ...item, id: "v2" }, false, async () => true);
  const before = r.huds.length;
  old.setHud({ heat: [], status: "stale", chips: [] });
  assert.equal(r.huds.length, before);
});

// ---- the desktop contract ----

test("library info advertises plugin capability versions generically", () => {
  assert.equal(normalizeLibraryInfo({ totalItems: 1, funscriptVersion: 1 }).pluginCapabilities?.funscriptVersion, 1);
  assert.equal(normalizeLibraryInfo({ totalItems: 1 }).pluginCapabilities, undefined);
  assert.equal(normalizeLibraryInfo({ totalItems: 1, funscriptVersion: 0 }).pluginCapabilities, undefined);
});

test("the funscript client adapter calls the funscript routes of the contract", async () => {
  const calls = [];
  const real = globalThis.fetch;
  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), method: init?.method ?? "GET", body: init?.body, auth: init?.headers?.Authorization });
    const u = String(url);
    if (u.includes("id=missing")) return { ok: false, status: 404, json: async () => ({ error: "no funscript" }) };
    return { ok: true, status: 200, json: async () => ({ source: "manual", name: "a.funscript", libraryItemId: null, offsetMs: 40, inverted: false, axes: { main: { actions: [{ at: 0, pos: 1 }] } } }) };
  };
  try {
    const client = createFunscriptApiClient(new PhoenixClient("http://desk:41595", "tok"));
    const got = await client.get("a b");
    assert.equal(got.offsetMs, 40);
    assert.equal(calls[0].url, "http://desk:41595/api/item/funscript?id=a%20b");
    assert.equal(await client.get("missing"), null);
    await client.post({ id: "v1", libraryItemId: "f1" });
    await client.post({ id: "v1", offsetMs: 90, inverted: true });
    assert.equal(calls[2].method, "POST");
    assert.deepEqual(JSON.parse(calls[2].body), { id: "v1", libraryItemId: "f1" });
    assert.deepEqual(JSON.parse(calls[3].body), { id: "v1", offsetMs: 90, inverted: true });
    assert.equal(calls[2].url, "http://desk:41595/api/item/funscript");
    await assert.rejects(async () => { globalThis.fetch = async () => ({ ok: false, status: 500, json: async () => ({}) }); await client.get("x"); });
  } finally { globalThis.fetch = real; }
});

import { InlinePluginHost } from "../src/plugins/host.ts";

test("inline adapter replays a single current state then throttles only ticks without claiming the legacy channel",async()=>{
  const r=rig();
  const inline=new InlinePluginHost(r.registry,()=>{});
  const ev=(type,wall)=>inline.event({type,state:"playing",wall,positionMs:wall,durationMs:5000,rate:1});
  inline.start(item,false);
  ev("state",0);ev("progress",500);
  await new Promise(resolve=>setImmediate(resolve));
  assert.equal(r.sessions[0].ctx.inline,true);
  assert.equal(r.listening(),false);
  assert.equal(inline.read().status,"hi");
  ev("progress",750);ev("progress",1000);ev("seeked",1100);
  inline.action("a");inline.background();
  inline.end();inline.end();
  r.sessions[0].ctx.setHud({status:"late",chips:[],heat:[]});
  assert.equal(inline.read(),undefined);
  assert.deepEqual(r.log,[["event","state"],["event","tick"],["event","state"],["hud","a"],["bg"],["stop","closed"]]);
});

test("a disabled or replaced inline session tears down a late startup and discards its HUD",async()=>{
  let resolve, context;
  const stops=[];
  const r=rig({startPlayer:async ctx=>{context=ctx;return new Promise(done=>resolve=done);}});
  const inline=new InlinePluginHost(r.registry,()=>{});
  inline.start(item,true);
  await Promise.resolve();
  r.registry.setEnabled("demo-plugin",false);
  context.setHud({status:"stale",chips:[],heat:[]});
  resolve({stop:reason=>stops.push(reason)});
  await new Promise(done=>setImmediate(done));
  assert.deepEqual(stops,["replaced"]);
  assert.equal(inline.read(),undefined);
});
