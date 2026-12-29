// Suzaku Clipper content script — closed Shadow DOM overlays for drag-and-drop collecting
// (webpage media + OS image files), "Ask where to save" modal, Capture Area / Visible / Full Page
// (backed by shared lib/capture-math.js via background), in-page Batch Save (backed by shared
// lib/page-scanner.js via background), browser-context media downloading, shortcuts, and toasts.

(() => {
  if (globalThis.__suzakuClipperContentLoaded) {
    return;
  }
  globalThis.__suzakuClipperContentLoaded = true;

  const ext = globalThis.browser ?? globalThis.chrome;
  if (!ext?.runtime) {
    return;
  }

  // Matches MAX_BROWSER_MEDIA_BYTES (45 MiB raw -> ~60 MiB base64, safely under phoenixd's 64 MiB JSON limit).
  const MAX_BROWSER_MEDIA_BYTES = 45 * 1024 * 1024;
  const MAX_CANVAS_DATA_URL_LEN = 60 * 1024 * 1024;

  // Screenshot actions require MV3 `activeTab` grant and are strictly triggered via `manifest.commands`,
  // popup, or context menu — never by an in-page `keydown` listener without `activeTab`.
  const IN_PAGE_SHORTCUT_ACTIONS = Object.freeze({
    saveBookmark: "save-bookmark",
    batchSave: "batch-save",
  });

  // Strictly non-secret UI/collect preferences only (NEVER `token`, `serverUrl`, or `connectionMode`).
  const DEFAULT_CONTENT_SETTINGS = Object.freeze({
    folderId: "",
    defaultTags: "",
    theme: "system",
    language: "auto",
    dragMode: "popup",
    altRightClickSave: true,
    askWhereToSave: false,
    downloadViaBrowser: false,
    screenshotFormat: "png",
    retinaCapture: true,
    scrollDelaySec: 0.5,
    shortcuts: {
      saveBookmark: "Alt+0",
      batchSave: "Alt+1",
      captureArea: "Alt+2",
      captureVisible: "Alt+3",
      capturePage: "Alt+4",
    },
    recentFolderIds: [],
  });

  let currentSettings = {
    ...DEFAULT_CONTENT_SETTINGS,
    shortcuts: { ...DEFAULT_CONTENT_SETTINGS.shortcuts },
  };
  let browserCommands = {};
  let cachedFolders = [];
  let cachedQuickFolders = [];
  let cachedMessages = {};
  let activeDragItem = null;
  let dragOverlayOpen = false;
  let dragOverlayFromOsFile = false;
  let osFileDragDepth = 0;
  let areaCaptureActive = false;
  let visibleCaptureActive = false;
  let pageCaptureActive = false;
  let lastActionDispatchAt = 0;

  const iconUrl = (() => {
    try {
      return ext.runtime.getURL("icons/icon-32.png");
    } catch {
      return "";
    }
  })();

  function applySafeSettings(patch) {
    if (!patch || typeof patch !== "object") return;
    for (const key of Object.keys(DEFAULT_CONTENT_SETTINGS)) {
      if (Object.prototype.hasOwnProperty.call(patch, key) && patch[key] !== undefined) {
        currentSettings[key] =
          key === "shortcuts" && patch[key] && typeof patch[key] === "object"
            ? { ...DEFAULT_CONTENT_SETTINGS.shortcuts, ...patch[key] }
            : patch[key];
      }
    }
    updateShadowTheme();
  }

  function sendRuntime(message) {
    const runtime = ext?.runtime;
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
          (reply) => reply || { ok: false, error: "No response from extension." },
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
        const res = runtime.sendMessage(message, (reply) => {
          const lastErr = runtime.lastError;
          if (lastErr && !reply) {
            finish({ ok: false, error: lastErr.message || "Message failed." });
            return;
          }
          finish(reply || { ok: false, error: "No response from extension." });
        });
        if (res && typeof res.then === "function") {
          res.then(
            (reply) => finish(reply || { ok: false, error: "No response from extension." }),
            (err) => finish({ ok: false, error: err?.message || "Message failed." }),
          );
        }
      } catch (err) {
        finish({ ok: false, error: err?.message || "Extension context invalidated." });
      }
    });
  }

  function msg(key, fallback, vars) {
    const template = cachedMessages[key] || fallback;
    if (!vars || typeof vars !== "object") {
      return template;
    }
    return String(template).replace(/\{(\w+)\}/g, (match, name) =>
      Object.prototype.hasOwnProperty.call(vars, name) && vars[name] !== undefined
        ? String(vars[name])
        : match,
    );
  }

  // ---------- Closed Shadow DOM Host ----------
  let shadowRoot = null;
  let hostEl = null;
  let overlayLayer = null;
  let modalLayer = null;
  let captureLayer = null;
  let toastLayer = null;
  let politeToastLayer = null;
  let assertiveToastLayer = null;
  let activeDialog = null;

  const SHADOW_CSS = `
    :host {
      all: initial;
      position: fixed;
      inset: 0;
      pointer-events: none;
      z-index: 2147483647;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    }
    * { box-sizing: border-box; font-family: inherit; }
    .sz-root {
      --bg: rgba(24, 26, 33, 0.90);
      --surface: rgba(33, 36, 46, 0.94);
      --surface-alt: rgba(45, 49, 62, 0.92);
      --border: rgba(255, 255, 255, 0.13);
      --text: #f3f5fa;
      --muted: #a1a8bc;
      --ok: #38c172;
      --warn: #f2b749;
      --err: #ef5350;
      --shadow: 0 22px 60px rgba(0, 0, 0, 0.48);
      color: var(--text);
      font-size: 13px;
      line-height: 1.4;
    }
    .sz-root[data-theme="light"] {
      --bg: rgba(250, 251, 254, 0.93);
      --surface: rgba(255, 255, 255, 0.96);
      --surface-alt: rgba(238, 241, 248, 0.95);
      --border: rgba(20, 26, 40, 0.12);
      --text: #191d26;
      --muted: #5d6475;
      --ok: #1f9d55;
      --warn: #c78512;
      --err: #d12c29;
      --shadow: 0 18px 50px rgba(15, 20, 35, 0.22);
    }
    .sz-root :is(button, input, select, textarea, a, [tabindex]):focus-visible {
      outline: 2px solid var(--accent-text);
      outline-offset: 2px;
    }
    .sz-sr-only {
      position: absolute;
      width: 1px;
      height: 1px;
      padding: 0;
      margin: -1px;
      overflow: hidden;
      clip: rect(0, 0, 0, 0);
      white-space: nowrap;
      border: 0;
    }

    .sz-drag-backdrop {
      position: fixed;
      inset: 0;
      display: flex;
      align-items: center;
      justify-content: center;
      background: rgba(8, 10, 16, 0.24);
      pointer-events: auto;
      animation: szFadeIn 120ms ease-out;
    }
    .sz-drag-card {
      width: min(560px, calc(100vw - 32px));
      height: 320px;
      display: grid;
      grid-template-columns: 1.05fr 1fr;
      background: var(--bg);
      border: 1px solid var(--border);
      border-radius: 16px;
      box-shadow: var(--shadow);
      backdrop-filter: blur(20px);
      -webkit-backdrop-filter: blur(20px);
      overflow: hidden;
    }
    .sz-drop-pane {
      padding: 18px;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      text-align: center;
      gap: 10px;
      border-right: 1px solid var(--border);
      transition: background 120ms ease;
    }
    .sz-drop-well {
      width: 100%;
      height: 100%;
      border: 2px dashed var(--border);
      border-radius: 12px;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
      gap: 10px;
      padding: 16px;
      transition: border-color 120ms ease, background 120ms ease, transform 120ms ease;
    }
    .sz-drop-pane.over .sz-drop-well,
    .sz-drop-well.over {
      border-color: var(--accent-fill);
      background: var(--accent-soft);
      transform: scale(0.99);
    }
    .sz-drop-icon {
      width: 44px;
      height: 44px;
      border-radius: 10px;
      object-fit: contain;
    }
    .sz-drop-title {
      font-size: 14px;
      font-weight: 600;
      color: var(--text);
    }
    .sz-drop-sub {
      font-size: 11.5px;
      color: var(--muted);
    }
    .sz-folder-pane {
      display: flex;
      flex-direction: column;
      min-height: 0;
      background: var(--surface);
    }
    .sz-folder-pane-head {
      padding: 10px 12px 8px;
      border-bottom: 1px solid var(--border);
      display: flex;
      flex-direction: column;
      gap: 6px;
    }
    .sz-folder-pane-title {
      font-size: 11px;
      font-weight: 600;
      text-transform: uppercase;
      letter-spacing: 0.05em;
      color: var(--muted);
    }
    .sz-input {
      width: 100%;
      padding: 6px 9px;
      border-radius: 7px;
      border: 1px solid var(--border-control);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
    }
    .sz-input:focus { border-color: var(--accent-text); }
    .sz-folder-list {
      flex: 1;
      overflow-y: auto;
      padding: 6px;
      display: flex;
      flex-direction: column;
      gap: 3px;
    }
    .sz-folder-row {
      width: 100%;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      padding: 7px 10px;
      border-radius: 8px;
      border: 1px solid transparent;
      background: transparent;
      color: var(--text);
      text-align: left;
      cursor: pointer;
      transition: background 100ms ease, border-color 100ms ease;
    }
    .sz-folder-row:hover,
    .sz-folder-row.over {
      background: var(--accent-soft);
      border-color: var(--accent-text);
    }
    .sz-folder-name {
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
      font-size: 12.5px;
      font-weight: 500;
    }
    .sz-folder-count {
      font-size: 11px;
      color: var(--muted);
      flex-shrink: 0;
    }
    .sz-folder-footer {
      padding: 8px 10px;
      border-top: 1px solid var(--border);
      display: flex;
      flex-direction: column;
      gap: 6px;
    }
    .sz-create-trigger {
      width: 100%;
      padding: 6px 10px;
      border-radius: 8px;
      border: 1px dashed var(--border-control);
      background: transparent;
      color: var(--accent-text);
      font-size: 12px;
      font-weight: 600;
      cursor: pointer;
      text-align: left;
    }
    .sz-create-trigger:hover {
      background: var(--accent-soft);
      border-color: var(--accent-text);
    }
    .sz-inline-create { display: flex; gap: 6px; }

    .sz-bottom-dock {
      position: fixed;
      left: 16px;
      right: 16px;
      bottom: 14px;
      display: flex;
      align-items: center;
      gap: 10px;
      padding: 10px 14px;
      border-radius: 14px;
      background: var(--bg);
      border: 1px solid var(--border);
      box-shadow: var(--shadow);
      backdrop-filter: blur(20px);
      -webkit-backdrop-filter: blur(20px);
      pointer-events: auto;
      animation: szSlideUp 130ms ease-out;
    }
    .sz-dock-main {
      display: flex;
      align-items: center;
      gap: 8px;
      padding: 8px 14px;
      border-radius: 10px;
      border: 1.5px dashed var(--border);
      flex-shrink: 0;
      font-weight: 600;
      font-size: 12.5px;
      transition: border-color 110ms ease, background 110ms ease;
    }
    .sz-dock-main.over {
      border-color: var(--accent-fill);
      background: var(--accent-soft);
    }
    .sz-dock-pills {
      flex: 1;
      display: flex;
      align-items: center;
      gap: 6px;
      overflow-x: auto;
      padding: 2px 0;
    }
    .sz-dock-pill {
      padding: 7px 12px;
      border-radius: 999px;
      border: 1px solid var(--border-control);
      background: var(--surface);
      color: var(--text);
      font-size: 12px;
      white-space: nowrap;
      cursor: pointer;
      transition: background 100ms ease, border-color 100ms ease;
    }
    .sz-dock-pill:hover,
    .sz-dock-pill.over {
      background: var(--accent-soft);
      border-color: var(--accent-text);
    }

    .sz-modal-backdrop {
      position: fixed;
      inset: 0;
      display: flex;
      align-items: center;
      justify-content: center;
      background: rgba(8, 10, 16, 0.56);
      backdrop-filter: blur(4px);
      pointer-events: auto;
      animation: szFadeIn 120ms ease-out;
    }
    .sz-modal {
      width: min(440px, calc(100vw - 28px));
      max-height: calc(100vh - 36px);
      display: flex;
      flex-direction: column;
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 14px;
      box-shadow: var(--shadow);
      overflow: hidden;
    }
    .sz-modal.wide { width: min(760px, calc(100vw - 28px)); }
    .sz-modal-head {
      padding: 12px 16px;
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
    }
    .sz-modal-title {
      display: flex;
      align-items: center;
      gap: 8px;
      font-size: 14px;
      font-weight: 600;
    }
    .sz-modal-body {
      padding: 14px 16px;
      overflow-y: auto;
      display: flex;
      flex-direction: column;
      gap: 11px;
    }
    .sz-modal-foot {
      padding: 10px 16px;
      border-top: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: flex-end;
      gap: 8px;
    }
    .sz-preview-box {
      width: 100%;
      max-height: 150px;
      border-radius: 10px;
      background: rgba(0, 0, 0, 0.25);
      display: flex;
      align-items: center;
      justify-content: center;
      overflow: hidden;
    }
    .sz-preview-box img {
      max-width: 100%;
      max-height: 150px;
      object-fit: contain;
      display: block;
    }
    .sz-field { display: flex; flex-direction: column; gap: 4px; }
    .sz-label { font-size: 11.5px; font-weight: 600; color: var(--muted); }
    .sz-row { display: flex; align-items: center; gap: 6px; }
    .sz-stars { display: flex; align-items: center; gap: 4px; }
    .sz-star {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      min-width: var(--target-min);
      min-height: var(--target-min);
      background: none;
      border: none;
      padding: 2px 3px;
      font-size: 20px;
      line-height: 1;
      color: var(--muted);
      cursor: pointer;
    }
    .sz-star.active { color: #f5b942; }
    .sz-textarea {
      width: 100%;
      min-height: 58px;
      resize: vertical;
      padding: 7px 9px;
      border-radius: 7px;
      border: 1px solid var(--border-control);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
    }
    .sz-textarea:focus { border-color: var(--accent-text); }
    .sz-btn {
      padding: 7px 13px;
      border-radius: 7px;
      border: 1px solid var(--border-control);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
      font-weight: 500;
      cursor: pointer;
    }
    .sz-btn:hover:not(:disabled) { border-color: var(--accent-text); }
    .sz-btn:disabled { opacity: 0.5; cursor: not-allowed; }
    .sz-btn-primary {
      background: var(--accent-fill);
      border-color: transparent;
      color: #fff;
      font-weight: 600;
    }
    .sz-btn-primary:hover:not(:disabled) { background: var(--accent-fill-hover); }
    .sz-btn-icon {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      min-width: var(--target-min);
      min-height: var(--target-min);
      background: transparent;
      border: none;
      color: var(--muted);
      font-size: 18px;
      line-height: 1;
      padding: 2px 6px;
      cursor: pointer;
    }
    .sz-btn-icon:hover { color: var(--text); }

    .sz-batch-grid {
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(126px, 1fr));
      gap: 8px;
      max-height: 320px;
      overflow-y: auto;
      padding: 2px;
    }
    .sz-batch-empty {
      grid-column: 1 / -1;
      text-align: center;
      padding: 20px 10px;
      font-size: 12px;
      color: var(--muted);
    }
    .sz-batch-card {
      position: relative;
      border-radius: 8px;
      border: 1.5px solid var(--border-control);
      background: var(--surface-alt);
      overflow: hidden;
      cursor: pointer;
      display: flex;
      flex-direction: column;
    }
    .sz-batch-card.selected { border-color: var(--accent-fill); }
    .sz-batch-thumb-wrap {
      position: relative;
      width: 100%;
      aspect-ratio: 4/3;
      background: #0d0e12;
      display: flex;
      align-items: center;
      justify-content: center;
      overflow: hidden;
    }
    .sz-batch-thumb {
      width: 100%;
      height: 100%;
      object-fit: cover;
      display: block;
    }
    .sz-batch-video-ph {
      font-size: 11px;
      font-weight: 600;
      letter-spacing: 0.05em;
      color: #ffffff;
    }
    .sz-batch-check {
      position: absolute;
      top: 5px;
      left: 5px;
      accent-color: var(--accent-fill);
    }
    .sz-batch-meta {
      padding: 5px 6px;
      font-size: 10.5px;
      color: var(--muted);
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
    .sz-chip {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      min-width: var(--target-min);
      min-height: var(--target-min);
      padding: 3px 9px;
      border-radius: 999px;
      border: 1px solid var(--border-control);
      background: var(--surface-alt);
      color: var(--muted);
      font-size: 11.5px;
      cursor: pointer;
    }
    .sz-chip.active {
      background: var(--accent-fill);
      border-color: var(--accent-fill);
      color: #fff;
    }

    .sz-area-overlay {
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.38);
      cursor: crosshair;
      pointer-events: auto;
      user-select: none;
      touch-action: none;
    }
    .sz-area-toolbar {
      position: fixed;
      top: 14px;
      left: 50%;
      transform: translateX(-50%);
      width: max-content;
      display: flex;
      align-items: center;
      flex-wrap: wrap;
      justify-content: center;
      gap: 8px;
      max-width: calc(100vw - 24px);
      padding: 8px 12px;
      border-radius: 12px;
      background: var(--bg);
      border: 1px solid var(--border);
      box-shadow: var(--shadow);
      color: var(--text);
      pointer-events: auto;
      cursor: default;
      z-index: 2;
    }
    .sz-area-toolbar-title {
      font-size: 12.5px;
      font-weight: 600;
      margin-right: 4px;
    }
    .sz-area-toolbar-hint {
      font-size: 11.5px;
      color: var(--muted);
    }
    .sz-area-toolbar-actions {
      display: flex;
      align-items: center;
      flex-wrap: wrap;
      gap: 6px;
    }
    .sz-area-toolbar .sz-btn[aria-pressed="true"] {
      background: var(--accent-soft);
      border-color: var(--accent-text);
      color: var(--text);
    }
    .sz-area-corner {
      position: fixed;
      width: 12px;
      height: 12px;
      margin-left: -6px;
      margin-top: -6px;
      border-radius: 999px;
      background: var(--accent-text);
      border: 2px solid #fff;
      box-shadow: 0 2px 8px rgba(0, 0, 0, 0.45);
      pointer-events: none;
      z-index: 1;
    }
    .sz-area-box {
      position: fixed;
      border: 2px solid var(--accent-fill);
      background: rgba(201, 68, 41, 0.08);
      box-shadow: 0 0 0 99999px rgba(0, 0, 0, 0.42);
      pointer-events: none;
    }
    .sz-area-dims {
      position: fixed;
      padding: 3px 8px;
      border-radius: 6px;
      background: rgba(18, 20, 28, 0.9);
      color: #fff;
      font-size: 11.5px;
      font-variant-numeric: tabular-nums;
      pointer-events: none;
      white-space: nowrap;
      z-index: 1;
    }

    .sz-toast-stack {
      position: fixed;
      right: 18px;
      bottom: 18px;
      display: flex;
      flex-direction: column;
      gap: 8px;
      pointer-events: none;
    }
    .sz-toast-region {
      display: flex;
      flex-direction: column;
      gap: 8px;
    }
    .sz-toast {
      display: flex;
      align-items: center;
      gap: 9px;
      max-width: 340px;
      padding: 10px 14px;
      border-radius: 10px;
      background: var(--surface);
      border: 1px solid var(--border);
      border-left: 3.5px solid var(--ok);
      box-shadow: var(--shadow);
      color: var(--text);
      font-size: 12.5px;
      font-weight: 500;
      pointer-events: auto;
      animation: szSlideUp 140ms ease-out;
    }
    .sz-toast[data-tone="warn"] { border-left-color: var(--warn); }
    .sz-toast[data-tone="error"] { border-left-color: var(--err); }
    .sz-toast img { width: 18px; height: 18px; border-radius: 4px; flex-shrink: 0; }

    @keyframes szFadeIn { from { opacity: 0; } to { opacity: 1; } }
    @keyframes szSlideUp {
      from { opacity: 0; transform: translateY(10px); }
      to { opacity: 1; transform: translateY(0); }
    }
  `;

  function resolveTheme(pref) {
    if (pref === "light" || pref === "dark") return pref;
    return window.matchMedia && window.matchMedia("(prefers-color-scheme: light)").matches
      ? "light"
      : "dark";
  }

  function ensureShadowHost() {
    if (shadowRoot && hostEl && hostEl.isConnected) {
      updateShadowTheme();
      return;
    }
    hostEl = document.createElement("div");
    hostEl.id = "suzaku-clipper-host";
    hostEl.setAttribute("data-suzaku-overlay", "true");
    shadowRoot = hostEl.attachShadow({ mode: "closed" });

    const style = document.createElement("style");
    const tokenCss = globalThis.SUZAKU_THEME_TOKENS?.shadowCss || "";
    style.textContent = `${tokenCss}\n${SHADOW_CSS}`;
    shadowRoot.appendChild(style);

    const root = document.createElement("div");
    root.className = "sz-root";
    root.dataset.theme = resolveTheme(currentSettings.theme);

    overlayLayer = document.createElement("div");
    modalLayer = document.createElement("div");
    captureLayer = document.createElement("div");
    toastLayer = document.createElement("div");
    toastLayer.className = "sz-toast-stack";

    politeToastLayer = document.createElement("div");
    politeToastLayer.className = "sz-toast-region";
    politeToastLayer.setAttribute("role", "status");
    politeToastLayer.setAttribute("aria-live", "polite");
    politeToastLayer.setAttribute("aria-atomic", "true");

    assertiveToastLayer = document.createElement("div");
    assertiveToastLayer.className = "sz-toast-region";
    assertiveToastLayer.setAttribute("role", "alert");
    assertiveToastLayer.setAttribute("aria-live", "assertive");
    assertiveToastLayer.setAttribute("aria-atomic", "true");

    toastLayer.append(politeToastLayer, assertiveToastLayer);

    root.append(overlayLayer, modalLayer, captureLayer, toastLayer);
    shadowRoot.appendChild(root);
    (document.documentElement || document.body).appendChild(hostEl);
  }

  function updateShadowTheme() {
    if (!shadowRoot) return;
    const root = shadowRoot.querySelector(".sz-root");
    if (root) {
      root.dataset.theme = resolveTheme(currentSettings.theme);
    }
  }

  function showToast(message, tone = "ok") {
    ensureShadowHost();
    const toast = document.createElement("div");
    toast.className = "sz-toast";
    toast.dataset.tone = tone;
    if (iconUrl) {
      const img = document.createElement("img");
      img.src = iconUrl;
      img.alt = "";
      toast.appendChild(img);
    }
    const span = document.createElement("span");
    span.textContent = message;
    toast.appendChild(span);
    const targetRegion = tone === "error" ? assertiveToastLayer : politeToastLayer;
    targetRegion.appendChild(toast);
    setTimeout(() => {
      toast.remove();
    }, 3400);
  }

  // ---------- Shared Closed-Shadow-DOM Overlay Dialog Controller ----------
  const FOCUSABLE_SELECTOR = [
    "button:not([disabled])",
    "[href]",
    'input:not([disabled]):not([type="hidden"])',
    "select:not([disabled])",
    "textarea:not([disabled])",
    '[tabindex]:not([tabindex="-1"])',
  ].join(", ");

  function isElementVisibleForFocus(el) {
    if (!el || !el.isConnected) return false;
    if (el.hasAttribute("hidden")) return false;
    const style = window.getComputedStyle(el);
    if (style.display === "none" || style.visibility === "hidden") return false;
    return el.getClientRects().length > 0;
  }

  function getFocusableElements(container) {
    if (!container) return [];
    return Array.from(container.querySelectorAll(FOCUSABLE_SELECTOR)).filter(isElementVisibleForFocus);
  }

  function safeFocus(el) {
    if (!el || typeof el.focus !== "function" || !el.isConnected) return;
    try {
      el.focus({ preventScroll: true });
    } catch {
      try {
        el.focus();
      } catch {
        // Ignore unfocusable elements.
      }
    }
  }

  function capturePriorHostFocus() {
    if (activeDialog && activeDialog.previousFocus) {
      return activeDialog.previousFocus;
    }
    const current = document.activeElement;
    if (current && current !== hostEl && current !== document.body && current !== document.documentElement) {
      return current;
    }
    return current && current !== hostEl ? current : null;
  }

  function openOverlayDialog({
    layer,
    mountEl,
    dialogEl,
    labelledById,
    backdropEl = null,
    initialFocusEl = null,
    previousFocus = undefined,
    onClose = null,
    onKeyDown = null,
  }) {
    ensureShadowHost();
    const targetLayer = layer || modalLayer;
    const savedPreviousFocus =
      previousFocus !== undefined ? previousFocus : capturePriorHostFocus();

    if (activeDialog) {
      activeDialog.close({ restoreFocus: false });
    }

    dialogEl.setAttribute("role", "dialog");
    dialogEl.setAttribute("aria-modal", "true");
    if (labelledById) {
      dialogEl.setAttribute("aria-labelledby", labelledById);
    }
    if (!dialogEl.hasAttribute("tabindex")) {
      dialogEl.setAttribute("tabindex", "-1");
    }

    targetLayer.replaceChildren(mountEl || dialogEl);

    let closed = false;
    const controller = {
      layer: targetLayer,
      dialogEl,
      previousFocus: savedPreviousFocus,
      close({ restoreFocus = true } = {}) {
        if (closed) return;
        closed = true;
        window.removeEventListener("keydown", handleKeyDown, true);
        if (activeDialog === controller) {
          activeDialog = null;
        }
        targetLayer.replaceChildren();
        if (typeof onClose === "function") {
          onClose();
        }
        if (restoreFocus && savedPreviousFocus && savedPreviousFocus.isConnected) {
          safeFocus(savedPreviousFocus);
        }
      },
    };

    const handleKeyDown = (e) => {
      if (closed) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        controller.close();
        return;
      }
      if (e.key === "Tab") {
        const focusables = getFocusableElements(dialogEl);
        if (focusables.length === 0) {
          e.preventDefault();
          safeFocus(dialogEl);
          return;
        }
        const first = focusables[0];
        const last = focusables[focusables.length - 1];
        const current = shadowRoot ? shadowRoot.activeElement : null;
        const inside = Boolean(current && dialogEl.contains(current));
        if (e.shiftKey) {
          if (!inside || current === first || current === dialogEl) {
            e.preventDefault();
            safeFocus(last);
          }
        } else if (!inside || current === last) {
          e.preventDefault();
          safeFocus(first);
        }
        return;
      }
      if (typeof onKeyDown === "function") {
        onKeyDown(e, controller);
        if (e.defaultPrevented) e.stopPropagation();
      }
    };

    if (backdropEl) {
      backdropEl.addEventListener("click", (e) => {
        if (e.target === backdropEl) {
          controller.close();
        }
      });
    }

    activeDialog = controller;
    window.addEventListener("keydown", handleKeyDown, true);

    const focusTarget =
      initialFocusEl && isElementVisibleForFocus(initialFocusEl)
        ? initialFocusEl
        : getFocusableElements(dialogEl)[0] || dialogEl;
    safeFocus(focusTarget);

    return controller;
  }

  async function withHostHidden(fn) {
    const prevDisplay = hostEl ? hostEl.style.display : null;
    if (hostEl) {
      hostEl.style.display = "none";
      await nextFrames(2);
    }
    try {
      return await fn();
    } finally {
      if (hostEl && prevDisplay !== null) {
        hostEl.style.display = prevDisplay;
      }
    }
  }

  // ---------- Settings & Folder Cache ----------
  async function syncSettingsAndMessages() {
    try {
      const res = await sendRuntime({ type: "suzaku:get-i18n" });
      if (res && res.ok) {
        if (res.settings) applySafeSettings(res.settings);
        if (res.messages) cachedMessages = res.messages;
        if (res.browserCommands) browserCommands = res.browserCommands;
      }
    } catch {
      // Ignore if service worker is waking up.
    }
  }

  async function refreshFolderCache() {
    const res = await sendRuntime({ type: "suzaku:list-folders" });
    if (res && res.ok) {
      cachedFolders = Array.isArray(res.folders) ? res.folders : [];
      cachedQuickFolders = Array.isArray(res.quickFolders)
        ? res.quickFolders
        : cachedFolders.filter((f) => !f.isLocked);
      if (res.settings) {
        applySafeSettings(res.settings);
      }
    }
    return cachedQuickFolders;
  }

  if (ext.storage?.onChanged) {
    ext.storage.onChanged.addListener((changes, area) => {
      if (area !== "local") return;
      const patch = {};
      for (const [key, change] of Object.entries(changes)) {
        if (Object.prototype.hasOwnProperty.call(DEFAULT_CONTENT_SETTINGS, key)) {
          patch[key] = change.newValue;
        }
      }
      applySafeSettings(patch);
      if (changes.language) {
        void syncSettingsAndMessages();
      }
    });
  }

  // ---------- Browser-context Media Fetcher ("Download through the browser") ----------
  function blobToDataUrl(blob) {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result || ""));
      reader.onerror = () => reject(new Error("Failed to read media blob."));
      reader.readAsDataURL(blob);
    });
  }

  function tryCanvasDataUrlForUrl(targetUrl) {
    const imgs = document.querySelectorAll("img");
    for (const img of imgs) {
      const src = img.currentSrc || img.src || "";
      if (src === targetUrl && img.complete && img.naturalWidth > 0 && img.naturalHeight > 0) {
        try {
          const canvas = document.createElement("canvas");
          canvas.width = img.naturalWidth;
          canvas.height = img.naturalHeight;
          const ctx = canvas.getContext("2d");
          ctx.drawImage(img, 0, 0);
          let dataUrl = canvas.toDataURL("image/png");
          if (dataUrl.length > MAX_CANVAS_DATA_URL_LEN) {
            dataUrl = canvas.toDataURL("image/jpeg", 0.92);
          }
          return dataUrl.length <= MAX_CANVAS_DATA_URL_LEN ? dataUrl : null;
        } catch {
          return null;
        }
      }
    }
    return null;
  }

  async function fetchMediaAsDataUrl(url) {
    if (!url || typeof url !== "string") {
      throw new Error("Missing media URL.");
    }
    if (url.slice(0, 5).toLowerCase() === "data:") {
      return url;
    }
    try {
      const response = await fetch(url, { credentials: "include" });
      if (!response.ok) {
        throw new Error(`HTTP ${response.status}`);
      }
      const blob = await response.blob();
      if (!blob || blob.size <= 0) {
        throw new Error("Empty response body.");
      }
      if (blob.size > MAX_BROWSER_MEDIA_BYTES) {
        throw new Error("Media exceeds the 45 MiB browser upload limit.");
      }
      const mime = String(blob.type || "")
        .split(";")[0]
        .trim()
        .toLowerCase();
      if (!mime || !mime.startsWith("image/")) {
        throw new Error(`Expected an image response, got "${mime || "unknown"}".`);
      }
      return await blobToDataUrl(blob);
    } catch (fetchErr) {
      const canvasUrl = tryCanvasDataUrlForUrl(url);
      if (canvasUrl) {
        return canvasUrl;
      }
      throw fetchErr;
    }
  }

  // ---------- Drag & Drop Media Extraction (Webpage Elements + OS Files) ----------
  const HIGH_RES_IMAGE_ATTRS = [
    "data-original",
    "data-hi-res-src",
    "data-full-src",
    "data-zoom-image",
  ];
  const LAZY_IMAGE_URL_ATTRS = [
    ...HIGH_RES_IMAGE_ATTRS,
    "data-lazy-src",
    "data-src",
  ];
  const LAZY_SRCSET_ATTRS = ["data-srcset", "data-lazy-srcset", "srcset"];
  const MEDIA_EXT_RE =
    /\.(png|jpe?g|webp|gif|avif|svg|bmp|ico|tiff?|heic|heif|mp4|webm|mov)(\?[^#]*)?(#.*)?$/i;
  const BG_URL_REGEX = /url\(\s*(?:"([^"]+)"|'([^']+)'|([^)"'\s]+))\s*\)/gi;

  function isValidLazyImageCandidate(raw) {
    if (typeof raw !== "string") return false;
    const trimmed = raw.trim();
    if (!trimmed || /[\r\n\t]/.test(trimmed)) return false;
    const hasSpace = /\s/.test(trimmed);
    const lower = trimmed.toLowerCase();
    if (lower.startsWith("data:image/")) {
      return !hasSpace;
    }
    if (
      lower.startsWith("http://") ||
      lower.startsWith("https://") ||
      trimmed.startsWith("//")
    ) {
      return true;
    }
    if (
      trimmed.startsWith("/") ||
      trimmed.startsWith("./") ||
      trimmed.startsWith("../")
    ) {
      return !hasSpace || MEDIA_EXT_RE.test(trimmed) || !/\s\/\s/.test(trimmed);
    }
    if (/^[a-z][a-z0-9+.-]*:/i.test(trimmed)) {
      return false;
    }
    if (hasSpace) {
      return MEDIA_EXT_RE.test(trimmed);
    }
    return trimmed.includes("/") || MEDIA_EXT_RE.test(trimmed);
  }

  function resolveCandidateUrl(raw) {
    if (!isValidLazyImageCandidate(raw)) return null;
    const trimmed = raw.trim();
    if (trimmed.toLowerCase().startsWith("data:image/")) {
      return trimmed;
    }
    if (typeof URL !== "function") {
      return isAllowedImageOrHttpUrl(trimmed) ? trimmed : null;
    }
    try {
      const base = document.baseURI || window.location.href;
      const resolved = new URL(trimmed, base).toString();
      return isAllowedImageOrHttpUrl(resolved) ? resolved : null;
    } catch {
      return null;
    }
  }

  function firstNonEmptyAttr(el, attrs, validator = null) {
    for (const attr of attrs) {
      const val = el.getAttribute(attr);
      if (val && val.trim() && (!validator || validator(val))) {
        return { attr, value: val.trim() };
      }
    }
    return null;
  }

  function resolveImageMediaAttrs(img, picture = null) {
    const lazyHit = firstNonEmptyAttr(img, LAZY_IMAGE_URL_ATTRS, isValidLazyImageCandidate);
    const pictureSource = picture
      ? picture.querySelector("source[data-srcset], source[data-lazy-srcset], source[srcset]")
      : null;
    const pictureSrcsetHit = pictureSource ? firstNonEmptyAttr(pictureSource, LAZY_SRCSET_ATTRS) : null;
    const imgSrcsetHit = firstNonEmptyAttr(img, LAZY_SRCSET_ATTRS);

    const lazyResolved = lazyHit ? resolveCandidateUrl(lazyHit.value) : null;
    const currentFallback =
      resolveCandidateUrl(img.currentSrc) ||
      resolveCandidateUrl(img.getAttribute("src")) ||
      resolveCandidateUrl(img.src) ||
      "";
    const url = lazyResolved || currentFallback;
    const preferUrl = Boolean(lazyResolved && HIGH_RES_IMAGE_ATTRS.includes(lazyHit.attr));
    const srcset = preferUrl ? "" : pictureSrcsetHit?.value || imgSrcsetHit?.value || "";

    let width = img.naturalWidth || img.width || 0;
    let height = img.naturalHeight || img.height || 0;
    const overridesPlaceholder = Boolean(lazyResolved && lazyResolved !== currentFallback);
    if (overridesPlaceholder && Math.max(width, height) < 32) {
      const rect = typeof img.getBoundingClientRect === "function" ? img.getBoundingClientRect() : null;
      const rw = Math.round(img.clientWidth || rect?.width || 0);
      const rh = Math.round(img.clientHeight || rect?.height || 0);
      if (Math.max(rw, rh) >= 32) {
        width = rw;
        height = rh;
      } else {
        width = 0;
        height = 0;
      }
    }

    return {
      url,
      fallbackUrl: lazyResolved ? currentFallback : "",
      srcset,
      preferUrl,
      width,
      height,
    };
  }

  function extractCssBgImageUrls(bgValue) {
    if (typeof bgValue !== "string" || !bgValue || bgValue === "none" || !bgValue.includes("url(")) {
      return [];
    }
    const urls = [];
    BG_URL_REGEX.lastIndex = 0;
    let match;
    while ((match = BG_URL_REGEX.exec(bgValue)) !== null) {
      const raw = (match[1] ?? match[2] ?? match[3] ?? "").trim();
      if (raw) urls.push(raw);
    }
    return urls;
  }

  function isAllowedImageOrHttpUrl(url) {
    if (typeof url !== "string" || !url.trim()) return false;
    const lower = url.trim().toLowerCase();
    return lower.startsWith("http://") || lower.startsWith("https://") || lower.startsWith("data:image/");
  }

  function extractMediaFromElement(target) {
    if (!target || !(target instanceof Element)) return null;

    const picture = target.closest("picture");
    const img =
      target.tagName === "IMG"
        ? target
        : picture?.querySelector("img") || target.closest("a")?.querySelector("img");
    if (img) {
      const { url, srcset } = resolveImageMediaAttrs(img, picture);
      if (isAllowedImageOrHttpUrl(url) || srcset) {
        return {
          kind: "image",
          url,
          srcset,
          name: img.alt || img.title || "",
          website: window.location.href,
          referer: window.location.href,
        };
      }
    }

    const video = target.tagName === "VIDEO" ? target : target.closest("video");
    if (video) {
      const url =
        video.currentSrc ||
        video.getAttribute("src") ||
        video.querySelector("source[src]")?.getAttribute("src") ||
        "";
      if (url && (url.startsWith("http://") || url.startsWith("https://"))) {
        return {
          kind: "video",
          url,
          name: video.getAttribute("title") || video.getAttribute("aria-label") || "",
          website: window.location.href,
          referer: window.location.href,
        };
      }
    }

    const link = target.closest("a[href]");
    if (link) {
      const href = link.href || "";
      if (/\.(png|jpe?g|webp|gif|avif|svg|mp4|webm|mov)(\?.*)?$/i.test(href)) {
        return {
          kind: /\.(mp4|webm|mov)(\?.*)?$/i.test(href) ? "video" : "image",
          url: href,
          name: link.title || link.textContent?.trim().slice(0, 80) || "",
          website: window.location.href,
          referer: window.location.href,
        };
      }
    }

    let bgNode = target;
    for (let depth = 0; depth < 3 && bgNode instanceof Element; depth += 1) {
      if (isSuzakuHostTarget(bgNode)) break;
      let bgValue = bgNode.style?.backgroundImage || "";
      if (!bgValue || !bgValue.includes("url(")) {
        try {
          bgValue = window.getComputedStyle(bgNode).backgroundImage || "";
        } catch {
          bgValue = "";
        }
      }
      for (const candidate of extractCssBgImageUrls(bgValue)) {
        try {
          const resolved = new URL(candidate, window.location.href).toString();
          if (isAllowedImageOrHttpUrl(resolved)) {
            return {
              kind: "image",
              url: resolved,
              name: bgNode.getAttribute("aria-label") || bgNode.getAttribute("title") || "",
              website: window.location.href,
              referer: window.location.href,
            };
          }
        } catch {
          // ignore invalid URL
        }
      }
      bgNode = bgNode.parentElement;
    }

    return null;
  }

  function isSuzakuHostTarget(target) {
    if (!hostEl || !target) return false;
    return target === hostEl || (target instanceof Node && hostEl.contains(target));
  }

  function extractMediaAtPoint(x, y, fallbackTarget = null) {
    const seen = new Set();
    if (
      typeof document.elementsFromPoint === "function" &&
      Number.isFinite(x) &&
      Number.isFinite(y)
    ) {
      let hitElements = [];
      try {
        hitElements = document.elementsFromPoint(x, y) || [];
      } catch {
        hitElements = [];
      }
      for (const el of hitElements) {
        if (!el || seen.has(el) || isSuzakuHostTarget(el)) continue;
        seen.add(el);
        const item = extractMediaFromElement(el);
        if (item) return item;
      }
    }
    if (fallbackTarget && !seen.has(fallbackTarget) && !isSuzakuHostTarget(fallbackTarget)) {
      return extractMediaFromElement(fallbackTarget);
    }
    return null;
  }

  async function extractMediaFromDropEvent(event) {
    if (activeDragItem) {
      return activeDragItem;
    }
    const dt = event.dataTransfer;
    if (!dt) return null;

    if (dt.files && dt.files.length > 0) {
      const file = dt.files[0];
      if (!file || (!file.type.startsWith("image/") && !file.type.startsWith("video/"))) {
        showToast(
          msg("overlay.dropOnlyMedia", "Only image and video files can be dropped into Suzaku."),
          "warn",
        );
        return null;
      }
      if (file.size > MAX_BROWSER_MEDIA_BYTES) {
        showToast(
          msg("overlay.dropTooLarge", "Dropped file exceeds the 45 MiB browser upload limit."),
          "error",
        );
        return null;
      }
      const dataUrl = await blobToDataUrl(file);
      return {
        kind: file.type.startsWith("video/") ? "video" : "image",
        url: dataUrl,
        isDataUrl: true,
        name: file.name.replace(/\.[^.]+$/, ""),
        website: window.location.href,
        referer: window.location.href,
      };
    }

    const html = dt.getData("text/html") || "";
    if (html) {
      const match = html.match(/<img[^>]+src=["']([^"']+)["']/i);
      if (match && match[1]) {
        try {
          const resolved = new URL(match[1], window.location.href).toString();
          if (isAllowedImageOrHttpUrl(resolved)) {
            return {
              kind: "image",
              url: resolved,
              name: "",
              website: window.location.href,
              referer: window.location.href,
            };
          }
        } catch {
          // ignore invalid URL
        }
      }
    }

    const uri = dt.getData("text/uri-list") || dt.getData("text/plain") || "";
    const firstLine = uri
      .split(/\r?\n/)
      .map((l) => l.trim())
      .find((l) => l && !l.startsWith("#"));
    if (firstLine && (firstLine.startsWith("http://") || firstLine.startsWith("https://"))) {
      return {
        kind: "image",
        url: firstLine,
        name: "",
        website: window.location.href,
        referer: window.location.href,
      };
    }

    return null;
  }

  // ---------- Save Flow ----------
  async function saveCollectedItem(
    item,
    { folderId, tags, star, annotation, name, forceDirect = false } = {},
  ) {
    if (!item || (!item.url && !item.srcset)) {
      showToast(msg("overlay.noMediaFound", "No capturable media found."), "error");
      return;
    }
    if (currentSettings.askWhereToSave && !forceDirect) {
      await openAskWhereToSaveModal(item, folderId);
      return;
    }
    const res = await sendRuntime({
      type: "suzaku:save-media",
      payload: {
        url: item.url,
        srcset: item.srcset || undefined,
        isDataUrl: Boolean(
          item.isDataUrl ||
            (typeof item.url === "string" && item.url.slice(0, 5).toLowerCase() === "data:"),
        ),
        name: name !== undefined ? name : item.name || "",
        website: item.website || window.location.href,
        referer: item.referer || window.location.href,
        folderId: folderId !== undefined ? folderId : currentSettings.folderId,
        tags,
        star,
        annotation,
        kind: item.kind || "image",
      },
    });
    if (res && res.ok) {
      if (res.data?.duplicate) {
        showToast(msg("overlay.duplicate", "Already in Suzaku library"), "warn");
      } else {
        showToast(msg("overlay.saved", "Saved to Suzaku"), "ok");
      }
    } else {
      showToast(res?.error || msg("overlay.saveFailed", "Failed to save to Suzaku."), "error");
    }
  }

  // ---------- Drag & Drop Overlay UI (Popup & Bottom Modes) ----------
  function closeDragOverlay() {
    dragOverlayOpen = false;
    dragOverlayFromOsFile = false;
    osFileDragDepth = 0;
    activeDragItem = null;
    if (overlayLayer) {
      overlayLayer.replaceChildren();
    }
  }

  function wireDropTarget(el, onDropHandler) {
    el.addEventListener("dragenter", (e) => {
      e.preventDefault();
      e.stopPropagation();
      el.classList.add("over");
    });
    el.addEventListener("dragover", (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
      el.classList.add("over");
    });
    el.addEventListener("dragleave", (e) => {
      if (!el.contains(e.relatedTarget)) {
        el.classList.remove("over");
      }
    });
    el.addEventListener("drop", async (e) => {
      e.preventDefault();
      e.stopPropagation();
      el.classList.remove("over");
      const item = await extractMediaFromDropEvent(e);
      closeDragOverlay();
      if (item) {
        await onDropHandler(item);
      }
    });
  }

  function openDragOverlay(item, { isOsFileDrag = false } = {}) {
    if (
      currentSettings.dragMode === "disabled" ||
      dragOverlayOpen ||
      areaCaptureActive ||
      visibleCaptureActive ||
      pageCaptureActive
    ) {
      return;
    }
    ensureShadowHost();
    dragOverlayOpen = true;
    dragOverlayFromOsFile = isOsFileDrag;
    activeDragItem = item;
    overlayLayer.replaceChildren();

    const mode = currentSettings.dragMode === "bottom" ? "bottom" : "popup";
    let filterText = "";

    const renderFoldersList = (container, isDock) => {
      container.replaceChildren();
      const q = filterText.trim().toLowerCase();
      const sourceList = q ? cachedFolders || [] : cachedQuickFolders || [];
      const folders = sourceList.filter((f) => {
        if (f.isLocked) return false;
        if (!q) return true;
        return (
          String(f.name || "").toLowerCase().includes(q) ||
          String(f.label || "").toLowerCase().includes(q)
        );
      });
      if (folders.length === 0) {
        const empty = document.createElement("div");
        empty.style.cssText = "padding:8px 10px;color:var(--muted);font-size:11.5px;";
        empty.textContent =
          cachedFolders.length === 0
            ? msg("overlay.noFolders", "No folders yet")
            : msg("overlay.noMatchingFolders", "No matching folders");
        container.appendChild(empty);
        return;
      }
      const maxVisible = isDock ? 10 : q ? 500 : 60;
      for (const folder of folders.slice(0, maxVisible)) {
        const el = document.createElement("button");
        el.type = "button";
        el.className = isDock ? "sz-dock-pill" : "sz-folder-row";
        if (isDock) {
          el.textContent = folder.name;
        } else {
          const nameSpan = document.createElement("span");
          nameSpan.className = "sz-folder-name";
          nameSpan.textContent = folder.label || folder.name;
          const countSpan = document.createElement("span");
          countSpan.className = "sz-folder-count";
          countSpan.textContent = String(folder.itemCount ?? 0);
          el.append(nameSpan, countSpan);
        }
        wireDropTarget(el, (dropped) => saveCollectedItem(dropped, { folderId: folder.id }));
        el.addEventListener("click", () => {
          const savedItem = activeDragItem;
          closeDragOverlay();
          if (savedItem) {
            void saveCollectedItem(savedItem, { folderId: folder.id });
          }
        });
        container.appendChild(el);
      }
    };

    let folderListContainer;
    if (mode === "popup") {
      const backdrop = document.createElement("div");
      backdrop.className = "sz-drag-backdrop";
      backdrop.addEventListener("dragover", (e) => e.preventDefault());
      backdrop.addEventListener("drop", (e) => {
        e.preventDefault();
        closeDragOverlay();
      });

      const card = document.createElement("div");
      card.className = "sz-drag-card";

      const dropPane = document.createElement("div");
      dropPane.className = "sz-drop-pane";
      const well = document.createElement("div");
      well.className = "sz-drop-well";
      if (iconUrl) {
        const logo = document.createElement("img");
        logo.className = "sz-drop-icon";
        logo.src = iconUrl;
        logo.alt = "";
        well.appendChild(logo);
      }
      const title = document.createElement("div");
      title.className = "sz-drop-title";
      title.textContent = msg("overlay.dropHere", "Drag and drop files here");
      const sub = document.createElement("div");
      sub.className = "sz-drop-sub";
      const activeFolder = cachedFolders.find((f) => f.id === currentSettings.folderId);
      sub.textContent = activeFolder
        ? msg("overlay.defaultFolder", "Default: {name}", { name: activeFolder.name })
        : msg("overlay.saveToRoot", "Save to Library Root");
      well.append(title, sub);
      dropPane.appendChild(well);
      wireDropTarget(dropPane, (dropped) => saveCollectedItem(dropped));

      const folderPane = document.createElement("div");
      folderPane.className = "sz-folder-pane";

      const head = document.createElement("div");
      head.className = "sz-folder-pane-head";
      const headTitle = document.createElement("div");
      headTitle.className = "sz-folder-pane-title";
      headTitle.textContent = msg("overlay.quickFolders", "Quick drop folders");
      const searchInput = document.createElement("input");
      searchInput.className = "sz-input";
      searchInput.type = "text";
      searchInput.placeholder = msg("overlay.filterFoldersPlaceholder", "Filter folders…");
      searchInput.setAttribute("aria-label", msg("overlay.filterFolders", "Filter folders"));
      searchInput.addEventListener("input", () => {
        filterText = searchInput.value;
        renderFoldersList(folderListContainer, false);
      });
      head.append(headTitle, searchInput);

      folderListContainer = document.createElement("div");
      folderListContainer.className = "sz-folder-list";
      renderFoldersList(folderListContainer, false);

      const footer = document.createElement("div");
      footer.className = "sz-folder-footer";
      const createBtn = document.createElement("button");
      createBtn.type = "button";
      createBtn.className = "sz-create-trigger";
      createBtn.textContent = msg("overlay.createOrSelect", "+ Create or select folder");
      wireDropTarget(createBtn, (dropped) => openAskWhereToSaveModal(dropped, "", true));
      createBtn.addEventListener("click", () => {
        const savedItem = activeDragItem;
        closeDragOverlay();
        if (savedItem) {
          void openAskWhereToSaveModal(savedItem, "", true);
        }
      });
      footer.appendChild(createBtn);

      folderPane.append(head, folderListContainer, footer);
      card.append(dropPane, folderPane);
      backdrop.appendChild(card);
      overlayLayer.appendChild(backdrop);
    } else {
      const dock = document.createElement("div");
      dock.className = "sz-bottom-dock";
      dock.addEventListener("dragover", (e) => e.preventDefault());

      const mainZone = document.createElement("div");
      mainZone.className = "sz-dock-main";
      if (iconUrl) {
        const logo = document.createElement("img");
        logo.src = iconUrl;
        logo.alt = "";
        logo.style.cssText = "width:22px;height:22px;border-radius:5px;";
        mainZone.appendChild(logo);
      }
      const label = document.createElement("span");
      label.textContent = msg("overlay.dropHere", "Drop to save");
      mainZone.appendChild(label);
      wireDropTarget(mainZone, (dropped) => saveCollectedItem(dropped));

      folderListContainer = document.createElement("div");
      folderListContainer.className = "sz-dock-pills";
      renderFoldersList(folderListContainer, true);

      const plusPill = document.createElement("button");
      plusPill.type = "button";
      plusPill.className = "sz-dock-pill";
      plusPill.style.color = "var(--accent-text)";
      plusPill.style.fontWeight = "600";
      plusPill.textContent = msg("overlay.addFolderPill", "+ Folder");
      wireDropTarget(plusPill, (dropped) => openAskWhereToSaveModal(dropped, "", true));
      plusPill.addEventListener("click", () => {
        const savedItem = activeDragItem;
        closeDragOverlay();
        if (savedItem) {
          void openAskWhereToSaveModal(savedItem, "", true);
        }
      });

      dock.append(mainZone, folderListContainer, plusPill);
      overlayLayer.appendChild(dock);
    }

    void refreshFolderCache().then(() => {
      if (dragOverlayOpen && folderListContainer && folderListContainer.isConnected) {
        renderFoldersList(folderListContainer, mode === "bottom");
      }
    });
  }

  // Webpage media dragstart
  document.addEventListener(
    "dragstart",
    (e) => {
      if (currentSettings.dragMode === "disabled") return;
      const item = extractMediaFromElement(e.target);
      if (item) {
        openDragOverlay(item, { isOsFileDrag: false });
      }
    },
    true,
  );

  document.addEventListener(
    "dragend",
    () => {
      if (dragOverlayOpen) {
        closeDragOverlay();
      }
    },
    true,
  );

  // OS file dragenter/dragleave (desktop image files dragged onto browser window)
  function isExternalFileDrag(event) {
    const types = event.dataTransfer?.types;
    if (!types) return false;
    return Array.from(types).includes("Files");
  }

  document.addEventListener(
    "dragenter",
    (e) => {
      if (currentSettings.dragMode === "disabled" || activeDragItem) return;
      if (!isExternalFileDrag(e)) return;
      osFileDragDepth += 1;
      if (osFileDragDepth === 1 && !dragOverlayOpen) {
        openDragOverlay(null, { isOsFileDrag: true });
      }
    },
    true,
  );

  document.addEventListener(
    "dragleave",
    (e) => {
      if (!dragOverlayFromOsFile) return;
      osFileDragDepth = Math.max(0, osFileDragDepth - 1);
      if (osFileDragDepth === 0 || (e.clientX === 0 && e.clientY === 0 && !e.relatedTarget)) {
        closeDragOverlay();
      }
    },
    true,
  );

  document.addEventListener(
    "drop",
    () => {
      osFileDragDepth = 0;
    },
    true,
  );

  // Alt+Right-Click quick save (pierces transparent overlays via elementsFromPoint)
  document.addEventListener(
    "contextmenu",
    (e) => {
      if (!e.isTrusted || e.button !== 2 || !currentSettings.altRightClickSave) return;
      if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
      if (activeDialog || dragOverlayOpen || isSuzakuHostTarget(e.target)) return;
      const targetEl = e.target instanceof Element ? e.target : e.target?.parentElement || null;
      if (isEditable(targetEl) || e.composedPath().some(isEditable)) return;

      const item = extractMediaAtPoint(e.clientX, e.clientY, targetEl);
      if (!item) return;

      e.preventDefault();
      e.stopPropagation();
      void saveCollectedItem(item);
    },
    true,
  );

  // ---------- "Ask where to save" Modal ----------
  async function openAskWhereToSaveModal(item, preselectedFolderId = "", focusNewFolder = false) {
    const previousFocus = capturePriorHostFocus();
    ensureShadowHost();
    await refreshFolderCache();

    const backdrop = document.createElement("div");
    backdrop.className = "sz-modal-backdrop";

    const modal = document.createElement("div");
    modal.className = "sz-modal";

    let dialog = null;
    const closeModal = () => {
      if (dialog) dialog.close();
    };

    const head = document.createElement("div");
    head.className = "sz-modal-head";
    const titleWrap = document.createElement("div");
    titleWrap.className = "sz-modal-title";
    if (iconUrl) {
      const img = document.createElement("img");
      img.src = iconUrl;
      img.alt = "";
      img.style.cssText = "width:18px;height:18px;border-radius:4px;";
      titleWrap.appendChild(img);
    }
    const titleText = document.createElement("span");
    titleText.id = "sz-save-modal-title";
    titleText.textContent = msg("modal.title", "Save to Suzaku");
    titleWrap.appendChild(titleText);

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "sz-btn-icon";
    closeBtn.textContent = "×";
    closeBtn.setAttribute("aria-label", msg("modal.close", "Close"));
    closeBtn.addEventListener("click", closeModal);
    head.append(titleWrap, closeBtn);

    const body = document.createElement("div");
    body.className = "sz-modal-body";

    if (item.url && item.kind !== "video") {
      const previewBox = document.createElement("div");
      previewBox.className = "sz-preview-box";
      const previewImg = document.createElement("img");
      previewImg.src = item.url;
      previewImg.alt = item.name || "";
      previewImg.referrerPolicy = "no-referrer";
      previewBox.appendChild(previewImg);
      body.appendChild(previewBox);
    }

    const nameField = document.createElement("label");
    nameField.className = "sz-field";
    const nameLbl = document.createElement("span");
    nameLbl.className = "sz-label";
    nameLbl.textContent = msg("modal.name", "Name");
    const nameInput = document.createElement("input");
    nameInput.className = "sz-input";
    nameInput.type = "text";
    nameInput.value = item.name || "";
    nameField.append(nameLbl, nameInput);
    body.appendChild(nameField);

    const folderField = document.createElement("div");
    folderField.className = "sz-field";
    const folderLbl = document.createElement("label");
    folderLbl.className = "sz-label";
    folderLbl.htmlFor = "sz-save-folder-select";
    folderLbl.textContent = msg("modal.folder", "Folder");
    const folderFilterInput = document.createElement("input");
    folderFilterInput.type = "search";
    folderFilterInput.className = "sz-input";
    folderFilterInput.placeholder = msg("overlay.filterFoldersPlaceholder", "Filter folders…");
    folderFilterInput.setAttribute("aria-label", msg("overlay.filterFolders", "Filter folders"));
    const folderRow = document.createElement("div");
    folderRow.className = "sz-row";
    const folderSelect = document.createElement("select");
    folderSelect.id = "sz-save-folder-select";
    folderSelect.className = "sz-input";
    folderSelect.style.flex = "1";

    const fillSelect = (selectedId, query = "") => {
      const q = String(query || "").trim().toLowerCase();
      const matched = [];
      for (const f of cachedFolders) {
        if (q) {
          const name = String(f.name || "").toLowerCase();
          const label = String(f.label || "").toLowerCase();
          if (!name.includes(q) && !label.includes(q)) continue;
        }
        matched.push(f);
      }
      const limit = q ? 500 : 200;
      const truncated = matched.length > limit;
      const visible = truncated ? matched.slice(0, limit) : matched;
      if (selectedId && !visible.some((f) => f.id === selectedId)) {
        const selected = cachedFolders.find((f) => f.id === selectedId);
        if (selected) visible.unshift(selected);
      }
      folderSelect.replaceChildren();
      const rootOpt = document.createElement("option");
      rootOpt.value = "";
      rootOpt.textContent = msg("batch.folderRoot", "(Library Root / Unfiled)");
      folderSelect.appendChild(rootOpt);
      for (const f of visible) {
        const opt = document.createElement("option");
        opt.value = f.id;
        opt.textContent = f.label || f.name;
        if (f.isLocked) opt.disabled = true;
        folderSelect.appendChild(opt);
      }
      if (truncated) {
        const hintOpt = document.createElement("option");
        hintOpt.value = "";
        hintOpt.disabled = true;
        hintOpt.textContent = msg(
          "folder.truncatedHint",
          "Showing {shown} of {total} — type to filter more…",
          { shown: visible.length, total: matched.length },
        );
        folderSelect.appendChild(hintOpt);
      }
      folderSelect.value = selectedId || "";
    };
    fillSelect(preselectedFolderId || currentSettings.folderId || "", "");
    folderFilterInput.addEventListener("input", () => {
      fillSelect(folderSelect.value, folderFilterInput.value);
    });
    folderFilterInput.addEventListener("keydown", (e) => {
      if (e.key === "ArrowDown" || e.key === "Enter") {
        e.preventDefault();
        folderSelect.focus();
      }
    });

    const createRow = document.createElement("div");
    createRow.id = "sz-save-new-folder-row";
    createRow.className = "sz-inline-create";
    createRow.style.display = focusNewFolder ? "flex" : "none";

    const newFolderToggle = document.createElement("button");
    newFolderToggle.type = "button";
    newFolderToggle.className = "sz-btn";
    newFolderToggle.textContent = msg("batch.newFolder", "+ New");
    newFolderToggle.setAttribute("aria-controls", createRow.id);
    newFolderToggle.setAttribute("aria-expanded", String(Boolean(focusNewFolder)));
    folderRow.append(folderSelect, newFolderToggle);

    const newFolderInput = document.createElement("input");
    newFolderInput.type = "text";
    newFolderInput.className = "sz-input";
    newFolderInput.placeholder = msg("overlay.createFolderPlaceholder", "New folder name…");
    newFolderInput.setAttribute("aria-label", msg("batch.newFolderInputLabel", "New folder name"));
    const createConfirmBtn = document.createElement("button");
    createConfirmBtn.type = "button";
    createConfirmBtn.className = "sz-btn sz-btn-primary";
    createConfirmBtn.textContent = msg("overlay.createBtn", "Create");
    createRow.append(newFolderInput, createConfirmBtn);

    const setCreateRowOpen = (isOpen) => {
      createRow.style.display = isOpen ? "flex" : "none";
      newFolderToggle.setAttribute("aria-expanded", String(Boolean(isOpen)));
    };

    newFolderToggle.addEventListener("click", () => {
      const nextOpen = createRow.style.display === "none";
      setCreateRowOpen(nextOpen);
      if (nextOpen) newFolderInput.focus();
    });

    const handleCreateFolder = async () => {
      const folderName = newFolderInput.value.trim();
      if (!folderName) return;
      createConfirmBtn.disabled = true;
      const res = await sendRuntime({
        type: "suzaku:create-folder",
        folderName,
        parent: folderSelect.value || undefined,
      });
      createConfirmBtn.disabled = false;
      if (res && res.ok) {
        cachedFolders = res.folders || cachedFolders;
        cachedQuickFolders = res.quickFolders || cachedQuickFolders;
        fillSelect(String(res.folder.id), folderFilterInput.value);
        newFolderInput.value = "";
        setCreateRowOpen(false);
        folderSelect.focus();
      } else {
        showToast(res?.error || msg("batch.errCreateFolder", "Failed to create folder."), "error");
      }
    };
    createConfirmBtn.addEventListener("click", () => void handleCreateFolder());
    newFolderInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void handleCreateFolder();
      }
    });

    folderField.append(folderLbl, folderFilterInput, folderRow, createRow);
    body.appendChild(folderField);

    const tagsField = document.createElement("label");
    tagsField.className = "sz-field";
    const tagsLbl = document.createElement("span");
    tagsLbl.className = "sz-label";
    tagsLbl.textContent = msg("modal.tags", "Tags");
    const tagsInput = document.createElement("input");
    tagsInput.className = "sz-input";
    tagsInput.type = "text";
    tagsInput.placeholder = msg("prefs.defaultTagsPlaceholder", "reference, web, inspiration");
    tagsInput.value = currentSettings.defaultTags || "";
    tagsField.append(tagsLbl, tagsInput);
    body.appendChild(tagsField);

    let rating = 0;
    const starField = document.createElement("div");
    starField.className = "sz-field";
    const starLbl = document.createElement("span");
    starLbl.id = "sz-save-rating-label";
    starLbl.className = "sz-label";
    starLbl.textContent = msg("modal.rating", "Rating");
    const starsRow = document.createElement("div");
    starsRow.className = "sz-stars";
    starsRow.setAttribute("role", "group");
    starsRow.setAttribute("aria-labelledby", starLbl.id);
    const starBtns = [];
    const paintStars = () => {
      starBtns.forEach((btn, idx) => {
        btn.classList.toggle("active", idx < rating);
        btn.setAttribute("aria-pressed", String(idx + 1 === rating));
      });
    };
    for (let s = 1; s <= 5; s += 1) {
      const sb = document.createElement("button");
      sb.type = "button";
      sb.className = "sz-star";
      sb.textContent = "★";
      const label = msg("modal.stars", "{count} of 5 stars", { count: s });
      sb.title = label;
      sb.setAttribute("aria-label", label);
      sb.setAttribute("aria-pressed", "false");
      sb.addEventListener("click", () => {
        rating = rating === s ? 0 : s;
        paintStars();
      });
      starBtns.push(sb);
      starsRow.appendChild(sb);
    }
    paintStars();
    starField.append(starLbl, starsRow);
    body.appendChild(starField);

    const noteField = document.createElement("label");
    noteField.className = "sz-field";
    const noteLbl = document.createElement("span");
    noteLbl.className = "sz-label";
    noteLbl.textContent = msg("modal.note", "Note");
    const noteInput = document.createElement("textarea");
    noteInput.className = "sz-textarea";
    noteInput.placeholder = msg("modal.notePlaceholder", "Optional note…");
    noteField.append(noteLbl, noteInput);
    body.appendChild(noteField);

    const foot = document.createElement("div");
    foot.className = "sz-modal-foot";
    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.className = "sz-btn";
    cancelBtn.textContent = msg("modal.cancel", "Cancel");
    cancelBtn.addEventListener("click", closeModal);

    const saveBtn = document.createElement("button");
    saveBtn.type = "button";
    saveBtn.className = "sz-btn sz-btn-primary";
    saveBtn.textContent = msg("modal.save", "Save");
    saveBtn.addEventListener("click", async () => {
      saveBtn.disabled = true;
      await saveCollectedItem(item, {
        name: nameInput.value.trim() || item.name,
        folderId: folderSelect.value,
        tags: tagsInput.value,
        star: rating > 0 ? rating : undefined,
        annotation: noteInput.value.trim() || undefined,
        forceDirect: true,
      });
      closeModal();
    });
    foot.append(cancelBtn, saveBtn);

    modal.append(head, body, foot);
    backdrop.appendChild(modal);

    dialog = openOverlayDialog({
      layer: modalLayer,
      mountEl: backdrop,
      dialogEl: modal,
      labelledById: titleText.id,
      backdropEl: backdrop,
      initialFocusEl: focusNewFolder ? newFolderInput : tagsInput,
      previousFocus,
    });
  }

  // ---------- In-Page Batch Save Modal (delegates to shared lib/page-scanner.js in background) ----------
  let activeInPageBatchProgress = null;

  function collectFallbackDocumentMedia() {
    const results = [];
    const visitedRoots = new Set();
    const queue = [document];
    const skipBgTags = new Set([
      "SCRIPT",
      "STYLE",
      "NOSCRIPT",
      "META",
      "LINK",
      "HEAD",
      "TITLE",
      "SVG",
      "PATH",
      "IMG",
      "VIDEO",
      "SOURCE",
      "PICTURE",
    ]);
    let bgInspected = 0;
    const MAX_BG_INSPECTED = 6000;
    const MAX_SHADOW_ROOTS = 200;

    while (queue.length > 0 && visitedRoots.size < MAX_SHADOW_ROOTS) {
      const root = queue.shift();
      if (!root || visitedRoots.has(root)) continue;
      visitedRoots.add(root);

      for (const picture of root.querySelectorAll("picture")) {
        const img = picture.querySelector("img");
        const alt = img ? img.alt || img.title || "" : "";
        const imgAttrs = img
          ? resolveImageMediaAttrs(img, picture)
          : { url: "", fallbackUrl: "", preferUrl: false, width: 0, height: 0 };
        for (const source of picture.querySelectorAll("source[srcset], source[data-srcset], source[data-lazy-srcset]")) {
          const hit = firstNonEmptyAttr(source, LAZY_SRCSET_ATTRS);
          if (hit) {
            results.push({
              kind: "image",
              srcset: hit.value,
              url: imgAttrs.url,
              fallbackUrl: imgAttrs.fallbackUrl,
              preferUrl: imgAttrs.preferUrl,
              width: imgAttrs.width,
              height: imgAttrs.height,
              alt,
            });
          }
        }
      }

      for (const img of root.querySelectorAll("img")) {
        const { url, fallbackUrl, srcset, preferUrl, width, height } = resolveImageMediaAttrs(img);
        if (!url && !srcset) continue;
        results.push({
          kind: "image",
          url,
          fallbackUrl,
          srcset,
          preferUrl,
          width,
          height,
          alt: img.alt || img.title || "",
        });
      }

      for (const video of root.querySelectorAll("video")) {
        const poster = video.poster || "";
        const width = video.videoWidth || video.clientWidth || 0;
        const height = video.videoHeight || video.clientHeight || 0;
        const title = video.getAttribute("title") || video.getAttribute("aria-label") || "";
        const urls = [];
        if (video.currentSrc) urls.push(video.currentSrc);
        if (video.getAttribute("src")) urls.push(video.getAttribute("src"));
        for (const source of video.querySelectorAll("source[src]")) {
          const src = source.getAttribute("src");
          if (src) urls.push(src);
        }
        for (const url of urls) {
          results.push({ kind: "video", url, poster, width, height, name: title });
        }
      }

      for (const el of root.querySelectorAll("*")) {
        if (el.shadowRoot && !visitedRoots.has(el.shadowRoot) && visitedRoots.size + queue.length < MAX_SHADOW_ROOTS) {
          queue.push(el.shadowRoot);
        }
        if (bgInspected >= MAX_BG_INSPECTED) continue;
        const tag = String(el.tagName || "").toUpperCase();
        if (skipBgTags.has(tag) || isSuzakuHostTarget(el)) continue;
        const w = el.clientWidth || 0;
        const h = el.clientHeight || 0;
        const inlineBg = el.style?.backgroundImage || "";
        if (w < 32 || h < 32) {
          if (!inlineBg || !inlineBg.includes("url(")) continue;
        }
        bgInspected += 1;
        let bgValue = inlineBg;
        if (!bgValue || !bgValue.includes("url(")) {
          try {
            bgValue = window.getComputedStyle(el).backgroundImage || "";
          } catch {
            bgValue = "";
          }
        }
        for (const bgUrl of extractCssBgImageUrls(bgValue)) {
          results.push({
            kind: "image",
            url: bgUrl,
            width: w,
            height: h,
            alt: el.getAttribute("aria-label") || el.getAttribute("title") || "",
          });
        }
      }
    }
    return results;
  }

  async function openInPageBatchModal() {
    const previousFocus = capturePriorHostFocus();
    await syncSettingsAndMessages();
    let scanRes = await sendRuntime({
      type: "suzaku:scan-page-media",
      pageUrl: window.location.href,
    });
    if (!scanRes || !scanRes.ok || !Array.isArray(scanRes.items)) {
      const rawItems = collectFallbackDocumentMedia();
      scanRes = await sendRuntime({
        type: "suzaku:normalize-scanned-media",
        items: rawItems,
        pageUrl: window.location.href,
      });
    }
    const items = (scanRes?.ok && Array.isArray(scanRes.items) ? scanRes.items : []).map((it) => ({
      ...it,
      selected: true,
    }));
    if (items.length === 0) {
      showToast(msg("batch.emptyPage", "No capturable images or videos found on this page."), "warn");
      return;
    }
    ensureShadowHost();
    await refreshFolderCache();

    let typeFilter = "all";
    let minEdge = 0;

    const backdrop = document.createElement("div");
    backdrop.className = "sz-modal-backdrop";
    const modal = document.createElement("div");
    modal.className = "sz-modal wide";
    let dialog = null;
    const closeModal = () => {
      if (dialog) dialog.close();
    };

    const head = document.createElement("div");
    head.className = "sz-modal-head";
    const titleWrap = document.createElement("div");
    titleWrap.id = "sz-batch-modal-title";
    titleWrap.className = "sz-modal-title";
    titleWrap.textContent = `${msg("action.batchSave", "Batch Save")} (${items.length})`;
    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "sz-btn-icon";
    closeBtn.textContent = "×";
    closeBtn.setAttribute("aria-label", msg("modal.close", "Close"));
    closeBtn.addEventListener("click", closeModal);
    head.append(titleWrap, closeBtn);

    const body = document.createElement("div");
    body.className = "sz-modal-body";

    const controls = document.createElement("div");
    controls.className = "sz-row";
    controls.style.flexWrap = "wrap";
    controls.style.justifyContent = "space-between";

    const imageCount = items.filter((i) => i.kind === "image").length;
    const videoCount = items.filter((i) => i.kind === "video").length;
    const filterGroup = document.createElement("div");
    filterGroup.className = "sz-row";
    filterGroup.setAttribute("role", "group");
    filterGroup.setAttribute("aria-label", msg("batch.filterGroupLabel", "Filter media type"));
    let firstFilterChip = null;
    for (const [val, lbl] of [
      ["all", `${msg("batch.filterAll", "All")} (${items.length})`],
      ["image", `${msg("batch.filterImages", "Images")} (${imageCount})`],
      ["video", `${msg("batch.filterVideos", "Videos")} (${videoCount})`],
    ]) {
      const chip = document.createElement("button");
      chip.type = "button";
      const isInitial = val === "all";
      chip.className = `sz-chip${isInitial ? " active" : ""}`;
      chip.setAttribute("aria-pressed", String(isInitial));
      chip.textContent = lbl;
      chip.addEventListener("click", () => {
        typeFilter = val;
        filterGroup.querySelectorAll(".sz-chip").forEach((c) => {
          c.classList.remove("active");
          c.setAttribute("aria-pressed", "false");
        });
        chip.classList.add("active");
        chip.setAttribute("aria-pressed", "true");
        renderGrid();
      });
      if (!firstFilterChip) firstFilterChip = chip;
      filterGroup.appendChild(chip);
    }

    const sizeSelect = document.createElement("select");
    sizeSelect.className = "sz-input";
    sizeSelect.style.width = "auto";
    sizeSelect.setAttribute("aria-label", msg("batch.sizeFilterLabel", "Minimum dimension"));
    for (const [val, lbl] of [
      ["0", msg("batch.sizeAny", "Any size")],
      ["200", "≥ 200px"],
      ["500", "≥ 500px"],
      ["1000", "≥ 1000px"],
    ]) {
      const opt = document.createElement("option");
      opt.value = val;
      opt.textContent = lbl;
      sizeSelect.appendChild(opt);
    }
    sizeSelect.addEventListener("change", () => {
      minEdge = Number(sizeSelect.value) || 0;
      renderGrid();
    });

    const selRow = document.createElement("div");
    selRow.className = "sz-row";
    const allBtn = document.createElement("button");
    allBtn.type = "button";
    allBtn.className = "sz-btn";
    allBtn.textContent = msg("batch.selectAll", "All");
    const noneBtn = document.createElement("button");
    noneBtn.type = "button";
    noneBtn.className = "sz-btn";
    noneBtn.textContent = msg("batch.selectNone", "None");
    selRow.append(sizeSelect, allBtn, noneBtn);
    controls.append(filterGroup, selRow);

    const metaRow = document.createElement("div");
    metaRow.className = "sz-row";
    metaRow.style.flexWrap = "wrap";
    const folderFilterInput = document.createElement("input");
    folderFilterInput.type = "search";
    folderFilterInput.className = "sz-input";
    folderFilterInput.style.flex = "0 1 150px";
    folderFilterInput.placeholder = msg("overlay.filterFoldersPlaceholder", "Filter folders…");
    folderFilterInput.setAttribute("aria-label", msg("overlay.filterFolders", "Filter folders"));
    const folderSelect = document.createElement("select");
    folderSelect.className = "sz-input";
    folderSelect.style.flex = "1";
    folderSelect.setAttribute("aria-label", msg("batch.folderLabel", "Destination Folder"));

    const fillBatchFolders = (selectedId, query = "") => {
      const q = String(query || "").trim().toLowerCase();
      const matched = [];
      for (const f of cachedFolders) {
        if (q) {
          const name = String(f.name || "").toLowerCase();
          const label = String(f.label || "").toLowerCase();
          if (!name.includes(q) && !label.includes(q)) continue;
        }
        matched.push(f);
      }
      const limit = q ? 500 : 200;
      const truncated = matched.length > limit;
      const visible = truncated ? matched.slice(0, limit) : matched;
      if (selectedId && !visible.some((f) => f.id === selectedId)) {
        const selected = cachedFolders.find((f) => f.id === selectedId);
        if (selected) visible.unshift(selected);
      }
      folderSelect.replaceChildren();
      const rootOpt = document.createElement("option");
      rootOpt.value = "";
      rootOpt.textContent = msg("batch.folderRoot", "(Library Root / Unfiled)");
      folderSelect.appendChild(rootOpt);
      for (const f of visible) {
        const opt = document.createElement("option");
        opt.value = f.id;
        opt.textContent = f.label || f.name;
        if (f.isLocked) opt.disabled = true;
        folderSelect.appendChild(opt);
      }
      if (truncated) {
        const hintOpt = document.createElement("option");
        hintOpt.value = "";
        hintOpt.disabled = true;
        hintOpt.textContent = msg(
          "folder.truncatedHint",
          "Showing {shown} of {total} — type to filter more…",
          { shown: visible.length, total: matched.length },
        );
        folderSelect.appendChild(hintOpt);
      }
      folderSelect.value = selectedId || "";
    };
    fillBatchFolders(currentSettings.folderId || "", "");
    folderFilterInput.addEventListener("input", () => {
      fillBatchFolders(folderSelect.value, folderFilterInput.value);
    });
    folderFilterInput.addEventListener("keydown", (e) => {
      if (e.key === "ArrowDown" || e.key === "Enter") {
        e.preventDefault();
        folderSelect.focus();
      }
    });

    const tagsInput = document.createElement("input");
    tagsInput.type = "text";
    tagsInput.className = "sz-input";
    tagsInput.style.flex = "1";
    tagsInput.placeholder = msg("batch.tagsPlaceholder", "Tags (comma-separated)");
    tagsInput.setAttribute("aria-label", msg("batch.tagsLabel", "Tags (comma-separated)"));
    tagsInput.value = currentSettings.defaultTags || "";
    metaRow.append(folderFilterInput, folderSelect, tagsInput);

    const grid = document.createElement("div");
    grid.className = "sz-batch-grid";

    const foot = document.createElement("div");
    foot.className = "sz-modal-foot";
    const summaryEl = document.createElement("span");
    summaryEl.style.marginRight = "auto";
    summaryEl.style.fontSize = "11.5px";
    summaryEl.style.color = "var(--muted)";
    let activeBatchId = null;
    let batchSaving = false;

    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.className = "sz-btn";
    cancelBtn.textContent = msg("modal.cancel", "Cancel");
    cancelBtn.addEventListener("click", () => {
      if (batchSaving && activeBatchId) {
        cancelBtn.disabled = true;
        cancelBtn.textContent = msg("batch.cancelling", "Cancelling…");
        void sendRuntime({ type: "suzaku:cancel-batch-save", batchId: activeBatchId });
        return;
      }
      closeModal();
    });
    const saveBtn = document.createElement("button");
    saveBtn.type = "button";
    saveBtn.className = "sz-btn sz-btn-primary";
    foot.append(summaryEl, cancelBtn, saveBtn);

    const visibleItems = () =>
      items.filter((i) => {
        if (typeFilter !== "all" && i.kind !== typeFilter) return false;
        if (minEdge > 0 && Math.max(i.width, i.height) < minEdge) return false;
        return true;
      });

    const uploadableItems = () => visibleItems().filter((i) => Boolean(i.selected));

    const updateSaveBtn = () => {
      const visible = visibleItems();
      const count = visible.filter((i) => Boolean(i.selected)).length;
      summaryEl.textContent =
        visible.length < items.length
          ? msg(
              "batch.summaryFiltered",
              "{selected} of {visible} shown selected ({total} total)",
              { selected: count, visible: visible.length, total: items.length },
            )
          : msg("batch.summary", "{selected} of {total} selected", {
              selected: count,
              total: items.length,
            });
      saveBtn.textContent = msg("batch.saveSelected", "Save Selected ({count})", { count });
      saveBtn.disabled = count === 0;
    };

    const renderGrid = () => {
      grid.replaceChildren();
      const visible = visibleItems();
      if (visible.length === 0) {
        const empty = document.createElement("div");
        empty.className = "sz-batch-empty";
        empty.textContent = msg("batch.emptyFiltered", "No media matches the current filters.");
        grid.appendChild(empty);
        updateSaveBtn();
        return;
      }
      for (const item of visible) {
        const card = document.createElement("label");
        card.className = `sz-batch-card${item.selected ? " selected" : ""}`;

        const thumbWrap = document.createElement("div");
        thumbWrap.className = "sz-batch-thumb-wrap";
        if (item.kind === "image" || item.poster) {
          const thumb = document.createElement("img");
          thumb.className = "sz-batch-thumb";
          thumb.loading = "lazy";
          thumb.referrerPolicy = "no-referrer";
          thumb.src = item.kind === "image" ? item.url : item.poster;
          thumb.alt = item.name || "";
          thumbWrap.appendChild(thumb);
        } else {
          const ph = document.createElement("span");
          ph.className = "sz-batch-video-ph";
          ph.textContent = msg("batch.videoLabel", "VIDEO");
          thumbWrap.appendChild(ph);
        }

        const cb = document.createElement("input");
        cb.type = "checkbox";
        cb.className = "sz-batch-check";
        cb.checked = item.selected;
        cb.addEventListener("change", () => {
          item.selected = cb.checked;
          card.classList.toggle("selected", item.selected);
          updateSaveBtn();
        });
        thumbWrap.appendChild(cb);

        const meta = document.createElement("div");
        meta.className = "sz-batch-meta";
        meta.textContent =
          item.width > 0 && item.height > 0
            ? `${item.width}×${item.height} · ${item.name || item.kind}`
            : item.name || item.kind;
        card.append(thumbWrap, meta);
        grid.appendChild(card);
      }
      updateSaveBtn();
    };

    allBtn.addEventListener("click", () => {
      for (const item of visibleItems()) item.selected = true;
      renderGrid();
    });
    noneBtn.addEventListener("click", () => {
      for (const item of items) item.selected = false;
      renderGrid();
    });

    saveBtn.addEventListener("click", async () => {
      const chosen = uploadableItems();
      if (chosen.length === 0 || batchSaving) return;
      batchSaving = true;
      const myBatchId = `page-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
      activeBatchId = myBatchId;
      saveBtn.disabled = true;
      saveBtn.textContent = msg("batch.savingCount", "Saving {count}…", { count: chosen.length });
      activeInPageBatchProgress = {
        batchId: myBatchId,
        handler: (evt) => {
          if (evt.batchId === myBatchId && evt.total > 0) {
            saveBtn.textContent = msg("batch.savingProgress", "Saving {uploaded}/{total}…", {
              uploaded: evt.uploaded ?? 0,
              total: evt.total,
            });
          }
        },
      };
      const res = await sendRuntime({
        type: "suzaku:batch-save",
        payload: {
          batchId: myBatchId,
          notifyTabProgress: true,
          items: chosen,
          folderId: folderSelect.value,
          tags: tagsInput.value,
          pageUrl: window.location.href,
        },
      });
      if (activeInPageBatchProgress?.batchId === myBatchId) {
        activeInPageBatchProgress = null;
      }
      batchSaving = false;
      activeBatchId = null;
      closeModal();
      if (res && res.ok) {
        const { succeeded, failed, total } = res.outcome;
        const toastMsg = failed
          ? msg("batch.statusSavedWithFailures", "Saved {succeeded}/{total} ({failed} failed).", {
              succeeded,
              total,
              failed,
            })
          : msg("batch.statusSaved", "Saved {succeeded}/{total}.", { succeeded, total });
        showToast(toastMsg, failed === 0 ? "ok" : succeeded > 0 ? "warn" : "error");
      } else if (res?.code === "ABORTED") {
        const savedCount = res.outcome?.succeeded ?? res.params?.succeeded ?? 0;
        const failedCount = res.outcome?.failed ?? res.params?.failed ?? 0;
        const totalCount = res.outcome?.total ?? res.params?.total ?? chosen.length;
        const cancelMsg =
          failedCount > 0
            ? msg(
                "batch.statusCancelledPartial",
                "Cancelled ({succeeded} saved, {failed} failed of {total}).",
                { succeeded: savedCount, failed: failedCount, total: totalCount },
              )
            : savedCount > 0
              ? msg("batch.statusCancelledSaved", "Cancelled ({succeeded} of {total} saved).", {
                  succeeded: savedCount,
                  total: totalCount,
                })
              : msg("batch.statusCancelled", "Batch save cancelled.");
        showToast(cancelMsg, "warn");
      } else {
        showToast(res?.error || msg("batch.errSaveFailed", "Batch save failed."), "error");
      }
    });

    body.append(controls, metaRow, grid);
    modal.append(head, body, foot);
    backdrop.appendChild(modal);
    renderGrid();

    dialog = openOverlayDialog({
      layer: modalLayer,
      mountEl: backdrop,
      dialogEl: modal,
      labelledById: titleWrap.id,
      backdropEl: backdrop,
      initialFocusEl: firstFilterChip || closeBtn,
      previousFocus,
      onClose: () => {
        if (batchSaving && activeBatchId) {
          const toCancel = activeBatchId;
          batchSaving = false;
          activeBatchId = null;
          if (activeInPageBatchProgress?.batchId === toCancel) {
            activeInPageBatchProgress = null;
          }
          void sendRuntime({ type: "suzaku:cancel-batch-save", batchId: toCancel });
        }
      },
    });
  }

  // ---------- Screenshot Helpers (Area, Visible, Full Page — Math Delegated to lib/capture-math.js) ----------
  function nextFrames(count = 2) {
    return new Promise((resolve) => {
      let left = count;
      const step = () => {
        left -= 1;
        if (left <= 0) resolve();
        else requestAnimationFrame(step);
      };
      requestAnimationFrame(step);
    });
  }

  function loadImageFromDataUrl(dataUrl) {
    return new Promise((resolve, reject) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => reject(new Error("Failed to decode captured frame."));
      img.src = dataUrl;
    });
  }

  function encodeCanvasWithFormat(canvas, format) {
    const isValidImageDataUrl = (val) =>
      typeof val === "string" && val.startsWith("data:image/") && val.length <= MAX_CANVAS_DATA_URL_LEN;
    const preferJpeg = format && format.mime === "image/jpeg";
    const quality = format?.canvasQuality ?? 0.92;
    let encoded = preferJpeg
      ? canvas.toDataURL("image/jpeg", quality)
      : canvas.toDataURL("image/png");
    if (!isValidImageDataUrl(encoded)) {
      encoded = canvas.toDataURL("image/jpeg", 0.9);
    }
    if (!isValidImageDataUrl(encoded)) {
      encoded = canvas.toDataURL("image/jpeg", 0.78);
    }
    if (!isValidImageDataUrl(encoded)) {
      throw new Error(msg("capture.errTooLarge", "Captured image exceeds the upload size limit."));
    }
    return encoded;
  }

  async function captureVisibleViewport() {
    if (visibleCaptureActive || pageCaptureActive || areaCaptureActive) return;
    visibleCaptureActive = true;
    try {
      await syncSettingsAndMessages();
      const res = await withHostHidden(() =>
        sendRuntime({ type: "suzaku:capture-visible-tab", format: "png" }),
      );
      if (!res || !res.ok || !res.dataUrl) {
        showToast(res?.error || msg("capture.errFailed", "Screenshot capture failed."), "error");
        return;
      }
      const img = await loadImageFromDataUrl(res.dataUrl);
      const mathRes = await sendRuntime({
        type: "suzaku:compute-visible-size",
        imageWidth: img.naturalWidth,
        imageHeight: img.naturalHeight,
        viewportWidth: window.innerWidth,
        viewportHeight: window.innerHeight,
        dpr: window.devicePixelRatio || 1,
        pageTitle: document.title || window.location.hostname || "",
      });
      if (!mathRes || !mathRes.ok) {
        throw new Error(mathRes?.error || "Could not compute screenshot size.");
      }

      const canvas = document.createElement("canvas");
      canvas.width = mathRes.size.outWidth;
      canvas.height = mathRes.size.outHeight;
      const ctx = canvas.getContext("2d");
      ctx.drawImage(
        img,
        0,
        0,
        img.naturalWidth,
        img.naturalHeight,
        0,
        0,
        mathRes.size.outWidth,
        mathRes.size.outHeight,
      );
      const encoded = encodeCanvasWithFormat(canvas, mathRes.format);

      await saveCollectedItem({
        kind: "image",
        url: encoded,
        isDataUrl: true,
        name: mathRes.name,
        website: window.location.href,
        referer: window.location.href,
      });
    } catch (err) {
      showToast(err?.message || msg("capture.errVisibleFailed", "Visible capture failed."), "error");
    } finally {
      visibleCaptureActive = false;
    }
  }

  async function commitAreaCapture(selection) {
    const res = await withHostHidden(() =>
      sendRuntime({ type: "suzaku:capture-visible-tab", format: "png" }),
    );
    if (!res || !res.ok || !res.dataUrl) {
      showToast(res?.error || msg("capture.errAreaFailed", "Area capture failed."), "error");
      return;
    }

    try {
      const img = await loadImageFromDataUrl(res.dataUrl);
      const mathRes = await sendRuntime({
        type: "suzaku:compute-crop-rect",
        selection,
        viewport: { width: window.innerWidth || 1, height: window.innerHeight || 1 },
        imageSize: { width: img.naturalWidth, height: img.naturalHeight },
        dpr: window.devicePixelRatio || 1,
        pageTitle: document.title || window.location.hostname || "",
      });
      if (!mathRes || !mathRes.ok) {
        throw new Error(mathRes?.error || msg("capture.errTooSmall", "Selection area is too small."));
      }
      const { sx, sy, sw, sh, outWidth, outHeight } = mathRes.rect;

      const canvas = document.createElement("canvas");
      canvas.width = outWidth;
      canvas.height = outHeight;
      const ctx = canvas.getContext("2d");
      ctx.drawImage(img, sx, sy, sw, sh, 0, 0, outWidth, outHeight);
      const encoded = encodeCanvasWithFormat(canvas, mathRes.format);

      await saveCollectedItem({
        kind: "image",
        url: encoded,
        isDataUrl: true,
        name: mathRes.name,
        website: window.location.href,
        referer: window.location.href,
      });
    } catch (err) {
      showToast(err?.message || "Failed to crop screenshot.", "error");
    }
  }

  function startAreaCapture() {
    if (areaCaptureActive || visibleCaptureActive || pageCaptureActive) return;
    const previousFocus = capturePriorHostFocus();
    ensureShadowHost();
    areaCaptureActive = true;

    const vw = Math.max(1, window.innerWidth);
    const vh = Math.max(1, window.innerHeight);
    const defaultW = Math.min(vw, Math.max(120, Math.min(480, Math.round(vw * 0.5))));
    const defaultH = Math.min(vh, Math.max(90, Math.min(320, Math.round(vh * 0.45))));
    let rectLeft = Math.max(0, Math.round((vw - defaultW) / 2));
    let rectTop = Math.max(0, Math.round((vh - defaultH) / 2));
    let rectWidth = Math.min(defaultW, vw - rectLeft);
    let rectHeight = Math.min(defaultH, vh - rectTop);

    const overlay = document.createElement("div");
    overlay.className = "sz-area-overlay";

    const toolbar = document.createElement("div");
    toolbar.className = "sz-area-toolbar";

    const titleEl = document.createElement("span");
    titleEl.id = "sz-area-capture-title";
    titleEl.className = "sz-area-toolbar-title";
    titleEl.textContent = msg("action.captureArea", "Capture Area");

    const hintEl = document.createElement("span");
    hintEl.className = "sz-area-toolbar-hint";
    hintEl.id = "sz-area-instructions";
    overlay.setAttribute("aria-describedby", hintEl.id);
    hintEl.textContent = msg("capture.instructions", "Drag or enable two-click mode. Arrows move, Shift+Arrows resize, Esc cancels.");

    const actions = document.createElement("div");
    actions.className = "sz-area-toolbar-actions";

    const captureBtn = document.createElement("button");
    captureBtn.type = "button";
    captureBtn.className = "sz-btn sz-btn-primary";
    captureBtn.textContent = msg("capture.confirm", "Capture");

    const fullViewportBtn = document.createElement("button");
    fullViewportBtn.type = "button";
    fullViewportBtn.className = "sz-btn";
    fullViewportBtn.textContent = msg("capture.fullViewport", "Full viewport");

    const twoClickBtn = document.createElement("button");
    twoClickBtn.type = "button";
    twoClickBtn.className = "sz-btn";
    twoClickBtn.textContent = msg("capture.twoClickMode", "Two-click mode");
    twoClickBtn.setAttribute("aria-pressed", "false");

    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.className = "sz-btn";
    cancelBtn.textContent = msg("modal.cancel", "Cancel");

    actions.append(captureBtn, fullViewportBtn, twoClickBtn, cancelBtn);
    toolbar.append(titleEl, hintEl, actions);

    // Prevent toolbar pointer events from triggering drag/corner selection on the overlay.
    toolbar.addEventListener("pointerdown", (e) => e.stopPropagation());
    toolbar.addEventListener("pointerup", (e) => e.stopPropagation());
    toolbar.addEventListener("click", (e) => e.stopPropagation());

    const box = document.createElement("div");
    box.className = "sz-area-box";

    const dims = document.createElement("div");
    dims.className = "sz-area-dims";

    const cornerMarker = document.createElement("div");
    cornerMarker.className = "sz-area-corner";
    cornerMarker.style.display = "none";

    const liveStatus = document.createElement("div");
    liveStatus.className = "sz-sr-only";
    liveStatus.setAttribute("role", "status");
    liveStatus.setAttribute("aria-live", "polite");
    liveStatus.setAttribute("aria-atomic", "true");

    overlay.append(toolbar, box, dims, cornerMarker, liveStatus);

    let dragging = false;
    let twoClickMode = false;
    let firstCorner = null;
    let prevRect = null;
    let startX = rectLeft;
    let startY = rectTop;
    let curX = rectLeft + rectWidth;
    let curY = rectTop + rectHeight;
    let announceTimer = null;
    let dialog = null;

    const announceStatus = (text, immediate = false) => {
      if (announceTimer) {
        clearTimeout(announceTimer);
        announceTimer = null;
      }
      if (immediate) {
        liveStatus.textContent = text;
        return;
      }
      announceTimer = setTimeout(() => {
        announceTimer = null;
        if (areaCaptureActive && liveStatus.isConnected) {
          liveStatus.textContent = text;
        }
      }, 150);
    };

    const setRect = (left, top, width, height, { announce = false, immediate = false, minSize = 2 } = {}) => {
      const curVw = Math.max(1, window.innerWidth);
      const curVh = Math.max(1, window.innerHeight);
      const clampedW = Math.max(Math.min(minSize, curVw), Math.min(curVw, Math.round(width)));
      const clampedH = Math.max(Math.min(minSize, curVh), Math.min(curVh, Math.round(height)));
      const clampedL = Math.max(0, Math.min(curVw - clampedW, Math.round(left)));
      const clampedT = Math.max(0, Math.min(curVh - clampedH, Math.round(top)));

      rectLeft = clampedL;
      rectTop = clampedT;
      rectWidth = clampedW;
      rectHeight = clampedH;

      box.style.display = "block";
      box.style.left = `${rectLeft}px`;
      box.style.top = `${rectTop}px`;
      box.style.width = `${rectWidth}px`;
      box.style.height = `${rectHeight}px`;

      const dpr = Number.isFinite(window.devicePixelRatio) ? window.devicePixelRatio : 1;
      const scaleLabel = currentSettings.retinaCapture && dpr > 1 ? ` (${Math.min(2, dpr)}x)` : "";
      dims.style.display = "block";
      dims.textContent = `${rectWidth} × ${rectHeight} px${scaleLabel}`;
      dims.style.left = `${Math.min(curVw - 140, Math.max(8, rectLeft))}px`;
      dims.style.top = `${Math.max(8, rectTop - 28)}px`;

      if (announce) {
        announceStatus(
          msg("capture.selection", "Selection {w} by {h} pixels at {x}, {y}", {
            w: rectWidth, h: rectHeight, x: rectLeft, y: rectTop,
          }),
          immediate,
        );
      }
    };

    const setRectFromPoints = (x1, y1, x2, y2, opts) => {
      const curVw = Math.max(1, window.innerWidth);
      const curVh = Math.max(1, window.innerHeight);
      const cx1 = Math.max(0, Math.min(curVw, x1));
      const cy1 = Math.max(0, Math.min(curVh, y1));
      const cx2 = Math.max(0, Math.min(curVw, x2));
      const cy2 = Math.max(0, Math.min(curVh, y2));
      const left = Math.min(cx1, cx2);
      const top = Math.min(cy1, cy2);
      const width = Math.abs(cx2 - cx1);
      const height = Math.abs(cy2 - cy1);
      setRect(left, top, width, height, { ...opts, minSize: 0 });
    };

    const closeCapture = () => {
      if (dialog) dialog.close();
    };

    const confirmCurrentSelection = () => {
      if (rectWidth < 2 || rectHeight < 2) {
        showToast(msg("capture.errTooSmall", "Selection area is too small."), "warn");
        return;
      }
      const selection = {
        x1: rectLeft,
        y1: rectTop,
        x2: rectLeft + rectWidth,
        y2: rectTop + rectHeight,
      };
      closeCapture();
      void commitAreaCapture(selection);
    };

    captureBtn.addEventListener("click", confirmCurrentSelection);
    cancelBtn.addEventListener("click", closeCapture);
    fullViewportBtn.addEventListener("click", () => {
      firstCorner = null;
      cornerMarker.style.display = "none";
      setRect(0, 0, window.innerWidth, window.innerHeight, { announce: true, immediate: true });
    });
    twoClickBtn.addEventListener("click", () => {
      twoClickMode = !twoClickMode;
      twoClickBtn.setAttribute("aria-pressed", String(twoClickMode));
      firstCorner = null;
      cornerMarker.style.display = "none";
      announceStatus(
        twoClickMode
          ? msg("capture.first", "Click the first corner.")
          : msg("capture.disabled", "Two-click mode disabled."),
        true,
      );
    });

    overlay.addEventListener("pointerdown", (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      if (twoClickMode) {
        const px = Math.max(0, Math.min(window.innerWidth, e.clientX));
        const py = Math.max(0, Math.min(window.innerHeight, e.clientY));
        if (!firstCorner) {
          firstCorner = { x: px, y: py };
          cornerMarker.style.left = `${px}px`;
          cornerMarker.style.top = `${py}px`;
          cornerMarker.style.display = "block";
          announceStatus(
            msg("capture.opposite", "Click the opposite corner."),
            true,
          );
        } else {
          setRectFromPoints(firstCorner.x, firstCorner.y, px, py, {
            announce: true,
            immediate: true,
          });
          firstCorner = null;
          cornerMarker.style.display = "none";
        }
        return;
      }
      dragging = true;
      prevRect = { left: rectLeft, top: rectTop, width: rectWidth, height: rectHeight };
      startX = curX = e.clientX;
      startY = curY = e.clientY;
      try {
        overlay.setPointerCapture(e.pointerId);
      } catch {
        // Ignore synthetic pointer events without an active pointer ID.
      }
      setRectFromPoints(startX, startY, curX, curY);
    });

    overlay.addEventListener("pointermove", (e) => {
      if (twoClickMode && firstCorner) {
        const px = Math.max(0, Math.min(window.innerWidth, e.clientX));
        const py = Math.max(0, Math.min(window.innerHeight, e.clientY));
        setRectFromPoints(firstCorner.x, firstCorner.y, px, py);
        return;
      }
      if (!dragging) return;
      curX = Math.max(0, Math.min(window.innerWidth, e.clientX));
      curY = Math.max(0, Math.min(window.innerHeight, e.clientY));
      setRectFromPoints(startX, startY, curX, curY);
    });

    overlay.addEventListener("pointercancel", () => {
      if (dragging && prevRect) {
        setRect(prevRect.left, prevRect.top, prevRect.width, prevRect.height);
      }
      dragging = false;
      prevRect = null;
    });

    overlay.addEventListener("pointerup", (e) => {
      if (!dragging) return;
      dragging = false;
      curX = Math.max(0, Math.min(window.innerWidth, e.clientX));
      curY = Math.max(0, Math.min(window.innerHeight, e.clientY));
      const selection = { x1: startX, y1: startY, x2: curX, y2: curY };

      if (Math.abs(curX - startX) < 2 || Math.abs(curY - startY) < 2) {
        if (prevRect) {
          setRect(prevRect.left, prevRect.top, prevRect.width, prevRect.height);
        }
        prevRect = null;
        return;
      }
      prevRect = null;

      closeCapture();
      void commitAreaCapture(selection);
    });

    const handleCaptureKeyDown = (e) => {
      if (e.ctrlKey || e.metaKey) return;
      const step = e.altKey ? 1 : 10;
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        if (e.shiftKey) {
          setRect(rectLeft, rectTop, rectWidth - step, rectHeight, { announce: true });
        } else {
          setRect(rectLeft - step, rectTop, rectWidth, rectHeight, { announce: true });
        }
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        if (e.shiftKey) {
          setRect(rectLeft, rectTop, rectWidth + step, rectHeight, { announce: true });
        } else {
          setRect(rectLeft + step, rectTop, rectWidth, rectHeight, { announce: true });
        }
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        if (e.shiftKey) {
          setRect(rectLeft, rectTop, rectWidth, rectHeight - step, { announce: true });
        } else {
          setRect(rectLeft, rectTop - step, rectWidth, rectHeight, { announce: true });
        }
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        if (e.shiftKey) {
          setRect(rectLeft, rectTop, rectWidth, rectHeight + step, { announce: true });
        } else {
          setRect(rectLeft, rectTop + step, rectWidth, rectHeight, { announce: true });
        }
      } else if (e.key === "Enter") {
        const active = shadowRoot ? shadowRoot.activeElement : null;
        if (active && active.tagName === "BUTTON") {
          return;
        }
        e.preventDefault();
        confirmCurrentSelection();
      }
    };

    dialog = openOverlayDialog({
      layer: captureLayer,
      mountEl: overlay,
      dialogEl: overlay,
      labelledById: titleEl.id,
      initialFocusEl: captureBtn,
      previousFocus,
      onKeyDown: handleCaptureKeyDown,
      onClose: () => {
        areaCaptureActive = false;
        if (announceTimer) {
          clearTimeout(announceTimer);
          announceTimer = null;
        }
      },
    });

    setRect(rectLeft, rectTop, rectWidth, rectHeight, { announce: true, immediate: true });
  }

  async function findFixedOrStickyElements(existingMap = null) {
    const fixedMap = existingMap || new Map();
    const skipTags = new Set([
      "SCRIPT",
      "STYLE",
      "NOSCRIPT",
      "META",
      "LINK",
      "HEAD",
      "TITLE",
      "BR",
      "OPTION",
    ]);
    const visitedRoots = new Set();
    const roots = [document];
    let processed = 0;

    while (roots.length > 0 && visitedRoots.size < 200) {
      const root = roots.shift();
      if (!root || visitedRoots.has(root)) continue;
      visitedRoots.add(root);

      const elements = root.querySelectorAll ? root.querySelectorAll("*") : [];
      for (const el of elements) {
        if (el === hostEl) continue;
        if (el.shadowRoot && !visitedRoots.has(el.shadowRoot)) {
          roots.push(el.shadowRoot);
        }
        const tag = String(el.tagName || "").toUpperCase();
        if (skipTags.has(tag)) continue;

        processed += 1;
        if (processed % 400 === 0) {
          await new Promise((r) => setTimeout(r, 0));
        }

        if (fixedMap.has(el)) continue;
        try {
          const style = window.getComputedStyle(el);
          if (style.position === "fixed" || style.position === "sticky") {
            fixedMap.set(el, el.style.visibility);
          }
        } catch {
          // Ignore inaccessible nodes.
        }
      }
    }

    return fixedMap;
  }

  async function captureFullPage() {
    if (pageCaptureActive || visibleCaptureActive || areaCaptureActive) return;
    pageCaptureActive = true;
    await syncSettingsAndMessages();

    const origX = window.scrollX;
    const origY = window.scrollY;
    const vw = Math.max(1, window.innerWidth);
    const vh = Math.max(1, window.innerHeight);
    const totalScrollH = Math.max(
      vh,
      document.documentElement?.scrollHeight || 0,
      document.body?.scrollHeight || 0,
    );

    const planRes = await sendRuntime({
      type: "suzaku:compute-stitch-plan",
      scrollHeight: totalScrollH,
      viewportHeight: vh,
      viewportWidth: vw,
      dpr: window.devicePixelRatio || 1,
      pageTitle: document.title || window.location.hostname || "",
    });
    if (!planRes || !planRes.ok || !planRes.plan) {
      pageCaptureActive = false;
      showToast(
        planRes?.error || msg("capture.errPageStartFailed", "Failed to start full-page capture."),
        "error",
      );
      return;
    }

    const { plan, format, name, scrollDelaySec } = planRes;
    const delayMs = Math.max(100, Math.min(5000, Math.round((scrollDelaySec || 0.5) * 1000)));
    const fixedEls = await findFixedOrStickyElements();
    let fixedHidden = false;

    const canvas = document.createElement("canvas");
    canvas.width = plan.outWidth;
    canvas.height = plan.outHeight;
    const ctx = canvas.getContext("2d");

    try {
      await withHostHidden(async () => {
        for (const step of plan.steps) {
          window.scrollTo({ left: origX, top: step.scrollY, behavior: "instant" });
          await new Promise((r) => setTimeout(r, delayMs));
          if (step.hideFixed) {
            await findFixedOrStickyElements(fixedEls);
            for (const el of fixedEls.keys()) {
              el.style.visibility = "hidden";
            }
            fixedHidden = true;
          }
          await nextFrames(2);

          const actualScrollY = window.scrollY;
          const res = await sendRuntime({
            type: "suzaku:capture-visible-tab",
            format: "png",
            step,
            actualScrollY,
            viewportHeight: vh,
          });
          if (!res || !res.ok || !res.dataUrl) {
            throw new Error(res?.error || "Failed to capture page frame.");
          }
          const slice = res.slice || step;
          if (slice.skip) {
            break;
          }

          const img = await loadImageFromDataUrl(res.dataUrl);
          const scaleY = img.naturalHeight / vh;
          const sy = Math.max(0, Math.round(slice.captureOffsetY * scaleY));
          const sh = Math.max(
            1,
            Math.min(img.naturalHeight - sy, Math.round(slice.sliceCssHeight * scaleY)),
          );
          const dy = Math.round(slice.destCssY * plan.outScale);
          const dh = Math.max(1, Math.round(slice.sliceCssHeight * plan.outScale));

          ctx.drawImage(img, 0, sy, img.naturalWidth, sh, 0, dy, canvas.width, dh);
        }
      });

      const encoded = encodeCanvasWithFormat(canvas, format);
      await saveCollectedItem({
        kind: "image",
        url: encoded,
        isDataUrl: true,
        name,
        website: window.location.href,
        referer: window.location.href,
      });
      if (plan.truncated) {
        showToast(
          msg("capture.pageCapped", "Full page capture capped at safe maximum height."),
          "warn",
        );
      }
    } catch (err) {
      showToast(
        err?.message || msg("capture.errPageFailed", "Full page capture failed."),
        "error",
      );
    } finally {
      if (fixedHidden) {
        for (const [el, prevVisibility] of fixedEls.entries()) {
          el.style.visibility = prevVisibility;
        }
      }
      window.scrollTo({ left: origX, top: origY, behavior: "instant" });
      pageCaptureActive = false;
    }
  }

  // ---------- Shortcuts (In-page for Save Bookmark & Batch Save; Screenshot actions via MV3 commands) ----------
  function eventToShortcutString(e) {
    const ignored = new Set(["Control", "Alt", "Shift", "Meta", "Dead", "Unidentified"]);
    if (ignored.has(e.key)) return null;
    const mods = [];
    if (e.ctrlKey) mods.push("Ctrl");
    if (e.altKey) mods.push("Alt");
    if (e.shiftKey) mods.push("Shift");
    if (e.metaKey) mods.push("Meta");
    if (mods.length === 0) return null;

    let key = null;
    if (/^Digit[0-9]$/.test(e.code)) key = e.code.slice(5);
    else if (/^Key[A-Z]$/.test(e.code)) key = e.code.slice(3);
    else if (/^F([1-9]|1[0-2])$/.test(e.code)) key = e.code;
    else if (e.key === " ") key = "Space";
    else if (typeof e.key === "string" && e.key.length === 1) key = e.key.toUpperCase();
    else if (typeof e.key === "string" && e.key.length > 1) key = e.key[0].toUpperCase() + e.key.slice(1);

    if (!key) return null;
    return [...mods, key].join("+");
  }

  function isEditable(target) {
    if (!target || !(target instanceof Element)) return false;
    if (target.isContentEditable) return true;
    const tag = target.tagName;
    return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
  }

  function runAction(action) {
    const now = Date.now();
    if (now - lastActionDispatchAt < 250) return;
    lastActionDispatchAt = now;

    if (action === "captureArea") {
      startAreaCapture();
    } else if (action === "captureVisible") {
      void captureVisibleViewport();
    } else if (action === "capturePage") {
      void captureFullPage();
    } else if (action === "batchSave") {
      void openInPageBatchModal();
    } else if (action === "saveBookmark") {
      void sendRuntime({ type: "suzaku:dispatch-action", action: "saveBookmark" });
    }
  }

  document.addEventListener(
    "keydown",
    (e) => {
      if (e.key === "Escape") {
        if (dragOverlayOpen) {
          closeDragOverlay();
          return;
        }
        if (activeDialog) {
          e.preventDefault();
          activeDialog.close();
          return;
        }
      }
      if (activeDialog || isEditable(e.target) || isEditable(shadowRoot?.activeElement)) return;
      const pressed = eventToShortcutString(e);
      if (!pressed) return;
      const shortcuts = currentSettings.shortcuts || DEFAULT_CONTENT_SETTINGS.shortcuts;
      for (const [action, commandName] of Object.entries(IN_PAGE_SHORTCUT_ACTIONS)) {
        const combo = shortcuts[action];
        if (!combo || combo.toLowerCase() !== pressed.toLowerCase()) continue;
        // Skip if the exact same keybind is already registered as a native MV3 browser command,
        // preventing double-firing while letting customized in-page bindings work cleanly.
        const nativeCombo = browserCommands[commandName];
        if (nativeCombo && nativeCombo.toLowerCase() === pressed.toLowerCase()) {
          return;
        }
        e.preventDefault();
        e.stopPropagation();
        runAction(action);
        return;
      }
    },
    true,
  );

  // ---------- Messages from Background / Popup ----------
  ext.runtime.onMessage.addListener((message, _sender, sendResponse) => {
    if (!message || typeof message !== "object") return false;

    if (message.type === "suzaku:toast") {
      showToast(message.message || "", message.tone || "ok");
      sendResponse({ ok: true });
      return false;
    }

    if (message.type === "suzaku:run-action") {
      runAction(message.action);
      sendResponse({ ok: true });
      return false;
    }

    if (message.type === "suzaku:open-save-modal") {
      if (Array.isArray(message.folders)) cachedFolders = message.folders;
      if (message.settings) applySafeSettings(message.settings);
      void openAskWhereToSaveModal(message.item, message.folderId || "");
      sendResponse({ ok: true });
      return false;
    }

    if (message.type === "suzaku:batch-progress") {
      if (
        activeInPageBatchProgress &&
        typeof activeInPageBatchProgress.handler === "function" &&
        message.batchId === activeInPageBatchProgress.batchId
      ) {
        activeInPageBatchProgress.handler(message);
      }
      sendResponse({ ok: true });
      return false;
    }

    if (message.type === "suzaku:fetch-media-data-url") {
      fetchMediaAsDataUrl(message.url)
        .then((dataUrl) => sendResponse({ ok: true, dataUrl }))
        .catch((err) => sendResponse({ ok: false, error: err?.message || "Fetch failed." }));
      return true;
    }

    return false;
  });

  void syncSettingsAndMessages();
})();
