import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

import { SUPPORTED_I18N_LANGS, getRawMessagesForLanguage } from "../lib/i18n.js";
import {
  createContextMenuItem,
  getShortcutCapabilities,
  openShortcutsPage,
  removeAllContextMenus,
  resetBrowserCommand,
  sendRuntimeMessage,
  toWebExtCommandShortcut,
  updateBrowserCommand,
} from "../lib/webext.js";

const EXT_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

test("removeAllContextMenus and createContextMenuItem handle callback-only Chrome 121-122 APIs and consume lastError", async () => {
  const events = [];
  let lastErrorReads = 0;
  const runtime = {
    get lastError() {
      lastErrorReads += 1;
      return { message: "Cannot create item with duplicate id" };
    },
  };
  const chromeMenus = {
    removeAll(callback) {
      events.push("removeAll:start");
      assert.equal(typeof callback, "function", "callback must be passed on chrome.*");
      setTimeout(() => {
        events.push("removeAll:done");
        callback();
      }, 5);
      // Chrome 121-122 returns undefined in callback mode.
      return undefined;
    },
    create(def, callback) {
      events.push(`create:${def.id}`);
      assert.equal(typeof callback, "function", "callback must be passed to consume lastError");
      setTimeout(() => callback(), 5);
      return def.id;
    },
  };

  await removeAllContextMenus(chromeMenus, runtime);
  await createContextMenuItem({ id: "suzaku-save-image", title: "Save" }, chromeMenus, runtime);

  assert.deepEqual(events, ["removeAll:start", "removeAll:done", "create:suzaku-save-image"]);
  assert.equal(lastErrorReads, 2, "runtime.lastError must be read in both callbacks");
});

test("removeAllContextMenus and createContextMenuItem handle Promise-only browser.* APIs", async () => {
  const events = [];
  const browserMenus = {
    removeAll(...args) {
      assert.equal(args.length, 0, "browser.* removeAll must be called with 0 arguments");
      events.push("removeAll");
      return Promise.resolve();
    },
    create(def, ...rest) {
      assert.equal(rest.length, 0, "browser.* create must be called with 1 argument");
      events.push(`create:${def.id}`);
      return Promise.resolve();
    },
  };

  const prevBrowser = globalThis.browser;
  globalThis.browser = { contextMenus: browserMenus };
  try {
    await removeAllContextMenus(browserMenus, {});
    await createContextMenuItem({ id: "suzaku-save-video", title: "Save Video" }, browserMenus, {});
  } finally {
    if (prevBrowser === undefined) {
      delete globalThis.browser;
    } else {
      globalThis.browser = prevBrowser;
    }
  }

  assert.deepEqual(events, ["removeAll", "create:suzaku-save-video"]);
});

test("sendRuntimeMessage calls Promise-only browser.runtime.sendMessage with exactly 1 argument", async () => {
  const receivedArgs = [];
  const browserRuntime = {
    sendMessage(...args) {
      receivedArgs.push(args);
      if (args.length !== 1) {
        throw new TypeError("Incorrect argument types for runtime.sendMessage.");
      }
      if (args[0].type === "suzaku:fail") {
        return Promise.reject(new Error("Background worker asleep"));
      }
      if (args[0].type === "suzaku:empty") {
        return Promise.resolve(undefined);
      }
      return Promise.resolve({ ok: true, echo: args[0].type });
    },
  };

  const prevBrowser = globalThis.browser;
  globalThis.browser = { runtime: browserRuntime };
  try {
    const okRes = await sendRuntimeMessage({ type: "suzaku:check-connection" }, browserRuntime);
    assert.deepEqual(okRes, { ok: true, echo: "suzaku:check-connection" });

    const failRes = await sendRuntimeMessage({ type: "suzaku:fail" }, browserRuntime);
    assert.equal(failRes.ok, false);
    assert.match(failRes.error, /Background worker asleep/);

    const emptyRes = await sendRuntimeMessage({ type: "suzaku:empty" }, browserRuntime);
    assert.equal(emptyRes.ok, false);
  } finally {
    if (prevBrowser === undefined) {
      delete globalThis.browser;
    } else {
      globalThis.browser = prevBrowser;
    }
  }

  assert.equal(receivedArgs.length, 3);
  for (const args of receivedArgs) {
    assert.equal(args.length, 1, "browser.runtime.sendMessage must receive exactly 1 argument");
  }
});

test("sendRuntimeMessage handles callback-only chrome.runtime.sendMessage and consumes lastError", async () => {
  let lastErrorReads = 0;
  const chromeRuntime = {
    get lastError() {
      lastErrorReads += 1;
      return { message: "Could not establish connection." };
    },
    sendMessage(message, callback) {
      assert.equal(typeof callback, "function", "chrome.runtime.sendMessage must pass callback");
      setTimeout(() => {
        if (message.type === "suzaku:ok") {
          callback({ ok: true, data: 42 });
        } else {
          callback(undefined);
        }
      }, 5);
      return undefined;
    },
  };

  const okRes = await sendRuntimeMessage({ type: "suzaku:ok" }, chromeRuntime);
  assert.deepEqual(okRes, { ok: true, data: 42 });

  const errRes = await sendRuntimeMessage({ type: "suzaku:err" }, chromeRuntime);
  assert.equal(errRes.ok, false);
  assert.equal(errRes.error, "Could not establish connection.");
  assert.equal(lastErrorReads, 2, "runtime.lastError must be consumed in every callback");
});

test("content.js sendRuntime passes exactly 1 argument on Promise-only globalThis.browser.runtime", async () => {
  const sentCalls = [];
  const browserRuntime = {
    getURL: (p) => `moz-extension://test/${p}`,
    onMessage: { addListener() {} },
    sendMessage(...args) {
      sentCalls.push(args);
      if (args.length !== 1) {
        throw new TypeError("browser.runtime.sendMessage must not receive a callback");
      }
      return Promise.resolve({
        ok: true,
        lang: "en",
        messages: {},
        settings: {},
        browserCommands: {},
      });
    },
  };

  const listeners = [];
  const noop = () => {};
  const sandbox = {
    console,
    setTimeout,
    clearTimeout,
    Promise,
    Object,
    Array,
    Set,
    Map,
    URL,
    Date,
    Math,
    Number,
    String,
    Boolean,
    RegExp,
    JSON,
    navigator: { userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:128.0) Gecko/20100101 Firefox/128.0" },
    window: {
      addEventListener: (type, fn) => listeners.push({ type, fn }),
      removeEventListener: noop,
      matchMedia: () => ({ matches: false, addEventListener: noop }),
      devicePixelRatio: 1,
      location: { href: "https://example.com/" },
    },
    document: {
      addEventListener: (type, fn) => listeners.push({ type, fn }),
      removeEventListener: noop,
      documentElement: {},
      body: {},
      title: "Example",
    },
    browser: {
      runtime: browserRuntime,
      storage: { onChanged: { addListener: noop } },
    },
  };
  sandbox.globalThis = sandbox;
  sandbox.self = sandbox;

  const contentSource = fs.readFileSync(path.join(EXT_ROOT, "content.js"), "utf8");
  vm.runInNewContext(contentSource, sandbox, { filename: "content.js" });

  // Allow microtasks from initial suzaku:get-i18n RPC to settle.
  await new Promise((resolve) => setTimeout(resolve, 10));

  assert.ok(sentCalls.length >= 1, "content.js should issue at least the initial suzaku:get-i18n RPC");
  for (const args of sentCalls) {
    assert.equal(args.length, 1, "content.js must pass exactly 1 argument to browser.runtime.sendMessage");
  }
  assert.equal(sentCalls[0][0].type, "suzaku:get-i18n");
});

test("getShortcutCapabilities and openShortcutsPage distinguish Chromium, Firefox, and Safari", async () => {
  // Chromium
  const chromeCreated = [];
  const chromeTabs = {
    async create(opts) {
      chromeCreated.push(opts);
      return { id: 1 };
    },
  };
  const chromeUa =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
  const chromeCaps = getShortcutCapabilities({
    commands: { getAll: async () => [] },
    tabs: chromeTabs,
    userAgent: chromeUa,
  });
  assert.equal(chromeCaps.browser, "chromium");
  assert.equal(chromeCaps.mode, "page");
  assert.equal(chromeCaps.canOpenShortcutsPage, true);
  assert.equal(chromeCaps.canUpdateCommands, false);
  assert.equal(chromeCaps.shortcutsUrl, "chrome://extensions/shortcuts");

  const chromeOpened = await openShortcutsPage({
    commands: { getAll: async () => [] },
    tabs: chromeTabs,
    userAgent: chromeUa,
  });
  assert.equal(chromeOpened, true);
  assert.deepEqual(chromeCreated, [{ url: "chrome://extensions/shortcuts" }]);

  // Firefox
  let firefoxTabsCalled = false;
  const firefoxTabs = {
    async create() {
      firefoxTabsCalled = true;
      throw new Error("about:addons is forbidden");
    },
  };
  const firefoxCommands = {
    getAll: async () => [],
    update: async () => {},
    reset: async () => {},
  };
  const firefoxUa =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:128.0) Gecko/20100101 Firefox/128.0";
  const firefoxCaps = getShortcutCapabilities({
    commands: firefoxCommands,
    tabs: firefoxTabs,
    userAgent: firefoxUa,
  });
  assert.equal(firefoxCaps.browser, "firefox");
  assert.equal(firefoxCaps.mode, "inline");
  assert.equal(firefoxCaps.canOpenShortcutsPage, false);
  assert.equal(firefoxCaps.canUpdateCommands, true);
  assert.equal(firefoxCaps.canResetCommands, true);
  assert.equal(firefoxCaps.shortcutsUrl, null);

  const firefoxOpened = await openShortcutsPage({
    commands: firefoxCommands,
    tabs: firefoxTabs,
    userAgent: firefoxUa,
  });
  assert.equal(firefoxOpened, false);
  assert.equal(firefoxTabsCalled, false, "openShortcutsPage must never call tabs.create on Firefox");

  // Safari (macOS and iOS)
  let safariTabsCalled = false;
  const safariTabs = {
    async create() {
      safariTabsCalled = true;
    },
  };
  const safariUa =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
  const safariCaps = getShortcutCapabilities({
    commands: { getAll: async () => [] },
    tabs: safariTabs,
    userAgent: safariUa,
  });
  assert.equal(safariCaps.browser, "safari");
  assert.equal(safariCaps.mode, "manual");
  assert.equal(safariCaps.canOpenShortcutsPage, false);
  assert.equal(safariCaps.canUpdateCommands, false);
  assert.equal(safariCaps.shortcutsUrl, null);

  const safariOpened = await openShortcutsPage({
    commands: { getAll: async () => [] },
    tabs: safariTabs,
    userAgent: safariUa,
  });
  assert.equal(safariOpened, false);
  assert.equal(safariTabsCalled, false, "openShortcutsPage must never call tabs.create on Safari");
});

test("updateBrowserCommand and resetBrowserCommand support Firefox commands.update/reset and format shortcuts", async () => {
  assert.equal(toWebExtCommandShortcut("Meta+Shift+2"), "Command+Shift+2");
  assert.equal(toWebExtCommandShortcut("Alt+ArrowUp"), "Alt+Up");
  assert.equal(toWebExtCommandShortcut("Ctrl+Shift+S", "Win32"), "Ctrl+Shift+S");
  assert.equal(toWebExtCommandShortcut("Ctrl+Shift+S", "MacIntel"), "MacCtrl+Shift+S");

  const updated = [];
  const resetCalls = [];
  const firefoxCommands = {
    async update(details) {
      if (details.shortcut === "Shift+A") {
        throw new Error("Invalid shortcut");
      }
      updated.push(details);
    },
    async reset(name) {
      resetCalls.push(name);
    },
  };

  const okUpdate = await updateBrowserCommand("capture-area", "Meta+Shift+2", {
    commands: firefoxCommands,
  });
  assert.deepEqual(okUpdate, { ok: true });
  assert.deepEqual(updated, [{ name: "capture-area", shortcut: "Command+Shift+2" }]);

  const badUpdate = await updateBrowserCommand("capture-area", "Shift+A", {
    commands: firefoxCommands,
  });
  assert.equal(badUpdate.ok, false);
  assert.match(badUpdate.error, /Invalid shortcut/);

  const okReset = await resetBrowserCommand("capture-area", { commands: firefoxCommands });
  assert.deepEqual(okReset, { ok: true });
  assert.deepEqual(resetCalls, ["capture-area"]);

  const unsupportedUpdate = await updateBrowserCommand("capture-area", "Alt+2", {
    commands: { getAll: async () => [] },
  });
  assert.equal(unsupportedUpdate.ok, false);

  const unsupportedReset = await resetBrowserCommand("capture-area", {
    commands: { getAll: async () => [] },
  });
  assert.equal(unsupportedReset.ok, false);
});

test("i18n includes shortcut guidance and error strings for all supported languages", () => {
  const requiredKeys = [
    "prefs.shortcutsBrowserHint",
    "prefs.shortcutsFirefoxHint",
    "prefs.shortcutsSafariGuide",
    "prefs.shortcutsOpenFailed",
    "prefs.shortcutUpdateFailed",
    "prefs.shortcutResetFailed",
    "prefs.shortcutPressKeys",
    "prefs.shortcutNotSet",
    "prefs.shortcutEditInlineTitle",
    "prefs.shortcutOpenBrowserTitle",
    "prefs.shortcutSafariTitle",
  ];

  for (const lang of SUPPORTED_I18N_LANGS) {
    const messages = getRawMessagesForLanguage(lang);
    for (const key of requiredKeys) {
      assert.equal(
        typeof messages[key],
        "string",
        `Missing i18n key ${key} for language ${lang}`,
      );
      assert.ok(messages[key].trim().length > 0, `Empty i18n key ${key} for language ${lang}`);
    }
  }
});
