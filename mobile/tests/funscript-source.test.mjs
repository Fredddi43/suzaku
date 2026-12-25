import assert from "node:assert/strict";
import test from "node:test";
import { keepScriptOffline, loadScript, normalizeServerFunscript, removeCachedScript, updateCachedTuning } from "../src/plugins/funscript/source.ts";

const body = (over = {}) => ({ source: "sidecar", name: "clip.funscript", libraryItemId: null, offsetMs: 120, inverted: true, axes: { main: { actions: [{ at: 0, pos: 0 }, { at: 800, pos: 100 }] }, roll: { actions: [{ at: 0, pos: 1 }] } }, ...over });
function cache() {
  const files = new Map();
  return { files, read: async k => files.get(k) ?? null, write: async (k, t) => void files.set(k, t), remove: async k => void files.delete(k) };
}
const api = reply => ({ get: async () => { if (reply instanceof Error) throw reply; return reply; }, post: async () => reply });

test("the contract body normalises, with or without the envelope", () => {
  assert.equal(normalizeServerFunscript(body()).offsetMs, 120);
  assert.equal(normalizeServerFunscript({ status: "success", data: body({ name: "w.funscript" }) }).name, "w.funscript");
  const odd = normalizeServerFunscript({ source: "weird", offsetMs: "x", axes: 5 });
  assert.deepEqual({ source: odd.source, offsetMs: odd.offsetMs, inverted: odd.inverted, axes: odd.axes }, { source: "sidecar", offsetMs: 0, inverted: false, axes: {} });
});

test("a resolved script loads with its offset and invert, main axis only", async () => {
  const c = cache();
  const loaded = await loadScript(api(normalizeServerFunscript(body())), c, "item/1", false);
  assert.equal(loaded.script.durationMs, 800);
  assert.deepEqual(loaded.tuning, { offsetMs: 120, inverted: true });
  assert.equal(loaded.fromCache, false);
  assert.equal(c.files.size, 0, "not stored unless the video is stored");
});

test("a stored video keeps the script offline, slimmed to the main axis, and falls back to it", async () => {
  const c = cache();
  await loadScript(api(normalizeServerFunscript(body())), c, "item/1", true);
  const [[key, text]] = [...c.files];
  assert.equal(key, "funscripts/item_1.json");
  assert.deepEqual(Object.keys(JSON.parse(text).axes), ["main"]);
  const offline = await loadScript(api(new Error("network")), c, "item/1", true);
  assert.equal(offline.fromCache, true);
  assert.equal(offline.source, "cache");
  assert.equal(offline.script.durationMs, 800);
  assert.equal(await loadScript(null, c, "item/1", true).then(l => l.fromCache), true, "no server at all");
  assert.equal(await loadScript(api(new Error("x")), c, "other", true), null);
});

test("a 404 means no script and drops a stale offline copy", async () => {
  const c = cache();
  c.files.set("funscripts/v1.json", JSON.stringify(body()));
  assert.equal(await loadScript(api(null), c, "v1", true), null);
  assert.equal(c.files.size, 0);
});

test("pinning keeps the script; unreachable or missing is silent", async () => {
  const c = cache();
  assert.equal(await keepScriptOffline(api(normalizeServerFunscript(body())), c, "v2"), true);
  assert.equal(c.files.size, 1);
  assert.equal(await keepScriptOffline(api(null), c, "v3"), false);
  assert.equal(await keepScriptOffline(api(new Error("down")), c, "v4"), false);
  await removeCachedScript(c, "v2");
  assert.equal(c.files.size, 0);
});

test("offset and invert edits made offline update the stored copy", async () => {
  const c = cache();
  await keepScriptOffline(api(normalizeServerFunscript(body())), c, "v5");
  await updateCachedTuning(c, "v5", { offsetMs: -40, inverted: false });
  assert.deepEqual((await loadScript(null, c, "v5", true)).tuning, { offsetMs: -40, inverted: false });
  await updateCachedTuning(c, "missing", { offsetMs: 1, inverted: false });
});

test("a script without a main axis is an error, not a crash", async () => {
  await assert.rejects(loadScript(api(normalizeServerFunscript(body({ axes: { roll: { actions: [{ at: 0, pos: 1 }] } } }))), cache(), "v6", false), /no main axis/);
});
