import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const CONTENT_JS_PATH = path.join(EXT_ROOT, "content.js");
const contentSource = fs.readFileSync(CONTENT_JS_PATH, "utf8");

test("content.js parses cleanly and keeps closed Shadow DOM isolation", () => {
  assert.doesNotThrow(() => new vm.Script(contentSource, { filename: "content.js" }));
  assert.match(contentSource, /attachShadow\(\{\s*mode:\s*"closed"\s*\}\)/);
});

test("SHADOW_CSS removes outline: none and defines :focus-visible outline", () => {
  assert.doesNotMatch(contentSource, /outline\s*:\s*none\s*;/);
  assert.match(
    contentSource,
    /:focus-visible\s*\{[^}]*outline:\s*2px solid var\(--accent-text\);[^}]*outline-offset:\s*2px;/,
  );
});

test("content.js defines shared Shadow DOM dialog controller with ARIA, focus trap, and focus restore", () => {
  assert.match(contentSource, /function openOverlayDialog\(/);
  assert.match(contentSource, /dialogEl\.setAttribute\("role",\s*"dialog"\)/);
  assert.match(contentSource, /dialogEl\.setAttribute\("aria-modal",\s*"true"\)/);
  assert.match(contentSource, /dialogEl\.setAttribute\("aria-labelledby",\s*labelledById\)/);
  assert.match(contentSource, /shadowRoot\.activeElement/);
  assert.match(contentSource, /safeFocus\(savedPreviousFocus\)/);
  // Global Escape handler delegates to activeDialog instead of ad-hoc modalLayer.replaceChildren().
  assert.match(contentSource, /if\s*\(activeDialog\)\s*\{\s*e\.preventDefault\(\);\s*activeDialog\.close\(\);/);
});

test("ensureShadowHost mounts persistent polite and assertive toast live regions", () => {
  assert.match(contentSource, /politeToastLayer\.setAttribute\("role",\s*"status"\)/);
  assert.match(contentSource, /politeToastLayer\.setAttribute\("aria-live",\s*"polite"\)/);
  assert.match(contentSource, /politeToastLayer\.setAttribute\("aria-atomic",\s*"true"\)/);
  assert.match(contentSource, /assertiveToastLayer\.setAttribute\("role",\s*"alert"\)/);
  assert.match(contentSource, /assertiveToastLayer\.setAttribute\("aria-live",\s*"assertive"\)/);
  assert.match(contentSource, /assertiveToastLayer\.setAttribute\("aria-atomic",\s*"true"\)/);
  assert.match(
    contentSource,
    /const targetRegion = tone === "error" \? assertiveToastLayer : politeToastLayer;/,
  );
});

test("overlay controls expose accessible names, labels, and pressed/expanded states", () => {
  // Save modal folder select label association
  assert.match(contentSource, /folderLbl\.htmlFor = "sz-save-folder-select"/);
  assert.match(contentSource, /folderSelect\.id = "sz-save-folder-select"/);
  // Save modal + New toggle and input
  assert.match(contentSource, /newFolderToggle\.setAttribute\("aria-controls",\s*createRow\.id\)/);
  assert.match(contentSource, /newFolderToggle\.setAttribute\("aria-expanded"/);
  assert.match(contentSource, /newFolderInput\.setAttribute\("aria-label"/);
  // Save modal star rating buttons
  assert.match(contentSource, /sb\.setAttribute\("aria-label",\s*label\)/);
  assert.match(contentSource, /btn\.setAttribute\("aria-pressed",\s*String\(idx \+ 1 === rating\)\)/);
  // Batch modal filter chips and tagsInput
  assert.match(contentSource, /chip\.setAttribute\("aria-pressed"/);
  assert.match(contentSource, /tagsInput\.setAttribute\("aria-label"/);
  // Drag overlay folder targets use native buttons and searchInput has aria-label
  assert.match(contentSource, /const el = document\.createElement\("button"\);\s*el\.type = "button";/);
  assert.match(contentSource, /searchInput\.setAttribute\("aria-label"/);
});

test("startAreaCapture provides keyboard, single-pointer two-click, and toolbar alternatives", () => {
  assert.match(contentSource, /captureBtn\.textContent = msg\("capture\.confirm",\s*"Capture"\)/);
  assert.match(contentSource, /fullViewportBtn\.textContent = msg\("capture\.fullViewport",\s*"Full viewport"\)/);
  assert.match(contentSource, /twoClickBtn\.textContent = msg\("capture\.twoClickMode",\s*"Two-click mode"\)/);
  assert.match(contentSource, /twoClickBtn\.setAttribute\("aria-pressed"/);
  assert.match(contentSource, /e\.key === "ArrowLeft"/);
  assert.match(contentSource, /e\.key === "ArrowRight"/);
  assert.match(contentSource, /e\.key === "ArrowUp"/);
  assert.match(contentSource, /e\.key === "ArrowDown"/);
  assert.match(contentSource, /liveStatus\.setAttribute\("role",\s*"status"\)/);
  assert.match(contentSource, /liveStatus\.setAttribute\("aria-live",\s*"polite"\)/);
});

test("content.js guards canvas capture size/data:, uses chunked yielding fixed/sticky scan, and cleans up modal batch state (H2, L5, L6, N2)", () => {
  const encodeFn = contentSource.match(/function encodeCanvasWithFormat[\s\S]*?\n  \}/);
  assert.ok(encodeFn, "expected encodeCanvasWithFormat in content.js");
  assert.match(encodeFn[0], /MAX_CANVAS_DATA_URL_LEN/);
  assert.match(encodeFn[0], /startsWith\("data:image\/"\)/);
  assert.match(encodeFn[0], /image\/jpeg/);

  const fixedFn = contentSource.match(/async function findFixedOrStickyElements[\s\S]*?\n  \}/);
  assert.ok(fixedFn, "expected async findFixedOrStickyElements in content.js");
  assert.match(fixedFn[0], /setTimeout\(r,\s*0\)/);
  assert.match(fixedFn[0], /el\.shadowRoot/);
  assert.match(fixedFn[0], /style\.position === "fixed" \|\| style\.position === "sticky"/);

  // L5: closing in-page batch modal aborts active batch and guards progress cleanup by batchId.
  assert.match(contentSource, /onClose:\s*\(\)\s*=>\s*\{[\s\S]*?suzaku:cancel-batch-save/);
  assert.match(contentSource, /activeInPageBatchProgress\?\.batchId === myBatchId/);

  // N2: single-save modal must not reference batchSaving or activeBatchId.
  const saveModalFn = contentSource.match(/async function openAskWhereToSaveModal[\s\S]*?\n  \}\n\n  \/\/ ---------- In-Page Batch Save Modal/);
  assert.ok(saveModalFn, "expected openAskWhereToSaveModal in content.js");
  assert.doesNotMatch(saveModalFn[0], /batchSaving|activeBatchId/);
});
