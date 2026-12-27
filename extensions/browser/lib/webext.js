// Thin promise-normalizing wrapper over `browser.*` (Firefox/Safari) and `chrome.*` (Chromium).

import {
  DEFAULT_SETTINGS,
  appendDiagnosticLog,
  normalizeSettings,
  sanitizeServerUrlForDebug,
} from "./suzaku-core.js";

export const ext = globalThis.browser ?? globalThis.chrome;

const LOGS_STORAGE_KEY = "suzakuDiagnosticLogs";
const STATUS_STORAGE_KEY = "suzakuConnectionStatus";

export async function loadSettings() {
  const stored = await ext.storage.local.get(Object.keys(DEFAULT_SETTINGS));
  return normalizeSettings(stored);
}

export async function saveSettings(patch) {
  await ext.storage.local.set(patch);
}

export async function loadDiagnosticLogs() {
  try {
    const stored = await ext.storage.local.get([LOGS_STORAGE_KEY]);
    return Array.isArray(stored?.[LOGS_STORAGE_KEY]) ? stored[LOGS_STORAGE_KEY] : [];
  } catch {
    return [];
  }
}

export async function recordDiagnosticLog(entry, token = "") {
  try {
    const current = await loadDiagnosticLogs();
    const next = appendDiagnosticLog(current, entry, { token });
    await ext.storage.local.set({ [LOGS_STORAGE_KEY]: next });
  } catch {
    // Diagnostic logging is best-effort.
  }
}

export async function saveConnectionStatus(status) {
  try {
    const safe = {
      connected: Boolean(status?.connected),
      mode: status?.mode || "local",
      serverUrl: sanitizeServerUrlForDebug(status?.serverUrl),
      libraryName: status?.libraryName || null,
      daemonVersion: status?.daemonVersion || null,
      lastCheckedAt: status?.lastCheckedAt || new Date().toISOString(),
      lastError: status?.lastError || null,
    };
    await ext.storage.local.set({ [STATUS_STORAGE_KEY]: safe });
  } catch {
    // Best-effort status cache.
  }
}

export async function loadConnectionStatus() {
  try {
    const stored = await ext.storage.local.get([STATUS_STORAGE_KEY]);
    return stored?.[STATUS_STORAGE_KEY] ?? null;
  } catch {
    return null;
  }
}

export async function getActiveTab() {
  const tabs = await ext.tabs.query({ active: true, currentWindow: true });
  return Array.isArray(tabs) && tabs.length > 0 ? tabs[0] : null;
}

export async function captureVisibleTab(windowId, { format = "png", quality = 92 } = {}) {
  if (!ext.tabs || typeof ext.tabs.captureVisibleTab !== "function") {
    throw new Error("Tab capture API is unavailable in this browser.");
  }
  const normalizedFormat = format === "jpeg" ? "jpeg" : "png";
  const options =
    normalizedFormat === "jpeg"
      ? { format: "jpeg", quality: Math.min(100, Math.max(10, Math.round(quality))) }
      : { format: "png" };
  const dataUrl = await ext.tabs.captureVisibleTab(windowId, options);
  if (typeof dataUrl !== "string" || !dataUrl.startsWith("data:image/")) {
    throw new Error("Browser returned an empty screenshot.");
  }
  return dataUrl;
}

export async function captureVisibleTabThumbnail(windowId) {
  if (!ext.tabs || typeof ext.tabs.captureVisibleTab !== "function") {
    return null;
  }
  try {
    return await captureVisibleTab(windowId, { format: "jpeg", quality: 80 });
  } catch {
    // Capture is optional (e.g. restricted tabs or browser settings); bookmark still saves without it.
    return null;
  }
}

export async function ensureContentScriptInjected(tabId) {
  if (!ext.scripting || typeof ext.scripting.executeScript !== "function") {
    return false;
  }
  try {
    await ext.scripting.executeScript({
      target: { tabId },
      files: ["lib/theme-tokens.js", "content.js"],
    });
    return true;
  } catch {
    return false;
  }
}

export async function sendMessageToTab(tabId, message) {
  if (!ext.tabs || typeof ext.tabs.sendMessage !== "function") {
    throw new Error("Cannot message browser tab.");
  }
  try {
    return await ext.tabs.sendMessage(tabId, message);
  } catch {
    const injected = await ensureContentScriptInjected(tabId);
    if (!injected) {
      throw new Error("This page does not allow extension scripts (e.g. browser internal page).");
    }
    return await ext.tabs.sendMessage(tabId, message);
  }
}

/**
 * Sends a runtime message to the extension background worker cleanly across both Promise-only
 * (`browser.runtime.sendMessage`, Firefox/Safari) and callback-based (`chrome.runtime.sendMessage`,
 * Chromium) APIs. Always consumes `runtime.lastError` in callback mode and never passes a callback
 * function to `globalThis.browser.runtime.sendMessage`.
 */
export function sendRuntimeMessage(
  message,
  runtime = globalThis.browser?.runtime ?? globalThis.chrome?.runtime ?? ext?.runtime,
) {
  if (!runtime || typeof runtime.sendMessage !== "function") {
    return Promise.resolve({ ok: false, error: "Extension runtime is unavailable." });
  }

  const isBrowserNamespace =
    typeof globalThis.browser !== "undefined" &&
    globalThis.browser?.runtime === runtime;

  if (isBrowserNamespace) {
    return Promise.resolve()
      .then(() => runtime.sendMessage(message))
      .then(
        (reply) => reply || { ok: false, error: "No response from background worker." },
        (err) => ({ ok: false, error: err?.message || "Message failed." }),
      );
  }

  return new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };
    try {
      const maybePromise = runtime.sendMessage(message, (reply) => {
        const lastErr = runtime.lastError;
        if (lastErr && !reply) {
          finish({ ok: false, error: lastErr.message || "Message failed." });
          return;
        }
        finish(reply || { ok: false, error: "No response from background worker." });
      });
      if (maybePromise && typeof maybePromise.then === "function") {
        maybePromise.then(
          (reply) => finish(reply || { ok: false, error: "No response from background worker." }),
          (err) => finish({ ok: false, error: err?.message || "Message failed." }),
        );
      }
    } catch (err) {
      finish({ ok: false, error: err?.message || "Extension error." });
    }
  });
}

const WEBEXT_KEY_MAP = Object.freeze({
  ArrowUp: "Up",
  ArrowDown: "Down",
  ArrowLeft: "Left",
  ArrowRight: "Right",
  ",": "Comma",
  ".": "Period",
});

/**
 * Converts an internal canonical shortcut string (e.g. `"Meta+Shift+2"`, `"Alt+ArrowUp"`)
 * into a WebExtension `commands.update` shortcut string (e.g. `"Command+Shift+2"`, `"Alt+Up"`).
 */
export function toWebExtCommandShortcut(shortcut, platform = globalThis.navigator?.platform) {
  if (typeof shortcut !== "string") {
    return "";
  }
  const parts = shortcut
    .split("+")
    .map((p) => p.trim())
    .filter(Boolean);
  if (parts.length < 2) {
    return "";
  }
  return parts
    .map((part) => {
      if (part === "Meta") return "Command";
      // Firefox maps Ctrl to Command on macOS. MacCtrl preserves the physical Control key.
      if (part === "Ctrl" && /^Mac/.test(platform)) return "MacCtrl";
      if (Object.prototype.hasOwnProperty.call(WEBEXT_KEY_MAP, part)) {
        return WEBEXT_KEY_MAP[part];
      }
      return part;
    })
    .join("+");
}

/**
 * Detects browser-specific extension shortcut capabilities:
 * - Firefox: supports inline `browser.commands.update` / `browser.commands.reset` (cannot open `about:addons`).
 * - Safari: requires manual configuration in Safari Settings (cannot open `chrome://` URLs).
 * - Chromium: opens `chrome://extensions/shortcuts` via `tabs.create`.
 */
export function getShortcutCapabilities({
  commands = globalThis.browser?.commands ?? globalThis.chrome?.commands ?? ext?.commands,
  tabs = globalThis.browser?.tabs ?? globalThis.chrome?.tabs ?? ext?.tabs,
  userAgent = typeof navigator !== "undefined" ? navigator.userAgent || "" : "",
} = {}) {
  const ua = String(userAgent || "");
  const canUpdateCommands = Boolean(commands && typeof commands.update === "function");
  const canResetCommands = Boolean(commands && typeof commands.reset === "function");
  const isFirefoxUa = /firefox|fxios/i.test(ua);
  const isChromiumUa = /chrome|chromium|crios|edg|edgios|opr|brave|vivaldi/i.test(ua);
  const isSafariUa = !isFirefoxUa && !isChromiumUa && (/safari/i.test(ua) || /applewebkit/i.test(ua));

  if (isFirefoxUa || (canUpdateCommands && !isChromiumUa && !isSafariUa)) {
    return {
      browser: "firefox",
      mode: canUpdateCommands ? "inline" : "manual",
      canOpenShortcutsPage: false,
      canUpdateCommands,
      canResetCommands,
      shortcutsUrl: null,
    };
  }

  if (isSafariUa) {
    return {
      browser: "safari",
      mode: "manual",
      canOpenShortcutsPage: false,
      canUpdateCommands: false,
      canResetCommands: false,
      shortcutsUrl: null,
    };
  }

  const canOpenShortcutsPage = Boolean(tabs && typeof tabs.create === "function");
  return {
    browser: "chromium",
    mode: canOpenShortcutsPage ? "page" : "manual",
    canOpenShortcutsPage,
    canUpdateCommands: false,
    canResetCommands: false,
    shortcutsUrl: canOpenShortcutsPage ? "chrome://extensions/shortcuts" : null,
  };
}

export async function openShortcutsPage({
  commands = globalThis.browser?.commands ?? globalThis.chrome?.commands ?? ext?.commands,
  tabs = globalThis.browser?.tabs ?? globalThis.chrome?.tabs ?? ext?.tabs,
  userAgent = typeof navigator !== "undefined" ? navigator.userAgent || "" : "",
} = {}) {
  const caps = getShortcutCapabilities({ commands, tabs, userAgent });
  if (!caps.canOpenShortcutsPage || !caps.shortcutsUrl || !tabs || typeof tabs.create !== "function") {
    return false;
  }
  try {
    await tabs.create({ url: caps.shortcutsUrl });
    return true;
  } catch {
    return false;
  }
}

/**
 * Updates a browser-managed keyboard command shortcut (supported natively on Firefox via
 * `browser.commands.update`).
 */
export async function updateBrowserCommand(
  name,
  shortcut,
  {
    commands = globalThis.browser?.commands ?? globalThis.chrome?.commands ?? ext?.commands,
  } = {},
) {
  if (!commands || typeof commands.update !== "function") {
    return { ok: false, error: "This browser does not support updating shortcuts inline." };
  }
  const commandName = typeof name === "string" ? name.trim() : "";
  const formatted = toWebExtCommandShortcut(shortcut);
  if (!commandName || !formatted) {
    return { ok: false, error: "Invalid command name or shortcut combination." };
  }
  try {
    await commands.update({ name: commandName, shortcut: formatted });
    return { ok: true };
  } catch (err) {
    return { ok: false, error: err?.message || "Failed to update browser shortcut." };
  }
}

/**
 * Resets a browser-managed keyboard command shortcut to its manifest default (supported on Firefox
 * via `browser.commands.reset`).
 */
export async function resetBrowserCommand(
  name,
  {
    commands = globalThis.browser?.commands ?? globalThis.chrome?.commands ?? ext?.commands,
  } = {},
) {
  if (!commands || typeof commands.reset !== "function") {
    return { ok: false, error: "This browser does not support resetting shortcuts inline." };
  }
  const commandName = typeof name === "string" ? name.trim() : "";
  if (!commandName) {
    return { ok: false, error: "Invalid command name." };
  }
  try {
    await commands.reset(commandName);
    return { ok: true };
  } catch (err) {
    return { ok: false, error: err?.message || "Failed to reset browser shortcut." };
  }
}

/**
 * Returns live browser-managed keyboard command bindings (`{ commandName: shortcutString }`)
 * via `ext.commands.getAll()`, or `{}` if unavailable.
 */
export async function getBrowserCommands() {
  if (!ext.commands || typeof ext.commands.getAll !== "function") {
    return {};
  }
  try {
    const list = await ext.commands.getAll();
    if (!Array.isArray(list)) {
      return {};
    }
    const map = {};
    for (const cmd of list) {
      if (cmd && typeof cmd.name === "string") {
        map[cmd.name] = typeof cmd.shortcut === "string" ? cmd.shortcut.trim() : "";
      }
    }
    return map;
  } catch {
    return {};
  }
}

export async function hasOriginPermission(originPattern) {
  if (!ext.permissions || typeof ext.permissions.contains !== "function") {
    return true;
  }
  try {
    return Boolean(await ext.permissions.contains({ origins: [originPattern] }));
  } catch {
    return false;
  }
}

export async function requestOriginPermission(originPattern) {
  if (!ext.permissions || typeof ext.permissions.request !== "function") {
    return true;
  }
  try {
    return Boolean(await ext.permissions.request({ origins: [originPattern] }));
  } catch {
    return false;
  }
}

export async function showNotification(title, message) {
  if (!ext.notifications || typeof ext.notifications.create !== "function") {
    return;
  }
  try {
    await ext.notifications.create({
      type: "basic",
      iconUrl: ext.runtime.getURL("icons/icon-128.png"),
      title,
      message,
    });
  } catch {
    // Notifications are best-effort across browsers/OSes.
  }
}

/**
 * Clears all context menu entries cleanly across both Promise-based (`browser.*`, Chrome 123+)
 * and callback-only (`chrome.*` 121-122) APIs, always consuming `runtime.lastError`.
 */
export function removeAllContextMenus(contextMenus = ext?.contextMenus, runtime = ext?.runtime) {
  if (!contextMenus || typeof contextMenus.removeAll !== "function") {
    return Promise.resolve();
  }
  const isBrowserNamespace =
    typeof globalThis.browser !== "undefined" &&
    globalThis.browser?.contextMenus === contextMenus;

  if (isBrowserNamespace) {
    return Promise.resolve()
      .then(() => contextMenus.removeAll())
      .catch(() => {});
  }

  return new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      void runtime?.lastError;
      resolve();
    };
    try {
      const maybePromise = contextMenus.removeAll(finish);
      if (maybePromise && typeof maybePromise.then === "function") {
        maybePromise.then(finish, finish);
      }
    } catch {
      try {
        const maybePromise = contextMenus.removeAll();
        if (maybePromise && typeof maybePromise.then === "function") {
          maybePromise.then(finish, finish);
        } else {
          finish();
        }
      } catch {
        finish();
      }
    }
  });
}

/**
 * Creates a context menu entry cleanly across both Promise-based (`browser.*`) and
 * callback-based (`chrome.*`) APIs, consuming `runtime.lastError` so duplicate-ID races never
 * surface `Unchecked runtime.lastError`.
 */
export function createContextMenuItem(
  definition,
  contextMenus = ext?.contextMenus,
  runtime = ext?.runtime,
) {
  if (!contextMenus || typeof contextMenus.create !== "function") {
    return Promise.resolve();
  }
  const isBrowserNamespace =
    typeof globalThis.browser !== "undefined" &&
    globalThis.browser?.contextMenus === contextMenus;

  if (isBrowserNamespace) {
    return Promise.resolve()
      .then(() => contextMenus.create(definition))
      .catch(() => {});
  }

  return new Promise((resolve) => {
    let settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      void runtime?.lastError;
      resolve();
    };
    try {
      contextMenus.create(definition, finish);
    } catch {
      finish();
    }
  });
}
