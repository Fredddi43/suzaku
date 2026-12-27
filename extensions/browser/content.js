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
    return new Promise((resolve) => {
      try {
        const res = ext.runtime.sendMessage(message, (reply) => {
          void ext.runtime.lastError;
          resolve(reply || { ok: false, error: "No response from extension." });
        });
        if (res && typeof res.then === "function") {
          res.then(resolve, (err) => resolve({ ok: false, error: err?.message || "Message failed." }));
        }
      } catch (err) {
        resolve({ ok: false, error: err?.message || "Extension context invalidated." });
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
      --accent: #e05a3f;
      --accent-soft: rgba(224, 90, 63, 0.20);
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
      --accent: #d3482d;
      --accent-soft: rgba(211, 72, 45, 0.14);
      --ok: #1f9d55;
      --warn: #c78512;
      --err: #d12c29;
      --shadow: 0 18px 50px rgba(15, 20, 35, 0.22);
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
      border-color: var(--accent);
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
      border: 1px solid var(--border);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
      outline: none;
    }
    .sz-input:focus { border-color: var(--accent); }
    .sz-folder-list {
      flex: 1;
      overflow-y: auto;
      padding: 6px;
      display: flex;
      flex-direction: column;
      gap: 3px;
    }
    .sz-folder-row {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      padding: 7px 10px;
      border-radius: 8px;
      border: 1px solid transparent;
      color: var(--text);
      cursor: pointer;
      transition: background 100ms ease, border-color 100ms ease;
    }
    .sz-folder-row:hover,
    .sz-folder-row.over {
      background: var(--accent-soft);
      border-color: var(--accent);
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
      border: 1px dashed var(--border);
      background: transparent;
      color: var(--accent);
      font-size: 12px;
      font-weight: 600;
      cursor: pointer;
      text-align: left;
    }
    .sz-create-trigger:hover {
      background: var(--accent-soft);
      border-color: var(--accent);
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
      border-color: var(--accent);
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
      border: 1px solid var(--border);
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
      border-color: var(--accent);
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
      border: 1px solid var(--border);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
      outline: none;
    }
    .sz-textarea:focus { border-color: var(--accent); }
    .sz-btn {
      padding: 7px 13px;
      border-radius: 7px;
      border: 1px solid var(--border);
      background: var(--surface-alt);
      color: var(--text);
      font-size: 12.5px;
      font-weight: 500;
      cursor: pointer;
    }
    .sz-btn:hover:not(:disabled) { border-color: var(--accent); }
    .sz-btn:disabled { opacity: 0.5; cursor: not-allowed; }
    .sz-btn-primary {
      background: var(--accent);
      border-color: transparent;
      color: #fff;
      font-weight: 600;
    }
    .sz-btn-primary:hover:not(:disabled) { filter: brightness(1.08); }
    .sz-btn-icon {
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
      border: 1.5px solid var(--border);
      background: var(--surface-alt);
      overflow: hidden;
      cursor: pointer;
      display: flex;
      flex-direction: column;
    }
    .sz-batch-card.selected { border-color: var(--accent); }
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
      accent-color: var(--accent);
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
      padding: 4px 9px;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--surface-alt);
      color: var(--muted);
      font-size: 11.5px;
      cursor: pointer;
    }
    .sz-chip.active {
      background: var(--accent);
      border-color: var(--accent);
      color: #fff;
    }

    .sz-area-overlay {
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.38);
      cursor: crosshair;
      pointer-events: auto;
      user-select: none;
    }
    .sz-area-hint {
      position: fixed;
      top: 16px;
      left: 50%;
      transform: translateX(-50%);
      padding: 7px 14px;
      border-radius: 999px;
      background: rgba(18, 20, 28, 0.88);
      color: #fff;
      font-size: 12.5px;
      font-weight: 500;
      box-shadow: 0 8px 24px rgba(0, 0, 0, 0.35);
      pointer-events: none;
    }
    .sz-area-box {
      position: fixed;
      border: 2px solid #e05a3f;
      background: rgba(224, 90, 63, 0.08);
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
    style.textContent = SHADOW_CSS;
    shadowRoot.appendChild(style);

    const root = document.createElement("div");
    root.className = "sz-root";
    root.dataset.theme = resolveTheme(currentSettings.theme);

    overlayLayer = document.createElement("div");
    modalLayer = document.createElement("div");
    captureLayer = document.createElement("div");
    toastLayer = document.createElement("div");
    toastLayer.className = "sz-toast-stack";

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
    toastLayer.appendChild(toast);
    setTimeout(() => {
      toast.remove();
    }, 3400);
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
      const sourceSrcset = picture?.querySelector("source[srcset]")?.getAttribute("srcset") || "";
      const srcset =
        sourceSrcset || img.getAttribute("srcset") || img.getAttribute("data-srcset") || "";
      const url =
        img.currentSrc ||
        img.getAttribute("data-original") ||
        img.getAttribute("data-src") ||
        img.src ||
        "";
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
        showToast("Only image and video files can be dropped into Suzaku.", "warn");
        return null;
      }
      if (file.size > MAX_BROWSER_MEDIA_BYTES) {
        showToast("Dropped file exceeds the 45 MiB browser upload limit.", "error");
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
      showToast("No capturable media found.", "error");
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
      showToast(res?.error || "Failed to save to Suzaku.", "error");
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
      const folders = (cachedQuickFolders || []).filter(
        (f) => !f.isLocked && (!q || f.name.toLowerCase().includes(q)),
      );
      if (folders.length === 0) {
        const empty = document.createElement("div");
        empty.style.cssText = "padding:8px 10px;color:var(--muted);font-size:11.5px;";
        empty.textContent = cachedFolders.length === 0 ? "No folders yet" : "No matching folders";
        container.appendChild(empty);
        return;
      }
      for (const folder of folders.slice(0, isDock ? 10 : 40)) {
        const el = document.createElement("div");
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
      sub.textContent = activeFolder ? `Default: ${activeFolder.name}` : "Save to Library Root";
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
      searchInput.placeholder = "Filter folders…";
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
      plusPill.style.color = "var(--accent)";
      plusPill.style.fontWeight = "600";
      plusPill.textContent = "+ Folder";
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
      if (!currentSettings.altRightClickSave) return;
      if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
      if (isSuzakuHostTarget(e.target)) return;
      const targetEl = e.target instanceof Element ? e.target : e.target?.parentElement || null;
      if (isEditable(targetEl)) return;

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
    ensureShadowHost();
    await refreshFolderCache();
    modalLayer.replaceChildren();

    const backdrop = document.createElement("div");
    backdrop.className = "sz-modal-backdrop";

    const modal = document.createElement("div");
    modal.className = "sz-modal";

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
    titleText.textContent = msg("modal.title", "Save to Suzaku");
    titleWrap.appendChild(titleText);

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "sz-btn-icon";
    closeBtn.textContent = "×";
    const closeModal = () => modalLayer.replaceChildren();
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
    const folderLbl = document.createElement("span");
    folderLbl.className = "sz-label";
    folderLbl.textContent = msg("modal.folder", "Folder");
    const folderRow = document.createElement("div");
    folderRow.className = "sz-row";
    const folderSelect = document.createElement("select");
    folderSelect.className = "sz-input";
    folderSelect.style.flex = "1";

    const fillSelect = (selectedId) => {
      folderSelect.replaceChildren();
      const rootOpt = document.createElement("option");
      rootOpt.value = "";
      rootOpt.textContent = "(Library Root / Unfiled)";
      folderSelect.appendChild(rootOpt);
      for (const f of cachedFolders) {
        const opt = document.createElement("option");
        opt.value = f.id;
        opt.textContent = f.label || f.name;
        if (f.isLocked) opt.disabled = true;
        folderSelect.appendChild(opt);
      }
      folderSelect.value = selectedId || "";
    };
    fillSelect(preselectedFolderId || currentSettings.folderId || "");

    const newFolderToggle = document.createElement("button");
    newFolderToggle.type = "button";
    newFolderToggle.className = "sz-btn";
    newFolderToggle.textContent = "+ New";
    folderRow.append(folderSelect, newFolderToggle);

    const createRow = document.createElement("div");
    createRow.className = "sz-inline-create";
    createRow.style.display = focusNewFolder ? "flex" : "none";
    const newFolderInput = document.createElement("input");
    newFolderInput.className = "sz-input";
    newFolderInput.placeholder = msg("overlay.createFolderPlaceholder", "New folder name…");
    const createConfirmBtn = document.createElement("button");
    createConfirmBtn.type = "button";
    createConfirmBtn.className = "sz-btn sz-btn-primary";
    createConfirmBtn.textContent = msg("overlay.createBtn", "Create");
    createRow.append(newFolderInput, createConfirmBtn);

    newFolderToggle.addEventListener("click", () => {
      createRow.style.display = createRow.style.display === "none" ? "flex" : "none";
      if (createRow.style.display === "flex") newFolderInput.focus();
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
        fillSelect(String(res.folder.id));
        newFolderInput.value = "";
        createRow.style.display = "none";
      } else {
        showToast(res?.error || "Could not create folder.", "error");
      }
    };
    createConfirmBtn.addEventListener("click", () => void handleCreateFolder());
    newFolderInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        void handleCreateFolder();
      }
    });

    folderField.append(folderLbl, folderRow, createRow);
    body.appendChild(folderField);

    const tagsField = document.createElement("label");
    tagsField.className = "sz-field";
    const tagsLbl = document.createElement("span");
    tagsLbl.className = "sz-label";
    tagsLbl.textContent = msg("modal.tags", "Tags");
    const tagsInput = document.createElement("input");
    tagsInput.className = "sz-input";
    tagsInput.type = "text";
    tagsInput.placeholder = "reference, art, ui";
    tagsInput.value = currentSettings.defaultTags || "";
    tagsField.append(tagsLbl, tagsInput);
    body.appendChild(tagsField);

    let rating = 0;
    const starField = document.createElement("div");
    starField.className = "sz-field";
    const starLbl = document.createElement("span");
    starLbl.className = "sz-label";
    starLbl.textContent = msg("modal.rating", "Rating");
    const starsRow = document.createElement("div");
    starsRow.className = "sz-stars";
    const starBtns = [];
    const paintStars = () => {
      starBtns.forEach((btn, idx) => {
        btn.classList.toggle("active", idx < rating);
      });
    };
    for (let s = 1; s <= 5; s += 1) {
      const sb = document.createElement("button");
      sb.type = "button";
      sb.className = "sz-star";
      sb.textContent = "★";
      sb.title = `${s} star${s > 1 ? "s" : ""}`;
      sb.addEventListener("click", () => {
        rating = rating === s ? 0 : s;
        paintStars();
      });
      starBtns.push(sb);
      starsRow.appendChild(sb);
    }
    starField.append(starLbl, starsRow);
    body.appendChild(starField);

    const noteField = document.createElement("label");
    noteField.className = "sz-field";
    const noteLbl = document.createElement("span");
    noteLbl.className = "sz-label";
    noteLbl.textContent = msg("modal.note", "Note");
    const noteInput = document.createElement("textarea");
    noteInput.className = "sz-textarea";
    noteInput.placeholder = "Optional note…";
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
    backdrop.addEventListener("click", (e) => {
      if (e.target === backdrop) closeModal();
    });
    modalLayer.appendChild(backdrop);

    if (focusNewFolder) {
      newFolderInput.focus();
    } else {
      tagsInput.focus();
    }
  }

  // ---------- In-Page Batch Save Modal (normalized via shared lib/page-scanner.js in background) ----------
  function collectRawDocumentMedia() {
    const results = [];
    for (const picture of document.querySelectorAll("picture")) {
      const img = picture.querySelector("img");
      const width = img ? img.naturalWidth || img.width || 0 : 0;
      const height = img ? img.naturalHeight || img.height || 0 : 0;
      const alt = img ? img.alt || img.title || "" : "";
      for (const source of picture.querySelectorAll("source[srcset]")) {
        const srcset = source.getAttribute("srcset");
        if (srcset) {
          results.push({
            kind: "image",
            srcset,
            url: img ? img.currentSrc || img.src || "" : "",
            width,
            height,
            alt,
          });
        }
      }
    }
    for (const img of document.querySelectorAll("img")) {
      const url =
        img.currentSrc ||
        img.getAttribute("data-original") ||
        img.getAttribute("data-src") ||
        img.getAttribute("src") ||
        "";
      const srcset = img.getAttribute("srcset") || img.getAttribute("data-srcset") || "";
      if (!url && !srcset) continue;
      results.push({
        kind: "image",
        url,
        srcset,
        width: img.naturalWidth || img.width || 0,
        height: img.naturalHeight || img.height || 0,
        alt: img.alt || img.title || "",
      });
    }
    for (const video of document.querySelectorAll("video")) {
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
    return results;
  }

  async function openInPageBatchModal() {
    await syncSettingsAndMessages();
    const rawItems = collectRawDocumentMedia();
    const normRes = await sendRuntime({
      type: "suzaku:normalize-scanned-media",
      items: rawItems,
      pageUrl: window.location.href,
    });
    const items = (normRes?.ok && Array.isArray(normRes.items) ? normRes.items : []).map((it) => ({
      ...it,
      selected: true,
    }));
    if (items.length === 0) {
      showToast(msg("batch.emptyPage", "No capturable images or videos found on this page."), "warn");
      return;
    }
    ensureShadowHost();
    await refreshFolderCache();
    modalLayer.replaceChildren();

    let typeFilter = "all";
    let minEdge = 0;

    const backdrop = document.createElement("div");
    backdrop.className = "sz-modal-backdrop";
    const modal = document.createElement("div");
    modal.className = "sz-modal wide";
    const closeModal = () => modalLayer.replaceChildren();

    const head = document.createElement("div");
    head.className = "sz-modal-head";
    const titleWrap = document.createElement("div");
    titleWrap.className = "sz-modal-title";
    titleWrap.textContent = `${msg("action.batchSave", "Batch Save")} (${items.length})`;
    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "sz-btn-icon";
    closeBtn.textContent = "×";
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
    for (const [val, lbl] of [
      ["all", `${msg("batch.filterAll", "All")} (${items.length})`],
      ["image", `${msg("batch.filterImages", "Images")} (${imageCount})`],
      ["video", `${msg("batch.filterVideos", "Videos")} (${videoCount})`],
    ]) {
      const chip = document.createElement("button");
      chip.type = "button";
      chip.className = `sz-chip${val === "all" ? " active" : ""}`;
      chip.textContent = lbl;
      chip.addEventListener("click", () => {
        typeFilter = val;
        filterGroup.querySelectorAll(".sz-chip").forEach((c) => c.classList.remove("active"));
        chip.classList.add("active");
        renderGrid();
      });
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
    const folderSelect = document.createElement("select");
    folderSelect.className = "sz-input";
    folderSelect.style.flex = "1";
    folderSelect.setAttribute("aria-label", msg("batch.folderLabel", "Destination Folder"));
    const rootOpt = document.createElement("option");
    rootOpt.value = "";
    rootOpt.textContent = msg("batch.folderRoot", "(Library Root / Unfiled)");
    folderSelect.appendChild(rootOpt);
    for (const f of cachedFolders) {
      const opt = document.createElement("option");
      opt.value = f.id;
      opt.textContent = f.label || f.name;
      if (f.isLocked) opt.disabled = true;
      folderSelect.appendChild(opt);
    }
    folderSelect.value = currentSettings.folderId || "";

    const tagsInput = document.createElement("input");
    tagsInput.className = "sz-input";
    tagsInput.style.flex = "1";
    tagsInput.placeholder = msg("batch.tagsPlaceholder", "Tags (comma-separated)");
    tagsInput.value = currentSettings.defaultTags || "";
    metaRow.append(folderSelect, tagsInput);

    const grid = document.createElement("div");
    grid.className = "sz-batch-grid";

    const foot = document.createElement("div");
    foot.className = "sz-modal-foot";
    const summaryEl = document.createElement("span");
    summaryEl.style.marginRight = "auto";
    summaryEl.style.fontSize = "11.5px";
    summaryEl.style.color = "var(--muted)";
    const cancelBtn = document.createElement("button");
    cancelBtn.type = "button";
    cancelBtn.className = "sz-btn";
    cancelBtn.textContent = msg("modal.cancel", "Cancel");
    cancelBtn.addEventListener("click", closeModal);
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
      if (chosen.length === 0) return;
      saveBtn.disabled = true;
      saveBtn.textContent = msg("batch.savingCount", "Saving {count}…", { count: chosen.length });
      const res = await sendRuntime({
        type: "suzaku:batch-save",
        payload: {
          items: chosen,
          folderId: folderSelect.value,
          tags: tagsInput.value,
          pageUrl: window.location.href,
        },
      });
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
      } else {
        showToast(res?.error || msg("batch.errSaveFailed", "Batch save failed."), "error");
      }
    });

    body.append(controls, metaRow, grid);
    modal.append(head, body, foot);
    backdrop.appendChild(modal);
    backdrop.addEventListener("click", (e) => {
      if (e.target === backdrop) closeModal();
    });
    modalLayer.appendChild(backdrop);
    renderGrid();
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
    if (format && format.mime === "image/jpeg") {
      return canvas.toDataURL("image/jpeg", format.canvasQuality ?? 0.92);
    }
    return canvas.toDataURL("image/png");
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
        showToast(res?.error || "Screenshot capture failed.", "error");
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
      showToast(err?.message || "Visible capture failed.", "error");
    } finally {
      visibleCaptureActive = false;
    }
  }

  function startAreaCapture() {
    if (areaCaptureActive || visibleCaptureActive || pageCaptureActive) return;
    ensureShadowHost();
    areaCaptureActive = true;
    captureLayer.replaceChildren();

    const overlay = document.createElement("div");
    overlay.className = "sz-area-overlay";
    const hint = document.createElement("div");
    hint.className = "sz-area-hint";
    hint.textContent = "Drag to select area · Press Esc to cancel";

    const box = document.createElement("div");
    box.className = "sz-area-box";
    box.style.display = "none";

    const dims = document.createElement("div");
    dims.className = "sz-area-dims";
    dims.style.display = "none";

    overlay.append(hint, box, dims);
    captureLayer.appendChild(overlay);

    let dragging = false;
    let startX = 0;
    let startY = 0;
    let curX = 0;
    let curY = 0;

    const cleanup = () => {
      areaCaptureActive = false;
      captureLayer.replaceChildren();
      window.removeEventListener("keydown", onKey, true);
    };

    const onKey = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        cleanup();
      }
    };
    window.addEventListener("keydown", onKey, true);

    const updateRect = () => {
      const left = Math.min(startX, curX);
      const top = Math.min(startY, curY);
      const width = Math.abs(curX - startX);
      const height = Math.abs(curY - startY);

      box.style.display = "block";
      box.style.left = `${left}px`;
      box.style.top = `${top}px`;
      box.style.width = `${width}px`;
      box.style.height = `${height}px`;

      const dpr = Number.isFinite(window.devicePixelRatio) ? window.devicePixelRatio : 1;
      const scaleLabel = currentSettings.retinaCapture && dpr > 1 ? ` (${Math.min(2, dpr)}x)` : "";
      dims.style.display = "block";
      dims.textContent = `${Math.round(width)} × ${Math.round(height)} px${scaleLabel}`;
      dims.style.left = `${Math.min(window.innerWidth - 140, Math.max(8, left))}px`;
      dims.style.top = `${Math.max(8, top - 28)}px`;
    };

    overlay.addEventListener("pointerdown", (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      dragging = true;
      startX = curX = e.clientX;
      startY = curY = e.clientY;
      overlay.setPointerCapture(e.pointerId);
      updateRect();
    });

    overlay.addEventListener("pointermove", (e) => {
      if (!dragging) return;
      curX = Math.max(0, Math.min(window.innerWidth, e.clientX));
      curY = Math.max(0, Math.min(window.innerHeight, e.clientY));
      updateRect();
    });

    overlay.addEventListener("pointerup", async (e) => {
      if (!dragging) return;
      dragging = false;
      curX = Math.max(0, Math.min(window.innerWidth, e.clientX));
      curY = Math.max(0, Math.min(window.innerHeight, e.clientY));
      const selection = { x1: startX, y1: startY, x2: curX, y2: curY };

      cleanup();
      if (Math.abs(curX - startX) < 2 || Math.abs(curY - startY) < 2) {
        return;
      }

      const res = await withHostHidden(() =>
        sendRuntime({ type: "suzaku:capture-visible-tab", format: "png" }),
      );
      if (!res || !res.ok || !res.dataUrl) {
        showToast(res?.error || "Area capture failed.", "error");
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
          throw new Error(mathRes?.error || "Selection area is too small.");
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
    });
  }

  function findFixedOrStickyElements() {
    const list = [];
    const all = document.querySelectorAll("*");
    for (const el of all) {
      if (el === hostEl) continue;
      const style = window.getComputedStyle(el);
      if (style.position === "fixed" || style.position === "sticky") {
        list.push({ el, prevVisibility: el.style.visibility });
      }
    }
    return list;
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
      showToast(planRes?.error || "Failed to start full-page capture.", "error");
      return;
    }

    const { plan, format, name, scrollDelaySec } = planRes;
    const delayMs = Math.max(100, Math.min(5000, Math.round((scrollDelaySec || 0.5) * 1000)));
    const fixedEls = findFixedOrStickyElements();
    let fixedHidden = false;

    const canvas = document.createElement("canvas");
    canvas.width = plan.outWidth;
    canvas.height = plan.outHeight;
    const ctx = canvas.getContext("2d");

    try {
      await withHostHidden(async () => {
        for (const step of plan.steps) {
          if (step.hideFixed && !fixedHidden) {
            for (const item of fixedEls) {
              item.el.style.visibility = "hidden";
            }
            fixedHidden = true;
          }
          window.scrollTo({ left: origX, top: step.scrollY, behavior: "instant" });
          await new Promise((r) => setTimeout(r, delayMs));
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
        showToast("Full page capture capped at safe maximum height.", "warn");
      }
    } catch (err) {
      showToast(err?.message || "Full page capture failed.", "error");
    } finally {
      if (fixedHidden) {
        for (const item of fixedEls) {
          item.el.style.visibility = item.prevVisibility;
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
        if (modalLayer && modalLayer.childElementCount > 0) {
          modalLayer.replaceChildren();
          return;
        }
      }
      if (isEditable(e.target)) return;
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
