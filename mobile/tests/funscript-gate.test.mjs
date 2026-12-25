import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import test from "node:test";
import funscriptGatePlugin, { isFunscriptEnabled } from "../scripts/funscript-gate.mjs";
import { registerBuiltInPlugins } from "../src/plugins/builtin.ts";
import { FUNSCRIPT_CATALOGS } from "../src/plugins/funscript/text.ts";
import { CATALOGS, PLURAL_SEPARATOR, SUPPORTED_LOCALES } from "../src/i18n/core.ts";
import { PluginRegistry } from "../src/plugins/registry.ts";

const MOBILE_ROOT = resolve(new URL("..", import.meta.url).pathname);

function makeRegistry() {
  const kv = new Map();
  const secrets = new Map();
  return new PluginRegistry(
    {
      getString: k => kv.get(k),
      set: (k, v) => kv.set(k, v),
      remove: k => kv.delete(k),
    },
    {
      getSecret: async k => secrets.get(k) ?? "",
      setSecret: async (k, v) => { secrets.set(k, v); return true; },
      deleteSecret: async k => { secrets.delete(k); return true; },
    },
  );
}

test("default / App Store built-in plugin list excludes funscript", async () => {
  const registry = makeRegistry();
  const handle = registerBuiltInPlugins(registry);
  assert.deepEqual(registry.list(), []);
  assert.equal(registry.get("funscript"), undefined);
  assert.doesNotMatch(handle.searchTerms, /funscript|handy|intiface|buttplug/i);
  handle.setSession({ client: null, capabilities: { funscriptVersion: 1 } });
  await handle.onItemReleased("v1");
});

test("funscript compile-time gate defaults off and blocks accidental imports when disabled", () => {
  assert.equal(isFunscriptEnabled({}), false);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "" }), false);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "0" }), false);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "false" }), false);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "1" }), true);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "true" }), true);
  assert.equal(isFunscriptEnabled({ SUZAKU_INCLUDE_FUNSCRIPT: "YES" }), true);

  const prev = process.env.SUZAKU_INCLUDE_FUNSCRIPT;
  try {
    delete process.env.SUZAKU_INCLUDE_FUNSCRIPT;
    const disabledPlugin = funscriptGatePlugin({ root: MOBILE_ROOT, platform: "ios", mode: "production" });
    const indexImporter = resolve(MOBILE_ROOT, "src/plugins/index.ts");
    assert.equal(disabledPlugin.resolveId("./builtin.ts", indexImporter), null);
    assert.throws(
      () => disabledPlugin.resolveId("./funscript/plugin.ts", indexImporter),
      /Blocked import/,
    );
    assert.throws(
      () => disabledPlugin.resolveId("./builtin.funscript.ts", indexImporter),
      /Blocked import/,
    );

    process.env.SUZAKU_INCLUDE_FUNSCRIPT = "1";
    const enabledPlugin = funscriptGatePlugin({ root: MOBILE_ROOT, platform: "android", mode: "production" });
    assert.equal(
      enabledPlugin.resolveId("./builtin.ts", indexImporter),
      resolve(MOBILE_ROOT, "src/plugins/builtin.funscript.ts"),
    );
  } finally {
    if (prev === undefined) delete process.env.SUZAKU_INCLUDE_FUNSCRIPT;
    else process.env.SUZAKU_INCLUDE_FUNSCRIPT = prev;
  }
});

test("default app and plugin-host sources have no funscript/Handy/Intiface strings and PluginsPanel renders an empty state", () => {
  const defaultFiles = [
    "src/plugins/index.ts",
    "src/plugins/registry.ts",
    "src/plugins/host.ts",
    "src/ui/api.ts",
    "src/ui/protocol.ts",
    "src/ui/store.tsx",
    "src/ui/offline.ts",
    "src/ui/screens/ServerScreen.tsx",
    "src/ui/screens/PluginsPanel.tsx",
    "src/ui/screens/ViewerScreen.tsx",
  ];
  for (const rel of defaultFiles) {
    const text = readFileSync(resolve(MOBILE_ROOT, rel), "utf8");
    assert.doesNotMatch(
      text,
      /funscript|handyfeeling|\bhandy\b|intiface|buttplug/i,
      `${rel} must not reference funscript/Handy/Intiface in default builds`,
    );
  }

  const panel = readFileSync(resolve(MOBILE_ROOT, "src/ui/screens/PluginsPanel.tsx"), "utf8");
  assert.match(panel, /list\.length === 0/);
  assert.match(panel, /t\("plugin\.none_built_in"\)/);
});

test("funscript texts live in their own catalogs, in every language, and stay out of the ones every build ships", () => {
  const placeholders = text => [...text.matchAll(/\{([a-zA-Z0-9_]+)\}/g)].map(m => m[1]).sort();
  const keys = Object.keys(FUNSCRIPT_CATALOGS.en).sort();
  for (const locale of SUPPORTED_LOCALES) {
    assert.doesNotMatch(JSON.stringify(CATALOGS[locale]), /funscript|\bhandy\b|intiface|buttplug/i, `shared ${locale} catalog`);
    const own = FUNSCRIPT_CATALOGS[locale];
    assert.deepEqual(Object.keys(own).sort(), keys, `${locale} keys`);
    for (const key of keys) {
      assert.ok(own[key].trim() && !own[key].includes(PLURAL_SEPARATOR), `${locale} ${key}`);
      assert.deepEqual(placeholders(own[key]), placeholders(FUNSCRIPT_CATALOGS.en[key]), `${locale} ${key}`);
    }
  }
});
