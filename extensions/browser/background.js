import {
  DEFAULT_FETCH_CONCURRENCY,
  runBatchSavePipeline,
} from "./lib/batch-save.js";
import {
  MIN_CAPTURE_INTERVAL_MS,
  buildScreenshotName,
  computeCropRect,
  computeScrollStitchPlan,
  computeVisibleOutputSize,
  resolveStitchSlice,
  screenshotMimeAndQuality,
} from "./lib/capture-math.js";
import {
  DEFAULT_UPLOAD_CONCURRENCY,
  SuzakuApiError,
  resolveClientForSettings,
} from "./lib/client.js";
import {
  getMessagesForLanguage,
  localizeErrorResponse,
  resolveLanguage,
  t,
} from "./lib/i18n.js";
import {
  buildBookmarkEnrichment,
  extractPageBookmarkMetadata,
  normalizeScannedMedia,
  parseSrcsetBestUrl,
  scanDocumentMedia,
} from "./lib/page-scanner.js";
import {
  ACTION_TO_COMMAND_NAME,
  BROWSER_COMMAND_ONLY_ACTIONS,
  COMMAND_NAME_TO_ACTION,
  buildDebugReport,
  flattenFolderTree,
  inferItemName,
  isLocalCorsServerUrl,
  orderFoldersForQuickDrop,
  parseTagsInput,
  pickContentSettings,
  recordRecentFolderId,
  redactSecret,
  sanitizeServerUrlForDebug,
  sanitizeUrlForLog,
  serverOriginMatchPattern,
} from "./lib/suzaku-core.js";
import {
  captureVisibleTab,
  captureVisibleTabThumbnail,
  createContextMenuItem,
  ext,
  getActiveTab,
  getBrowserCommands,
  getShortcutCapabilities,
  hasOriginPermission,
  loadConnectionStatus,
  loadDiagnosticLogs,
  loadSettings,
  openShortcutsPage,
  recordDiagnosticLog,
  removeAllContextMenus,
  resetBrowserCommand,
  saveConnectionStatus,
  saveSettings,
  sendMessageToTab,
  showNotification,
  updateBrowserCommand,
} from "./lib/webext.js";

const SCREENSHOT_COMMANDS = BROWSER_COMMAND_ONLY_ACTIONS.map(action => ACTION_TO_COMMAND_NAME[action]);

const MENU_IDS = Object.freeze({
  IMAGE: "suzaku-save-image",
  VIDEO: "suzaku-save-video",
  BOOKMARK: "suzaku-save-bookmark",
});

const MENU_DEFINITIONS = Object.freeze([
  {
    id: MENU_IDS.IMAGE,
    titleKey: "menu.saveImage",
    contexts: ["image"],
  },
  {
    id: MENU_IDS.VIDEO,
    titleKey: "menu.saveVideo",
    contexts: ["video"],
  },
  {
    id: MENU_IDS.BOOKMARK,
    titleKey: "menu.saveBookmark",
    contexts: ["page", "frame", "selection", "link", "image", "video"],
  },
]);

let menuRegistrationChain = Promise.resolve();
let lastCaptureTimestampMs = 0;
const activeBatchSaves = new Map();

async function getCurrentLang() {
  const settings = await loadSettings();
  return resolveLanguage(settings.language);
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Calls `captureVisibleTab` while respecting Chromium's `MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND`
 * quota (2 calls/sec). Spaces consecutive captures by at least `MIN_CAPTURE_INTERVAL_MS` and
 * retries once if a quota error still occurs.
 */
async function captureVisibleTabPaced(windowId, options) {
  const now = Date.now();
  const elapsed = now - lastCaptureTimestampMs;
  if (lastCaptureTimestampMs > 0 && elapsed < MIN_CAPTURE_INTERVAL_MS) {
    await sleep(MIN_CAPTURE_INTERVAL_MS - elapsed);
  }
  try {
    lastCaptureTimestampMs = Date.now();
    return await captureVisibleTab(windowId, options);
  } catch (error) {
    const msg = String(error?.message || "");
    if (/MAX_CAPTURE_VISIBLE_TAB_CALLS_PER_SECOND|quota/i.test(msg)) {
      await sleep(600);
      lastCaptureTimestampMs = Date.now();
      return await captureVisibleTab(windowId, options);
    }
    throw error;
  }
}

async function performRegisterContextMenus() {
  if (!ext.contextMenus) {
    return;
  }
  const lang = await getCurrentLang();
  await removeAllContextMenus();
  for (const def of MENU_DEFINITIONS) {
    await createContextMenuItem({
      id: def.id,
      title: t(lang, def.titleKey),
      contexts: def.contexts,
    });
  }
}

function registerContextMenus() {
  menuRegistrationChain = menuRegistrationChain.then(
    () => performRegisterContextMenus(),
    () => performRegisterContextMenus(),
  );
  return menuRegistrationChain;
}

// Chromium can retain the old required loopback grants as optional grants on
// upgrade. With either grant, GETs omit the extension Origin that identifies
// Clipper to the daemon. Drop only those exact grants before the first request.
async function migrateLocalPermissions() {
  if (!ext.runtime.getURL?.("").startsWith("chrome-extension://") ||
      !ext.permissions?.getAll || !ext.permissions.remove) return;
  const { origins = [] } = await ext.permissions.getAll();
  const legacy = origins.filter(origin =>
    origin === "http://127.0.0.1/*" || origin === "http://localhost/*"
  );
  if (legacy.length) await ext.permissions.remove({ origins: legacy });
}

let localPermissionsReady;

async function resolveConnection(settings) {
  if (settings.connectionMode === "local") {
    localPermissionsReady ??= migrateLocalPermissions().catch(() => {
      // A temporary permissions API failure should not prevent a normal fetch.
      localPermissionsReady = null;
    });
    await localPermissionsReady;
  }
  if (settings.connectionMode === "remote") {
    if (!isLocalCorsServerUrl(settings.serverUrl)) {
      const pattern = serverOriginMatchPattern(settings.serverUrl);
      const granted = await hasOriginPermission(pattern);
      if (!granted) {
        throw new SuzakuApiError(`Host permission required for ${pattern}.`, {
          status: 0,
          code: "PERMISSION_REQUIRED",
          params: { origin: pattern },
        });
      }
    }
    if (!settings.token.trim()) {
      throw new SuzakuApiError("Access code is required for remote servers.", {
        status: 401,
        code: "AUTH_REQUIRED",
        params: { reason: "missing" },
      });
    }
  }
  return resolveClientForSettings(settings);
}

async function notifyTabOrBrowser(tabId, { tone = "ok", title = null, message }) {
  if (typeof tabId === "number") {
    try {
      await sendMessageToTab(tabId, {
        type: "suzaku:toast",
        tone,
        message,
      });
      return;
    } catch {
      // Fall back to system notification on restricted pages.
    }
  }
  const lang = await getCurrentLang();
  await showNotification(title || t(lang, "notify.title"), message);
}

async function readPageBookmarkMetadata(tabId, pageUrl) {
  if (
    typeof tabId !== "number" ||
    !ext.scripting?.executeScript ||
    !pageUrl ||
    (!pageUrl.startsWith("http://") && !pageUrl.startsWith("https://"))
  ) {
    return null;
  }
  try {
    const executions = await ext.scripting.executeScript({
      target: { tabId },
      func: extractPageBookmarkMetadata,
    });
    return executions?.[0]?.result ?? null;
  } catch {
    return null;
  }
}

async function fetchMediaViaTab(tabId, url, signal = null) {
  if (typeof tabId !== "number" || !url || url.toLowerCase().startsWith("data:")) {
    return null;
  }
  if (signal?.aborted) {
    const abortErr = new SuzakuApiError("Batch capture cancelled.", {
      status: 0,
      code: "ABORTED",
    });
    throw abortErr;
  }
  let onAbort = null;
  try {
    const fetchPromise = sendMessageToTab(tabId, {
      type: "suzaku:fetch-media-data-url",
      url,
    });
    const resp = signal
      ? await new Promise((resolve, reject) => {
          onAbort = () =>
            reject(
              new SuzakuApiError("Batch capture cancelled.", {
                status: 0,
                code: "ABORTED",
              }),
            );
          signal.addEventListener("abort", onAbort, { once: true });
          fetchPromise.then(resolve, reject);
        })
      : await fetchPromise;
    if (resp && resp.ok && typeof resp.dataUrl === "string" && resp.dataUrl.startsWith("data:")) {
      return resp.dataUrl;
    }
  } catch (err) {
    if (signal?.aborted || (err instanceof SuzakuApiError && err.code === "ABORTED")) {
      throw err;
    }
    // Fallback to direct daemon fetch if tab fetch fails.
  } finally {
    if (signal && onAbort) {
      signal.removeEventListener("abort", onAbort);
    }
  }
  return null;
}

async function performCheckConnection({ forContentScript = false } = {}) {
  const settings = await loadSettings();
  const safeSettings = forContentScript ? pickContentSettings(settings) : settings;
  const checkedAt = new Date().toISOString();
  try {
    const resolved = await resolveConnection(settings);
    // The directory already contains the folders. Avoid a second, expensive
    // cover lookup on every popup open, especially for large libraries.
    const { name, discoveryName, totalItems, folders } = await resolved.client.getLibraryInfo();
    const libraryInfo = { name, discoveryName, totalItems };
    const rawFolders = Array.isArray(folders) ? folders : await resolved.client.listFolders();
    const flattened = flattenFolderTree(rawFolders);
    const libraryName = libraryInfo.discoveryName || libraryInfo.name || "Library";
    const status = {
      connected: true,
      mode: resolved.mode,
      serverUrl: sanitizeServerUrlForDebug(resolved.serverUrl),
      libraryName,
      daemonVersion: resolved.health?.version || null,
      lastCheckedAt: checkedAt,
      lastError: null,
    };
    await saveConnectionStatus(status);
    const reply = {
      ok: true,
      mode: resolved.mode,
      health: resolved.health,
      libraryInfo,
      folders: flattened,
      quickFolders: orderFoldersForQuickDrop(flattened, settings.recentFolderIds, settings.folderId),
      settings: safeSettings,
    };
    if (!forContentScript) {
      reply.serverUrl = resolved.serverUrl;
    }
    return reply;
  } catch (error) {
    const safeError = redactSecret(error?.message || "Connection failed.", settings.token);
    const status = {
      connected: false,
      mode: settings.connectionMode,
      serverUrl:
        settings.connectionMode === "remote"
          ? sanitizeServerUrlForDebug(settings.serverUrl)
          : "http://127.0.0.1:47120",
      libraryName: null,
      daemonVersion: null,
      lastCheckedAt: checkedAt,
      lastError: safeError,
    };
    await saveConnectionStatus(status);
    await recordDiagnosticLog(
      { level: "warn", event: "connection.check_failed", detail: safeError },
      settings.token,
    );
    return {
      ok: false,
      code: error instanceof SuzakuApiError ? error.code : "ERROR",
      status: error instanceof SuzakuApiError ? error.status : 0,
      params: error instanceof SuzakuApiError && error.params ? error.params : undefined,
      error: safeError,
      settings: safeSettings,
    };
  }
}

async function performCreateFolder({ folderName, parent }) {
  const settings = await loadSettings();
  try {
    const resolved = await resolveConnection(settings);
    const created = await resolved.client.createFolder({ folderName, parent });
    const recentFolderIds = recordRecentFolderId(settings.recentFolderIds, String(created.id));
    await saveSettings({ recentFolderIds });
    const rawFolders = await resolved.client.listFolders();
    const flattened = flattenFolderTree(rawFolders);
    await recordDiagnosticLog(
      { level: "info", event: "folder.create", detail: `Created folder ${created.name}` },
      settings.token,
    );
    return {
      ok: true,
      folder: created,
      folders: flattened,
      quickFolders: orderFoldersForQuickDrop(flattened, recentFolderIds, settings.folderId),
    };
  } catch (error) {
    const message = redactSecret(error?.message || "Failed to create folder.", settings.token);
    await recordDiagnosticLog(
      { level: "error", event: "folder.create_failed", detail: message },
      settings.token,
    );
    return {
      ok: false,
      code:
        error instanceof SuzakuApiError
          ? error.code
          : typeof error?.code === "string"
            ? error.code
            : "ERROR",
      params: error instanceof SuzakuApiError && error.params ? error.params : undefined,
      error: message,
    };
  }
}

async function performSaveMedia(payload, tabId) {
  const settings = await loadSettings();
  try {
    const resolved = await resolveConnection(settings);
    let captureUrl = payload.url;
    if (typeof payload.srcset === "string" && payload.srcset.trim()) {
      const bestFromSrcset = parseSrcsetBestUrl(payload.srcset, payload.website || "");
      if (bestFromSrcset) {
        captureUrl = bestFromSrcset;
      }
    }
    const isAlreadyDataUrl =
      typeof captureUrl === "string" && captureUrl.slice(0, 5).toLowerCase() === "data:";
    const inferredName = inferItemName(captureUrl, payload.name || "");

    // Never route video payloads through in-browser base64 encoding; match performBatchSave.
    if (
      !isAlreadyDataUrl &&
      !payload.skipBrowserDownload &&
      payload.kind !== "video" &&
      settings.downloadViaBrowser
    ) {
      const dataUrl = await fetchMediaViaTab(tabId, captureUrl);
      if (dataUrl) {
        captureUrl = dataUrl;
      }
    }

    const tags =
      payload.tags !== undefined ? parseTagsInput(payload.tags) : parseTagsInput(settings.defaultTags);
    const folderId =
      payload.folderId !== undefined ? payload.folderId || undefined : settings.folderId || undefined;

    const data = await resolved.client.addFromUrl({
      url: captureUrl,
      name: inferredName,
      website: payload.website || "",
      referer: payload.referer || payload.website || "",
      tags,
      folderId,
      star: Number.isInteger(payload.star) ? payload.star : undefined,
      annotation: typeof payload.annotation === "string" ? payload.annotation : undefined,
    });

    if (folderId) {
      const recentFolderIds = recordRecentFolderId(settings.recentFolderIds, folderId);
      await saveSettings({ recentFolderIds });
    }
    await recordDiagnosticLog(
      {
        level: "info",
        event: "capture.media",
        detail: `${inferredName} (${data?.duplicate ? "duplicate" : "saved"})`,
      },
      settings.token,
    );
    return { ok: true, data };
  } catch (error) {
    const message = redactSecret(error?.message || "Capture failed.", settings.token);
    await recordDiagnosticLog(
      { level: "error", event: "capture.media_failed", detail: message },
      settings.token,
    );
    return {
      ok: false,
      code: error instanceof SuzakuApiError ? error.code : "ERROR",
      status: error instanceof SuzakuApiError ? error.status : 0,
      params: error instanceof SuzakuApiError && error.params ? error.params : undefined,
      error: message,
    };
  }
}

async function performSaveBookmark(payload = {}) {
  const settings = await loadSettings();
  try {
    const resolved = await resolveConnection(settings);
    let tab = null;
    if (!payload.url || typeof payload.windowId !== "number" || typeof payload.tabId !== "number") {
      tab = await getActiveTab();
    }
    const pageUrl = payload.url || tab?.url || "";
    if (!pageUrl) {
      throw new Error("This tab does not have a bookmarkable URL.");
    }
    const tabId = typeof payload.tabId === "number" ? payload.tabId : tab?.id;
    const windowId = typeof payload.windowId === "number" ? payload.windowId : tab?.windowId;
    const [thumbnail, pageMeta] = await Promise.all([
      typeof windowId === "number" ? captureVisibleTabThumbnail(windowId) : Promise.resolve(null),
      readPageBookmarkMetadata(tabId, pageUrl),
    ]);
    const rawTabTitle =
      (typeof payload.tabTitle === "string" && payload.tabTitle) || tab?.title || "";
    const explicitName =
      typeof payload.name === "string" && payload.name.trim() && payload.name !== rawTabTitle
        ? payload.name
        : "";
    const enriched = buildBookmarkEnrichment(pageMeta, {
      explicitName,
      fallbackTitle: rawTabTitle,
      explicitAnnotation: typeof payload.annotation === "string" ? payload.annotation : undefined,
      explicitTags: payload.tags,
      defaultTags: settings.defaultTags,
    });
    const folderId =
      payload.folderId !== undefined ? payload.folderId || undefined : settings.folderId || undefined;

    const data = await resolved.client.addBookmark({
      url: pageUrl,
      name: enriched.name || rawTabTitle || "",
      base64: thumbnail ?? undefined,
      tags: enriched.tags,
      folderId,
      star: Number.isInteger(payload.star) ? payload.star : undefined,
      annotation: enriched.annotation,
    });

    if (folderId) {
      const recentFolderIds = recordRecentFolderId(settings.recentFolderIds, folderId);
      await saveSettings({ recentFolderIds });
    }
    await recordDiagnosticLog(
      {
        level: "info",
        event: "capture.bookmark",
        detail: `${sanitizeUrlForLog(pageUrl)} (${data?.duplicate ? "duplicate" : "saved"})`,
      },
      settings.token,
    );
    return {
      ok: true,
      data,
      pageUrl,
      title: enriched.name || rawTabTitle || "",
    };
  } catch (error) {
    const message = redactSecret(error?.message || "Failed to save bookmark.", settings.token);
    await recordDiagnosticLog(
      { level: "error", event: "capture.bookmark_failed", detail: message },
      settings.token,
    );
    return {
      ok: false,
      code: error instanceof SuzakuApiError ? error.code : "ERROR",
      status: error instanceof SuzakuApiError ? error.status : 0,
      params: error instanceof SuzakuApiError && error.params ? error.params : undefined,
      error: message,
    };
  }
}

function broadcastBatchProgress(batchId, progress, tabId, notifyTabProgress) {
  const event = {
    type: "suzaku:batch-progress",
    batchId,
    fetched: progress.fetched ?? 0,
    uploaded: progress.uploaded ?? 0,
    succeeded: progress.succeeded ?? 0,
    failed: progress.failed ?? 0,
    total: progress.total ?? 0,
  };
  try {
    const maybePromise = ext.runtime?.sendMessage?.(event);
    if (maybePromise && typeof maybePromise.catch === "function") {
      maybePromise.catch(() => {});
    }
  } catch {
    // Ignore when popup is closed.
  }
  if (notifyTabProgress && typeof tabId === "number") {
    void sendMessageToTab(tabId, event).catch(() => {});
  }
}

async function performBatchSave(payload, tabId) {
  const batchId =
    typeof payload.batchId === "string" && payload.batchId.trim()
      ? payload.batchId.trim()
      : `batch-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  const notifyTabProgress = Boolean(payload.notifyTabProgress);
  const controller = new AbortController();
  activeBatchSaves.set(batchId, controller);

  let settings = null;
  try {
    settings = await loadSettings();
    if (controller.signal.aborted) {
      const total = Array.isArray(payload.items) ? payload.items.length : 0;
      const abortErr = new SuzakuApiError("Batch capture cancelled.", {
        status: 0,
        code: "ABORTED",
        params: { succeeded: 0, failed: 0, total },
      });
      abortErr.partialOutcome = { total, succeeded: 0, failed: 0, results: [] };
      throw abortErr;
    }
    const resolved = await resolveConnection(settings);
    if (controller.signal.aborted) {
      const total = Array.isArray(payload.items) ? payload.items.length : 0;
      const abortErr = new SuzakuApiError("Batch capture cancelled.", {
        status: 0,
        code: "ABORTED",
        params: { succeeded: 0, failed: 0, total },
      });
      abortErr.partialOutcome = { total, succeeded: 0, failed: 0, results: [] };
      throw abortErr;
    }
    const useBrowserDownload =
      payload.downloadViaBrowser !== undefined
        ? Boolean(payload.downloadViaBrowser)
        : settings.downloadViaBrowser;
    const tags =
      payload.tags !== undefined ? parseTagsInput(payload.tags) : parseTagsInput(settings.defaultTags);
    const folderId =
      payload.folderId !== undefined ? payload.folderId || undefined : settings.folderId || undefined;

    const outcome = await runBatchSavePipeline({
      items: payload.items || [],
      pageUrl: payload.pageUrl || "",
      tags,
      folderId,
      useBrowserDownload,
      fetchMedia:
        typeof tabId === "number"
          ? (url, opts) => fetchMediaViaTab(tabId, url, opts?.signal ?? controller.signal)
          : null,
      client: resolved.client,
      fetchConcurrency: DEFAULT_FETCH_CONCURRENCY,
      uploadConcurrency: DEFAULT_UPLOAD_CONCURRENCY,
      signal: controller.signal,
      onProgress: (progress) =>
        broadcastBatchProgress(batchId, progress, tabId, notifyTabProgress),
    });
    if (folderId && outcome.succeeded > 0) {
      const recentFolderIds = recordRecentFolderId(settings.recentFolderIds, folderId);
      await saveSettings({ recentFolderIds });
    }
    await recordDiagnosticLog(
      {
        level: "info",
        event: "capture.batch",
        detail: `${outcome.succeeded}/${outcome.total} saved (${outcome.failed} failed)`,
      },
      settings.token,
    );
    return { ok: true, batchId, outcome };
  } catch (error) {
    const token = settings?.token || "";
    const message = redactSecret(error?.message || "Batch capture failed.", token);
    await recordDiagnosticLog(
      { level: "error", event: "capture.batch_failed", detail: message },
      token,
    );
    const reply = {
      ok: false,
      batchId,
      code: error instanceof SuzakuApiError ? error.code : "ERROR",
      status: error instanceof SuzakuApiError ? error.status : 0,
      params: error instanceof SuzakuApiError && error.params ? error.params : undefined,
      error: message,
    };
    if (error instanceof SuzakuApiError && error.partialOutcome) {
      reply.outcome = error.partialOutcome;
    }
    return reply;
  } finally {
    if (activeBatchSaves.get(batchId) === controller) {
      activeBatchSaves.delete(batchId);
    }
  }
}

async function dispatchAction(action, explicitTabId = null) {
  const lang = await getCurrentLang();
  const tab =
    typeof explicitTabId === "number"
      ? await ext.tabs.get(explicitTabId).catch(() => null)
      : await getActiveTab();
  if (!tab || typeof tab.id !== "number") {
    const err = t(lang, "feedback.noActiveTab");
    await showNotification(t(lang, "notify.title"), err);
    return { ok: false, code: "NO_ACTIVE_TAB", error: err };
  }

  if (action === "saveBookmark") {
    const result = await performSaveBookmark({
      url: tab.url,
      tabTitle: tab.title,
      windowId: tab.windowId,
      tabId: tab.id,
    });
    if (result.ok) {
      const msg = result.data?.duplicate
        ? t(lang, "feedback.bookmarkDuplicate")
        : t(lang, "notify.bookmarkSaved");
      await notifyTabOrBrowser(tab.id, { tone: result.data?.duplicate ? "warn" : "ok", message: msg });
    } else {
      await notifyTabOrBrowser(tab.id, {
        tone: "error",
        message: localizeErrorResponse(lang, result, "feedback.bookmarkSaveFailed"),
      });
    }
    return result;
  }

  if (!tab.url || (!tab.url.startsWith("http://") && !tab.url.startsWith("https://"))) {
    const err = t(lang, "notify.httpOnly");
    await showNotification(t(lang, "notify.title"), err);
    return { ok: false, code: "HTTP_ONLY", error: err };
  }

  try {
    await sendMessageToTab(tab.id, {
      type: "suzaku:run-action",
      action,
    });
    return { ok: true };
  } catch (error) {
    const msg = error?.message || t(lang, "notify.cannotRunOnPage");
    await showNotification(t(lang, "notify.title"), msg);
    return { ok: false, code: "CAPTURE_START_FAILED", error: msg };
  }
}

async function handleContextMenuClick(info, tab) {
  const settings = await loadSettings();
  const lang = resolveLanguage(settings.language);
  const tabId = typeof tab?.id === "number" ? tab.id : null;

  if (info.menuItemId === MENU_IDS.BOOKMARK) {
    const pageUrl = tab?.url || info.pageUrl || "";
    const result = await performSaveBookmark({
      url: pageUrl,
      tabTitle: tab?.title || "",
      windowId: tab?.windowId,
      tabId,
    });
    if (result.ok) {
      const msg = result.data?.duplicate
        ? t(lang, "feedback.bookmarkDuplicate")
        : t(lang, "notify.bookmarkSaved");
      await notifyTabOrBrowser(tabId, { tone: result.data?.duplicate ? "warn" : "ok", message: msg });
    } else {
      await notifyTabOrBrowser(tabId, {
        tone: "error",
        title: t(lang, "notify.captureFailedTitle"),
        message: localizeErrorResponse(lang, result, "feedback.bookmarkSaveFailed"),
      });
    }
    return;
  }

  if (info.menuItemId === MENU_IDS.IMAGE || info.menuItemId === MENU_IDS.VIDEO) {
    const targetUrl = info.srcUrl;
    if (!targetUrl) {
      await notifyTabOrBrowser(tabId, {
        tone: "error",
        message: t(lang, "notify.noMediaUrl"),
      });
      return;
    }
    const pageUrl = tab?.url || info.pageUrl || "";
    const kind = info.menuItemId === MENU_IDS.VIDEO ? "video" : "image";
    const inferredName = inferItemName(targetUrl, "");

    if (settings.askWhereToSave && tabId !== null) {
      try {
        const state = await performCheckConnection({ forContentScript: true });
        await sendMessageToTab(tabId, {
          type: "suzaku:open-save-modal",
          item: {
            url: targetUrl,
            kind,
            name: inferredName,
            website: pageUrl,
            referer: pageUrl,
          },
          folders: state.ok ? state.folders : [],
          settings: pickContentSettings(settings),
        });
        return;
      } catch {
        // Fall through to direct save on restricted pages.
      }
    }

    const result = await performSaveMedia(
      {
        url: targetUrl,
        name: inferredName,
        website: pageUrl,
        referer: pageUrl,
        kind,
      },
      tabId,
    );
    if (result.ok) {
      const msg =
        kind === "video"
          ? result.data?.duplicate
            ? t(lang, "notify.videoDuplicate")
            : t(lang, "notify.videoSaved")
          : result.data?.duplicate
            ? t(lang, "notify.imageDuplicate")
            : t(lang, "notify.imageSaved");
      await notifyTabOrBrowser(tabId, { tone: result.data?.duplicate ? "warn" : "ok", message: msg });
    } else {
      await notifyTabOrBrowser(tabId, {
        tone: "error",
        title: t(lang, "notify.captureFailedTitle"),
        message: localizeErrorResponse(lang, result, "overlay.saveFailed"),
      });
    }
  }
}

async function handleRuntimeMessage(message, sender) {
  if (!message || typeof message !== "object") {
    return { ok: false, error: "Invalid message." };
  }
  const fromContentScript = Boolean(sender?.tab);
  const tabId = typeof sender?.tab?.id === "number" ? sender.tab.id : message.tabId ?? null;

  switch (message.type) {
    case "suzaku:check-connection":
      return performCheckConnection({ forContentScript: fromContentScript });

    case "suzaku:list-folders": {
      const state = await performCheckConnection({ forContentScript: true });
      return state.ok
        ? {
            ok: true,
            folders: state.folders,
            quickFolders: state.quickFolders,
            settings: state.settings,
          }
        : state;
    }

    case "suzaku:create-folder":
      return performCreateFolder({
        folderName: message.folderName,
        parent: message.parent,
      });

    case "suzaku:save-media":
      return performSaveMedia(message.payload || message, tabId);

    case "suzaku:save-bookmark":
      return performSaveBookmark({
        ...(message.payload || message),
        tabId: tabId ?? message.payload?.tabId ?? message.tabId,
        windowId: sender?.tab?.windowId ?? message.payload?.windowId ?? message.windowId,
      });

    case "suzaku:batch-save":
      return performBatchSave(message.payload || message, tabId);

    case "suzaku:cancel-batch-save": {
      const targetId = typeof message.batchId === "string" ? message.batchId.trim() : "";
      let cancelled = 0;
      if (targetId) {
        const ctrl = activeBatchSaves.get(targetId);
        if (ctrl) {
          ctrl.abort();
          cancelled = 1;
        }
      } else {
        for (const ctrl of activeBatchSaves.values()) {
          ctrl.abort();
          cancelled += 1;
        }
      }
      return { ok: true, cancelled };
    }

    case "suzaku:scan-page-media": {
      if (typeof tabId !== "number" || !ext.scripting?.executeScript) {
        return { ok: false, error: "Cannot scan media on this tab." };
      }
      try {
        const executions = await ext.scripting.executeScript({
          target: { tabId },
          func: scanDocumentMedia,
        });
        const scanResult = executions?.[0]?.result;
        const pageUrl = scanResult?.pageUrl || sender?.tab?.url || message.pageUrl || "";
        const baseUrl = scanResult?.baseUrl || pageUrl;
        const normalized = normalizeScannedMedia(scanResult?.items ?? [], baseUrl);
        return { ok: true, pageUrl, baseUrl, ...normalized };
      } catch (error) {
        return { ok: false, error: error?.message || "Failed to scan page media." };
      }
    }

    case "suzaku:capture-visible-tab": {
      const windowId = sender?.tab?.windowId ?? message.windowId;
      if (typeof windowId !== "number") {
        return { ok: false, error: "Could not determine browser window for screenshot." };
      }
      try {
        const dataUrl = await captureVisibleTabPaced(windowId, {
          format: message.format || "png",
          quality: message.quality ?? 92,
        });
        const reply = { ok: true, dataUrl };
        if (message.step && typeof message.viewportHeight === "number") {
          reply.slice = resolveStitchSlice(
            message.step,
            message.actualScrollY,
            message.viewportHeight,
          );
        }
        return reply;
      } catch (error) {
        return { ok: false, error: error?.message || "Failed to capture visible tab." };
      }
    }

    case "suzaku:compute-crop-rect": {
      try {
        const settings = await loadSettings();
        const rect = computeCropRect({
          selection: message.selection,
          viewport: message.viewport,
          imageSize: message.imageSize,
          dpr: message.dpr,
          retina: settings.retinaCapture,
        });
        const format = screenshotMimeAndQuality(settings.screenshotFormat);
        const name = buildScreenshotName("Area", message.pageTitle || "");
        return { ok: true, rect, format, name };
      } catch (error) {
        return { ok: false, error: error?.message || "Invalid crop area." };
      }
    }

    case "suzaku:compute-visible-size": {
      try {
        const settings = await loadSettings();
        const size = computeVisibleOutputSize({
          imageWidth: message.imageWidth,
          imageHeight: message.imageHeight,
          viewportWidth: message.viewportWidth,
          viewportHeight: message.viewportHeight,
          dpr: message.dpr,
          retina: settings.retinaCapture,
        });
        const format = screenshotMimeAndQuality(settings.screenshotFormat);
        const name = buildScreenshotName("Visible", message.pageTitle || "");
        return { ok: true, size, format, name };
      } catch (error) {
        return { ok: false, error: error?.message || "Invalid visible capture dimensions." };
      }
    }

    case "suzaku:compute-stitch-plan": {
      try {
        const settings = await loadSettings();
        const plan = computeScrollStitchPlan({
          scrollHeight: message.scrollHeight,
          viewportHeight: message.viewportHeight,
          viewportWidth: message.viewportWidth,
          dpr: message.dpr,
          retina: settings.retinaCapture,
        });
        const format = screenshotMimeAndQuality(settings.screenshotFormat);
        const name = buildScreenshotName("Full Page", message.pageTitle || "");
        return { ok: true, plan, format, name, scrollDelaySec: settings.scrollDelaySec };
      } catch (error) {
        return { ok: false, error: error?.message || "Failed to compute stitch plan." };
      }
    }

    case "suzaku:normalize-scanned-media": {
      const normalized = normalizeScannedMedia(message.items, message.pageUrl || "");
      return { ok: true, ...normalized };
    }

    case "suzaku:dispatch-action":
      return dispatchAction(message.action, message.tabId ?? tabId);

    case "suzaku:get-commands": {
      const commands = await getBrowserCommands();
      const capabilities = getShortcutCapabilities();
      return { ok: true, commands, capabilities };
    }

    case "suzaku:open-shortcuts": {
      const capabilities = getShortcutCapabilities();
      if (!capabilities.canOpenShortcutsPage) {
        return {
          ok: false,
          error:
            capabilities.browser === "safari"
              ? "Safari extension shortcuts must be configured in Safari Settings."
              : "This browser does not allow opening a shortcuts page directly.",
          capabilities,
        };
      }
      const opened = await openShortcutsPage();
      return opened
        ? { ok: true, capabilities }
        : { ok: false, error: "Could not open browser shortcuts page.", capabilities };
    }

    case "suzaku:update-command": {
      const name = typeof message.name === "string" ? message.name.trim() : "";
      if (!SCREENSHOT_COMMANDS.includes(name)) {
        return { ok: false, error: `Unknown command: ${String(message.name || "")}` };
      }
      const result = await updateBrowserCommand(name, message.shortcut);
      const commands = await getBrowserCommands();
      if (!result.ok) {
        return { ok: false, error: result.error || "Failed to update shortcut.", commands };
      }
      return { ok: true, commands };
    }

    case "suzaku:reset-commands": {
      // Bookmark and batch bindings are edited in-page. Preserve their native overrides.
      let firstError = null;
      for (const name of SCREENSHOT_COMMANDS) {
        const res = await resetBrowserCommand(name);
        if (!res.ok && !firstError) {
          firstError = res.error || "Failed to reset shortcut.";
        }
      }
      const commands = await getBrowserCommands();
      if (firstError) {
        return { ok: false, error: firstError, commands };
      }
      return { ok: true, commands };
    }

    case "suzaku:get-i18n": {
      const [settings, browserCommands] = await Promise.all([
        loadSettings(),
        getBrowserCommands(),
      ]);
      const { lang, messages } = getMessagesForLanguage(settings.language);
      return {
        ok: true,
        lang,
        messages,
        settings: pickContentSettings(settings),
        browserCommands,
      };
    }

    case "suzaku:get-debug-report": {
      const [settings, connectionStatus, logs] = await Promise.all([
        loadSettings(),
        loadConnectionStatus(),
        loadDiagnosticLogs(),
      ]);
      const manifest =
        ext.runtime && typeof ext.runtime.getManifest === "function"
          ? ext.runtime.getManifest()
          : null;
      const report = buildDebugReport({
        manifest,
        settings,
        connectionStatus,
        logs,
      });
      return { ok: true, report };
    }

    default:
      return { ok: false, error: `Unknown message type: ${String(message.type)}` };
  }
}

ext.runtime.onInstalled.addListener(() => {
  void registerContextMenus();
});

if (ext.runtime.onStartup) {
  ext.runtime.onStartup.addListener(() => {
    void registerContextMenus();
  });
}

if (ext.storage?.onChanged) {
  ext.storage.onChanged.addListener((changes, area) => {
    if (area === "local" && changes.language) {
      void registerContextMenus();
    }
  });
}

if (ext.contextMenus?.onClicked) {
  ext.contextMenus.onClicked.addListener((info, tab) => {
    void handleContextMenuClick(info, tab);
  });
}

if (ext.commands?.onCommand) {
  ext.commands.onCommand.addListener((command) => {
    const action = COMMAND_NAME_TO_ACTION[command];
    if (action) {
      void dispatchAction(action);
    }
  });
}

if (ext.runtime?.onMessage) {
  ext.runtime.onMessage.addListener((message, sender, sendResponse) => {
    handleRuntimeMessage(message, sender)
      .then((res) => sendResponse(res))
      .catch((error) => sendResponse({ ok: false, error: error?.message || "Internal error." }));
    return true;
  });
}
