import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

test("manifest.json is valid MV3 for Chrome/Edge/Firefox/Safari and references existing assets", () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(EXT_ROOT, "manifest.json"), "utf8"));

  assert.equal(manifest.manifest_version, 3);
  assert.equal(manifest.background.service_worker, "background.js");
  assert.deepEqual(manifest.background.scripts, ["background.js"]);
  assert.equal(manifest.background.type, "module");

  for (const perm of ["contextMenus", "storage", "activeTab", "scripting", "notifications"]) {
    assert.ok(manifest.permissions.includes(perm), `missing permission: ${perm}`);
  }

  // Chromium strips Origin from privileged GETs, including grants implicit in
  // content script matches. The local daemon needs that origin in LAN mode.
  assert.deepEqual(manifest.host_permissions ?? [], []);
  assert.deepEqual(manifest.optional_host_permissions, ["http://*/*", "https://*/*"]);
  assert.equal(manifest.minimum_chrome_version, "121");
  assert.ok(manifest.browser_specific_settings?.gecko?.id, "gecko extension id required");
  assert.equal(manifest.browser_specific_settings?.gecko?.strict_min_version, "128.0");

  // Content scripts for zero-click drag-and-drop overlay and customizable shortcuts.
  assert.ok(Array.isArray(manifest.content_scripts) && manifest.content_scripts.length >= 1);
  assert.deepEqual(manifest.content_scripts.flatMap((cs) => cs.matches), ["https://*/*"]);
  assert.deepEqual(manifest.content_scripts[0].js, ["lib/theme-tokens.js", "content.js"]);
  assert.equal(manifest.content_scripts[0].run_at, "document_idle");

  // MV3 commands: Chrome caps `suggested_key` at 4 entries per extension.
  const commands = manifest.commands || {};
  for (const name of ["save-bookmark", "batch-save", "capture-area", "capture-visible", "capture-page"]) {
    assert.ok(commands[name], `missing command: ${name}`);
  }
  const suggestedCount = Object.values(commands).filter((c) => Boolean(c.suggested_key)).length;
  assert.ok(suggestedCount <= 4, `Chrome MV3 allows at most 4 suggested_key commands, got ${suggestedCount}`);

  const referencedFiles = [
    manifest.action.default_popup,
    manifest.background.service_worker,
    ...manifest.background.scripts,
    ...manifest.content_scripts.flatMap((cs) => cs.js || []),
    ...(manifest.web_accessible_resources || []).flatMap((r) => r.resources || []),
    ...Object.values(manifest.icons),
    ...Object.values(manifest.action.default_icon),
  ];
  for (const relPath of referencedFiles) {
    assert.ok(fs.existsSync(path.join(EXT_ROOT, relPath)), `missing manifest file: ${relPath}`);
  }
});
