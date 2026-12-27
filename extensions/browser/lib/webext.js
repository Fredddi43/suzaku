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

export async function openShortcutsPage() {
  if (!ext.tabs || typeof ext.tabs.create !== "function") {
    return false;
  }
  const isFirefox =
    typeof navigator !== "undefined" && /firefox/i.test(navigator.userAgent || "");
  const url = isFirefox ? "about:addons" : "chrome://extensions/shortcuts";
  try {
    await ext.tabs.create({ url });
    return true;
  } catch {
    return false;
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
