import assert from "node:assert/strict";
import test from "node:test";
import { PluginRegistry, validateManifest, coerceSetting } from "../src/plugins/registry.ts";
import { funscriptManifest } from "../src/plugins/funscript/plugin.ts";

const manifest = (over = {}) => ({ id: "demo", name: "Demo", description: "A demo plugin.", version: "1.0.0", capabilities: ["item-actions"], settings: [], ...over });
function make() {
  const kv = new Map(), secrets = new Map();
  const store = { getString: k => kv.get(k), set: (k, v) => kv.set(k, v), remove: k => kv.delete(k) };
  const secretStore = { getSecret: async k => secrets.get(k) ?? "", setSecret: async (k, v) => (secrets.set(k, v), true), deleteSecret: async k => (secrets.delete(k), true) };
  return { kv, secrets, registry: new PluginRegistry(store, secretStore) };
}

test("the funscript manifest is valid and the plugin starts disabled", () => {
  validateManifest(funscriptManifest);
  assert.equal(funscriptManifest.defaultEnabled, false);
  for (const c of ["player-overlay", "item-actions", "settings-panel", "background-service"]) assert.ok(funscriptManifest.capabilities.includes(c));
});

test("bad manifests are rejected with a readable reason", () => {
  assert.throws(() => validateManifest(manifest({ id: "Bad Id" })), /id must be/);
  assert.throws(() => validateManifest(manifest({ version: "1.0" })), /version/);
  assert.throws(() => validateManifest(manifest({ capabilities: ["root"] })), /unknown capability/);
  assert.throws(() => validateManifest(manifest({ settings: [{ key: "a", kind: "toggle", label: "A", default: true }, { key: "a", kind: "toggle", label: "B", default: false }] })), /duplicate setting/);
  assert.throws(() => validateManifest(manifest({ settings: [{ key: "n", kind: "number", label: "N", default: 9, min: 0, max: 5, step: 1 }] })), /out of range/);
  assert.throws(() => validateManifest(manifest({ settings: [{ key: "c", kind: "choice", label: "C", default: "z", options: [{ value: "a", label: "A" }] }] })), /not an option/);
});

test("enable state defaults off, persists, and notifies", () => {
  const { registry, kv } = make();
  registry.register({ manifest: manifest() });
  registry.register({ manifest: manifest({ id: "on", defaultEnabled: true }) });
  assert.throws(() => registry.register({ manifest: manifest() }), /already registered/);
  assert.equal(registry.isEnabled("demo"), false);
  assert.equal(registry.isEnabled("on"), true);
  assert.equal(registry.isEnabled("nope"), false);
  let notified = 0;
  const off = registry.subscribe(() => notified++);
  registry.setEnabled("demo", true);
  registry.setEnabled("demo", true);
  assert.equal(notified, 1, "no change, no notification");
  assert.deepEqual(registry.enabledWith("item-actions").map(p => p.manifest.id).sort(), ["demo", "on"]);
  assert.deepEqual(registry.enabledWith("player-overlay"), []);
  registry.setEnabled("on", false);
  assert.equal(registry.isEnabled("on"), false, "an explicit off beats defaultEnabled");
  off();
  const again = new PluginRegistry({ getString: k => kv.get(k), set: () => {}, remove: () => {} }, { getSecret: async () => "" });
  again.register({ manifest: manifest() });
  assert.equal(again.isEnabled("demo"), true, "state is read back from storage");
  kv.set("plugins/state", "{not json");
  assert.equal(again.isEnabled("demo"), false, "corrupt state falls back to the default");
});

test("settings are coerced to their type and range", () => {
  const { registry } = make();
  registry.register({ manifest: manifest({ settings: [
    { key: "on", kind: "toggle", label: "On", default: true },
    { key: "n", kind: "number", label: "N", default: 50, min: 0, max: 100, step: 10, unit: "ms" },
    { key: "c", kind: "choice", label: "C", default: "a", options: [{ value: "a", label: "A" }, { value: "b", label: "B" }] },
    { key: "t", kind: "text", label: "T", default: "x" },
    { key: "s", kind: "secret", label: "S" },
  ] }) });
  assert.deepEqual({ ...registry.settings("demo") }, { on: true, n: 50, c: "a", t: "x" }, "defaults, no secret key");
  registry.setSetting("demo", "n", 47);
  assert.equal(registry.settings("demo").n, 50);
  registry.setSetting("demo", "n", 999);
  assert.equal(registry.settings("demo").n, 100);
  registry.setSetting("demo", "c", "b");
  assert.equal(registry.settings("demo").c, "b");
  assert.equal(coerceSetting({ key: "c", kind: "choice", label: "", default: "a", options: [{ value: "a", label: "" }] }, "zzz"), "a");
  assert.throws(() => registry.setSetting("demo", "nope", 1), /Unknown setting/);
  assert.throws(() => registry.setSetting("demo", "s", "hunter2"), /secret/);
});

test("secrets go to the secret store only, never the key-value store", async () => {
  const { registry, kv, secrets } = make();
  registry.register({ manifest: manifest({ settings: [{ key: "key", kind: "secret", label: "Key" }, { key: "t", kind: "text", label: "T", default: "" }] }) });
  await registry.setSecret("demo", "key", "ABCDE12345");
  assert.equal(secrets.get("plugin.demo.key"), "ABCDE12345");
  registry.setSetting("demo", "t", "visible");
  assert.ok(![...kv.values()].some(v => v.includes("ABCDE12345")), "the secret never reaches the key-value store");
  assert.equal(await registry.hasSecret("demo", "key"), true);
  assert.equal(await registry.secretReader("demo").get("key"), "ABCDE12345");
  await assert.rejects(async () => registry.secretReader("demo").get("t"), /not a secret/);
  await registry.setSecret("demo", "key", "");
  assert.equal(await registry.hasSecret("demo", "key"), false);
});

test("the enable state can be mirrored without settings or secrets", () => {
  const a = make(), b = make();
  for (const r of [a.registry, b.registry]) r.register({ manifest: manifest() });
  a.registry.setEnabled("demo", true);
  const state = a.registry.exportState();
  assert.deepEqual(state, { version: 1, plugins: { demo: { enabled: true, version: "1.0.0" } } });
  b.registry.importState({ ...state, plugins: { ...state.plugins, unknown: { enabled: true } } });
  assert.equal(b.registry.isEnabled("demo"), true);
  b.registry.importState({ version: 2 });
  b.registry.importState(null);
  assert.equal(b.registry.isEnabled("demo"), true);
});
