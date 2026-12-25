// Regression guard: NitroUI 0.7.0 packages (nitro-ui-renderer, nitro-ui-glass,
// nitro-ui-navigation, nitro-ui-harness) pin `"react": "19.3.0"` as a direct
// dependency rather than a peerDependency. If mobile/package.json declares a
// different react version, Bun installs two copies of react and the Hermes
// bundle crashes at launch (`Cannot read property 'useMemoCache' of null`).

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import test from "node:test";

const MOBILE_PKG_URL = new URL("../package.json", import.meta.url);
const BUN_LOCK_URL = new URL("../bun.lock", import.meta.url);
const RENDERER_PKG_URL = new URL("../node_modules/nitro-ui-renderer/package.json", import.meta.url);

/**
 * Parses Bun's JSONC text lockfile (`bun.lock`, which allows trailing commas)
 * without touching string literals.
 */
function parseBunLock(source) {
  let out = "";
  let inString = false;
  let escaped = false;

  for (let i = 0; i < source.length; i += 1) {
    const ch = source[i];
    if (inString) {
      out += ch;
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inString = false;
      }
      continue;
    }

    if (ch === '"') {
      inString = true;
      out += ch;
      continue;
    }

    if (ch === ",") {
      let j = i + 1;
      while (j < source.length && /\s/.test(source[j])) {
        j += 1;
      }
      if (source[j] === "}" || source[j] === "]") {
        continue;
      }
    }

    out += ch;
  }

  return JSON.parse(out);
}

/**
 * Extracts package name and version from a bun.lock package spec such as
 * `"react@19.3.0"` or `"@types/react@19.3.4"`.
 */
function splitPackageSpec(spec) {
  const at = spec.lastIndexOf("@");
  assert.ok(at > 0, `Unexpected package spec in bun.lock: ${spec}`);
  return {
    name: spec.slice(0, at),
    version: spec.slice(at + 1),
  };
}

/**
 * Groups all entries in bun.lock's `packages` map by resolved package name.
 */
function collectResolvedPackages(lock) {
  const byName = new Map();
  for (const [key, entry] of Object.entries(lock.packages ?? {})) {
    if (!Array.isArray(entry) || typeof entry[0] !== "string") {
      continue;
    }
    const { name, version } = splitPackageSpec(entry[0]);
    const list = byName.get(name) ?? [];
    list.push({ key, version });
    byName.set(name, list);
  }
  return byName;
}

test("mobile/bun.lock resolves strictly one react version and matches nitro-ui-renderer", () => {
  const mobilePkg = JSON.parse(readFileSync(MOBILE_PKG_URL, "utf8"));
  const declaredReact = mobilePkg.dependencies?.react;
  assert.equal(
    typeof declaredReact,
    "string",
    "mobile/package.json must declare dependencies.react",
  );

  const lock = parseBunLock(readFileSync(BUN_LOCK_URL, "utf8"));
  const byName = collectResolvedPackages(lock);

  const reactEntries = byName.get("react") ?? [];
  assert.equal(
    reactEntries.length,
    1,
    `Expected strictly 1 react entry in mobile/bun.lock, found ${reactEntries.length}: ${JSON.stringify(reactEntries)}`,
  );
  assert.equal(
    reactEntries[0].key,
    "react",
    `Expected top-level "react" entry in mobile/bun.lock, found "${reactEntries[0].key}"`,
  );
  assert.equal(
    reactEntries[0].version,
    declaredReact,
    `mobile/bun.lock react@${reactEntries[0].version} does not match mobile/package.json react@${declaredReact}`,
  );

  // Verify every NitroUI package in bun.lock that directly depends on react pins the same version.
  for (const [key, entry] of Object.entries(lock.packages ?? {})) {
    if (!key.startsWith("nitro-ui-") || !Array.isArray(entry)) {
      continue;
    }
    const meta = entry[2];
    const pinnedReact = meta?.dependencies?.react;
    if (typeof pinnedReact === "string") {
      assert.equal(
        declaredReact,
        pinnedReact,
        `mobile/package.json react@${declaredReact} must match ${key}'s pinned react@${pinnedReact}`,
      );
    }
  }

  // When node_modules is installed, verify against the installed nitro-ui-renderer manifest too.
  if (existsSync(RENDERER_PKG_URL)) {
    const rendererPkg = JSON.parse(readFileSync(RENDERER_PKG_URL, "utf8"));
    const rendererReact = rendererPkg.dependencies?.react;
    if (typeof rendererReact === "string") {
      assert.equal(
        declaredReact,
        rendererReact,
        `mobile/package.json react@${declaredReact} must match node_modules/nitro-ui-renderer react@${rendererReact}`,
      );
    }
  }
});

test("mobile/bun.lock has no duplicate singleton runtime packages", () => {
  const lock = parseBunLock(readFileSync(BUN_LOCK_URL, "utf8"));
  const byName = collectResolvedPackages(lock);

  const singletons = [
    "react",
    "react-reconciler",
    "nitro-core",
    "nitro-ui-core",
    "nitro-ui-glass",
    "nitro-ui-navigation",
    "nitro-ui-renderer",
    "nitro-ui-runtime",
  ];

  for (const pkg of singletons) {
    const entries = byName.get(pkg) ?? [];
    assert.equal(
      entries.length,
      1,
      `Expected strictly 1 "${pkg}" entry in mobile/bun.lock, found ${entries.length}: ${JSON.stringify(entries)}`,
    );
  }
});
