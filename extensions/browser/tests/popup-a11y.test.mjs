import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import { SUPPORTED_I18N_LANGS, getMessagesForLanguage, t } from "../lib/i18n.js";
import {
  bindRadioGroup,
  bindToggleGroup,
  createViewFocusManager,
  syncDocumentLanguage,
} from "../lib/popup-a11y.js";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function createMockClassList() {
  const set = new Set();
  return {
    add: (...names) => names.forEach((n) => set.add(n)),
    remove: (...names) => names.forEach((n) => set.delete(n)),
    contains: (name) => set.has(name),
    toggle: (name, force) => {
      const next = force === undefined ? !set.has(name) : Boolean(force);
      if (next) set.add(name);
      else set.delete(name);
      return next;
    },
  };
}

function createMockElement(doc, { id = "", dataset = {} } = {}) {
  const attrs = new Map();
  const listeners = new Map();
  const children = new Set();

  const el = {
    id,
    dataset: { ...dataset },
    hidden: false,
    disabled: false,
    isConnected: true,
    classList: createMockClassList(),
    setAttribute(name, value) {
      attrs.set(name, String(value));
    },
    getAttribute(name) {
      return attrs.has(name) ? attrs.get(name) : null;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, new Set());
      listeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      listeners.get(type)?.delete(fn);
    },
    dispatchEvent(event) {
      const handlers = listeners.get(event.type);
      if (!handlers) return;
      for (const fn of [...handlers]) {
        fn(event);
      }
    },
    click() {
      el.dispatchEvent({ type: "click", preventDefault() {} });
    },
    focus() {
      if (doc) doc.activeElement = el;
    },
    appendChild(child) {
      children.add(child);
      return child;
    },
    contains(target) {
      if (target === el) return true;
      for (const child of children) {
        if (child === target || (typeof child.contains === "function" && child.contains(target))) {
          return true;
        }
      }
      return false;
    },
  };

  return el;
}

function createMockDocument() {
  const body = { tagName: "BODY" };
  return {
    body,
    activeElement: body,
    documentElement: { lang: "en" },
  };
}

function dispatchKey(el, key) {
  let prevented = false;
  el.dispatchEvent({
    type: "keydown",
    key,
    preventDefault() {
      prevented = true;
    },
  });
  return prevented;
}

test("bindRadioGroup applies role=radio, aria-checked, roving tabindex, and arrow/Home/End wrap-around navigation", () => {
  const doc = createMockDocument();
  const light = createMockElement(doc, { id: "theme-light", dataset: { themeChoice: "light" } });
  const dark = createMockElement(doc, { id: "theme-dark", dataset: { themeChoice: "dark" } });
  const system = createMockElement(doc, { id: "theme-system", dataset: { themeChoice: "system" } });
  const buttons = [light, dark, system];
  const selected = [];

  const group = bindRadioGroup({
    buttons,
    getValue: (btn) => btn.dataset.themeChoice,
    onSelect: (value) => selected.push(value),
  });

  for (const btn of buttons) {
    assert.equal(btn.getAttribute("role"), "radio");
  }

  group.sync("system");
  assert.equal(light.getAttribute("aria-checked"), "false");
  assert.equal(light.getAttribute("tabindex"), "-1");
  assert.equal(dark.getAttribute("aria-checked"), "false");
  assert.equal(dark.getAttribute("tabindex"), "-1");
  assert.equal(system.getAttribute("aria-checked"), "true");
  assert.equal(system.getAttribute("tabindex"), "0");
  assert.equal(system.classList.contains("active"), true);

  // ArrowRight wraps from last (system) to first (light)
  system.focus();
  assert.equal(dispatchKey(system, "ArrowRight"), true);
  assert.equal(doc.activeElement, light);
  assert.equal(light.getAttribute("aria-checked"), "true");
  assert.equal(light.getAttribute("tabindex"), "0");
  assert.equal(system.getAttribute("aria-checked"), "false");
  assert.equal(system.getAttribute("tabindex"), "-1");
  assert.deepEqual(selected, ["light"]);

  // ArrowDown moves to dark
  assert.equal(dispatchKey(light, "ArrowDown"), true);
  assert.equal(doc.activeElement, dark);
  assert.equal(dark.getAttribute("aria-checked"), "true");
  assert.equal(dark.getAttribute("tabindex"), "0");

  // ArrowUp moves back to light
  assert.equal(dispatchKey(dark, "ArrowUp"), true);
  assert.equal(doc.activeElement, light);

  // ArrowLeft wraps from first (light) to last (system)
  assert.equal(dispatchKey(light, "ArrowLeft"), true);
  assert.equal(doc.activeElement, system);
  assert.equal(system.getAttribute("aria-checked"), "true");

  // Home jumps to first, End jumps to last
  assert.equal(dispatchKey(system, "Home"), true);
  assert.equal(doc.activeElement, light);
  assert.equal(dispatchKey(light, "End"), true);
  assert.equal(doc.activeElement, system);

  // Unhandled key does not preventDefault or change selection
  assert.equal(dispatchKey(system, "Tab"), false);
  assert.equal(doc.activeElement, system);

  // Click selects and notifies
  dark.click();
  assert.equal(dark.getAttribute("aria-checked"), "true");
  assert.equal(dark.getAttribute("tabindex"), "0");
  assert.equal(selected.at(-1), "dark");

  // Unknown value keeps first radio tabbable so keyboard users are never trapped out
  group.sync("unknown");
  assert.equal(light.getAttribute("tabindex"), "0");
  assert.equal(light.getAttribute("aria-checked"), "false");
  assert.equal(dark.getAttribute("tabindex"), "-1");
  assert.equal(system.getAttribute("tabindex"), "-1");

  group.destroy();
  const countBefore = selected.length;
  light.click();
  assert.equal(selected.length, countBefore);
});

test("bindToggleGroup keeps aria-pressed and active class in sync across sync() and clicks", () => {
  const doc = createMockDocument();
  const allChip = createMockElement(doc, { dataset: { filter: "all" } });
  const imgChip = createMockElement(doc, { dataset: { filter: "image" } });
  const vidChip = createMockElement(doc, { dataset: { filter: "video" } });
  const selections = [];

  const group = bindToggleGroup({
    buttons: [allChip, imgChip, vidChip],
    getValue: (chip) => chip.dataset.filter,
    onSelect: (value) => selections.push(value),
  });

  group.sync("all");
  assert.equal(allChip.getAttribute("aria-pressed"), "true");
  assert.equal(imgChip.getAttribute("aria-pressed"), "false");
  assert.equal(vidChip.getAttribute("aria-pressed"), "false");
  assert.equal(allChip.classList.contains("active"), true);

  imgChip.click();
  assert.equal(allChip.getAttribute("aria-pressed"), "false");
  assert.equal(imgChip.getAttribute("aria-pressed"), "true");
  assert.equal(vidChip.getAttribute("aria-pressed"), "false");
  assert.equal(imgChip.classList.contains("active"), true);
  assert.equal(allChip.classList.contains("active"), false);
  assert.deepEqual(selections, ["image"]);

  // Rescan resets back to "all"
  group.sync("all");
  assert.equal(allChip.getAttribute("aria-pressed"), "true");
  assert.equal(imgChip.getAttribute("aria-pressed"), "false");

  group.destroy();
});

test("createViewFocusManager moves focus into sub-views and restores focus to opener on return to main", () => {
  const doc = createMockDocument();
  const mainView = createMockElement(doc, { id: "view-main" });
  const batchView = createMockElement(doc, { id: "view-batch" });
  const prefsView = createMockElement(doc, { id: "view-prefs" });
  batchView.hidden = true;
  prefsView.hidden = true;

  const statusPill = createMockElement(doc, { id: "status-pill" });
  const actSaveUrl = createMockElement(doc, { id: "act-save-url" });
  const actBatchSave = createMockElement(doc, { id: "act-batch-save" });
  const openPrefsBtn = createMockElement(doc, { id: "open-prefs-btn" });
  mainView.appendChild(statusPill);
  mainView.appendChild(actSaveUrl);
  mainView.appendChild(actBatchSave);
  mainView.appendChild(openPrefsBtn);

  const batchBackBtn = createMockElement(doc, { id: "batch-back-btn" });
  const prefsBackBtn = createMockElement(doc, { id: "prefs-back-btn" });
  batchView.appendChild(batchBackBtn);
  prefsView.appendChild(prefsBackBtn);

  const manager = createViewFocusManager({
    views: { main: mainView, batch: batchView, prefs: prefsView },
    entryTargets: { batch: batchBackBtn, prefs: prefsBackBtn },
    defaultView: "main",
    fallbackFocusTarget: actSaveUrl,
    doc,
  });

  // Scenario 1: keyboard focus on #act-batch-save -> open batch -> back to main
  actBatchSave.focus();
  manager.showView("batch");
  assert.equal(mainView.hidden, true);
  assert.equal(batchView.hidden, false);
  assert.equal(doc.activeElement, batchBackBtn);

  manager.showView("main");
  assert.equal(mainView.hidden, false);
  assert.equal(batchView.hidden, true);
  assert.equal(doc.activeElement, actBatchSave);

  // Scenario 2: explicit opener (#open-prefs-btn) even if activeElement was body -> open prefs -> back
  doc.activeElement = doc.body;
  manager.showView("prefs", { opener: openPrefsBtn });
  assert.equal(doc.activeElement, prefsBackBtn);
  manager.showView("main");
  assert.equal(doc.activeElement, openPrefsBtn);

  // Scenario 3: opener #status-pill -> open prefs -> back
  statusPill.focus();
  manager.showView("prefs");
  assert.equal(doc.activeElement, prefsBackBtn);
  manager.showView("main");
  assert.equal(doc.activeElement, statusPill);

  // Scenario 4: disconnected opener falls back cleanly instead of dropping to BODY
  openPrefsBtn.focus();
  manager.showView("prefs");
  openPrefsBtn.isConnected = false;
  manager.showView("main");
  assert.equal(doc.activeElement, actSaveUrl);
  assert.notEqual(doc.activeElement, doc.body);
});

test("syncDocumentLanguage updates document.documentElement.lang for all supported locales", () => {
  const doc = createMockDocument();
  for (const locale of SUPPORTED_I18N_LANGS) {
    const { lang } = getMessagesForLanguage(locale);
    syncDocumentLanguage(doc, lang);
    assert.equal(doc.documentElement.lang, locale);
  }
});

test("popup.html, popup.css, and i18n.js satisfy static accessibility contracts", () => {
  const html = fs.readFileSync(path.join(EXT_ROOT, "popup.html"), "utf8");
  const css = fs.readFileSync(path.join(EXT_ROOT, "popup.css"), "utf8");

  // 4 radiogroups and 10 radio buttons
  const radiogroupMatches = html.match(/role="radiogroup"/g) || [];
  assert.equal(radiogroupMatches.length, 4, "expected 4 role=radiogroup containers");
  const radioMatches = html.match(/role="radio"/g) || [];
  assert.equal(radioMatches.length, 10, "expected 10 role=radio buttons across the 4 radiogroups");

  // 3 filter chips with aria-pressed
  const chipMatches = html.match(/class="chip[^"]*"[^>]*aria-pressed="(true|false)"/g) || [];
  assert.equal(chipMatches.length, 3, "expected 3 filter chips with aria-pressed");

  // Required aria-label + data-i18n-aria-label attributes
  for (const [id, key] of [
    ["batch-new-folder-input", "batch.newFolderInputLabel"],
    ["batch-tags-input", "batch.tagsLabel"],
    ["pref-new-folder-input", "batch.newFolderInputLabel"],
    ["prefs-back-btn", "common.back"],
  ]) {
    const pattern = new RegExp(
      `id="${id}"[\\s\\S]*?aria-label="[^"]+"[\\s\\S]*?data-i18n-aria-label="${key}"`,
    );
    assert.match(html, pattern, `expected ${id} to have aria-label and data-i18n-aria-label="${key}"`);
    for (const lang of SUPPORTED_I18N_LANGS) {
      const value = t(lang, key);
      assert.ok(value && value !== key, `expected localized value for ${key} in ${lang}`);
    }
  }

  // popup.css must not suppress focus outlines and must include shared :focus-visible outline
  assert.equal(/outline\s*:\s*none\b/.test(css), false, "popup.css must not contain outline: none");
  assert.match(css, /:focus-visible[\s\S]*?outline:\s*2px solid var\(--accent-text\)/);
  assert.match(css, /:focus-visible[\s\S]*?outline-offset:\s*2px/);

  // L2 & M3: popup.js renders truncated folder hint and clears folder filter when creating a new folder.
  const popupJs = fs.readFileSync(path.join(EXT_ROOT, "popup.js"), "utf8");
  assert.match(popupJs, /folder\.truncatedHint/);
  assert.match(
    popupJs,
    /async function createInlineFolder[\s\S]*?batchFolderQuery = ""[\s\S]*?populateFolderSelect\(selectEl,\s*state\.folders,\s*createdId,\s*""\)/,
  );
});
